//! `git.fetch` natively: protocol-v2 fetches through the `dekopon:http/client` shape into a
//! workspace-shaped pool, against `git http-backend` on loopback, each compared with native git
//! fetching the same wants from the same server.

#![cfg(test)]

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use dekopon_broker_host::asset::AssetInputs;
use dekopon_broker_host::{
    BrokerHostError, BrokerHostLimits, BrokerProviderRegistry, HttpInvocation, Streams,
};
use dekopon_capability::broker::AuthorizationGate;
use dekopon_capability::{
    ExecutionConstraints, ProposedInvocation, StorageAccess, StorageConstraints, StorageInterface,
    StorageIsolation, StorageRetention, StorageScope,
};
use dekopon_core::{Actor, TraceId};
use dekopon_git_provider::{
    FetchCommand, FetchInput, FetchOutcome, Loopback, Pool, Transport, git, run_fetch,
};
use dekopon_provider_sdk::provider::endpoint::Base;
use dekopon_provider_sdk::provider::workspace::{Failure, QuotaLimit, QuotaRefusal, StorageError};
use dekopon_provider_sdk::provider::{Header, HttpError, Request, Response};
use dekopon_storage_host::{Failure as Refusal, StorageHostError};

mod pool;
use pool::{Call, Dir, Quota, Writer, claim};

fn git_env(command: &mut Command) -> &mut Command {
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("LC_ALL", "C")
}

fn native(dir: &Path, args: &[&str]) -> (Vec<u8>, Vec<u8>, i32) {
    let out = git_env(Command::new("git").arg("-C").arg(dir).args(args))
        .output()
        .expect("git runs");
    (out.stdout, out.stderr, out.status.code().unwrap_or(-1))
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let (stdout, stderr, status) = native(dir, args);
    assert_eq!(
        status,
        0,
        "git {args:?}: {}",
        String::from_utf8_lossy(&stderr)
    );
    String::from_utf8(stdout).unwrap().trim_end().to_owned()
}

pub struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let unique = format!(
            "git-fetch-{label}-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let path = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `git http-backend` behind a minimal HTTP/1.1 server on loopback, one CGI run per request.
struct Server {
    port: u16,
    log: Arc<Mutex<Vec<String>>>,
}

fn serve(root: PathBuf) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&log);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let root = root.clone();
            let seen = Arc::clone(&seen);
            std::thread::spawn(move || handle(stream, &root, &seen));
        }
    });
    Server { port, log }
}

fn handle(stream: TcpStream, root: &Path, seen: &Mutex<Vec<String>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut writer = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = line.split_whitespace();
        let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
            return;
        };
        let (method, target) = (method.to_owned(), target.to_owned());
        let mut headers = BTreeMap::new();
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            let (name, value) = header.split_once(':').unwrap();
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        let mut body = Vec::new();
        if headers
            .get("transfer-encoding")
            .is_some_and(|value| value == "chunked")
        {
            loop {
                let mut size = String::new();
                reader.read_line(&mut size).unwrap();
                let size = usize::from_str_radix(size.trim(), 16).unwrap();
                let mut chunk = vec![0; size + 2];
                reader.read_exact(&mut chunk).unwrap();
                if size == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..size]);
            }
        } else if let Some(length) = headers.get("content-length") {
            body.resize(length.parse().unwrap(), 0);
            reader.read_exact(&mut body).unwrap();
        }
        if headers
            .get("content-encoding")
            .is_some_and(|value| value == "gzip")
        {
            let mut gunzip = Command::new("gzip")
                .arg("-dc")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            gunzip.stdin.take().unwrap().write_all(&body).unwrap();
            body = gunzip.wait_with_output().unwrap().stdout;
        }
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let mut cgi = git_env(&mut Command::new("git"))
            .arg("http-backend")
            .env("GIT_PROJECT_ROOT", root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("PATH_INFO", path)
            .env("QUERY_STRING", query)
            .env("REQUEST_METHOD", &method)
            .env("REMOTE_ADDR", "127.0.0.1")
            .env(
                "CONTENT_TYPE",
                headers.get("content-type").cloned().unwrap_or_default(),
            )
            .env("CONTENT_LENGTH", body.len().to_string())
            .env(
                "GIT_PROTOCOL",
                headers.get("git-protocol").cloned().unwrap_or_default(),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        cgi.stdin.take().unwrap().write_all(&body).unwrap();
        let out = cgi.wait_with_output().unwrap().stdout;
        let split = out
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap_or(0);
        let (head, payload) = (&out[..split], &out[(split + 4).min(out.len())..]);
        let mut status = "200 OK".to_owned();
        let mut response = String::new();
        for line in String::from_utf8_lossy(head).split("\r\n") {
            match line.split_once(':') {
                Some((name, value)) if name.eq_ignore_ascii_case("status") => {
                    value.trim().clone_into(&mut status);
                }
                Some(_) => response.push_str(&format!("{line}\r\n")),
                None => {}
            }
        }
        seen.lock()
            .unwrap()
            .push(format!("{method} {}", path.rsplit('/').next().unwrap()));
        writer
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\n{response}Content-Length: {}\r\n\r\n",
                    payload.len()
                )
                .as_bytes(),
            )
            .unwrap();
        writer.write_all(payload).unwrap();
        if headers
            .get("connection")
            .is_some_and(|value| value == "close")
        {
            return;
        }
    }
}

struct Fixture {
    tmp: TempDir,
    server: Server,
    base: String,
    head: String,
    r3: String,
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn commit_all(work: &Path, message: &str, date: u64) -> String {
    ok(work, &["add", "-A"]);
    let date = format!("{date} +0000");
    let out = git_env(Command::new("git").arg("-C").arg(work).args([
        "-c",
        "user.name=A",
        "-c",
        "user.email=a@example.com",
        "commit",
        "-q",
        "-m",
        message,
    ]))
    .env("GIT_AUTHOR_DATE", &date)
    .env("GIT_COMMITTER_DATE", &date)
    .output()
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    ok(work, &["rev-parse", "HEAD"])
}

/// A server repository: five commits of history, then base, head and a third round, with an
/// executable, a symlink, nested directories, a binary file and a file over 1 MiB.
fn fixture() -> Fixture {
    let tmp = TempDir::new("srv");
    let work = tmp.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    ok(&work, &["init", "-q", "-b", "main"]);
    for n in 0..5 {
        write(&work.join("README.md"), format!("history {n}\n").as_bytes());
        commit_all(&work, &format!("history {n}"), 1_700_000_000 + n);
    }
    let big: Vec<u8> = (0..120_000_u32)
        .flat_map(|n| format!("line {n}\n").into_bytes())
        .collect();
    write(&work.join("README.md"), b"# app\n");
    write(&work.join("src/main.rs"), b"fn main() {}\n");
    write(&work.join("src/lib/deep/mod.rs"), b"pub mod x;\n");
    write(&work.join("scripts/run.sh"), b"#!/bin/sh\necho run\n");
    std::fs::set_permissions(
        work.join("scripts/run.sh"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    symlink("README.md", work.join("link")).unwrap();
    write(&work.join("gone.txt"), b"leaves in head\n");
    write(&work.join("gone/only.txt"), b"its directory leaves too\n");
    write(&work.join("data/big.txt"), &big);
    write(&work.join("data/bin"), b"\x00\x01\x02binary");
    let base = commit_all(&work, "base", 1_700_001_000);
    write(&work.join("README.md"), b"# app\n\nNow with docs.\n");
    write(&work.join("src/new.rs"), b"// new\n");
    std::fs::remove_file(work.join("gone.txt")).unwrap();
    std::fs::remove_dir_all(work.join("gone")).unwrap();
    let mut big2 = big;
    big2.extend_from_slice(b"one more line\n");
    write(&work.join("data/big.txt"), &big2);
    let head = commit_all(&work, "head\n\nwith a body", 1_700_002_000);
    write(&work.join("src/main.rs"), b"fn main() { run(); }\n");
    std::fs::remove_file(work.join("src/new.rs")).unwrap();
    let r3 = commit_all(&work, "round three", 1_700_003_000);
    let srv = tmp.0.join("srv/acme/app.git");
    std::fs::create_dir_all(srv.parent().unwrap()).unwrap();
    ok(
        &tmp.0,
        &[
            "clone",
            "-q",
            "--bare",
            "--no-local",
            work.to_str().unwrap(),
            srv.to_str().unwrap(),
        ],
    );
    ok(
        &srv,
        &["config", "uploadpack.allowReachableSHA1InWant", "true"],
    );
    ok(&srv, &["config", "uploadpack.allowFilter", "true"]);
    ok(&srv, &["update-ref", "refs/heads/main", &base]);
    ok(&srv, &["update-ref", "refs/pull/1/head", &head]);
    ok(&srv, &["update-ref", "refs/pull/1/r3", &r3]);
    let server = serve(tmp.0.join("srv"));
    Fixture {
        tmp,
        server,
        base,
        head,
        r3,
    }
}

impl Fixture {
    fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.server.port)
    }

    fn url(&self) -> String {
        format!("{}/acme/app.git", self.origin())
    }

    fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut *self.server.log.lock().unwrap())
    }

    fn dir(&self, name: &str) -> PathBuf {
        let dir = self.tmp.0.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

/// Runs the command up to the provider's exit; the broker has not ended the call.
fn start(
    pool: &Dir,
    origin: &str,
    dir: Option<&str>,
    command: FetchCommand,
    args: &[&str],
) -> FetchOutcome {
    run_fetch(
        pool,
        &Loopback::new(),
        &Base::parse(origin).unwrap(),
        &FetchInput {
            repository: dir.map(str::to_owned),
            command,
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        },
    )
}

fn run(
    pool: &Dir,
    fx: &Fixture,
    dir: Option<&str>,
    command: FetchCommand,
    args: &[&str],
) -> FetchOutcome {
    let outcome = start(pool, &fx.origin(), dir, command, args);
    pool.finish(outcome.error.is_none())
        .expect("the queue applies");
    outcome
}

/// Runs a command the provider finishes and the broker then refuses: the path and why.
fn conflict(
    pool: &Dir,
    fx: &Fixture,
    dir: Option<&str>,
    command: FetchCommand,
    args: &[&str],
) -> (String, Refusal) {
    succeeded(&start(pool, &fx.origin(), dir, command, args));
    match pool.finish(true) {
        Err(StorageHostError::QueueRefused(error)) => (error.path, error.failure),
        other => panic!("the queue is refused: {other:?}"),
    }
}

fn succeeded(outcome: &FetchOutcome) -> String {
    if let Some(error) = &outcome.error {
        panic!(
            "{error}\nstdout: {}",
            String::from_utf8_lossy(&outcome.stdout)
        );
    }
    String::from_utf8(outcome.stdout.clone()).unwrap()
}

fn failed(outcome: &FetchOutcome) -> (u8, String) {
    let error = outcome.error.as_ref().expect("the call fails");
    (error.status(), error.to_string())
}

fn objects(repo: &Path) -> Vec<String> {
    let listed = ok(repo, &["cat-file", "--batch-all-objects", "--batch-check"]);
    let mut lines: Vec<String> = listed.lines().map(str::to_owned).collect();
    lines.sort();
    lines
}

fn refs(repo: &Path) -> String {
    ok(repo, &["for-each-ref", "--format=%(objectname) %(refname)"])
}

fn shallow(repo: &Path) -> String {
    std::fs::read_to_string(repo.join("shallow")).unwrap_or_default()
}

fn packs(repo: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(repo.join("objects/pack"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "pack"))
        .collect();
    found.sort();
    found
}

/// Native git fetching the same wants, keeping them where the provider keeps them; returns the
/// server's object count from its progress.
fn native_fetch(repo: &Path, url: &str, args: &[&str]) -> usize {
    let mut argv = vec!["fetch", "--progress", "--no-tags", "--no-write-fetch-head"];
    argv.extend(args.iter().take_while(|arg| arg.starts_with("--")));
    argv.push(url);
    argv.extend(args.iter().skip_while(|arg| arg.starts_with("--")));
    let (_, stderr, status) = native(repo, &argv);
    let text = String::from_utf8_lossy(&stderr);
    assert_eq!(status, 0, "{text}");
    text.split(['\r', '\n'])
        .find_map(|line| line.trim().strip_prefix("remote: Total "))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|count| count.parse().ok())
        .unwrap_or(0)
}

/// Each `.idx` is byte-identical to native `git index-pack` of the same `.pack`.
fn assert_index_pack(repo: &Path, scratch: &Path) {
    for pack in packs(repo) {
        let copy = scratch.join(pack.file_name().unwrap());
        std::fs::copy(&pack, &copy).unwrap();
        ok(scratch, &["index-pack", copy.to_str().unwrap()]);
        let theirs = std::fs::read(copy.with_extension("idx")).unwrap();
        let ours = std::fs::read(pack.with_extension("idx")).unwrap();
        assert!(
            theirs == ours,
            "{} differs from git index-pack",
            pack.display()
        );
    }
}

fn new_pack(repo: &Path, before: &[PathBuf]) -> PathBuf {
    let added: Vec<PathBuf> = packs(repo)
        .into_iter()
        .filter(|pack| !before.contains(pack))
        .collect();
    assert_eq!(added.len(), 1, "{added:?}");
    added[0].clone()
}

fn fetched_count(out: &str) -> usize {
    out.split("Fetched ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .and_then(|n| n.parse().ok())
        .unwrap()
}

fn pack_objects(pack: &Path) -> usize {
    let idx = std::fs::read(pack.with_extension("idx")).unwrap();
    u32::from_be_bytes(idx[8 + 255 * 4..8 + 256 * 4].try_into().unwrap()) as usize
}

/// The tree `git archive REV` writes, as the workspace holds it: a symlink is a file holding its
/// target, and an executable a plain file.
fn archive(repo: &Path, rev: &str, into: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::create_dir_all(into).unwrap();
    let tar = git_env(
        Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["archive", rev]),
    )
    .output()
    .unwrap()
    .stdout;
    let mut untar = Command::new("tar")
        .arg("-xf")
        .arg("-")
        .arg("-C")
        .arg(into)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    untar.stdin.take().unwrap().write_all(&tar).unwrap();
    assert!(untar.wait().unwrap().success());
    files(into, &[])
}

fn files(root: &Path, skip: &[&str]) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if skip.contains(&rel.as_str()) {
                continue;
            }
            let kind = entry.file_type().unwrap();
            if kind.is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                out.insert(rel, target.to_string_lossy().into_owned().into_bytes());
            } else if kind.is_dir() {
                stack.push(path);
            } else {
                out.insert(rel, std::fs::read(&path).unwrap());
            }
        }
    }
    out
}

#[test]
fn clone_fetch_by_sha_and_ref_and_check_out_match_native_git() {
    let fx = fixture();
    let pool_dir = fx.dir("pool");
    let pool = Dir::new(&pool_dir);
    let ours = pool_dir.join("repos/app.git");
    let theirs = fx.dir("native").join("app.git");
    let scratch = fx.dir("scratch");

    std::fs::create_dir_all(pool_dir.join("repos")).unwrap();
    let out = succeeded(&run(
        &pool,
        &fx,
        Some("repos"),
        FetchCommand::Clone,
        &["--bare", "acme/app", "app.git"],
    ));
    assert!(out.contains("at depth 1"), "{out}");
    assert_eq!(
        fx.take_requests(),
        ["GET refs", "POST git-upload-pack", "POST git-upload-pack"]
    );
    ok(
        theirs.parent().unwrap(),
        &[
            "clone",
            "-q",
            "--bare",
            "--depth",
            "1",
            "--no-tags",
            &fx.url(),
            "app.git",
        ],
    );
    fx.take_requests();
    assert_eq!(objects(&ours), objects(&theirs));
    assert_eq!(shallow(&ours), shallow(&theirs));
    assert_eq!(refs(&ours), refs(&theirs));
    assert_eq!(ok(&ours, &["symbolic-ref", "HEAD"]), "refs/heads/main");

    // By SHA, depth 1, with the kept refs as haves.
    let before = packs(&ours);
    let head_ref = format!("refs/fetched/{}", fx.head);
    let out = succeeded(&run(
        &pool,
        &fx,
        Some("repos/app.git"),
        FetchCommand::Fetch,
        &["origin", &fx.head],
    ));
    assert!(out.contains(&format!("{} {head_ref}", fx.head)), "{out}");
    assert!(out.contains("sending 1 have;"), "{out}");
    assert_eq!(fx.take_requests(), ["GET refs", "POST git-upload-pack"]);
    let total = native_fetch(
        &theirs,
        &fx.url(),
        &["--depth=1", &format!("+{}:{head_ref}", fx.head)],
    );
    fx.take_requests();
    assert_eq!(fetched_count(&out), total);
    assert!(pack_objects(&new_pack(&ours, &before)) >= total);
    assert_eq!(objects(&ours), objects(&theirs));
    assert_eq!(shallow(&ours), shallow(&theirs));
    assert_eq!(refs(&ours), refs(&theirs));

    // By ref, incremental: only what the kept refs do not already cover.
    let before = packs(&ours);
    let out = succeeded(&run(
        &pool,
        &fx,
        Some("repos/app.git"),
        FetchCommand::Fetch,
        &["pull/1/r3"],
    ));
    assert!(out.contains("refs/remotes/origin/pull/1/r3"), "{out}");
    assert_eq!(
        fx.take_requests(),
        ["GET refs", "POST git-upload-pack", "POST git-upload-pack"]
    );
    let total = native_fetch(
        &theirs,
        &fx.url(),
        &["--depth=1", "+refs/pull/1/r3:refs/remotes/origin/pull/1/r3"],
    );
    fx.take_requests();
    let incremental = fetched_count(&out);
    assert_eq!(incremental, total);
    new_pack(&ours, &before);
    assert!(
        incremental < 10,
        "{incremental} objects: the haves were not used"
    );
    assert_eq!(objects(&ours), objects(&theirs));
    assert_eq!(shallow(&ours), shallow(&theirs));
    assert_eq!(refs(&ours), refs(&theirs));
    assert_index_pack(&ours, &scratch);

    // Base and head checked out, each byte-identical to git archive.
    for (name, rev) in [("base", &fx.base), ("head", &fx.head)] {
        let out = succeeded(&run(
            &pool,
            &fx,
            Some("repos/app.git"),
            FetchCommand::Worktree,
            &["add", &format!("../{name}"), rev],
        ));
        assert!(out.contains("HEAD is now at"), "{out}");
        let expected = archive(&theirs, rev, &scratch.join(format!("archive-{name}")));
        assert_eq!(
            files(&pool_dir.join("repos").join(name), &[".git"]),
            expected,
            "{name}"
        );
        assert_eq!(
            ok(&pool_dir.join("repos").join(name), &["rev-parse", "HEAD"]),
            *rev
        );
    }
    // Native git takes the worktree for a clean checkout once it refreshes the zeroed stat data.
    let head_tree = pool_dir.join("repos/head");
    assert_eq!(
        ok(
            &head_tree,
            &["-c", "core.fileMode=false", "status", "--porcelain"]
        ),
        ""
    );

    // A re-checkout writes only the paths whose blob changed and removes the paths that left.
    let changed = ok(
        &theirs,
        &["diff", "--name-status", "--no-renames", &fx.head, &fx.r3],
    );
    let writes = changed
        .lines()
        .filter(|line| !line.starts_with('D'))
        .count();
    let removes = changed.lines().filter(|line| line.starts_with('D')).count();
    let out = succeeded(&run(
        &pool,
        &fx,
        Some("repos/head"),
        FetchCommand::Checkout,
        &[&fx.r3],
    ));
    assert!(
        out.contains(&format!("Updated {writes} files"))
            && out.contains(&format!("removed {removes} in")),
        "{out}\n{changed}"
    );
    let expected = archive(&theirs, &fx.r3, &scratch.join("archive-r3"));
    assert_eq!(files(&head_tree, &[".git"]), expected);
    assert_eq!(ok(&head_tree, &["rev-parse", "HEAD"]), fx.r3);
}

#[test]
fn a_non_bare_clone_checks_out_head_and_reads_through_git_read() {
    let fx = fixture();
    let pool_dir = fx.dir("pool");
    let pool = Dir::new(&pool_dir);
    let out = succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &[&fx.url(), "app"],
    ));
    assert!(out.contains("Checked out"), "{out}");
    let theirs = fx.dir("native").join("app");
    ok(
        theirs.parent().unwrap(),
        &["clone", "-q", "--depth", "1", "--no-tags", &fx.url(), "app"],
    );
    let ours = pool_dir.join("app");
    assert_eq!(objects(&ours), objects(&theirs));
    assert_eq!(shallow(&ours.join(".git")), shallow(&theirs.join(".git")));
    assert_eq!(refs(&ours), refs(&theirs));
    assert_eq!(files(&ours, &[".git"]), files(&theirs, &[".git"]));
    let read = git(&pool, Some("app"), &["log", "--format=%H %s"]);
    assert!(read.error.is_none());
    assert_eq!(read.stdout, native(&theirs, &["log", "--format=%H %s"]).0);
}

// At 22 bytes, gone/only.txt and data/big.txt are absent from main.
// The pull request changes the latter and grows README.md to exactly 22.
const FILTER: &str = "--filter=blob:limit=22";

#[test]
fn filtered_refetch_keeps_the_pack_under_quota() {
    let fx = fixture();
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &[FILTER, "acme/app", "app"],
    ));
    let pack = packs(&root.join("app/.git")).pop().unwrap();
    let room = pack.metadata().unwrap().len();
    assert!(room < pack.with_extension("idx").metadata().unwrap().len());
    let used: u64 = files(&root, &[])
        .values()
        .map(|bytes| bytes.len() as u64)
        .sum();
    let tight = Dir::with_quota(
        &root,
        Quota {
            max_bytes: used + room,
            ..Quota::DEFAULT
        },
    );
    let fetch = ["fetch", "origin", "main"];
    let show = || call(&pool, &fx, "app", &["show", "HEAD:README.md"]).unwrap();
    let fetched = call(&tight, &fx, "app", &fetch);
    assert_eq!(show(), "# app\n");
    fetched.unwrap();

    // An interrupted fetch can leave just the pack. Refuse the index once,
    // then verify that another fetch can finish publishing it.
    std::fs::remove_file(pack.with_extension("idx")).unwrap();
    let refused = Dir::hooked(&root, refuse_at("stage", 1));
    let (status, error) = call(&refused, &fx, "app", &fetch).unwrap_err();
    assert_eq!(status, 128);
    assert!(error.contains(".idx'"), "{error}");
    assert!(pack.exists());
    call(&pool, &fx, "app", &fetch).unwrap();
    assert_eq!(show(), "# app\n");
}

#[test]
fn filtered_path_checkout_indexes_omissions_in_an_empty_worktree() {
    let fx = fixture();
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &[FILTER, "acme/app", "app"],
    ));
    call(
        &pool,
        &fx,
        "app",
        &["worktree", "add", "--no-checkout", "../linked", "HEAD"],
    )
    .unwrap();
    let linked = |args: &[&str]| call(&pool, &fx, "linked", args).unwrap();
    linked(&["checkout", "HEAD", "--", "data/"]);
    assert_eq!(linked(&["status", "--short", "--", "data/"]), "");
    assert!(!root.join("linked/README.md").exists());
    linked(&["checkout", "HEAD", "--", "."]);
    assert_eq!(linked(&["status", "--short"]), "");
    assert_eq!(
        std::fs::read(root.join("linked/README.md")).unwrap(),
        b"# app\n"
    );
    let local = root.join("linked/data/big.txt");
    write(&local, b"local");
    linked(&["checkout", "HEAD", "--", "data/"]);
    assert_eq!(std::fs::read(local).unwrap(), b"local");

    let work = root.join("linked");
    ok(&work, &["update-index", "--chmod=+x", "gone/only.txt"]);
    linked(&["checkout", "HEAD", "--", "gone/"]);
    let status = ["status", "--short", "--", "gone/"];
    assert_eq!(linked(&status), "M  gone/only.txt\n");
    let (code, message) = call(&pool, &fx, "linked", &["checkout", "HEAD"]).unwrap_err();
    assert_eq!(code, 1);
    assert!(message.contains("gone/only.txt"), "{message}");
    assert_eq!(linked(&status), "M  gone/only.txt\n");

    // If the blob is available later, restoring from the index clears the bit.
    let text = ok(
        &fx.tmp.0.join("srv/acme/app.git"),
        &["show", "HEAD:gone/only.txt"],
    );
    let text = format!("{text}\n");
    make_object(&work, &["hash-object", "-w", "--stdin"], &text);
    linked(&["checkout", "--", "gone/only.txt"]);
    assert_eq!(
        std::fs::read_to_string(work.join("gone/only.txt")).unwrap(),
        text
    );
}

#[test]
fn filtered_check_reports_skipped_paths_alongside_whitespace_errors() {
    let fx = fixture();
    let repo = fx.tmp.0.join("srv/acme/app.git");
    let data = ok(&repo, &["rev-parse", "refs/pull/1/head:data"]);
    let small = make_object(&repo, &["hash-object", "-w", "--stdin"], "bad \n");
    let tree = make_object(
        &repo,
        &["mktree"],
        &format!(
            "040000 tree {data}\tdata\n100644 blob {small}\tsmall\n160000 commit {}\tsub\n",
            fx.r3
        ),
    );
    let head = make_object(&repo, &["commit-tree", &tree, "-p", &fx.base], "whitespace");
    ok(&repo, &["update-ref", "HEAD", &head]);
    let pool = Dir::new(fx.dir("pool"));
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &[FILTER, "--depth=2", "acme/app", "app"],
    ));
    let check = git(&pool, Some("app"), &["diff", "--check", "HEAD^", "HEAD"]);
    pool.finish(true).unwrap();
    assert_eq!(check.error.unwrap().status(), 2);
    assert_eq!(check.stdout, b"small:1: trailing whitespace.\n+bad \n");
    let notice = check.notice.unwrap();
    assert!(
        notice.contains("data/big.txt") && notice.contains("gone/only.txt"),
        "{notice}"
    );
    let (_, message) = call(&pool, &fx, "app", &["show", "HEAD:sub"]).unwrap_err();
    assert!(
        message.contains("bad object") && !message.contains("--filter"),
        "{message}"
    );
    let input = serde_json::json!({"repository": "app", "command": "diff", "args": ["--check", "HEAD^", "HEAD"]});
    let (stdout, stderr, status) = component_read(&pool, input);
    assert_eq!(status, 2);
    assert_eq!(stdout, check.stdout);
    assert!(
        stderr.contains(&notice) && stderr.contains("whitespace errors"),
        "{stderr}"
    );
}

#[test]
fn filtered_clones_keep_small_files_and_fetch_a_changed_large_file() {
    let fx = fixture();
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    let full = run(&pool, &fx, None, FetchCommand::Clone, &["acme/app", "full"]);
    succeeded(&full);
    assert_eq!(full.notice, None);
    assert!(root.join("full/data/big.txt").exists());
    ok(
        &root.join("full"),
        &["config", "--add", "remote.origin.url", "unused"],
    );
    call(&pool, &fx, "full", &["fetch", "origin", "main"]).unwrap();
    for (dir, flag) in [("app", "--depth=1"), ("bare", "--bare")] {
        let app = root.join(dir);
        let cloned = run(
            &pool,
            &fx,
            None,
            FetchCommand::Clone,
            &[flag, FILTER, "acme/app", dir],
        );
        succeeded(&cloned);
        assert!(cloned.traffic.received < full.traffic.received);
        let notice = cloned.notice.unwrap();
        assert_eq!(notice.lines().count(), 1);
        assert!(notice.starts_with(
            "2 files of 22 bytes or more are not here. git show REV:PATH can't print them."
        ));
        assert!(notice.contains("gh repo read-file"));
        assert_eq!(
            ok(&app, &["config", "remote.origin.partialclonefilter"]),
            "blob:limit=22"
        );
        let read = |args: &[&str]| call(&pool, &fx, dir, args).unwrap();
        if dir == "app" {
            assert_eq!(read(&["status", "--short"]), "");
            assert_eq!(ok(&app, &["status", "--short"]), "");
            assert!(!app.join("data/big.txt").exists());
            assert!(!app.join("gone/only.txt").exists());
            assert_eq!(
                std::fs::read(app.join("src/main.rs")).unwrap(),
                b"fn main() {}\n"
            );
        }
        let missing = |spec: &str| {
            let (code, message) = call(&pool, &fx, dir, &["show", spec]).unwrap_err();
            assert_eq!(code, 128);
            assert!(
                message.contains(spec) && message.contains(FILTER),
                "{message}"
            );
        };
        missing("HEAD:data/big.txt");
        let mixed = git(
            &pool,
            Some(dir),
            &[
                "show",
                "HEAD:data/big.txt",
                "HEAD:README.md",
                "HEAD:gone/only.txt",
            ],
        );
        pool.finish(true).unwrap();
        assert_eq!(mixed.stdout, b"# app\n");
        let error = mixed.error.unwrap();
        assert_eq!(error.status(), 128);
        assert!(error.to_string().contains("HEAD:data/big.txt"));
        assert!(mixed.notice.unwrap().contains("HEAD:gone/only.txt"));
        assert!(read(&["fetch", "origin", "refs/pull/1/head"]).contains("sending 0 haves"));
        missing("origin/pull/1/head:data/big.txt");
        missing("origin/pull/1/head:README.md");
        let names = read(&["diff", "--name-status", "HEAD", &fx.head]);
        assert!(names.contains("D\tgone/only.txt"));
        assert!(names.contains("A\tsrc/new.rs"));
        let diff = git(&pool, Some(dir), &["diff", "HEAD", &fx.head]);
        pool.finish(true).unwrap();
        assert!(diff.error.is_none(), "{:?}", diff.error);
        assert!(diff.notice.unwrap().contains("data/big.txt"));
        let patch = String::from_utf8(diff.stdout).unwrap();
        assert!(patch.contains("+// new") && !patch.contains("-# app"));
        let check = read(&["diff", "--check", "HEAD", &fx.head]);
        assert_eq!(check, "");
        read(&["fetch", "--deepen", "1", "origin", &fx.head]);
        let log = git(
            &pool,
            Some(dir),
            &["log", "--name-only", "--format=", &fx.head],
        );
        pool.finish(true).unwrap();
        assert!(log.error.is_none(), "{:?}", log.error);
        assert!(
            String::from_utf8(log.stdout)
                .unwrap()
                .contains("data/big.txt\n")
        );
        let notice = log.notice.unwrap();
        assert!(
            notice.contains("data/big.txt") && notice.contains("this clone stops here"),
            "{notice}"
        );
        let show = git(&pool, Some(dir), &["show", "--stat", "-p", &fx.head]);
        pool.finish(true).unwrap();
        assert!(show.error.is_none(), "{:?}", show.error);
        assert!(show.notice.unwrap().contains("data/big.txt"));
        assert!(String::from_utf8(show.stdout).unwrap().contains("+// new"));
    }
}

#[test]
fn filtered_checkout_only_removes_a_clean_copy_when_a_file_grows() {
    let fx = fixture();
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    let app = root.join("app");
    let file = app.join("README.md");
    let args = [FILTER, "acme/app", "app"];
    succeeded(&run(&pool, &fx, None, FetchCommand::Clone, &args));
    let read = |args: &[&str]| call(&pool, &fx, "app", args).unwrap();
    read(&["fetch", "origin", "refs/pull/1/head"]);
    let checkout =
        |pool: &Dir, args: &[&str]| run(pool, &fx, Some("app"), FetchCommand::Checkout, args);
    let racing = Dir::hooked(
        &root,
        once_at("usage", "", |writer| writer.put("app/README.md", b"edited")),
    );
    assert_eq!(
        conflict(
            &racing,
            &fx,
            Some("app"),
            FetchCommand::Checkout,
            &[&fx.head]
        ),
        ("/app/README.md".to_owned(), Refusal::Changed)
    );
    let (code, error) = failed(&checkout(&pool, &[&fx.head]));
    assert_eq!(code, 1);
    assert!(error.contains("README.md"));
    assert_eq!(std::fs::read(&file).unwrap(), b"edited");
    assert_eq!(read(&["rev-parse", "HEAD"]).trim(), fx.base);
    read(&["checkout", "--", "README.md"]);
    assert_eq!(std::fs::read(&file).unwrap(), b"# app\n");
    let changed = checkout(&pool, &[&fx.head]);
    succeeded(&changed);
    assert!(changed.notice.unwrap().contains("README.md"));
    assert!(!file.exists());
    assert_eq!(std::fs::read(app.join("src/new.rs")).unwrap(), b"// new\n");
    assert_eq!(read(&["status", "--short"]), "");
    write(&file, b"local");
    let restore = checkout(&pool, &["--", "README.md"]);
    succeeded(&restore);
    assert!(restore.notice.unwrap().contains("README.md"));
    assert_eq!(failed(&checkout(&pool, &["main"])).0, 1);
    assert_eq!(std::fs::read(&file).unwrap(), b"local");
    std::fs::remove_file(&file).unwrap();
    read(&["checkout", "main"]);
    assert_eq!(std::fs::read(&file).unwrap(), b"# app\n");
    assert_eq!(read(&["status", "--short"]), "");
    read(&["worktree", "add", "../linked", &fx.head]);
    assert!(!root.join("linked/README.md").exists());
    assert_eq!(
        call(&pool, &fx, "linked", &["status", "--short"]).unwrap(),
        ""
    );
}

#[test]
fn filtered_revision_uses_binary_units_and_counts_only_the_selected_tree() {
    let fx = fixture();
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    for (limit, label) in [("100k", "100 KiB"), ("1m", "1 MiB"), ("2m", "")] {
        let spec = format!("blob:limit={limit}");
        let args = [
            "--filter",
            &spec,
            "--revision=refs/pull/1/head",
            "--depth=2",
            "acme/app",
            limit,
        ];
        let got = run(&pool, &fx, None, FetchCommand::Clone, &args);
        succeeded(&got);
        assert_eq!(
            root.join(limit).join("data/big.txt").exists(),
            label.is_empty()
        );
        if label.is_empty() {
            assert_eq!(got.notice, None);
        } else {
            assert!(
                got.notice
                    .unwrap()
                    .starts_with(&format!("1 file of {label} or more is not here."))
            );
        }
        fx.take_requests();
        let out = call(&pool, &fx, limit, &["fetch", "origin", "main"]).unwrap();
        assert!(out.contains("sending 0 haves"), "{out}");
        assert!(fetched_count(&out) > 0, "{out}");
        assert_eq!(fx.take_requests(), CLONE_REQUESTS);
    }
}

#[test]
fn filtered_renames_compare_only_available_blobs_and_count_each_path() {
    let fx = fixture();
    let repo = fx.tmp.0.join("srv/acme/app.git");
    let blob = |n| make_object(&repo, &["hash-object", "-w", "--stdin"], &"x".repeat(n));
    let (small, big) = (blob(1023), blob(1024));
    let tree = |suffix: &str| {
        make_object(
            &repo,
            &["mktree"],
            &format!(
                "100644 blob {small}\tcode-{suffix}\n100644 blob {big}\tlarge-{suffix}\n100644 blob {big}\tduplicate\n"
            ),
        )
    };
    let base = make_object(&repo, &["commit-tree", &tree("old")], "before");
    let head = make_object(&repo, &["commit-tree", &tree("new"), "-p", &base], "after");
    ok(&repo, &["update-ref", "HEAD", &head]);
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    let args = ["--depth=2", "--filter=blob:limit=1k", "acme/app", "app"];
    let cloned = run(&pool, &fx, None, FetchCommand::Clone, &args);
    succeeded(&cloned);
    assert!(cloned.notice.unwrap().starts_with("2 files of 1 KiB"));
    let names = call(
        &pool,
        &fx,
        "app",
        &["diff", "--name-status", "HEAD^", "HEAD"],
    )
    .unwrap();
    assert_eq!(
        names,
        "R100\tcode-old\tcode-new\nA\tlarge-new\nD\tlarge-old\n"
    );
}

#[test]
fn filter_refusals_name_the_filter_and_leave_nothing() {
    let fx = fixture();
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    let clone = |flag: &str| {
        run(
            &pool,
            &fx,
            None,
            FetchCommand::Clone,
            &[flag, "acme/app", "app"],
        )
    };
    for spec in [
        "blob:none",
        "tree:1",
        "blob:limit=-1",
        "blob:limit=1kb",
        "blob:limit=18446744073709551615m",
    ] {
        let (code, error) = failed(&clone(&format!("--filter={spec}")));
        assert_eq!(code, 129);
        assert!(
            error.contains(spec) && error.contains("--filter=blob:limit=N"),
            "{error}"
        );
    }
    assert!(fx.take_requests().is_empty());
    ok(
        &fx.tmp.0.join("srv/acme/app.git"),
        &["config", "uploadpack.allowFilter", "false"],
    );
    let (code, error) = failed(&clone(FILTER));
    assert_eq!(code, 128);
    assert!(error.contains("Clone without --filter"));
    assert!(!root.join("app").exists());
}

/// Eight blobs shared across the tree keep the pack small while the checkout reads and
/// writes more than 250 MiB. Store them uncompressed to make the read volume predictable.
#[test]
fn a_large_clone_checks_out_all_its_files() {
    let fx = fixture();
    let repo = fx.dir("srv/acme/large.git");
    ok(&repo, &["init", "-q", "--bare", "-b", "main"]);
    ok(&repo, &["config", "core.compression", "0"]);
    let blobs: Vec<_> = ('a'..='h')
        .map(|c| {
            make_object(
                &repo,
                &["hash-object", "-w", "--stdin"],
                &c.to_string().repeat(2 * 1024 * 1024),
            )
        })
        .collect();
    let entries: String = blobs
        .iter()
        .cycle()
        .take(128)
        .enumerate()
        .map(|(i, id)| format!("100644 blob {id}\tf{i:03}\n"))
        .collect();
    let tree = make_object(&repo, &["mktree"], &entries);
    let head = make_object(&repo, &["commit-tree", &tree], "large\n");
    ok(&repo, &["update-ref", "HEAD", &head]);

    let root = fx.dir("pool");
    let pool = Dir::with_quota(
        &root,
        Quota {
            max_bytes: 320 * 1024 * 1024,
            ..Quota::DEFAULT
        },
    );
    succeeded(&start(
        &pool,
        &fx.origin(),
        None,
        FetchCommand::Clone,
        &["--depth", "1", "acme/large"],
    ));
    let ended = pool.finish(true).unwrap();
    println!(
        "{} bytes read, {} written",
        ended.read_bytes, ended.write_bytes
    );
    assert!(ended.read_bytes > 250 * 1024 * 1024);
    assert!(ended.write_bytes > 250 * 1024 * 1024);
    let app = root.join("large");
    assert_eq!(ok(&app, &["rev-parse", "HEAD"]), head);
    assert_eq!(ok(&app, &["status", "--porcelain"]), "");
}

#[test]
fn a_damaged_or_truncated_pack_leaves_no_clone() {
    struct Pack(Vec<u8>);
    impl Transport for Pack {
        fn send(&self, request: Request) -> Result<Response, HttpError> {
            if !request
                .body
                .get(4..)
                .is_some_and(|body| body.starts_with(b"command=fetch"))
            {
                return Loopback::new().send(request);
            }
            // Keep the sideband framing valid even when the pack is short.
            let mut body = format!("000dpackfile\n{:04x}\x01", self.0.len() + 5).into_bytes();
            body.extend(&self.0);
            body.extend(b"0000");
            Ok(Response {
                status: 200,
                headers: vec![],
                body,
            })
        }
    }

    let fx = fixture();
    let repo = fx.dir("srv/acme/tiny.git");
    ok(&repo, &["init", "-q", "-b", "main"]);
    write(&repo.join("file"), b"content\n");
    commit_all(&repo, "tiny", 1_700_000_000);
    let (mut pack, _, status) = native(&repo, &["pack-objects", "--stdout", "--all"]);
    assert_eq!(status, 0);
    let mut damaged = pack.clone();
    // Set the reserved DEFLATE block type just past the first object's zlib header.
    let first = gix_pack::data::Entry::from_bytes(&pack[12..], 12, gix_hash::Kind::Sha1).unwrap();
    damaged[12 + first.header_size() + 2] |= 0b110;
    pack.pop();

    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    let input = FetchInput {
        repository: None,
        command: FetchCommand::Clone,
        args: vec!["acme/tiny".into()],
    };
    for bytes in [damaged, pack] {
        let outcome = run_fetch(
            &pool,
            &Pack(bytes),
            &Base::parse(&fx.origin()).unwrap(),
            &input,
        );
        let (code, message) = failed(&outcome);
        assert_eq!(code, 128);
        assert!(
            message.starts_with("fatal: index-pack: inflate returned"),
            "{message}"
        );
        assert_eq!(pool.finish(false).unwrap().write_bytes, 0);
        assert!(pool_entries(&root).is_empty());
    }
}

/// The fixture with branches and tags for `clone --branch`. `v1` is a tag that begins another
/// tag's name, `both` a branch and a tag on different commits, and `file` a tag on a blob.
fn named_fixture() -> Fixture {
    let fx = fixture();
    let srv = fx.tmp.0.join("srv/acme/app.git");
    ok(&srv, &["branch", "topic/one", &fx.r3]);
    ok(&srv, &["branch", "both", &fx.head]);
    ok(&srv, &["tag", "both", &fx.r3]);
    ok(&srv, &["tag", "light", &fx.head]);
    ok(&srv, &["tag", "v1.2", &fx.base]);
    ok(&srv, &["tag", "file", &format!("{}:README.md", fx.head)]);
    for (tag, target) in [("v1", fx.head.as_str()), ("nested", "v1")] {
        ok(
            &srv,
            &[
                "-c",
                "user.name=A",
                "-c",
                "user.email=a@example.com",
                "tag",
                "-a",
                "-m",
                tag,
                tag,
                target,
            ],
        );
    }
    fx
}

const CLONE_REQUESTS: [&str; 3] = ["GET refs", "POST git-upload-pack", "POST git-upload-pack"];

#[test]
fn clone_revision_fetches_only_the_requested_history_and_can_fetch_main_later() {
    let fx = fixture();
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    let work = fx.tmp.0.join("work");
    let expected = archive(&work, &fx.head, &fx.dir("tree"));
    for (revision, requests) in [("refs/pull/1/head", 3), (fx.head.as_str(), 2)] {
        for bare in [false, true] {
            let dir = format!("app-{requests}-{bare}");
            let flag = format!("--revision={revision}");
            let mut args = vec!["--depth", "1", flag.as_str()];
            if bare {
                args.push("--bare");
            }
            args.extend(["acme/app", dir.as_str()]);
            fx.take_requests();
            succeeded(&run(&pool, &fx, None, FetchCommand::Clone, &args));
            assert_eq!(fx.take_requests(), CLONE_REQUESTS[..requests]);

            let app = root.join(&dir);
            let gitdir = app.join(if bare { "" } else { ".git" });
            let head = format!("{}\n", fx.head);
            assert_eq!(std::fs::read_to_string(gitdir.join("HEAD")).unwrap(), head);
            assert_eq!(shallow(&gitdir), head);
            assert_eq!(refs(&app), "");
            let reached = ok(&app, &["rev-list", "--objects", "HEAD"]);
            let reached: BTreeSet<_> = reached.lines().map(|line| &line[..40]).collect();
            let held = objects(&app);
            assert_eq!(
                held.iter().map(|line| &line[..40]).collect::<BTreeSet<_>>(),
                reached
            );

            let read = |args: &[&str]| call(&pool, &fx, &dir, args).unwrap();
            assert_eq!(read(&["rev-parse", "HEAD"]), head);
            assert_eq!(read(&["log", "--format=%H"]), head);
            assert!(read(&["show"]).starts_with(&format!("commit {head}")));
            if !bare {
                assert_eq!(files(&app, &[".git"]), expected);
                assert!(read(&["status"]).starts_with("Not currently on any branch.\n"));
                assert_eq!(read(&["status", "--short"]), "");
            }
            let out = read(&["fetch", "origin", "main"]);
            assert_eq!(fx.take_requests(), CLONE_REQUESTS);
            let whole = ok(&app, &["rev-list", "--objects", "origin/main"])
                .lines()
                .count();
            assert!(
                fetched_count(&out) < whole,
                "{whole} objects on main: {out}"
            );
            assert!(out.contains("sending 1 have;"), "{out}");
            ok(&app, &["fsck"]);
            assert_eq!(read(&["rev-parse", "origin/main"]).trim_end(), fx.base);
            assert_eq!(read(&["rev-parse", "HEAD"]), head);
        }
    }
}

#[test]
fn fetch_offers_a_detached_head_only_from_its_own_worktree() {
    let fx = fixture();
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    let args = ["--revision=refs/pull/1/head", "acme/app", "app"];
    succeeded(&run(&pool, &fx, None, FetchCommand::Clone, &args));
    call(&pool, &fx, "app", &["worktree", "add", "../linked", "HEAD"]).unwrap();
    ok(
        &root.join("app"),
        &["symbolic-ref", "HEAD", "refs/heads/unborn"],
    );

    let out = call(&pool, &fx, "app", &["fetch", "origin", "main"]).unwrap();
    assert!(out.contains("sending 0 haves"), "{out}");
    let out = call(&pool, &fx, "linked", &["fetch", "origin", "pull/1/r3"]).unwrap();
    assert!(out.contains("sending 2 haves"), "{out}");
}

#[test]
fn clone_revision_detaches_even_at_a_branch_or_annotated_tag() {
    let fx = named_fixture();
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    for (name, id) in [
        ("refs/heads/topic/one", &fx.r3),
        ("refs/tags/nested", &fx.head),
    ] {
        let args = ["--revision", name, "--depth=2", "acme/app", id];
        succeeded(&run(&pool, &fx, None, FetchCommand::Clone, &args));
        assert_eq!(refs(&root.join(id)), "");
        let log = call(&pool, &fx, id, &["log", "--format=%H"]).unwrap();
        assert_eq!(log.lines().next(), Some(id.as_str()));
        assert_eq!(log.lines().count(), 2);
    }
}

#[test]
fn clone_revision_refusals_leave_no_directory() {
    let fx = named_fixture();
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    let refuse = |flags: &[&str], message: &str| {
        let args = [flags, &["acme/app", "app"]].concat();
        let result = run(&pool, &fx, None, FetchCommand::Clone, &args);
        assert_eq!(failed(&result), (128, format!("fatal: {message}")));
        assert!(!root.join("app").exists());
    };
    for flags in [
        &["--branch=main", "--revision=HEAD"][..],
        &["--revision", "HEAD", "-bmain"],
    ] {
        refuse(
            flags,
            "options '--revision' and '--branch' cannot be used together",
        );
    }
    assert!(fx.take_requests().is_empty());
    refuse(
        &["--revision=refs/pull/1/he"],
        "Remote revision refs/pull/1/he not found in upstream origin",
    );
    assert_eq!(fx.take_requests(), CLONE_REQUESTS[..2]);
    refuse(
        &["--bare", "--revision=refs/tags/file"],
        "could not parse refs/tags/file: it doesn't stand for a commit",
    );
}

#[test]
fn clone_branch_leaves_what_native_git_leaves() {
    let fx = named_fixture();
    let pool_dir = fx.dir("pool");
    let pool = Dir::new(&pool_dir);
    let native_dir = fx.dir("native");
    let url = fx.url();
    let names = ["main", "topic/one", "both", "light", "v1", "nested"];
    for (n, name) in names.into_iter().enumerate() {
        for (bare, depth) in [(false, "1"), (false, "2"), (true, "1"), (true, "2")] {
            let at = format!("{n}-{bare}-{depth}");
            let mut args = vec!["--depth", depth, "--single-branch", "--branch", name];
            if bare {
                args.push("--bare");
            }
            args.extend([url.as_str(), at.as_str()]);
            fx.take_requests();
            let out = succeeded(&run(&pool, &fx, None, FetchCommand::Clone, &args));
            assert_eq!(fx.take_requests(), CLONE_REQUESTS, "{args:?}");
            assert!(out.contains("in 3 requests"), "{out}");
            let argv = [&["clone", "-q", "--no-tags"][..], &args].concat();
            ok(&native_dir, &argv);
            let (ours, theirs) = (pool_dir.join(&at), native_dir.join(&at));
            // Native git's pack also holds tags that none of its refs name.
            let reached = ok(&theirs, &["rev-list", "--objects", "--all"]);
            let reached: BTreeSet<&str> = reached.lines().map(|line| &line[..40]).collect();
            let held = objects(&ours);
            let held: BTreeSet<&str> = held.iter().map(|line| &line[..40]).collect();
            assert_eq!(held, reached, "{args:?}");
            assert_eq!(refs(&ours), refs(&theirs), "{args:?}");
            let gitdir = |repo: &Path| repo.join(if bare { "" } else { ".git" });
            let head = |repo: &Path| std::fs::read_to_string(gitdir(repo).join("HEAD")).unwrap();
            assert_eq!(head(&ours), head(&theirs), "{args:?}");
            assert_eq!(
                shallow(&gitdir(&ours)),
                shallow(&gitdir(&theirs)),
                "{args:?}"
            );
            if !bare {
                assert_eq!(files(&ours, &[".git"]), files(&theirs, &[".git"]));
                assert_eq!(ok(&ours, &["status", "--porcelain"]), "", "{args:?}");
            }
        }
    }

    // The clone of an annotated tag sends the tag's own id as a have on its next fetch.
    let of_tag = format!("{}-false-1", names.iter().position(|n| *n == "v1").unwrap());
    succeeded(&run(
        &pool,
        &fx,
        Some(&of_tag),
        FetchCommand::Fetch,
        &["origin", "topic/one"],
    ));
    let of_tag = pool_dir.join(of_tag);
    assert_eq!(ok(&of_tag, &["rev-parse", "origin/topic/one"]), fx.r3);
    ok(&of_tag, &["fsck", "--strict"]);
}

#[test]
fn clone_takes_the_branch_as_native_git_spells_it() {
    let fx = named_fixture();
    let pool_dir = fx.dir("pool");
    let pool = Dir::new(&pool_dir);
    for (n, flags) in [
        &["--branch", "topic/one"][..],
        &["--branch=topic/one"],
        &["-b", "topic/one"],
        &["-btopic/one"],
        &["-b", "light", "--branch=nope", "-b", "topic/one"],
    ]
    .into_iter()
    .enumerate()
    {
        let at = n.to_string();
        let args = [flags, &["acme/app", at.as_str()]].concat();
        succeeded(&run(&pool, &fx, None, FetchCommand::Clone, &args));
        let head = std::fs::read_to_string(pool_dir.join(&at).join(".git/HEAD")).unwrap();
        assert_eq!(head, "ref: refs/heads/topic/one\n", "{flags:?}");
    }
    fx.take_requests();
    for flag in ["--branch", "-b", "--revision", "--filter"] {
        let args = ["acme/app", "app", flag];
        let (status, message) = failed(&run(&pool, &fx, None, FetchCommand::Clone, &args));
        assert_eq!(status, 2, "{message}");
        assert_eq!(message, format!("error: option `{flag}' requires a value"));
    }
    let args = ["--unsupported", "acme/app", "app"];
    let (status, message) = failed(&run(&pool, &fx, None, FetchCommand::Clone, &args));
    assert_eq!(status, 129);
    assert!(
        message.ends_with(
            "it takes --depth N, --branch NAME or --revision REV, --filter=blob:limit=N and --bare"
        ),
        "{message}"
    );
    assert!(fx.take_requests().is_empty(), "refused before any request");
}

#[test]
fn clone_of_a_branch_the_server_lacks_is_native_gits_refusal_and_writes_nothing() {
    let fx = named_fixture();
    let pool_dir = fx.dir("pool");
    let pool = Dir::new(&pool_dir);
    write(&pool_dir.join("notes.txt"), b"mine\n");
    std::fs::create_dir_all(pool_dir.join("app")).unwrap();
    let before = pool_entries(&pool_dir);
    let native_dir = fx.dir("native");
    let url = fx.url();
    for bare in [&[][..], &["--bare"]] {
        for name in [
            "nope",
            "topic",
            "v1.",
            "HEAD",
            "heads/both",
            "refs/heads/both",
            "refs/tags/v1",
            "",
            "a b",
        ] {
            let args = [bare, &["--branch", name, &url, "app"]].concat();
            fx.take_requests();
            let (status, message) = failed(&run(&pool, &fx, None, FetchCommand::Clone, &args));
            assert_eq!(fx.take_requests(), CLONE_REQUESTS[..2], "{name:?}");
            let (_, stderr, theirs) = native(&native_dir, &[&["clone", "-q"][..], &args].concat());
            let stderr = String::from_utf8(stderr).unwrap();
            assert_eq!((status, i32::from(status)), (128, theirs));
            assert_eq!(message, stderr.trim_end(), "{name:?}");
            assert_eq!(pool_entries(&pool_dir), before, "{name:?}");
        }
        // The server has this tag, but no commit is behind it.
        let args = [bare, &["--branch", "file", &url, "app"]].concat();
        let (status, message) = failed(&run(&pool, &fx, None, FetchCommand::Clone, &args));
        assert_eq!(status, 128);
        assert_eq!(
            message,
            "fatal: could not parse refs/tags/file: it doesn't stand for a commit"
        );
        assert_eq!(pool_entries(&pool_dir), before);
    }
}

#[test]
fn the_fetch_that_show_names_brings_the_patch() {
    let fx = fixture();
    let pool = Dir::new(fx.dir("pool"));
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["--bare", "acme/app", "app.git"],
    ));
    succeeded(&run(
        &pool,
        &fx,
        Some("app.git"),
        FetchCommand::Fetch,
        &["origin", &fx.head],
    ));
    let show = || {
        let got = git(&pool, Some("app.git"), &["show", &fx.head]);
        assert!(got.error.is_none(), "{:?}", got.error);
        let ended = pool.finish(true).expect("the read ends");
        assert_eq!(ended.write_bytes, 0);
        String::from_utf8(got.stdout).unwrap()
    };
    let before = show();
    assert!(!before.contains("diff --git"), "{before}");
    let (_, command) = before.rsplit_once("Run ").unwrap();
    paste_fetch(
        &pool,
        &fx,
        command.strip_suffix(", then show it again.\n").unwrap(),
    );
    let theirs = fx.tmp.0.join("srv/acme/app.git");
    let origin = String::from_utf8(native(&theirs, &["show", &fx.head]).0).unwrap();
    assert!(origin.contains("diff --git"));
    assert_eq!(show(), origin);
}

/// Runs any command as its own call: its stdout, or the refusal.
fn call(pool: &Dir, fx: &Fixture, dir: &str, args: &[&str]) -> Result<String, (u8, String)> {
    let fetching = match args[0] {
        "fetch" => FetchCommand::Fetch,
        "checkout" => FetchCommand::Checkout,
        "worktree" => FetchCommand::Worktree,
        _ => {
            let got = git(pool, Some(dir), args);
            pool.finish(true).expect("the read ends");
            return match got.error {
                Some(error) => Err((error.status(), error.to_string())),
                None => Ok(String::from_utf8(got.stdout).unwrap()),
            };
        }
    };
    let got = run(pool, fx, Some(dir), fetching, &args[1..]);
    match &got.error {
        Some(_) => Err(failed(&got)),
        None => Ok(succeeded(&got)),
    }
}

/// The fixture with `main` at the last of its five commits of history, each one small file, and
/// that commit.
fn history() -> (Fixture, String) {
    let fx = fixture();
    let srv = fx.tmp.0.join("srv/acme/app.git");
    let tip = ok(&srv, &["rev-parse", &format!("{}~1", fx.base)]);
    ok(&srv, &["update-ref", "refs/heads/main", &tip]);
    (fx, tip)
}

#[test]
fn show_and_diff_quote_the_clone_in_the_same_fetch() {
    let (fx, tip) = history();
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    let dir = "it's app";
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/app", dir],
    ));
    let show = ["show", "HEAD"];
    let diff = ["diff", "HEAD~1", "HEAD"];
    let before = call(&pool, &fx, dir, &show).unwrap();
    let (_, command) = before.rsplit_once("Run ").unwrap();
    let command = command.strip_suffix(", then show it again.\n").unwrap();
    assert_eq!(
        command,
        format!(r"git -C 'it'\''s app' fetch --deepen 1 origin {tip}")
    );
    let (_, refusal) = call(&pool, &fx, dir, &diff).unwrap_err();
    assert!(refusal.ends_with(&format!("Run {command}, then try again.")));
    paste_fetch(&pool, &fx, command);
    for args in [&show[..], &diff] {
        assert_eq!(
            call(&pool, &fx, dir, args).unwrap().trim_end(),
            ok(&root.join(dir), args)
        );
    }
}

#[test]
fn the_fetch_a_refused_revision_names_makes_the_command_work() {
    let (fx, tip) = history();
    let work = fx.tmp.0.join("work");
    for (at, (depth, missing, args)) in [
        (1, 1, &["diff", "HEAD~1", "HEAD"][..]),
        (1, 1, &["show", "HEAD^"]),
        (1, 3, &["log", "HEAD~3"]),
        (1, 4, &["rev-parse", "--verify", "HEAD~4"]),
        (1, 3, &["show", "HEAD^~2:README.md"]),
        (3, 2, &["diff", "--stat", "HEAD~4", "HEAD"]),
        (1, 1, &["checkout", "HEAD~1"]),
        (1, 2, &["checkout", "HEAD~2", "--", "README.md"]),
        (1, 2, &["worktree", "add", "../tree", "HEAD^^"]),
    ]
    .into_iter()
    .enumerate()
    {
        let root = fx.dir(&format!("pool-{at}"));
        let pool = Dir::new(&root);
        let clone = ["--depth", &depth.to_string(), "acme/app", "app"];
        succeeded(&run(&pool, &fx, None, FetchCommand::Clone, &clone));
        let app = root.join("app");
        let cut = ok(&work, &["rev-parse", &format!("{}~{}", tip, depth - 1)]);
        let before = pool_entries(&root);
        let (status, refusal) = call(&pool, &fx, "app", args).unwrap_err();
        assert_eq!(status, 128);
        assert_eq!(
            refusal,
            format!(
                "fatal: This clone is shallow and does not hold the parent of commit {cut}. Run git -C app fetch --deepen {missing} origin {cut}, then try again."
            ),
            "{args:?}"
        );
        assert!(pool_entries(&root) == before, "{args:?} wrote something");

        let (_, command) = refusal.split_once("Run ").unwrap();
        paste_fetch(
            &pool,
            &fx,
            command.strip_suffix(", then try again.").unwrap(),
        );
        let now = call(&pool, &fx, "app", args).unwrap();
        let readme = |dir: &str| std::fs::read_to_string(root.join(dir).join("README.md")).unwrap();
        match args {
            ["checkout", "HEAD~1"] => assert_eq!(readme("app"), "history 3\n"),
            ["checkout", ..] => assert_eq!(readme("app"), "history 2\n"),
            ["worktree", ..] => assert_eq!(readme("tree"), "history 2\n"),
            // The commit is there; its own parent is one more, as `show` says of any such commit.
            ["show", "HEAD^"] => {
                assert!(now.starts_with(&ok(&app, &["log", "-1", "HEAD^"])), "{now}");
            }
            _ => assert_eq!(now.trim_end(), ok(&app, args), "{args:?}"),
        }
    }
}

#[test]
fn a_deepened_clone_that_holds_the_first_commit_keeps_native_gits_words() {
    let (fx, tip) = history();
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    let clone = ["acme/app", "app"];
    succeeded(&run(&pool, &fx, None, FetchCommand::Clone, &clone));
    // The history is five commits. No clone of one can know that, so the fetch is named first.
    let (_, refusal) = call(&pool, &fx, "app", &["log", "HEAD~5"]).unwrap_err();
    assert!(
        refusal.contains("git -C app fetch --deepen 5 origin"),
        "{refusal}"
    );
    let deepen = ["fetch", "--deepen", "5", "origin", &tip];
    call(&pool, &fx, "app", &deepen).unwrap();
    for args in [
        &["log", "HEAD~5"][..],
        &["show", "HEAD~4^"],
        &["rev-parse", "--verify", "HEAD~5"],
        &["checkout", "HEAD~5"],
        &["worktree", "add", "../tree", "HEAD~5"],
    ] {
        let (_, stderr, status) = native(&root.join("app"), args);
        let (code, refusal) = call(&pool, &fx, "app", args).unwrap_err();
        assert_eq!(
            (i32::from(code), format!("{refusal}\n")),
            (status, String::from_utf8(stderr).unwrap()),
            "{args:?}"
        );
    }
}

#[test]
fn checkout_of_a_branch_name_checks_out_the_branch_when_a_tag_shares_its_name() {
    let fx = fixture();
    let pool_dir = fx.dir("pool");
    let pool = Dir::new(&pool_dir);
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &[&fx.url(), "app"],
    ));
    succeeded(&run(
        &pool,
        &fx,
        Some("app"),
        FetchCommand::Fetch,
        &["origin", &fx.head],
    ));
    let app = pool_dir.join("app");
    ok(&app, &["tag", "main", &fx.head]);

    // `main` names both the branch, at base, and a tag, at head: native git takes the branch.
    succeeded(&run(
        &pool,
        &fx,
        Some("app"),
        FetchCommand::Checkout,
        &["main"],
    ));
    assert_eq!(ok(&app, &["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert_eq!(
        files(&app, &[".git"]),
        archive(&app, &fx.base, &fx.dir("base-archive"))
    );
    assert_eq!(ok(&app, &["status", "--porcelain"]), "");

    // `main~0` is a revision, so the tag resolves first and HEAD detaches at it.
    succeeded(&run(
        &pool,
        &fx,
        Some("app"),
        FetchCommand::Checkout,
        &["main~0"],
    ));
    assert_eq!(
        std::fs::read_to_string(app.join(".git/HEAD")).unwrap(),
        format!("{}\n", fx.head)
    );
    assert_eq!(
        files(&app, &[".git"]),
        archive(&app, &fx.head, &fx.dir("head-archive"))
    );
    assert_eq!(ok(&app, &["status", "--porcelain"]), "");
}

#[test]
fn shallow_reads_answer_as_native_git_does() {
    let fx = fixture();
    let pool_dir = fx.dir("pool");
    let pool = Dir::new(&pool_dir);
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["--bare", "acme/app", "app.git"],
    ));
    succeeded(&run(
        &pool,
        &fx,
        Some("app.git"),
        FetchCommand::Fetch,
        &[&fx.base, &fx.head],
    ));
    let theirs = fx.dir("native").join("app.git");
    ok(
        theirs.parent().unwrap(),
        &[
            "clone",
            "-q",
            "--bare",
            "--depth",
            "1",
            "--no-tags",
            &fx.url(),
            "app.git",
        ],
    );
    native_fetch(
        &theirs,
        &fx.url(),
        &[
            "--depth=1",
            &format!("+{0}:refs/fetched/{0}", fx.base),
            &format!("+{0}:refs/fetched/{0}", fx.head),
        ],
    );
    for argv in [
        vec![
            "log".to_owned(),
            "--format=%H %s".to_owned(),
            format!("{}..{}", fx.base, fx.head),
        ],
        vec![
            "diff".to_owned(),
            "--name-status".to_owned(),
            fx.base.clone(),
            fx.head.clone(),
        ],
        vec!["log".to_owned(), "--oneline".to_owned(), fx.head.clone()],
    ] {
        let words: Vec<&str> = argv.iter().map(String::as_str).collect();
        let got = git(&pool, Some("app.git"), &words);
        let (stdout, stderr, status) = native(&theirs, &words);
        assert_eq!(got.stdout, stdout, "{argv:?}");
        assert_eq!(
            got.error
                .as_ref()
                .map_or(0, |error| i32::from(error.status())),
            status,
            "{argv:?}"
        );
        if let Some(error) = &got.error {
            assert_eq!(
                format!("{error}\n"),
                String::from_utf8_lossy(&stderr),
                "{argv:?}"
            );
        }
    }
    pool.finish(true).unwrap();
    let srv = fx.tmp.0.join("srv/acme/app.git");
    ok(&srv, &["branch", "feature", &fx.r3]);
    let at = |args: &[&str]| call(&pool, &fx, "app.git", args);
    at(&["fetch", "origin", "feature"]).unwrap();
    let diff = ["diff", "main...origin/feature"];
    let (status, error) = at(&diff).unwrap_err();
    assert_eq!(status, 128);
    assert_eq!(
        error,
        format!(
            "fatal: main...origin/feature: no merge base in this clone, which is shallow. Run git -C app.git fetch --deepen 200 origin {} {}, then try again. If it says this again, deepen further.",
            fx.base, fx.r3
        )
    );
    let command = error
        .split_once("Run ")
        .unwrap()
        .1
        .split_once(", then")
        .unwrap()
        .0;
    paste_fetch(&pool, &fx, command);
    let expected = native(&srv, &["diff", "main...feature"]);
    assert_eq!(expected.2, 0);
    assert!(!expected.0.is_empty());
    assert_eq!(at(&diff).unwrap().as_bytes(), expected.0);
}

#[test]
fn missing_revisions_name_the_fetch_or_the_tracking_branch() {
    let fx = fixture();
    let srv = fx.tmp.0.join("srv/acme/app.git");
    ok(&srv, &["branch", "feature", &fx.head]);
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/app", "app"],
    ));
    let at = |args: &[&str]| call(&pool, &fx, "app", args);
    fn commands<'a>(rev: &'a str, tree: &'a str) -> [Vec<&'a str>; 5] {
        [
            vec!["diff", "main", rev],
            vec!["log", rev],
            vec!["show", rev],
            vec!["checkout", rev],
            vec!["worktree", "add", tree, rev],
        ]
    }
    let check = |rev: &str, hint: &str| {
        fx.take_requests();
        for args in commands(rev, "../tree") {
            let (code, message) = at(&args).unwrap_err();
            let first = match args[0] {
                "checkout" => {
                    format!("error: pathspec '{rev}' did not match any file(s) known to git")
                }
                "worktree" => format!("fatal: invalid reference: {rev}"),
                _ if rev == fx.r3 => format!("fatal: bad object {rev}"),
                _ => format!(
                    "fatal: ambiguous argument '{rev}': unknown revision or path not in the working tree."
                ),
            };
            assert_eq!(code, if args[0] == "checkout" { 1 } else { 128 });
            assert_eq!(message.lines().next().unwrap(), first, "{args:?}");
            assert_eq!(message.lines().last().unwrap(), hint, "{args:?}");
        }
        assert!(fx.take_requests().is_empty());
    };
    let branch = "This clone holds only: main. If feature is a branch or tag on the remote: git -C app fetch origin feature";
    check("feature", branch);
    for args in [
        ["diff", "main...feature"],
        ["log", "feature..main"],
        ["diff", "main...origin/feature"],
    ] {
        assert!(at(&args).unwrap_err().1.ends_with(branch));
    }
    for rev in [
        "+bad",
        "bad name",
        "bad.lock",
        "bad~x",
        "bad*",
        "../bad",
        "bad^{nope}",
    ] {
        assert!(
            !at(&["log", rev]).unwrap_err().1.contains("fetch origin"),
            "{rev}"
        );
    }
    paste_fetch(&pool, &fx, branch.rsplit_once(": ").unwrap().1);
    check("feature", "It is here as origin/feature.");
    assert!(
        at(&["diff", "main...feature"])
            .unwrap_err()
            .1
            .ends_with("It is here as origin/feature.")
    );
    let sha = format!(
        "This clone doesn't hold {0}: git -C app fetch origin {0}",
        fx.r3
    );
    check(&fx.r3, &sha);
    for args in [
        ["diff", &format!("main...{}", fx.r3)],
        ["log", &format!("{}..main", fx.r3)],
    ] {
        assert!(at(&args).unwrap_err().1.ends_with(&sha));
    }
    paste_fetch(&pool, &fx, sha.split_once(": ").unwrap().1);
    for (rev, tree, expected) in [
        ("origin/feature", "../topic", &fx.head),
        (&fx.r3, "../tree", &fx.r3),
    ] {
        for args in commands(rev, tree) {
            at(&args).unwrap();
        }
        for path in [root.join("app"), root.join("app").join(tree)] {
            assert_eq!(ok(&path, &["rev-parse", "HEAD"]), *expected);
        }
    }
}

#[test]
fn missing_range_ends_name_a_branch_even_when_neither_resolves() {
    let fx = fixture();
    let srv = fx.tmp.0.join("srv/acme/app.git");
    ok(&srv, &["branch", "release", &fx.head]);
    ok(&srv, &["branch", "feature", &fx.r3]);
    let pool = Dir::new(fx.dir("pool"));
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/app", "app"],
    ));
    let at = |args: &[&str]| call(&pool, &fx, "app", args);
    let ranges = [
        ["diff", "release...feature"],
        ["diff", "release..feature"],
        ["log", "release..feature"],
        ["rev-parse", "release..feature"],
    ];
    let check = |args: [&str; 2], hint: &str| {
        let (status, error) = at(&args).unwrap_err();
        assert_eq!(status, 128);
        assert!(
            error.starts_with(&format!("fatal: ambiguous argument '{}':", args[1])),
            "{error}"
        );
        assert!(error.ends_with(hint), "{args:?}: {error}");
    };
    let fetch = "git -C app fetch origin release";
    fx.take_requests();
    for args in ranges.into_iter().chain([
        ["diff", "origin/release...origin/feature"],
        ["diff", "HEAD~1...release"],
        ["diff", "bad~x...release"],
        ["log", "release~1..feature"],
        ["rev-parse", "main..release"],
    ]) {
        check(
            args,
            &format!(
                "This clone holds only: main. If release is a branch or tag on the remote: {fetch}"
            ),
        );
    }
    check(["log", "bad..ref"], "git -C app fetch origin bad");
    assert!(fx.take_requests().is_empty());
    paste_fetch(&pool, &fx, fetch);
    check(
        ["diff", "origin/release...feature"],
        "git -C app fetch origin feature",
    );
    at(&["fetch", "origin", "feature"]).unwrap();
    for args in ranges {
        check(args, "It is here as origin/release.");
    }
    check(
        ["log", "release~1..feature"],
        "It is here as origin/release.",
    );
    for command in ["log", "diff", "rev-parse"] {
        at(&[command, "origin/release..origin/feature"]).unwrap();
    }
    at(&["fetch", "origin", "refs/pull/1/head"]).unwrap();
    for (name, tracking) in [
        ("refs/pull/1/head", "origin/pull/1/head"),
        ("heads/feature", "origin/feature"),
    ] {
        check(["show", name], &format!("It is here as {tracking}."));
        at(&["show", tracking]).unwrap();
    }
}

#[test]
fn missing_commit_paths_distinguish_an_unfetched_tree_from_an_absent_file() {
    let fx = fixture();
    let pool = Dir::new(fx.dir("pool"));
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/app", "app"],
    ));
    let at = |args: &[&str]| call(&pool, &fx, "app", args);
    let sha = &fx.r3;
    let path = format!("{sha}:README.md");
    let fetch = format!("git -C app fetch origin {sha}");
    let hint = format!("This clone doesn't hold {sha}: {fetch}");
    for command in ["show", "rev-parse"] {
        assert_eq!(
            at(&[command, &path]).unwrap_err(),
            (
                128,
                format!("fatal: path 'README.md' does not exist in '{sha}'\n{hint}")
            )
        );
    }
    for (rev, advice) in [
        (path.as_str(), hint.as_str()),
        ("topic:README.md", "git -C app fetch origin topic"),
    ] {
        let (status, message) = at(&["rev-parse", "--verify", rev]).unwrap_err();
        assert_eq!(status, 128);
        assert!(
            message.starts_with("fatal: Needed a single revision\n") && message.ends_with(advice),
            "{message}"
        );
    }
    paste_fetch(&pool, &fx, &fetch);
    assert_eq!(at(&["show", &path]).unwrap(), "# app\n\nNow with docs.\n");
    at(&["rev-parse", "--verify", &path]).unwrap();
    assert_eq!(
        at(&["show", &format!("{sha}:missing")]).unwrap_err(),
        (
            128,
            format!("fatal: path 'missing' does not exist in '{sha}'")
        )
    );
}

#[test]
fn missing_commit_suffixes_fetch_the_base_then_deepen_the_parent() {
    let fx = fixture();
    let pool = Dir::new(fx.dir("pool"));
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/app", "app"],
    ));
    let at = |args: &[&str]| call(&pool, &fx, "app", args);
    let sha = &fx.r3;
    let parent = format!("{sha}^1");
    let range = format!("{sha}~1..{sha}");
    let fetch = format!("git -C app fetch origin {sha}");
    let hint = format!("This clone doesn't hold {sha}: {fetch}");
    let commands = [
        &["diff", &parent, sha][..],
        &["log", &range],
        &["diff", &range],
        &["show", &format!("{sha}^")],
        &["rev-parse", "--verify", &parent],
        &["show", &format!("{sha}^:README.md")],
        &["checkout", &parent],
        &["worktree", "add", "../tree", &parent],
    ];
    let peel = format!("{sha}^{{commit}}");
    fx.take_requests();
    for args in commands.into_iter().chain([&["show", &peel][..]]) {
        let (status, error) = at(args).unwrap_err();
        assert_eq!(status, if args[0] == "checkout" { 1 } else { 128 });
        let first = match args[0] {
            "checkout" => {
                format!("error: pathspec '{parent}' did not match any file(s) known to git")
            }
            "worktree" => format!("fatal: invalid reference: {parent}"),
            "rev-parse" => "fatal: Needed a single revision".to_owned(),
            "show" if args[1].contains(':') => format!("fatal: invalid object name '{sha}^'."),
            _ => format!(
                "fatal: ambiguous argument '{}': unknown revision or path not in the working tree.",
                args[1]
            ),
        };
        assert_eq!(error.lines().next(), Some(first.as_str()));
        assert!(error.ends_with(&hint), "{args:?}: {error}");
    }
    assert!(fx.take_requests().is_empty());
    paste_fetch(&pool, &fx, &fetch);
    at(&["show", &peel]).unwrap();
    let deepen = format!("git -C app fetch --deepen 1 origin {sha}");
    for args in commands {
        let (status, error) = at(args).unwrap_err();
        assert_eq!(status, 128);
        assert!(error.contains(&deepen), "{args:?}: {error}");
    }
    paste_fetch(&pool, &fx, &deepen);
    for args in commands {
        at(args).unwrap();
    }
}

#[test]
fn fetch_advice_quotes_names_and_lists_at_most_five_branches() {
    let fx = fixture();
    let srv = fx.tmp.0.join("srv/acme/app.git");
    let branch = "topic/it's$here";
    ok(&srv, &["branch", branch, &fx.head]);
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    let dir = "my app";
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/app", dir],
    ));
    let app = root.join(dir);
    for name in ["a", "b", "c", "d", "e", "f"] {
        ok(&app, &["branch", name]);
    }
    ok(&app, &["tag", "skip"]);
    let at = |rev: &str| call(&pool, &fx, dir, &["show", rev]);
    let error = at(branch).unwrap_err().1;
    assert!(
        error.contains("This clone holds only: a, b, c, d, e, and 2 more."),
        "{error}"
    );
    paste_fetch(&pool, &fx, error.rsplit_once(": ").unwrap().1);
    at(&format!("origin/{branch}")).unwrap();
    ok(&app, &["remote", "remove", "origin"]);
    assert!(!at("missing").unwrap_err().1.contains("fetch origin"));
    assert!(!at(&fx.r3).unwrap_err().1.contains("fetch origin"));
    assert!(!at("HEAD^").unwrap_err().1.contains("fetch"));
    let show = at("HEAD").unwrap();
    assert!(show.ends_with("so there is no patch to show.\n"));
    assert_eq!(
        log_notice(&root, dir, &[]).as_deref(),
        Some("git log: this clone stops here (1 commit).\n")
    );
}

#[test]
fn fetch_head_follows_the_remote_default_and_leaves_local_branches_alone() {
    let fx = fixture();
    let srv = fx.tmp.0.join("srv/acme/app.git");
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/app", "app"],
    ));
    ok(&srv, &["branch", "topic", &fx.head]);
    ok(&srv, &["symbolic-ref", "HEAD", "refs/heads/topic"]);
    let app = root.join("app");
    for id in [&fx.head, &fx.r3] {
        ok(&srv, &["update-ref", "refs/heads/topic", id]);
        call(&pool, &fx, "app", &["fetch", "origin", "HEAD"]).unwrap();
        assert_eq!(
            ok(&app, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
            "refs/remotes/origin/topic"
        );
        assert_eq!(ok(&app, &["rev-parse", "origin/HEAD"]), *id);
        assert_eq!(ok(&app, &["symbolic-ref", "HEAD"]), "refs/heads/main");
        assert_eq!(ok(&app, &["rev-parse", "main"]), fx.base);
        assert_eq!(ok(&app, &["branch", "--list"]), "* main");
        call(&pool, &fx, "app", &["show", "origin/HEAD"]).unwrap();
    }
    // A detached remote HEAD has no branch for origin/HEAD to track.
    ok(&srv, &["update-ref", "--no-deref", "HEAD", &fx.base]);
    let (status, error) = call(&pool, &fx, "app", &["fetch", "origin", "HEAD"]).unwrap_err();
    assert_eq!(status, 128);
    let command = error
        .strip_prefix("fatal: remote HEAD does not name a branch. Run ")
        .unwrap();
    assert_eq!(command, format!("git -C app fetch origin {}", fx.base));
    paste_fetch(&pool, &fx, command);
    assert_eq!(ok(&app, &["rev-parse", "origin/HEAD"]), fx.r3);
}

#[test]
fn the_repository_and_the_checkout_that_restores_an_edit_are_named() {
    let fx = fixture();
    let root = fx.dir("pool");
    let pool = Dir::new(&root);
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/app", "app"],
    ));
    for args in [
        &["log"][..],
        &["fetch", "origin", "HEAD"],
        &["checkout", "HEAD"],
    ] {
        assert_eq!(call(&pool, &fx, "app/src", args).unwrap_err(),
            (128, "fatal: not a git repository: app/src. Parent directories aren't searched; use git -C app".to_owned()));
    }
    let file = root.join("app/README.md");
    write(&file, b"edited");
    let at = |args: &[&str]| call(&pool, &fx, "app", args).unwrap();
    let out = at(&["checkout", "HEAD"]);
    assert!(out.contains("Updated 0 files"));
    assert!(out.ends_with("Files you edited or deleted stay as they are: git -C app status lists them, git -C app checkout -- FILE restores one.\n"));
    assert_eq!(std::fs::read(&file).unwrap(), b"edited");
    assert!(at(&["status"]).contains("README.md"));
    assert!(!at(&["checkout", "--", "README.md"]).contains("stay as they are"));
    assert_eq!(std::fs::read(&file).unwrap(), b"# app\n");
}

#[test]
fn http_refusals_show_only_a_plain_reason_and_the_wait() {
    struct Refusal(Response);
    impl Transport for Refusal {
        fn send(&self, _: Request) -> Result<Response, HttpError> {
            Ok(self.0.clone())
        }
    }
    let fx = fixture();
    let pool = Dir::new(fx.dir("pool"));
    let origin = Base::parse(&fx.origin()).unwrap();
    let url = fx.url();
    let refusal = |status, mime: &str, wait: Option<&str>, body: &str| {
        let mut headers = vec![
            Header::text("Content-Type", mime).unwrap(),
            Header::text("Other", "hidden").unwrap(),
        ];
        if let Some(wait) = wait {
            headers.push(Header::text("RETRY-after", wait).unwrap());
        }
        let transport = Refusal(Response {
            status,
            headers,
            body: body.as_bytes().to_vec(),
        });
        let result = run_fetch(
            &pool,
            &transport,
            &origin,
            &FetchInput {
                repository: None,
                command: FetchCommand::Clone,
                args: vec!["acme/app".into()],
            },
        );
        assert_eq!(result.traffic.requests, 1);
        assert_eq!(pool.finish(false).unwrap().write_bytes, 0);
        failed(&result)
    };
    let plain = "Text/Plain; charset=utf-8";
    let access = format!("fatal: unable to access '{url}/': The requested URL returned error: ");
    assert_eq!(
        refusal(404, plain, None, "hidden"),
        (
            128,
            format!(
                "fatal: repository '{url}/' not found, or this command's credential can't see it"
            )
        )
    );
    assert_eq!(
        refusal(401, plain, None, "hidden"),
        (128, format!("fatal: Authentication failed for '{url}/'"))
    );
    assert_eq!(
        refusal(429, plain, Some("60"), "slow\t down\u{7f}\r\nhidden"),
        (
            75,
            format!("{access}429\nslow down\nTry again after 60 seconds.")
        )
    );
    assert_eq!(
        refusal(429, plain, None, "slow down"),
        (75, format!("{access}429\nslow down"))
    );
    assert_eq!(
        refusal(403, plain, None, &"é".repeat(201)),
        (128, format!("{access}403\n{}…", "é".repeat(200)))
    );
    assert_eq!(
        refusal(503, "text/html", None, "<p>hidden</p>"),
        (128, format!("{access}503"))
    );
    assert_eq!(
        refusal(503, plain, Some("invalid"), "busy"),
        (75, format!("{access}503\nbusy"))
    );
    let date = "Wed, 21 Oct 2015 07:28:00 GMT";
    assert_eq!(
        refusal(503, plain, Some(date), "busy"),
        (75, format!("{access}503\nbusy\nTry again after {date}."))
    );
}

/// The words of a command line as `sh` splits it, without the leading `git`.
fn pasted(command: &str) -> Vec<String> {
    let rest = command.strip_prefix("git ").expect("a git command");
    let out = Command::new("sh")
        .args(["-c", &format!("printf '%s\\n' {rest}")])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn paste_fetch(pool: &Dir, fx: &Fixture, command: &str) {
    let words = pasted(command);
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let ["-C", at, "fetch", args @ ..] = words.as_slice() else {
        panic!("{words:?}");
    };
    succeeded(&run(pool, fx, Some(at), FetchCommand::Fetch, args));
}

/// `log` prints what native git prints and exits 0; returns what it says on stderr.
fn log_notice(root: &Path, dir: &str, args: &[&str]) -> Option<String> {
    let words = [&["log"], args].concat();
    let got = git(&Dir::new(root), Some(dir), &words);
    assert!(got.error.is_none(), "{words:?}");
    let (stdout, _, status) = native(&root.join(dir), &words);
    assert_eq!(status, 0, "{words:?}");
    assert_eq!(
        String::from_utf8_lossy(&got.stdout),
        String::from_utf8_lossy(&stdout),
        "{words:?}"
    );
    got.notice
}

#[test]
fn log_names_the_command_that_brings_what_a_shallow_clone_left_out() {
    let fx = fixture();
    let (first, fourth) = (
        ok(&fx.tmp.0.join("work"), &["rev-parse", "main~7"]),
        ok(&fx.tmp.0.join("work"), &["rev-parse", "main~5"]),
    );
    for (dir, shown, clone) in [
        ("app", "app", &["acme/app", "app"][..]),
        ("it's app", r"'it'\''s app'", &["acme/app", "it's app"]),
        ("app.git", "app.git", &["--bare", "acme/app", "app.git"]),
        ("tree", "tree", &["--bare", "acme/app", "app.git"]),
    ] {
        let root = fx.dir(&format!("pool-{}", dir.replace(['\'', ' '], "-")));
        let pool = Dir::new(&root);
        succeeded(&run(&pool, &fx, None, FetchCommand::Clone, clone));
        if dir == "tree" {
            let add = ["add", "../tree", "HEAD"];
            succeeded(&run(
                &pool,
                &fx,
                Some("app.git"),
                FetchCommand::Worktree,
                &add,
            ));
        }
        let line = |commits: &str, cut: &str| {
            Some(format!(
                "git log: this clone stops here ({commits}). For older history: git -C {shown} fetch --deepen 200 origin {cut}\n"
            ))
        };
        let log = |args: &[&str]| log_notice(&root, dir, args);

        // One commit. A path it doesn't hold prints nothing, and the answer is still cut short.
        for args in [
            &[][..],
            &["--oneline"],
            &["--all"],
            &["-n", "1"],
            &["--", "README.md"],
            &["-n", "1", "--", "README.md"],
            &["--", "gone-before.txt"],
        ] {
            assert_eq!(log(args), line("1 commit", &fx.base), "{dir}: {args:?}");
        }
        assert_eq!(log(&["-n", "0"]), None);

        // Four commits: said only when the walk gets to the last of them.
        succeeded(&run(
            &pool,
            &fx,
            Some(dir),
            FetchCommand::Fetch,
            &["--deepen", "3", "origin", &fx.base],
        ));
        assert_eq!(log(&["-n", "3"]), None);
        assert_eq!(log(&["-n", "1", "--", "README.md"]), None);
        assert_eq!(log(&["HEAD~2..HEAD"]), None);
        assert_eq!(log(&[&format!("{fourth}..HEAD")]), None);
        assert_eq!(log(&["--", "src/main.rs"]), line("4 commits", &fourth));
        let notice = log(&[]).unwrap();
        assert_eq!(Some(&notice), line("4 commits", &fourth).as_ref());

        // The command in the line, pasted, brings the rest, and then `log` says nothing.
        let (_, command) = notice.trim_end().split_once("older history: ").unwrap();
        paste_fetch(&pool, &fx, command);
        assert_eq!(log(&[]), None);
        assert_eq!(log(&["--", "README.md"]), None);
        assert_eq!(log(&["--all"]), None);
        let whole = git(&Dir::new(&root), Some(dir), &["log", "--format=%H"]).stdout;
        assert!(
            String::from_utf8(whole)
                .unwrap()
                .ends_with(&format!("{first}\n"))
        );
    }
}

/// Runs `git.read` in the built component on `pool`: its stdout, stderr and exit status.
fn component_read(pool: &Dir, input: serde_json::Value) -> (Vec<u8>, String, u8) {
    let component = std::env::var_os("DEKOPON_PROVIDER_COMPONENT")
        .expect("DEKOPON_PROVIDER_COMPONENT must point at a freshly built component");
    let host = pool.host();
    let constraints = ExecutionConstraints {
        storage: Some(StorageConstraints {
            interface: StorageInterface::Workspace,
            access: StorageAccess::ReadOnly,
            scope: StorageScope::SharedConversation,
            retention: StorageRetention::default(),
            namespace: None,
            isolation: StorageIsolation::Shared,
        }),
        ..ExecutionConstraints::default()
    };
    let authorized = AuthorizationGate::new()
        .authorize(
            ProposedInvocation::new(
                "component".parse().unwrap(),
                "git.read".parse().unwrap(),
                Actor::Agent {
                    agent: "reviewer".parse().unwrap(),
                },
                TraceId::new(*b"git-provider-log").unwrap(),
                input,
            ),
            "git".parse().unwrap(),
            "test".to_owned(),
            "test-broker".parse().unwrap(),
            "a".repeat(64),
            constraints,
        )
        .unwrap();
    let grant = host
        .grant(claim("component", "git.read", StorageAccess::ReadOnly))
        .unwrap();
    let (theirs, mut ours) = UnixStream::pair().unwrap();
    let reader = std::thread::spawn(move || {
        let mut stdout = Vec::new();
        ours.read_to_end(&mut stdout).unwrap();
        stdout
    });
    let assets = AssetInputs {
        streams: Some(Streams {
            stdin: None,
            stdout: theirs.into(),
        }),
        ..AssetInputs::default()
    };
    let output = tokio::runtime::Runtime::new().unwrap().block_on(async {
        BrokerProviderRegistry::load_with_storage(
            [PathBuf::from(component)],
            BrokerHostLimits::default(),
            Some(host),
        )
        .await
        .unwrap()
        .invoke_with_storage(
            authorized,
            None,
            Some(grant),
            HttpInvocation::default(),
            assets,
        )
        .await
    });
    let (stderr, status) = match output {
        Ok(output) => (output.stderr, 0),
        Err(failure) => match *failure.error {
            BrokerHostError::ProviderFailure { stderr, status, .. } => (stderr, status),
            other => panic!("{other}"),
        },
    };
    (reader.join().unwrap(), stderr, status)
}

#[test]
fn the_component_writes_the_line_to_stderr_and_succeeds() {
    let fx = fixture();
    let root = fx.dir("pool");
    let clone = ["--bare", "acme/app", "app.git"];
    succeeded(&run(
        &Dir::new(&root),
        &fx,
        None,
        FetchCommand::Clone,
        &clone,
    ));
    let (native_log, _, _) = native(&root.join("app.git"), &["log"]);
    for (args, stderr) in [
        (
            vec![],
            format!(
                "git log: this clone stops here (1 commit). For older history: git -C app.git fetch --deepen 200 origin {}\n",
                fx.base
            ),
        ),
        (
            vec!["--name-only", "--format="],
            format!(
                "git log: this clone stops here (1 commit). No changes are listed at the shallow boundary because the parent is missing. For older history: git -C app.git fetch --deepen 200 origin {}\n",
                fx.base
            ),
        ),
        (vec!["-n", "0"], String::new()),
    ] {
        let input = serde_json::json!({"repository": "app.git", "command": "log", "args": args});
        let stdout = if args.is_empty() {
            &native_log[..]
        } else {
            b""
        };
        assert_eq!(
            component_read(&Dir::new(&root), input),
            (stdout.to_vec(), stderr, 0)
        );
    }
}

#[test]
fn log_of_a_range_says_only_that_its_own_side_was_cut() {
    let fx = fixture();
    let root = fx.dir("pool");
    let clone = ["--bare", "acme/app", "app.git"];
    succeeded(&run(
        &Dir::new(&root),
        &fx,
        None,
        FetchCommand::Clone,
        &clone,
    ));
    let app = root.join("app.git");
    let pool = Dir::new(&app);
    let fetch = |args: &[&str]| {
        succeeded(&run(&pool, &fx, None, FetchCommand::Fetch, args));
    };
    let range = format!("{}..{}", fx.base, fx.head);
    // Without `-C`, the command has none either.
    let line = |commits: &str, cut: &str| {
        Some(format!(
            "git log: this clone stops here ({commits}). For older history: git fetch --deepen 200 origin {cut}\n"
        ))
    };
    let notice = |args: &[&str]| {
        let got = git(&Dir::new(&app), None, args);
        assert!(got.error.is_none(), "{args:?}");
        got.notice
    };
    fetch(&["origin", &fx.head]);
    assert_eq!(notice(&["log", &range]), line("1 commit", &fx.head));
    fetch(&["--depth", "2", "origin", &fx.head]);
    assert_eq!(notice(&["log", &range]), None);
    assert_eq!(notice(&["log", &fx.head]), line("2 commits", &fx.base));
    for args in [
        &["show", "-s", &fx.base][..],
        &["rev-parse", &fx.base],
        &["diff", &fx.base, &fx.head],
    ] {
        assert_eq!(notice(args), None);
    }
}

#[test]
fn quota_refuses_a_fetch_and_a_checkout_and_evicts_nothing() {
    let fx = fixture();
    let pool_dir = fx.dir("pool");
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        None,
        FetchCommand::Clone,
        &["--bare", "acme/app", "app.git"],
    ));
    // A pool bigger than the pack, so the pool's limit refuses it and not one file's.
    write(&pool_dir.join("notes"), &vec![b'n'; 1024 * 1024]);
    let repo = pool_dir.join("app.git");
    let before_refs = refs(&repo);
    let before_packs = packs(&repo);
    let before_files = files(&pool_dir, &[]);
    let used: u64 = before_files.values().map(|bytes| bytes.len() as u64).sum();

    let tight = Dir::with_quota(
        &pool_dir,
        Quota {
            max_bytes: used + 200,
            ..Quota::DEFAULT
        },
    );
    let refused = run(
        &tight,
        &fx,
        Some("app.git"),
        FetchCommand::Fetch,
        &[&fx.head],
    );
    assert!(
        refused.error.is_some(),
        "{}",
        String::from_utf8_lossy(&refused.stdout)
    );
    let (status, message) = failed(&refused);
    assert_eq!(status, 128, "{message}");
    assert!(
        message.contains("pool-bytes (perPool.maxBytes)") && message.contains(".pack'"),
        "{message}"
    );
    assert!(message.contains("nothing was evicted"), "{message}");
    assert_eq!(refs(&repo), before_refs);
    assert_eq!(packs(&repo), before_packs);
    assert_eq!(files(&pool_dir, &[]), before_files);
    let read = git(
        &tight,
        Some("app.git"),
        &["show", &format!("{}:README.md", fx.base)],
    );
    assert_eq!(read.stdout, b"# app\n");

    let roomy = Dir::new(&pool_dir);
    succeeded(&run(
        &roomy,
        &fx,
        Some("app.git"),
        FetchCommand::Fetch,
        &[&fx.head],
    ));
    let after_fetch = files(&pool_dir, &[]);
    let used: u64 = after_fetch.values().map(|bytes| bytes.len() as u64).sum();
    let tight = Dir::with_quota(
        &pool_dir,
        Quota {
            max_bytes: used + 100_000,
            ..Quota::DEFAULT
        },
    );
    let refused = run(
        &tight,
        &fx,
        Some("app.git"),
        FetchCommand::Worktree,
        &["add", "../head", &fx.head],
    );
    let (status, message) = failed(&refused);
    assert_eq!(status, 128, "{message}");
    assert!(
        message.contains("pool-bytes (perPool.maxBytes)") && message.contains("short"),
        "{message}"
    );
    assert_eq!(
        files(&pool_dir, &[]),
        after_fetch,
        "a refused checkout leaves nothing behind"
    );

    let entries = Dir::new(&pool_dir).usage().files;
    let few = Dir::with_quota(
        &pool_dir,
        Quota {
            max_files: entries + 5,
            ..Quota::DEFAULT
        },
    );
    let (_, message) = failed(&run(
        &few,
        &fx,
        Some("app.git"),
        FetchCommand::Worktree,
        &["add", "../head", &fx.head],
    ));
    assert!(
        message.contains("pool-files (perPool.maxFiles)"),
        "{message}"
    );
    assert_eq!(files(&pool_dir, &[]), after_fetch);

    let after = pool_entries(&pool_dir);
    let taken = Dir::hooked(&pool_dir, refuse_at("queue", 2));
    let (_, message) = failed(&run(
        &taken,
        &fx,
        Some("app.git"),
        FetchCommand::Worktree,
        &["add", "../head", &fx.head],
    ));
    assert!(message.contains("pool-bytes"), "{message}");
    assert_eq!(pool_entries(&pool_dir), after, "{message}");
}

/// Refuses the `nth` call named `name`, counted from 1, for the pool's quota, as when another
/// writer takes the room.
fn refuse_at(
    name: &'static str,
    nth: usize,
) -> impl FnMut(&Call, &Writer) -> Result<(), StorageError> + 'static {
    let mut seen = 0;
    move |call, _| {
        if call.name == name {
            seen += 1;
            if seen == nth {
                return Err(StorageError {
                    path: call.path.clone(),
                    failure: Failure::QuotaExceeded(QuotaRefusal {
                        limit: QuotaLimit::PoolBytes,
                        used: 1,
                        cap: 1,
                        requested: 1,
                    }),
                });
            }
        }
        Ok(())
    }
}

/// Runs `act` once, before the first call named `name` at `path` (any path when it is empty):
/// another writer at work.
fn once_at(
    name: &'static str,
    path: &'static str,
    act: impl FnOnce(&Writer) + 'static,
) -> impl FnMut(&Call, &Writer) -> Result<(), StorageError> + 'static {
    let mut act = Some(act);
    move |call, writer| {
        if call.name == name
            && (path.is_empty() || call.path == path)
            && let Some(act) = act.take()
        {
            act(writer);
        }
        Ok(())
    }
}

/// Records every call in the log it returns.
fn recording(root: &Path) -> (Dir, Rc<RefCell<Vec<Call>>>) {
    let log = Rc::new(RefCell::new(Vec::new()));
    let kept = Rc::clone(&log);
    let dir = Dir::hooked(root, move |call, _| {
        kept.borrow_mut().push(call.clone());
        Ok(())
    });
    (dir, log)
}

/// A pool with a bare clone `app.git`, and with `first` one worktree added from it, which makes
/// `app.git/worktrees`.
fn bare_pool(fx: &Fixture, name: &str, first: bool) -> PathBuf {
    let pool_dir = fx.dir(name);
    succeeded(&run(
        &Dir::new(&pool_dir),
        fx,
        None,
        FetchCommand::Clone,
        &["--bare", "acme/app", "app.git"],
    ));
    if first {
        succeeded(&run(
            &Dir::new(&pool_dir),
            fx,
            Some("app.git"),
            FetchCommand::Worktree,
            &["add", "../first", &fx.base],
        ));
    }
    pool_dir
}

/// While a clone or `worktree add` runs, no other invocation sees any of it, its entry under
/// `worktrees/` included; when the call ends all of it is there. Refused or killed at any kind
/// of call, its pack already written or not, it leaves the pool and its quota as they were, and
/// the same command then succeeds.
#[test]
fn a_clone_or_worktree_is_seen_whole_or_not_at_all() {
    let fx = fixture();
    let bare = bare_pool(&fx, "bare", false);
    let empty = |name: &str, made: bool| {
        let pool_dir = fx.dir(name);
        if made {
            std::fs::create_dir(pool_dir.join("app")).unwrap();
        }
        pool_dir
    };
    let clone = (None, FetchCommand::Clone, vec!["acme/app", "app"]);
    let worktree = (
        Some("app.git"),
        FetchCommand::Worktree,
        vec!["add", "../base", fx.base.as_str()],
    );
    for (pool_dir, (dir, command, args), landed) in [
        (empty("missing", false), &clone, "app/.git/index"),
        (empty("empty", true), &clone, "app/.git/index"),
        (bare, &worktree, "app.git/worktrees/base/index"),
    ] {
        let before = pool_entries(&pool_dir);
        let log = Rc::new(RefCell::new(Vec::new()));
        let watched = {
            let (before, log) = (before.clone(), Rc::clone(&log));
            Dir::hooked(&pool_dir, move |call, writer| {
                if matches!(call.name, "publish" | "queue" | "commit") {
                    assert_eq!(writer.entries(), before, "seen before {call:?}");
                }
                log.borrow_mut().push(call.name);
                Ok(())
            })
        };
        let probe = start(&watched, &fx.origin(), *dir, *command, args);
        succeeded(&probe);
        watched.finish(false).unwrap();
        assert_eq!(pool_entries(&pool_dir), before);

        let log = log.take();
        for name in ["create-directory", "publish", "queue", "commit", "write-at"] {
            let count = log.iter().filter(|seen| **seen == name).count();
            if count == 0 {
                assert_eq!(
                    (name, *command),
                    ("create-directory", FetchCommand::Worktree)
                );
                continue;
            }
            for nth in [1, count] {
                let refused = Dir::hooked(&pool_dir, refuse_at(name, nth));
                let (status, message) = failed(&run(&refused, &fx, *dir, *command, args));
                assert_eq!(status, 128, "{name} {nth}: {message}");
                assert_eq!(pool_entries(&pool_dir), before, "{name} {nth}: {message}");

                let mut refuse = refuse_at(name, nth);
                let killed = Dir::hooked(&pool_dir, move |call, writer| {
                    if refuse(call, writer).is_err() {
                        std::panic::resume_unwind(Box::new("killed"));
                    }
                    Ok(())
                });
                let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    start(&killed, &fx.origin(), *dir, *command, args)
                }));
                assert!(died.is_err(), "{name} {nth}");
                killed.finish(false).unwrap();
                assert_eq!(pool_entries(&pool_dir), before, "{name} {nth}: killed");
            }
        }

        succeeded(&run(&Dir::new(&pool_dir), &fx, *dir, *command, args));
        assert!(pool_dir.join(landed).exists());
    }
}

/// Another writer puts a file at the destination while a clone or `worktree add` runs. Whether
/// the call then fails or would have succeeded, the file is there, unchanged, and nothing of the
/// call's is; the broker's refusal names the destination.
#[test]
fn another_writer_at_the_destination_keeps_its_file() {
    let fx = fixture();
    for (made, fails) in [(false, false), (false, true), (true, false), (true, true)] {
        let pool_dir = fx.dir(&format!("clone-{made}-{fails}"));
        if made {
            std::fs::create_dir(pool_dir.join("app")).unwrap();
        }
        let mut theirs = once_at("commit", "", |writer| {
            writer.put("app/README.md", b"theirs\n")
        });
        let mut refuse = refuse_at("queue", 3);
        let pool = Dir::hooked(&pool_dir, move |call, writer| {
            theirs(call, writer)?;
            if fails { refuse(call, writer) } else { Ok(()) }
        });
        let args = ["acme/app", "app"];
        if fails {
            let (status, message) = failed(&run(&pool, &fx, None, FetchCommand::Clone, &args));
            assert_eq!(status, 128, "{message}");
        } else {
            assert_eq!(
                conflict(&pool, &fx, None, FetchCommand::Clone, &args),
                ("/app".to_owned(), Refusal::NotEmpty)
            );
        }
        assert_eq!(
            pool_entries(&pool_dir),
            BTreeMap::from([
                ("app".to_owned(), None),
                ("app/README.md".to_owned(), Some(b"theirs\n".to_vec())),
            ]),
            "{made} {fails}"
        );
    }

    let pool_dir = bare_pool(&fx, "worktree", false);
    let mut expected = pool_entries(&pool_dir);
    let pool = Dir::hooked(
        &pool_dir,
        once_at("commit", "", |writer| {
            writer.put("base/notes.txt", b"theirs\n")
        }),
    );
    assert_eq!(
        conflict(
            &pool,
            &fx,
            Some("app.git"),
            FetchCommand::Worktree,
            &["add", "../base", &fx.base],
        ),
        ("/base".to_owned(), Refusal::NotEmpty)
    );
    expected.insert("base".to_owned(), None);
    expected.insert("base/notes.txt".to_owned(), Some(b"theirs\n".to_vec()));
    assert_eq!(pool_entries(&pool_dir), expected);
}

/// Two `worktree add` calls at once. With one base name both pick the same entry, and the second
/// to finish is refused, naming it. In a repository with no `worktrees/` yet both make it, so
/// the second is refused whatever its name. The first keeps its worktree, and trying again works.
#[test]
fn the_second_of_two_worktrees_added_at_once_is_refused_and_named() {
    let fx = fixture();
    for (first, theirs, refused) in [
        (true, "../else/base", "/app.git/worktrees/base"),
        (false, "../other", "/app.git/worktrees"),
    ] {
        let pool_dir = bare_pool(&fx, &format!("twice-{first}"), first);
        let (origin, rev) = (fx.origin(), fx.head.clone());
        succeeded(&run(
            &Dir::new(&pool_dir),
            &fx,
            Some("app.git"),
            FetchCommand::Fetch,
            &[&fx.head],
        ));
        let pool = Dir::hooked(
            &pool_dir,
            once_at("commit", "", move |writer| {
                let other = Dir::beside(writer);
                let args = ["add", theirs, &rev];
                let added = start(
                    &other,
                    &origin,
                    Some("app.git"),
                    FetchCommand::Worktree,
                    &args,
                );
                succeeded(&added);
                other.finish(true).unwrap();
            }),
        );
        let add = ["add", "../base", fx.base.as_str()];
        assert_eq!(
            conflict(&pool, &fx, Some("app.git"), FetchCommand::Worktree, &add),
            (refused.to_owned(), Refusal::NotEmpty)
        );
        assert!(!pool_dir.join("base").exists());
        let kept = pool_dir.join(theirs.trim_start_matches("../"));
        assert_eq!(ok(&kept, &["rev-parse", "HEAD"]), fx.head);
        succeeded(&run(
            &Dir::new(&pool_dir),
            &fx,
            Some("app.git"),
            FetchCommand::Worktree,
            &add,
        ));
        assert_eq!(ok(&pool_dir.join("base"), &["rev-parse", "HEAD"]), fx.base);
    }
}

/// A destination that is, is under, or holds the new worktree's own entry under `worktrees/` is
/// refused before anything is queued.
#[test]
fn a_worktree_that_overlaps_its_own_entry_is_refused_before_anything_is_queued() {
    let fx = fixture();
    let pool_dir = bare_pool(&fx, "overlap", false);
    let before = pool_entries(&pool_dir);
    for path in ["worktrees/base", "worktrees/base/base", "worktrees"] {
        let (pool, log) = recording(&pool_dir);
        let (status, message) = failed(&run(
            &pool,
            &fx,
            Some("app.git"),
            FetchCommand::Worktree,
            &["add", path, &fx.base],
        ));
        assert_eq!(status, 128, "{message}");
        assert!(
            message.contains(&format!("'{path}' overlaps 'app.git/worktrees/")),
            "{message}"
        );
        let writes: Vec<Call> = log
            .take()
            .into_iter()
            .filter(|call| !matches!(call.name, "open" | "size" | "read-at" | "stat" | "list"))
            .collect();
        assert_eq!(writes, [], "{path}");
        assert_eq!(pool_entries(&pool_dir), before, "{path}");
    }
}

/// Every entry under `root`, directories (as `None`) and all: the whole pool.
fn pool_entries(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                stack.push(path);
                out.insert(rel, None);
            } else if kind.is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                out.insert(
                    rel,
                    Some(target.to_string_lossy().into_owned().into_bytes()),
                );
            } else {
                out.insert(rel, Some(std::fs::read(&path).unwrap()));
            }
        }
    }
    out
}

/// A server repository with 65 files at `base`, 60 of them under `pkg/`. `head` turns a file
/// into a directory and a directory into a file, renames, removes, adds and modifies a file;
/// `r3` rewrites every file under `pkg/` at the same size.
fn wide() -> Fixture {
    let tmp = TempDir::new("wide");
    let work = tmp.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    ok(&work, &["init", "-q", "-b", "main"]);
    for module in 0..6 {
        for file in 0..10 {
            write(
                &work.join(format!("pkg/m{module}/f{file}.txt")),
                format!("module {module} file {file}\n").as_bytes(),
            );
        }
    }
    write(&work.join("kind"), b"a file\n");
    write(&work.join("tree/leaf.txt"), b"a leaf\n");
    write(&work.join("docs/old.md"), b"# docs\n");
    write(&work.join("drop.txt"), b"dropped in head\n");
    write(&work.join("keep.txt"), b"kept\n");
    let base = commit_all(&work, "base", 1_700_001_000);
    std::fs::remove_file(work.join("kind")).unwrap();
    write(&work.join("kind/inner.txt"), b"now a directory\n");
    std::fs::remove_dir_all(work.join("tree")).unwrap();
    write(&work.join("tree"), b"now a file\n");
    std::fs::rename(work.join("docs/old.md"), work.join("docs/new.md")).unwrap();
    std::fs::remove_file(work.join("drop.txt")).unwrap();
    write(&work.join("add.txt"), b"added\n");
    write(&work.join("fresh/child.txt"), b"in a new directory\n");
    write(&work.join("pkg/m0/f0.txt"), b"changed\n");
    let head = commit_all(&work, "head", 1_700_002_000);
    for module in 0..6 {
        for file in 0..10 {
            write(
                &work.join(format!("pkg/m{module}/f{file}.txt")),
                format!("MODULE {module} FILE {file}\n").as_bytes(),
            );
        }
    }
    let r3 = commit_all(&work, "round three", 1_700_003_000);
    let srv = tmp.0.join("srv/acme/wide.git");
    std::fs::create_dir_all(srv.parent().unwrap()).unwrap();
    ok(
        &tmp.0,
        &[
            "clone",
            "-q",
            "--bare",
            "--no-local",
            work.to_str().unwrap(),
            srv.to_str().unwrap(),
        ],
    );
    ok(
        &srv,
        &["config", "uploadpack.allowReachableSHA1InWant", "true"],
    );
    ok(&srv, &["update-ref", "refs/heads/main", &base]);
    ok(&srv, &["update-ref", "refs/heads/next", &r3]);
    let server = serve(tmp.0.join("srv"));
    Fixture {
        tmp,
        server,
        base,
        head,
        r3,
    }
}

/// The changes a call queued, a big file's commit included.
fn queued(log: &Rc<RefCell<Vec<Call>>>) -> BTreeSet<(&'static str, String)> {
    log.take()
        .into_iter()
        .filter_map(|call| {
            let name = match call.name {
                "commit" => "write",
                name => name.strip_prefix("queue ")?,
            };
            Some((name, call.path))
        })
        .collect()
}

/// Clone, `checkout REV` and `worktree add` queue the work tree and its index. In a worktree that
/// exists a checkout queues only what differs, prunes what it empties, and does nothing at once.
/// Each tree matches `git archive`, and native git reads it as clean.
#[test]
fn a_checkout_queues_what_differs_and_matches_native_git() {
    let fx = wide();
    let srv = fx.tmp.0.join("srv/acme/wide.git");
    let scratch = fx.dir("scratch");
    let pool_dir = fx.dir("pool");
    let (pool, log) = recording(&pool_dir);
    let clean = |dir: &Path| ok(dir, &["status", "--porcelain"]);
    let base = archive(&srv, &fx.base, &scratch.join("base"));
    let head = archive(&srv, &fx.head, &scratch.join("head"));

    let cloned = run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/wide", "wide"],
    );
    succeeded(&cloned);
    // One call for DIR and one for the whole tree, each with the usage it asks for first.
    let calls = log
        .borrow()
        .iter()
        .filter(|call| call.name == "queue")
        .count();
    assert_eq!(calls, 2);
    let changes = queued(&log);
    for path in base.keys().map(String::as_str).chain([".git/index"]) {
        assert!(
            changes.contains(&("write", format!("wide/{path}"))),
            "{path}"
        );
    }
    let wide = pool_dir.join("wide");
    assert_eq!(files(&wide, &[".git"]), base);
    assert_eq!(clean(&wide), "");

    succeeded(&run(
        &pool,
        &fx,
        Some("wide"),
        FetchCommand::Fetch,
        &["origin", &fx.head],
    ));
    // A file the checkout would remove the directory `tree` from under is local work.
    write(&wide.join("tree/mine.txt"), b"mine\n");
    let (status, message) = failed(&run(
        &pool,
        &fx,
        Some("wide"),
        FetchCommand::Checkout,
        &[&fx.head],
    ));
    assert_eq!(status, 1, "{message}");
    assert!(
        message
            .contains("untracked working tree files would be overwritten by checkout:\n\ttree\n"),
        "{message}"
    );
    let mut with_mine = base.clone();
    with_mine.insert("tree/mine.txt".to_owned(), b"mine\n".to_vec());
    assert_eq!(files(&wide, &[".git"]), with_mine);
    std::fs::remove_file(wide.join("tree/mine.txt")).unwrap();
    log.take();
    succeeded(&run(
        &pool,
        &fx,
        Some("wide"),
        FetchCommand::Checkout,
        &[&fx.head],
    ));
    assert!(
        !log.borrow()
            .iter()
            .any(|call| matches!(call.name, "publish" | "remove" | "create-directory")),
        "nothing lands before the call ends"
    );
    let expected: BTreeSet<(&str, String)> = [
        ("remove", "docs/old.md"),
        ("remove", "drop.txt"),
        ("remove", "kind"),
        ("remove", "tree/leaf.txt"),
        ("prune-directory", "tree"),
        ("create-directory", "fresh"),
        ("create-directory", "kind"),
        ("write", "add.txt"),
        ("write", "docs/new.md"),
        ("write", "fresh/child.txt"),
        ("write", "kind/inner.txt"),
        ("write", "pkg/m0/f0.txt"),
        ("write", "tree"),
        ("write", ".git/index"),
        ("write", ".git/HEAD"),
    ]
    .into_iter()
    .map(|(name, path)| (name, format!("wide/{path}")))
    .collect();
    assert_eq!(queued(&log), expected);
    assert_eq!(files(&wide, &[".git"]), head);
    assert!(wide.join("kind").is_dir() && wide.join("tree").is_file());
    assert_eq!(clean(&wide), "");

    succeeded(&run(
        &pool,
        &fx,
        Some("wide"),
        FetchCommand::Worktree,
        &["add", "../wt", &fx.base],
    ));
    let wt = pool_dir.join("wt");
    assert_eq!(files(&wt, &[".git"]), base);
    assert_eq!(clean(&wt), "");

    // Its index is in the repository's own directory, and a file is restored from there.
    write(&wt.join("keep.txt"), b"edited\n");
    std::fs::remove_file(wt.join("drop.txt")).unwrap();
    succeeded(&run(
        &pool,
        &fx,
        Some("wt"),
        FetchCommand::Checkout,
        &["--", "keep.txt", "drop.txt"],
    ));
    assert_eq!(files(&wt, &[".git"]), base);
    assert_eq!(clean(&wt), "");
}

/// A checkout refused part-way, or killed, leaves every file, the index and `HEAD` as they were:
/// at its first change, and at a file big enough to be committed on its own, after others are
/// queued.
#[test]
fn a_failed_checkout_changes_nothing() {
    let fx = fixture();
    let pool_dir = fx.dir("pool");
    for (dir, command, args) in [
        (None, FetchCommand::Clone, vec!["acme/app", "app"]),
        (Some("app"), FetchCommand::Fetch, vec!["origin", &fx.head]),
    ] {
        succeeded(&run(&Dir::new(&pool_dir), &fx, dir, command, &args));
    }
    let before = pool_entries(&pool_dir);
    for (name, rev) in [
        ("queue", vec![fx.head.as_str()]),
        ("commit", vec![fx.head.as_str()]),
        ("commit", vec![fx.head.as_str(), "--", "README.md", "data"]),
    ] {
        let (status, message) = failed(&run(
            &Dir::hooked(&pool_dir, refuse_at(name, 1)),
            &fx,
            Some("app"),
            FetchCommand::Checkout,
            &rev,
        ));
        assert_eq!(status, 128, "{name}: {message}");
        assert!(message.contains("pool-bytes"), "{name}: {message}");
        assert_eq!(pool_entries(&pool_dir), before, "{name}: {message}");
    }
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("app"),
        FetchCommand::Checkout,
        &[&fx.head],
    ));
}

/// Another writer changes something after `checkout REV` read it: the whole checkout is refused,
/// naming that path, and nothing else in the pool changed.
#[test]
fn another_writers_change_refuses_the_checkout_and_names_the_path() {
    type Act = fn(&Writer);
    let fx = wide();
    let pool_dir = wide_clone(&fx, "conflicts");
    let before = pool_entries(&pool_dir);
    let restore = || {
        std::fs::remove_dir_all(pool_dir.join("wide")).unwrap();
        for (path, bytes) in &before {
            let path = pool_dir.join(path);
            match bytes {
                Some(bytes) => std::fs::write(path, bytes).unwrap(),
                None => std::fs::create_dir_all(path).unwrap(),
            }
        }
    };
    let theirs = b"theirs\n";
    let cases: [(&str, Refusal, Act); 7] = [
        // One it replaces, with the same bytes too: the condition is the file, not its content.
        ("wide/pkg/m0/f0.txt", Refusal::Changed, |writer| {
            writer.put("wide/pkg/m0/f0.txt", b"theirs\n");
        }),
        ("wide/pkg/m0/f0.txt", Refusal::Changed, |writer| {
            writer.put("wide/pkg/m0/f0.txt", b"module 0 file 0\n");
        }),
        // One it removes, and one it adds.
        ("wide/drop.txt", Refusal::Changed, |writer| {
            writer.put("wide/drop.txt", b"theirs\n");
        }),
        ("wide/add.txt", Refusal::AlreadyExists, |writer| {
            writer.put("wide/add.txt", b"theirs\n");
        }),
        // One in a directory it makes.
        ("wide/fresh", Refusal::NotEmpty, |writer| {
            writer.put("wide/fresh/child.txt", b"theirs\n");
        }),
        ("wide/.git/index", Refusal::Changed, |writer| {
            writer.put("wide/.git/index", b"theirs\n");
        }),
        ("wide/.git/HEAD", Refusal::Changed, |writer| {
            writer.put("wide/.git/HEAD", b"theirs\n");
        }),
    ];
    for (path, refusal, act) in cases {
        let pool = Dir::hooked(&pool_dir, once_at("usage", "", act));
        assert_eq!(
            conflict(
                &pool,
                &fx,
                Some("wide"),
                FetchCommand::Checkout,
                &[&fx.head]
            ),
            (format!("/{path}"), refusal)
        );
        let mut expected = before.clone();
        let at = if path == "wide/fresh" {
            expected.insert(path.to_owned(), None);
            "wide/fresh/child.txt"
        } else {
            path
        };
        let now = pool_entries(&pool_dir);
        let left = now[at].clone().unwrap();
        assert!(left == theirs || left == b"module 0 file 0\n", "{path}");
        expected.insert(at.to_owned(), Some(left));
        assert_eq!(now, expected, "{path}");
        restore();
    }

    // Another writer moves the file aside, puts one with the same bytes there while the checkout
    // reads the path, and moves the first back. The file there is not the one that was read.
    let mut swap = once_at("open", "wide/pkg/m0/f0.txt", |writer| {
        writer.rename("wide/pkg/m0/f0.txt", "aside");
        writer.put("wide/pkg/m0/f0.txt", b"module 0 file 0\n");
    });
    let mut back = once_at("usage", "", |writer| {
        writer.rename("aside", "wide/pkg/m0/f0.txt");
    });
    let pool = Dir::hooked(&pool_dir, move |call, writer| {
        swap(call, writer)?;
        back(call, writer)
    });
    assert_eq!(
        conflict(
            &pool,
            &fx,
            Some("wide"),
            FetchCommand::Checkout,
            &[&fx.head]
        ),
        ("/wide/pkg/m0/f0.txt".to_owned(), Refusal::Changed)
    );
    assert_eq!(pool_entries(&pool_dir), before);

    // A file big enough to be committed on its own is under the same condition.
    let fx = fixture();
    let pool_dir = fx.dir("big");
    for (dir, command, args) in [
        (None, FetchCommand::Clone, vec!["acme/app", "app"]),
        (Some("app"), FetchCommand::Fetch, vec!["origin", &fx.head]),
    ] {
        succeeded(&run(&Dir::new(&pool_dir), &fx, dir, command, &args));
    }
    let mut expected = pool_entries(&pool_dir);
    let pool = Dir::hooked(
        &pool_dir,
        once_at("usage", "", |writer| {
            writer.put("app/data/big.txt", b"theirs\n")
        }),
    );
    assert_eq!(
        conflict(&pool, &fx, Some("app"), FetchCommand::Checkout, &[&fx.head]),
        ("/app/data/big.txt".to_owned(), Refusal::Changed)
    );
    expected.insert("app/data/big.txt".to_owned(), Some(theirs.to_vec()));
    assert_eq!(pool_entries(&pool_dir), expected);
}

/// What another writer adds where a checkout only takes away stays, and the checkout succeeds: a
/// file at a tracked path that was already missing, and one in a directory the checkout empties.
#[test]
fn a_checkout_leaves_what_another_writer_adds_where_it_only_removes() {
    let fx = fixture();
    let pool_dir = fx.dir("pool");
    for (dir, command, args) in [
        (None, FetchCommand::Clone, vec!["acme/app", "app"]),
        (Some("app"), FetchCommand::Fetch, vec!["origin", &fx.head]),
    ] {
        succeeded(&run(&Dir::new(&pool_dir), &fx, dir, command, &args));
    }
    let app = pool_dir.join("app");
    std::fs::remove_file(app.join("gone.txt")).unwrap();
    let pool = Dir::hooked(
        &pool_dir,
        once_at("usage", "", |writer| {
            writer.put("app/gone.txt", b"theirs\n");
            writer.put("app/gone/theirs.txt", b"theirs\n");
        }),
    );
    succeeded(&run(
        &pool,
        &fx,
        Some("app"),
        FetchCommand::Checkout,
        &[&fx.head],
    ));
    let mut expected = archive(
        &fx.tmp.0.join("srv/acme/app.git"),
        &fx.head,
        &fx.tmp.0.join("archive"),
    );
    for path in ["gone.txt", "gone/theirs.txt"] {
        expected.insert(path.to_owned(), b"theirs\n".to_vec());
    }
    assert_eq!(files(&app, &[".git"]), expected);
}

/// A checkout that rewrites files keeps each old file until the call ends, beside its new copy,
/// and moves HEAD while they are held. Its up-front check counts all three: one byte short is
/// refused before anything is queued, and exactly enough succeeds, detached or on a branch.
#[test]
fn a_rewriting_checkout_is_refused_up_front_when_old_and_new_copies_do_not_fit() {
    let fx = wide();
    let pool_dir = fx.dir("pool");
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/wide", "wide"],
    ));
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("wide"),
        FetchCommand::Fetch,
        &["origin", &fx.r3],
    ));
    let srv = fx.tmp.0.join("srv/acme/wide.git");
    for (rev, head) in [
        (fx.r3.as_str(), format!("{}\n", fx.r3)),
        ("main", "ref: refs/heads/main\n".to_owned()),
    ] {
        let before = files(&pool_dir, &[]);
        let used = Dir::new(&pool_dir).usage().used_bytes;
        let quota = |headroom: u64| {
            Dir::with_quota(
                &pool_dir,
                Quota {
                    max_bytes: used + headroom,
                    ..Quota::DEFAULT
                },
            )
        };
        let (_, message) = failed(&run(
            &quota(0),
            &fx,
            Some("wide"),
            FetchCommand::Checkout,
            &[rev],
        ));
        let needs: u64 = message
            .split(" needs ")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .and_then(|bytes| bytes.parse().ok())
            .unwrap_or_else(|| panic!("{message}"));
        assert_eq!(files(&pool_dir, &[]), before, "{rev}: {message}");
        let (status, message) = failed(&run(
            &quota(needs - 1),
            &fx,
            Some("wide"),
            FetchCommand::Checkout,
            &[rev],
        ));
        assert_eq!(status, 128, "{rev}: {message}");
        assert!(
            message.contains("1 short; nothing was written"),
            "{rev}: {message}"
        );
        assert_eq!(files(&pool_dir, &[]), before, "{rev}");
        succeeded(&run(
            &quota(needs),
            &fx,
            Some("wide"),
            FetchCommand::Checkout,
            &[rev],
        ));
        let wide = pool_dir.join("wide");
        assert_eq!(
            files(&wide, &[".git"]),
            archive(&srv, rev, &fx.dir(&format!("archive-{}", &rev[..4]))),
            "{rev}"
        );
        assert_eq!(
            std::fs::read(wide.join(".git/HEAD")).unwrap(),
            head.as_bytes()
        );
    }
}

/// A file the checkout does not remove, where it needs a directory, refuses the checkout before
/// anything is removed: an untracked one, full or path-limited, and a tracked one in a
/// path-limited checkout. The tree, its index and HEAD stay as they were.
#[test]
fn a_file_left_where_a_directory_goes_refuses_the_checkout_before_any_write() {
    let fx = wide();
    let pool_dir = fx.dir("pool");
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/wide", "wide"],
    ));
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("wide"),
        FetchCommand::Fetch,
        &["origin", &fx.head],
    ));
    let wide = pool_dir.join("wide");
    write(&wide.join("fresh"), b"untracked\n");
    let before = files(&pool_dir, &[]);
    assert!(before.contains_key("wide/.git/index") && before.contains_key("wide/drop.txt"));
    for args in [
        vec![fx.head.as_str()],
        vec![fx.head.as_str(), "--", "fresh"],
    ] {
        let (status, message) = failed(&run(
            &Dir::new(&pool_dir),
            &fx,
            Some("wide"),
            FetchCommand::Checkout,
            &args,
        ));
        assert_eq!(status, 1, "{args:?}: {message}");
        assert!(
            message.contains(
                "untracked working tree files would be overwritten by checkout:\n\tfresh\n"
            ),
            "{args:?}: {message}"
        );
        assert_eq!(files(&pool_dir, &[]), before, "{args:?}: {message}");
    }
    // A path-limited checkout removes nothing, so a tracked file where it needs a directory
    // refuses it too.
    let (status, message) = failed(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("wide"),
        FetchCommand::Checkout,
        &[&fx.head, "--", "kind"],
    ));
    assert_eq!(status, 1, "{message}");
    assert!(
        message.contains("would replace the tracked files kind with directories"),
        "{message}"
    );
    assert_eq!(files(&pool_dir, &[]), before, "{message}");
}

/// A full checkout that would replace or remove a staged change, an index entry that differs
/// from `HEAD`, refuses before any write, though the file matches the index: an edit where a
/// file becomes a directory, an edit and an addition under a directory that becomes a file, an
/// edit to a file the revision changes and one to a file it keeps. A worktree added with
/// `--no-checkout` has no index and nothing staged, so a path-limited and then a full checkout
/// both succeed there.
#[test]
fn a_full_checkout_refuses_to_replace_or_remove_a_staged_change() {
    let fx = wide();
    for (case, path, bytes) in [
        ("file-to-dir", "kind", &b"staged edit\n"[..]),
        ("dir-to-file-edit", "tree/leaf.txt", b"staged edit\n"),
        ("dir-to-file-add", "tree/my-notes.txt", b"staged notes\n"),
        ("changed", "pkg/m0/f0.txt", b"staged edit\n"),
        ("kept", "keep.txt", b"staged edit\n"),
    ] {
        let pool_dir = fx.dir(case);
        succeeded(&run(
            &Dir::new(&pool_dir),
            &fx,
            None,
            FetchCommand::Clone,
            &["acme/wide", "wide"],
        ));
        succeeded(&run(
            &Dir::new(&pool_dir),
            &fx,
            Some("wide"),
            FetchCommand::Fetch,
            &["origin", &fx.head],
        ));
        let wide = pool_dir.join("wide");
        write(&wide.join(path), bytes);
        ok(&wide, &["add", path]);
        let staged = ok(&wide, &["ls-files", "-s", "--", path]);
        assert!(!staged.is_empty(), "{case}");
        let before = files(&pool_dir, &[]);
        let (status, message) = failed(&run(
            &Dir::new(&pool_dir),
            &fx,
            Some("wide"),
            FetchCommand::Checkout,
            &[&fx.head],
        ));
        assert_eq!(status, 1, "{case}: {message}");
        assert!(
            message.contains(&format!(
                "Your local changes to the following files would be overwritten by checkout:\n\t{path}\n"
            )),
            "{case}: {message}"
        );
        assert_eq!(std::fs::read(wide.join(path)).unwrap(), bytes, "{case}");
        assert_eq!(ok(&wide, &["ls-files", "-s", "--", path]), staged, "{case}");
        assert_eq!(files(&pool_dir, &[]), before, "{case}: {message}");
    }

    // A staged mode change alone, with the file as the index has it, is a staged change too.
    let pool_dir = wide_clone(&fx, "mode-only");
    let wide = pool_dir.join("wide");
    ok(&wide, &["update-index", "--chmod=+x", "keep.txt"]);
    let staged = ok(&wide, &["ls-files", "-s", "--", "keep.txt"]);
    assert!(staged.starts_with("100755 "), "{staged}");
    let before = files(&pool_dir, &[]);
    let (status, message) = failed(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("wide"),
        FetchCommand::Checkout,
        &[&fx.head],
    ));
    assert_eq!(status, 1, "{message}");
    assert!(
        message.contains(
            "Your local changes to the following files would be overwritten by checkout:\n\tkeep.txt\n"
        ),
        "{message}"
    );
    assert_eq!(ok(&wide, &["ls-files", "-s", "--", "keep.txt"]), staged);
    assert_eq!(files(&pool_dir, &[]), before, "{message}");

    let pool_dir = fx.dir("no-checkout");
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/wide", "wide"],
    ));
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("wide"),
        FetchCommand::Fetch,
        &["origin", &fx.head],
    ));
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("wide"),
        FetchCommand::Worktree,
        &["add", "--no-checkout", "../part", &fx.base],
    ));
    let part = pool_dir.join("part");
    assert!(files(&part, &[".git"]).is_empty());
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("part"),
        FetchCommand::Checkout,
        &[&fx.base, "--", "keep.txt", "pkg/m0"],
    ));
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("part"),
        FetchCommand::Checkout,
        &[&fx.head],
    ));
    assert_eq!(
        files(&part, &[".git"]),
        archive(
            &fx.tmp.0.join("srv/acme/wide.git"),
            &fx.head,
            &fx.tmp.0.join("archive")
        ),
    );
}

/// A pool holding a clone of the `wide()` fixture at `wide`, with `head` fetched into it.
fn wide_clone(fx: &Fixture, name: &str) -> PathBuf {
    let pool_dir = fx.dir(name);
    succeeded(&run(
        &Dir::new(&pool_dir),
        fx,
        None,
        FetchCommand::Clone,
        &["acme/wide", "wide"],
    ));
    succeeded(&run(
        &Dir::new(&pool_dir),
        fx,
        Some("wide"),
        FetchCommand::Fetch,
        &["origin", &fx.head],
    ));
    pool_dir
}

/// An index with a path at merge stages 1 to 3 is refused by a full and a path-limited
/// checkout with native git's message, before any write, and keeps its three stages.
#[test]
fn a_checkout_refuses_an_unmerged_index() {
    let fx = wide();
    let pool_dir = wide_clone(&fx, "unmerged");
    let wide = pool_dir.join("wide");
    let path = "pkg/m0/f0.txt";
    let ident = ["-c", "user.name=A", "-c", "user.email=a@example.com"];
    ok(&wide, &["checkout", &fx.head, "--", path]);
    ok(&wide, &[&ident[..], &["stash", "-q"]].concat());
    write(&wide.join(path), b"staged edit\n");
    ok(&wide, &["add", path]);
    let (_, stderr, status) = native(&wide, &[&ident[..], &["stash", "apply"]].concat());
    assert_eq!(status, 1, "{}", String::from_utf8_lossy(&stderr));
    ok(&wide, &["checkout", "--theirs", path]);
    let stages = ok(&wide, &["ls-files", "-s"]);
    for stage in 1..=3 {
        assert!(
            stages.contains(&format!(" {stage}\t{path}")),
            "{stage}: {stages}"
        );
    }
    let (_, stderr, status) = native(&wide, &["checkout", &fx.head]);
    let native_message = String::from_utf8_lossy(&stderr).into_owned();
    assert_eq!(status, 1, "{native_message}");
    assert!(
        native_message.contains("error: you need to resolve your current index first"),
        "{native_message}"
    );
    for args in [
        vec![fx.head.as_str()],
        vec![fx.head.as_str(), "--", "add.txt"],
    ] {
        let before = files(&pool_dir, &[]);
        let (status, message) = failed(&run(
            &Dir::new(&pool_dir),
            &fx,
            Some("wide"),
            FetchCommand::Checkout,
            &args,
        ));
        assert_eq!(status, 1, "{args:?}: {message}");
        assert!(
            message.contains("error: you need to resolve your current index first"),
            "{args:?}: {message}"
        );
        assert_eq!(files(&pool_dir, &[]), before, "{args:?}: {message}");
        assert_eq!(ok(&wide, &["ls-files", "-s"]), stages, "{args:?}");
    }
}

/// A split index (`core.splitIndex`) keeps its entries in a shared index the provider does
/// not read, so a full and a path-limited checkout refuse it, naming its `link` extension,
/// before any write, and the staged file stays in it.
#[test]
fn a_checkout_refuses_a_split_index() {
    let fx = wide();
    let pool_dir = wide_clone(&fx, "split");
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("wide"),
        FetchCommand::Worktree,
        &["add", "--no-checkout", "../part", &fx.base],
    ));
    let part = pool_dir.join("part");
    write(&part.join("my-notes.txt"), b"staged notes\n");
    ok(
        &part,
        &["-c", "core.splitIndex=true", "add", "my-notes.txt"],
    );
    write(&part.join("my-notes.txt"), b"edited again\n");
    let staged = ok(&part, &["ls-files", "-s"]);
    assert!(staged.contains("\tmy-notes.txt"), "{staged}");
    for args in [
        vec![fx.head.as_str()],
        vec![fx.head.as_str(), "--", "keep.txt"],
    ] {
        let before = files(&pool_dir, &[]);
        let (status, message) = failed(&run(
            &Dir::new(&pool_dir),
            &fx,
            Some("part"),
            FetchCommand::Checkout,
            &args,
        ));
        assert_eq!(status, 128, "{args:?}: {message}");
        assert!(message.contains("link"), "{args:?}: {message}");
        assert_eq!(files(&pool_dir, &[]), before, "{args:?}: {message}");
        assert_eq!(ok(&part, &["ls-files", "-s"]), staged, "{args:?}");
    }
}

/// A submodule's directory is checked like a tracked file before a checkout removes it or
/// puts a file there: local work in it refuses the checkout, and an empty one goes.
#[test]
fn a_checkout_keeps_local_work_where_a_submodule_was() {
    let fx = fixture();
    let srv = fx.tmp.0.join("srv/acme/app.git");
    let listing = ok(&srv, &["ls-tree", &fx.base]);
    let tree_with = |entry: &str| {
        let mut child = git_env(Command::new("git").arg("-C").arg(&srv).arg("mktree"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(format!("{listing}\n{entry}\n").as_bytes())
            .unwrap();
        String::from_utf8(child.wait_with_output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_owned()
    };
    let commit = |tree: &str, message: &str| {
        let out = git_env(Command::new("git").arg("-C").arg(&srv).args([
            "commit-tree",
            tree,
            "-p",
            &fx.base,
            "-m",
            message,
        ]))
        .env("GIT_AUTHOR_NAME", "A")
        .env("GIT_AUTHOR_EMAIL", "a@example.com")
        .env("GIT_COMMITTER_NAME", "A")
        .env("GIT_COMMITTER_EMAIL", "a@example.com")
        .output()
        .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let with_sub = commit(
        &tree_with(&format!("160000 commit {}\tsub", fx.base)),
        "a submodule",
    );
    let readme = ok(&srv, &["rev-parse", &format!("{}:README.md", fx.base)]);
    let sub_file = commit(
        &tree_with(&format!("100644 blob {readme}\tsub")),
        "a file where the submodule was",
    );
    ok(&srv, &["update-ref", "refs/heads/with-sub", &with_sub]);
    ok(&srv, &["update-ref", "refs/heads/sub-file", &sub_file]);

    let pool_dir = fx.dir("pool");
    let pool = Dir::new(&pool_dir);
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["--bare", "acme/app", "app.git"],
    ));
    succeeded(&run(
        &pool,
        &fx,
        Some("app.git"),
        FetchCommand::Fetch,
        &[&with_sub, &sub_file],
    ));
    succeeded(&run(
        &pool,
        &fx,
        Some("app.git"),
        FetchCommand::Worktree,
        &["add", "../w", &with_sub],
    ));
    let sub = pool_dir.join("w/sub");
    assert!(sub.is_dir());

    // Local work at the submodule's path: a file in place of its directory, then a file in it.
    for local in ["w/sub", "w/sub/work.txt"] {
        let path = pool_dir.join(local);
        if local == "w/sub" {
            std::fs::remove_dir(&sub).unwrap();
        } else {
            std::fs::create_dir(&sub).unwrap();
        }
        std::fs::write(&path, b"local work\n").unwrap();
        let before = files(&pool_dir, &[]);
        for rev in [&fx.base, &sub_file] {
            let (status, message) = failed(&run(
                &Dir::new(&pool_dir),
                &fx,
                Some("w"),
                FetchCommand::Checkout,
                &[rev],
            ));
            assert_eq!(status, 1, "{local} {rev}: {message}");
            assert!(
                message.contains("Your local changes to the following files would be overwritten by checkout:\n\tsub\n"),
                "{local} {rev}: {message}"
            );
            assert_eq!(files(&pool_dir, &[]), before, "{local} {rev}");
        }
        std::fs::remove_file(&path).unwrap();
    }
    std::fs::create_dir_all(&sub).unwrap();

    // An empty one goes, and a file can take its place and give it back.
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("w"),
        FetchCommand::Checkout,
        &[&sub_file],
    ));
    assert_eq!(std::fs::read(&sub).unwrap(), b"# app\n");
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("w"),
        FetchCommand::Checkout,
        &[&with_sub],
    ));
    assert!(sub.is_dir());
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("w"),
        FetchCommand::Checkout,
        &[&fx.base],
    ));
    assert!(!sub.exists());
    assert_eq!(
        archive(&srv, &fx.base, &fx.tmp.0.join("archive-base")),
        files(&pool_dir.join("w"), &[".git"])
    );

    // A tracked file that becomes a submodule leaves its directory, though another writer had a
    // directory there at the checkout's first look and put the file back before it was read.
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("w"),
        FetchCommand::Checkout,
        &[&sub_file],
    ));
    let mut away = once_at("stat", "w/sub", |writer| {
        writer.rename("w/sub", "aside");
        writer.put("w/sub/theirs", b"theirs\n");
    });
    let mut back = once_at("open", "w/sub", |writer| {
        writer.rename("w/sub", "theirs");
        writer.rename("aside", "w/sub");
    });
    let pool = Dir::hooked(&pool_dir, move |call, writer| {
        away(call, writer)?;
        back(call, writer)
    });
    succeeded(&run(
        &pool,
        &fx,
        Some("w"),
        FetchCommand::Checkout,
        &[&with_sub],
    ));
    assert!(pool_dir.join("theirs/theirs").is_file());
    assert!(sub.is_dir());
}

/// A path-limited checkout that turns a file into a directory, or a directory into a file,
/// drops the index entry it displaces when that path is already gone from disk, as native
/// git's does, so native git can still write a tree from the index.
#[test]
fn a_path_limited_checkout_drops_the_index_entries_it_displaces() {
    let fx = fixture();
    let srv = fx.tmp.0.join("srv/acme/app.git");
    let listing = ok(&srv, &["ls-tree", &fx.base]);
    let readme = ok(&srv, &["rev-parse", &format!("{}:README.md", fx.base)]);
    let main_rs = ok(&srv, &["rev-parse", &format!("{}:src/main.rs", fx.base)]);
    let inner = make_object(
        &srv,
        &["mktree"],
        &format!("100644 blob {main_rs}\tinner.txt\n"),
    );
    let commit = |entry: &str, message: &str| {
        let tree = make_object(&srv, &["mktree"], &format!("{listing}\n{entry}\n"));
        make_object(
            &srv,
            &["commit-tree", &tree, "-p", &fx.base, "-m", message],
            "",
        )
    };
    let file = commit(&format!("100644 blob {readme}\tkind"), "kind is a file");
    let dir = commit(&format!("040000 tree {inner}\tkind"), "kind is a directory");
    ok(&srv, &["update-ref", "refs/heads/kind-file", &file]);
    ok(&srv, &["update-ref", "refs/heads/kind-dir", &dir]);

    let pool_dir = fx.dir("pool");
    let pool = Dir::new(&pool_dir);
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["--bare", "acme/app", "app.git"],
    ));
    succeeded(&run(
        &pool,
        &fx,
        Some("app.git"),
        FetchCommand::Fetch,
        &[&file, &dir],
    ));
    let native_dir = fx.tmp.0.join("native");
    ok(
        &fx.tmp.0,
        &[
            "clone",
            "-q",
            "--no-checkout",
            srv.to_str().unwrap(),
            native_dir.to_str().unwrap(),
        ],
    );

    for (name, from, to, keeps, drops) in [
        ("w-file", &file, &dir, "kind/inner.txt", "kind"),
        ("w-dir", &dir, &file, "kind", "kind/inner.txt"),
    ] {
        succeeded(&run(
            &pool,
            &fx,
            Some("app.git"),
            FetchCommand::Worktree,
            &["add", &format!("../{name}"), from],
        ));
        let work = pool_dir.join(name);
        ok(&native_dir, &["checkout", "-q", "--detach", from]);
        for at in [&work, &native_dir] {
            let kind = at.join("kind");
            if kind.is_dir() {
                std::fs::remove_dir_all(&kind).unwrap();
            } else {
                std::fs::remove_file(&kind).unwrap();
            }
        }
        succeeded(&run(
            &pool,
            &fx,
            Some(name),
            FetchCommand::Checkout,
            &[to, "--", "kind"],
        ));
        ok(&native_dir, &["checkout", to, "--", "kind"]);

        let staged = ok(&work, &["ls-files", "--stage"]);
        assert_eq!(staged, ok(&native_dir, &["ls-files", "--stage"]), "{name}");
        let paths: Vec<&str> = staged
            .lines()
            .filter_map(|line| line.split('\t').nth(1))
            .collect();
        assert!(paths.contains(&keeps), "{name}: {staged}");
        assert!(!paths.contains(&drops), "{name}: {staged}");
        ok(&work, &["write-tree"]);
        assert_eq!(
            files(&work, &[".git"]),
            files(&native_dir, &[".git"]),
            "{name}"
        );
    }
}

/// A git object made by `git ARGS` in `repo` with `input` on stdin, by a fixed author.
fn make_object(repo: &Path, args: &[&str], input: &str) -> String {
    let mut child = git_env(Command::new("git").arg("-C").arg(repo).args(args))
        .env("GIT_AUTHOR_NAME", "A")
        .env("GIT_AUTHOR_EMAIL", "a@example.com")
        .env("GIT_COMMITTER_NAME", "A")
        .env("GIT_COMMITTER_EMAIL", "a@example.com")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// The count a quota refusal says the checkout `needs`, in `unit`.
fn needs(message: &str, unit: &str) -> u64 {
    let count = message
        .split(" needs ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .and_then(|count| count.parse().ok())
        .unwrap_or_else(|| panic!("{message}"));
    assert!(
        message.contains(&format!(" needs {count} {unit};")),
        "{message}"
    );
    count
}

/// A tracked file the checkout removes, under a directory replaced locally by a file, refuses
/// the checkout before anything is removed, naming that file as untracked work in the way.
#[test]
fn a_file_where_a_removed_path_has_its_directory_refuses_the_checkout_before_any_write() {
    let fx = fixture();
    let pool_dir = fx.dir("pool");
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/app", "app"],
    ));
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("app"),
        FetchCommand::Fetch,
        &["origin", &fx.head],
    ));
    let app = pool_dir.join("app");
    std::fs::remove_dir_all(app.join("gone")).unwrap();
    std::fs::write(app.join("gone"), b"local work\n").unwrap();
    let before = files(&pool_dir, &[]);
    assert!(before.contains_key("app/.git/index") && before.contains_key("app/gone.txt"));
    let (status, message) = failed(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("app"),
        FetchCommand::Checkout,
        &[&fx.head],
    ));
    assert_eq!(status, 1, "{message}");
    assert!(
        message
            .contains("untracked working tree files would be overwritten by checkout:\n\tgone\n"),
        "{message}"
    );
    assert_eq!(files(&pool_dir, &[]), before, "{message}");
}

/// A submodule the checkout removes, under a directory replaced locally by a file, refuses the
/// checkout before anything is removed, naming that file as untracked work in the way.
#[test]
fn a_file_where_a_removed_submodule_has_its_directory_refuses_the_checkout_before_any_write() {
    let fx = fixture();
    let srv = fx.tmp.0.join("srv/acme/app.git");
    let listing = ok(&srv, &["ls-tree", &fx.base]);
    let mods = make_object(
        &srv,
        &["mktree"],
        &format!("160000 commit {}\tsub\n", fx.base),
    );
    let tree = make_object(
        &srv,
        &["mktree"],
        &format!("{listing}\n040000 tree {mods}\tmods\n"),
    );
    let with_mods = make_object(
        &srv,
        &[
            "commit-tree",
            &tree,
            "-p",
            &fx.base,
            "-m",
            "a nested submodule",
        ],
        "",
    );
    ok(&srv, &["update-ref", "refs/heads/with-mods", &with_mods]);

    let pool_dir = fx.dir("pool");
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/app", "app"],
    ));
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("app"),
        FetchCommand::Fetch,
        &["origin", &with_mods],
    ));
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("app"),
        FetchCommand::Checkout,
        &[&with_mods],
    ));
    let app = pool_dir.join("app");
    assert!(app.join("mods/sub").is_dir());
    std::fs::remove_dir_all(app.join("mods")).unwrap();
    std::fs::write(app.join("mods"), b"local work\n").unwrap();
    let before = files(&pool_dir, &[]);
    assert!(before.contains_key("app/.git/index") && before.contains_key("app/gone.txt"));
    let (status, message) = failed(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("app"),
        FetchCommand::Checkout,
        &[&fx.base],
    ));
    assert_eq!(status, 1, "{message}");
    assert!(
        message
            .contains("untracked working tree files would be overwritten by checkout:\n\tmods\n"),
        "{message}"
    );
    assert_eq!(files(&pool_dir, &[]), before, "{message}");
}

/// A queued removal frees neither bytes nor an entry until the call ends, so the quota check asks
/// for the same room whether a file the checkout removes is there or already gone, and exactly
/// that room is enough.
#[test]
fn a_file_the_checkout_removes_is_not_counted_as_room() {
    let fx = wide();
    let pool_dir = fx.dir("pool");
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/wide", "wide"],
    ));
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("wide"),
        FetchCommand::Fetch,
        &["origin", &fx.r3],
    ));
    let wide = pool_dir.join("wide");
    // What the checkout asks for, by bytes and then by entries, with nothing to spare.
    let refused = || {
        let usage = Dir::new(&pool_dir).usage();
        let before = files(&pool_dir, &[]);
        let mut asked = Vec::new();
        for (quota, unit) in [
            (
                Quota {
                    max_bytes: usage.used_bytes,
                    ..Quota::DEFAULT
                },
                "bytes",
            ),
            (
                Quota {
                    max_files: usage.files,
                    ..Quota::DEFAULT
                },
                "entries",
            ),
        ] {
            let (status, message) = failed(&run(
                &Dir::with_quota(&pool_dir, quota),
                &fx,
                Some("wide"),
                FetchCommand::Checkout,
                &[&fx.r3],
            ));
            assert_eq!(status, 128, "{message}");
            assert!(message.contains("nothing was written"), "{message}");
            assert_eq!(files(&pool_dir, &[]), before, "{message}");
            asked.push(needs(&message, unit));
        }
        (asked[0], asked[1])
    };
    let (bytes, entries) = refused();
    std::fs::remove_file(wide.join("drop.txt")).unwrap();
    assert_eq!(refused(), (bytes, entries));

    let used = Dir::new(&pool_dir).usage().used_bytes;
    let quota = |headroom: u64| {
        Dir::with_quota(
            &pool_dir,
            Quota {
                max_bytes: used + headroom,
                ..Quota::DEFAULT
            },
        )
    };
    let before = files(&pool_dir, &[]);
    let (status, message) = failed(&run(
        &quota(bytes - 1),
        &fx,
        Some("wide"),
        FetchCommand::Checkout,
        &[&fx.r3],
    ));
    assert_eq!(status, 128, "{message}");
    assert!(
        message.contains("1 short; nothing was written"),
        "{message}"
    );
    assert_eq!(files(&pool_dir, &[]), before, "{message}");
    succeeded(&run(
        &quota(bytes),
        &fx,
        Some("wide"),
        FetchCommand::Checkout,
        &[&fx.r3],
    ));
    let srv = fx.tmp.0.join("srv/acme/wide.git");
    assert_eq!(
        files(&wide, &[".git"]),
        archive(&srv, &fx.r3, &fx.dir("archive-r3"))
    );
    assert_eq!(
        std::fs::read(wide.join(".git/HEAD")).unwrap(),
        format!("{}\n", fx.r3).as_bytes()
    );
    assert_eq!(ok(&wide, &["status", "--porcelain"]), "");
}

#[test]
fn paths_and_origins_outside_their_bounds_are_refused() {
    let fx = fixture();
    let pool_dir = fx.dir("pool");
    let pool = Dir::new(&pool_dir);
    for spec in [
        "https://evil.example/acme/app",
        "http://127.0.0.2:1/acme/app",
    ] {
        let (status, message) = failed(&run(&pool, &fx, None, FetchCommand::Clone, &[spec]));
        assert_eq!(status, 128);
        assert!(
            message.contains("is not on the configured origin"),
            "{message}"
        );
    }
    assert!(
        fx.take_requests().is_empty(),
        "nothing left for another host"
    );
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["--bare", "acme/app", "app.git"],
    ));
    for args in [&["add", "../../x", "HEAD"][..], &["add", "/abs", "HEAD"]] {
        let (_, message) = failed(&run(
            &pool,
            &fx,
            Some("app.git"),
            FetchCommand::Worktree,
            args,
        ));
        assert!(message.contains("outside the workspace"), "{message}");
    }
    let (_, message) = failed(&run(
        &pool,
        &fx,
        Some("../app.git"),
        FetchCommand::Fetch,
        &[&fx.head],
    ));
    assert!(message.contains("'..' is not allowed"), "{message}");
    let (_, message) = failed(&run(
        &pool,
        &fx,
        Some("app.git"),
        FetchCommand::Fetch,
        &["+main:refs/x"],
    ));
    assert!(message.contains("not supported"), "{message}");
    fx.take_requests();
    for rev in ["../../etc", "bad..ref"] {
        let (_, message) = failed(&run(
            &pool,
            &fx,
            Some("app.git"),
            FetchCommand::Fetch,
            &[rev],
        ));
        assert!(message.contains("invalid refspec"), "{message}");
    }
    // A config edited to point elsewhere does not move the origin.
    let config = pool_dir.join("app.git/config");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace(&fx.origin(), "https://evil.example")).unwrap();
    let (_, message) = failed(&run(
        &pool,
        &fx,
        Some("app.git"),
        FetchCommand::Fetch,
        &[&fx.head],
    ));
    assert!(
        message.contains("is not on the configured origin"),
        "{message}"
    );
    assert!(fx.take_requests().is_empty(), "refused before any request");
}

#[test]
fn a_tree_naming_a_path_outside_the_checkout_is_refused_before_any_write() {
    let fx = fixture();
    let srv = fx.tmp.0.join("srv/acme/app.git");
    let blob =
        {
            let mut child = git_env(Command::new("git").arg("-C").arg(&srv).args([
                "hash-object",
                "-w",
                "--stdin",
            ]))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
            child.stdin.take().unwrap().write_all(b"owned\n").unwrap();
            String::from_utf8(child.wait_with_output().unwrap().stdout)
                .unwrap()
                .trim()
                .to_owned()
        };
    let mut raw = b"100644 ..\0".to_vec();
    raw.extend_from_slice(&hex(&blob));
    let tree = {
        let mut child = git_env(Command::new("git").arg("-C").arg(&srv).args([
            "hash-object",
            "-t",
            "tree",
            "-w",
            "--literally",
            "--stdin",
        ]))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
        child.stdin.take().unwrap().write_all(&raw).unwrap();
        String::from_utf8(child.wait_with_output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_owned()
    };
    let evil = {
        let out = git_env(Command::new("git").arg("-C").arg(&srv).args([
            "commit-tree",
            &tree,
            "-m",
            "evil",
        ]))
        .env("GIT_AUTHOR_NAME", "A")
        .env("GIT_AUTHOR_EMAIL", "a@example.com")
        .env("GIT_COMMITTER_NAME", "A")
        .env("GIT_COMMITTER_EMAIL", "a@example.com")
        .output()
        .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    ok(&srv, &["update-ref", "refs/heads/evil", &evil]);
    let pool_dir = fx.dir("pool");
    let pool = Dir::new(&pool_dir);
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["--bare", "acme/app", "app.git"],
    ));
    succeeded(&run(
        &pool,
        &fx,
        Some("app.git"),
        FetchCommand::Fetch,
        &["evil"],
    ));
    let before = files(&pool_dir, &[]);
    let (_, message) = failed(&run(
        &pool,
        &fx,
        Some("app.git"),
        FetchCommand::Worktree,
        &["add", "../w", &evil],
    ));
    assert!(message.contains("invalid path '..'"), "{message}");
    assert_eq!(files(&pool_dir, &[]), before);
}

#[test]
fn a_tree_naming_a_path_that_is_not_utf8_is_refused_before_any_write() {
    let fx = fixture();
    let srv = fx.tmp.0.join("srv/acme/app.git");
    // The base tree plus a blob named with the bytes `\xffname.txt`, built in the object store
    // so no such name is ever on a disk.
    let readme = ok(&srv, &["rev-parse", &format!("{}:README.md", fx.base)]);
    let mut listing = ok(&srv, &["ls-tree", &fx.base]).into_bytes();
    listing.extend_from_slice(format!("\n100644 blob {readme}\t").as_bytes());
    listing.extend_from_slice(b"\xffname.txt\n");
    let tree = {
        let mut child = git_env(Command::new("git").arg("-C").arg(&srv).arg("mktree"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&listing).unwrap();
        String::from_utf8(child.wait_with_output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_owned()
    };
    let named = {
        let out = git_env(Command::new("git").arg("-C").arg(&srv).args([
            "commit-tree",
            &tree,
            "-p",
            &fx.base,
            "-m",
            "a name that is not UTF-8",
        ]))
        .env("GIT_AUTHOR_NAME", "A")
        .env("GIT_AUTHOR_EMAIL", "a@example.com")
        .env("GIT_COMMITTER_NAME", "A")
        .env("GIT_COMMITTER_EMAIL", "a@example.com")
        .output()
        .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    assert!(
        ok(&srv, &["ls-tree", "--name-only", &named]).contains("\"\\377name.txt\""),
        "the commit holds the name"
    );
    let refused = |outcome: &FetchOutcome, route: &str| {
        let (status, message) = failed(outcome);
        assert_eq!(status, 128, "{route}: {message}");
        assert!(
            message.contains("path is not UTF-8") && message.contains("\"\\377name.txt\""),
            "{route}: {message}"
        );
    };

    let pool_dir = fx.dir("pool");
    let pool = Dir::new(&pool_dir);
    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["--bare", "acme/app", "app.git"],
    ));
    succeeded(&run(
        &pool,
        &fx,
        Some("app.git"),
        FetchCommand::Fetch,
        &[&fx.base, &named],
    ));

    // `worktree add` at the commit.
    let before = files(&pool_dir, &[]);
    refused(
        &run(
            &pool,
            &fx,
            Some("app.git"),
            FetchCommand::Worktree,
            &["add", "../u", &named],
        ),
        "worktree add",
    );
    assert_eq!(files(&pool_dir, &[]), before, "worktree add");
    assert!(!pool_dir.join("u").exists());

    // `checkout` of the commit in a worktree at the base: its files, index and HEAD stay.
    succeeded(&run(
        &pool,
        &fx,
        Some("app.git"),
        FetchCommand::Worktree,
        &["add", "../w", &fx.base],
    ));
    let before = files(&pool_dir, &[]);
    refused(
        &run(&pool, &fx, Some("w"), FetchCommand::Checkout, &[&named]),
        "checkout",
    );
    assert_eq!(files(&pool_dir, &[]), before, "checkout");
    assert_eq!(ok(&pool_dir.join("w"), &["rev-parse", "HEAD"]), fx.base);

    // A non-bare clone whose remote HEAD is the commit.
    ok(&srv, &["update-ref", "refs/heads/main", &named]);
    refused(
        &run(&pool, &fx, None, FetchCommand::Clone, &["acme/app", "app"]),
        "clone",
    );
    assert_eq!(files(&pool_dir, &[]), before, "clone");
    assert!(!pool_dir.join("app").exists());
}

fn hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect()
}

/// `dekopon:http/client`'s `send` through `curl`, for the measurement's one live run
/// against github.com; the loopback tests use the provider's own `Loopback`.
struct Curl;

impl dekopon_git_provider::Transport for Curl {
    fn send(
        &self,
        request: dekopon_provider_sdk::provider::Request,
    ) -> Result<dekopon_provider_sdk::provider::Response, dekopon_provider_sdk::provider::HttpError>
    {
        let mut command = Command::new("curl");
        command.args([
            "-sS",
            "--http1.1",
            "-D",
            "-",
            "-o",
            "-",
            "-X",
            &request.method,
        ]);
        for header in &request.headers {
            command.arg("-H").arg(format!(
                "{}: {}",
                header.name,
                String::from_utf8_lossy(&header.value)
            ));
        }
        if !request.body.is_empty() {
            command.args(["--data-binary", "@-"]);
        }
        command
            .arg(&request.uri)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = command.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&request.body)
            .unwrap();
        let out = child.wait_with_output().unwrap().stdout;
        let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&out[..split]).into_owned();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        Ok(dekopon_provider_sdk::provider::Response {
            status,
            headers: Vec::new(),
            body: out[split + 4..].to_vec(),
        })
    }
}

/// The measurement on a real or review-sized repository. `GIT_FETCH_POC_ORIGIN` is the origin (a loopback
/// `git http-backend` over a dekopon mirror, or `https://github.com` for the one live run),
/// `GIT_FETCH_POC_REPO` the `OWNER/REPO`, and `GIT_FETCH_POC_REVS` the base, the head and the
/// next head. Prints the requests, workspace calls and timings; asserts equality with native git.
#[test]
#[ignore = "needs GIT_FETCH_POC_ORIGIN, GIT_FETCH_POC_REPO and GIT_FETCH_POC_REVS"]
fn proof_of_concept() {
    let origin = std::env::var("GIT_FETCH_POC_ORIGIN").unwrap();
    let repo = std::env::var("GIT_FETCH_POC_REPO").unwrap();
    let revs = std::env::var("GIT_FETCH_POC_REVS").unwrap();
    let revs: Vec<&str> = revs.split(',').collect();
    let (base, head, next) = (revs[0], revs[1], revs[2]);
    let url = format!("{origin}/{repo}.git");
    let tmp = TempDir::new("poc");
    let pool_dir = tmp.0.join("pool");
    std::fs::create_dir_all(&pool_dir).unwrap();
    let pool = Dir::new(&pool_dir);
    let base_url = Base::parse(&origin).unwrap();
    let loopback = Loopback::new();
    let curl = Curl;
    let call = |dir: Option<&str>, command, args: &[&str]| {
        let input = FetchInput {
            repository: dir.map(str::to_owned),
            command,
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        };
        let started = std::time::Instant::now();
        let outcome = if origin.starts_with("https://") {
            run_fetch(&pool, &curl, &base_url, &input)
        } else {
            run_fetch(&pool, &loopback, &base_url, &input)
        };
        let ended = pool.finish(outcome.error.is_none()).unwrap();
        let elapsed = started.elapsed();
        let out = succeeded(&outcome);
        println!(
            "git {command:?} {args:?}: {:.0} ms; {} requests, {} bytes received; workspace: {} calls, {} bytes read, {} bytes written\n  {}",
            elapsed.as_secs_f64() * 1000.0,
            outcome.traffic.requests,
            outcome.traffic.received,
            ended.operations,
            ended.read_bytes,
            ended.write_bytes,
            out.trim_end().replace('\n', "\n  ")
        );
        out
    };
    let native_dir = tmp.0.join("native");
    std::fs::create_dir_all(&native_dir).unwrap();
    let theirs = native_dir.join("repo.git");
    let scratch = tmp.0.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();

    std::fs::create_dir_all(pool_dir.join("repos")).unwrap();
    let ours = pool_dir.join("repos/repo.git");
    // Cold: the clone's own fetch of HEAD, then #1062's base and head by SHA into the pool.
    let started = std::time::Instant::now();
    let out = call(
        Some("repos"),
        FetchCommand::Clone,
        &["--bare", &repo, "repo.git"],
    );
    let native_started = std::time::Instant::now();
    let (_, stderr, status) = native(
        &native_dir,
        &[
            "clone",
            "--bare",
            "--progress",
            "--depth",
            "1",
            "--no-tags",
            &url,
            "repo.git",
        ],
    );
    assert_eq!(status, 0);
    let total = String::from_utf8_lossy(&stderr)
        .split(['\r', '\n'])
        .find_map(|line| {
            line.trim()
                .strip_prefix("remote: Total ")
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|n| n.parse::<usize>().ok())
        })
        .unwrap_or(0);
    println!(
        "native clone: {total} objects in {:.0} ms",
        native_started.elapsed().as_secs_f64() * 1000.0
    );
    assert_eq!(fetched_count(&out), total);
    let out = call(
        Some("repos/repo.git"),
        FetchCommand::Fetch,
        &["origin", base, head],
    );
    let cold_fetch = started.elapsed();
    let native_started = std::time::Instant::now();
    let total = native_fetch(
        &theirs,
        &url,
        &[
            "--depth=1",
            &format!("+{base}:refs/fetched/{base}"),
            &format!("+{head}:refs/fetched/{head}"),
        ],
    );
    println!(
        "native fetch of base and head: {total} objects in {:.0} ms",
        native_started.elapsed().as_secs_f64() * 1000.0
    );
    assert_eq!(fetched_count(&out), total);
    for (name, rev) in [("base", base), ("head", head)] {
        call(
            Some("repos/repo.git"),
            FetchCommand::Worktree,
            &["add", &format!("../{name}"), rev],
        );
        let expected = archive(&theirs, rev, &scratch.join(name));
        let got = files(&pool_dir.join("repos").join(name), &[".git"]);
        assert_eq!(got.len(), expected.len(), "{name}: file set");
        assert!(got == expected, "{name}: bytes differ from git archive");
        println!(
            "{name}: {} files byte-identical to git archive {rev}",
            got.len()
        );
    }
    println!(
        "cold (fetch base and head, check both out): {:.0} ms",
        started.elapsed().as_secs_f64() * 1000.0
    );
    let _ = cold_fetch;
    // Warm: the next head, with the kept refs as haves, and the re-checkout of head.
    let started = std::time::Instant::now();
    let out = call(
        Some("repos/repo.git"),
        FetchCommand::Fetch,
        &["origin", next],
    );
    let total = native_fetch(
        &theirs,
        &url,
        &["--depth=1", &format!("+{next}:refs/fetched/{next}")],
    );
    println!("native incremental fetch: {total} objects");
    assert_eq!(fetched_count(&out), total);
    call(Some("repos/head"), FetchCommand::Checkout, &[next]);
    println!(
        "warm (fetch next head, re-check out head): {:.0} ms",
        started.elapsed().as_secs_f64() * 1000.0
    );
    let expected = archive(&theirs, next, &scratch.join("next"));
    assert!(
        files(&pool_dir.join("repos/head"), &[".git"]) == expected,
        "re-checkout differs"
    );
    let ours_objects = objects(&ours);
    let theirs_objects = objects(&theirs);
    let ours_ids: BTreeSet<&str> = ours_objects.iter().map(|line| &line[..40]).collect();
    let theirs_ids: BTreeSet<&str> = theirs_objects.iter().map(|line| &line[..40]).collect();
    assert_eq!(ours_ids, theirs_ids, "object sets differ");
    assert_eq!(refs(&ours), refs(&theirs));
    println!(
        "objects: {} in both repositories; refs equal",
        ours_ids.len()
    );
    assert_index_pack(&ours, &scratch);
    println!("every .idx byte-identical to git index-pack");
    assert_eq!(shallow(&ours), shallow(&theirs));
    println!(
        "shallow equal: {} boundaries",
        shallow(&ours).lines().count()
    );
    println!(
        "pool: {} bytes in {} files",
        files(&pool_dir, &[])
            .values()
            .map(|b| b.len())
            .sum::<usize>(),
        files(&pool_dir, &[]).len()
    );
}

/// A copy of `wide` in `pool_dir` for native git to run the same command in.
fn twin(pool_dir: &Path, name: &str) -> PathBuf {
    let to = pool_dir.with_extension(name);
    let _ = std::fs::remove_dir_all(&to);
    for (path, bytes) in pool_entries(&pool_dir.join("wide")) {
        match bytes {
            Some(bytes) => write(&to.join(path), &bytes),
            None => std::fs::create_dir_all(to.join(path)).unwrap(),
        }
    }
    to
}

/// The files, the index and what `git status` says of them.
fn state(repo: &Path) -> (BTreeMap<String, Vec<u8>>, String, String) {
    let index = ok(repo, &["ls-files", "-s"]);
    let status = ok(repo, &["status", "--porcelain", "-uall"]);
    (files(repo, &[".git"]), index, status)
}

/// A path-limited checkout brings each named file back whatever was done to it, and touches no
/// other: files, index, status and the count of files written are native git's.
#[test]
fn a_named_file_comes_back_as_native_git_brings_it_back() {
    type Edit = fn(&Path);
    let edited: Edit = |at| write(&at.join("keep.txt"), b"edited, and longer\n");
    let deleted: Edit = |at| std::fs::remove_file(at.join("keep.txt")).unwrap();
    let emptied: Edit = |at| write(&at.join("keep.txt"), b"");
    let same_size: Edit = |at| write(&at.join("keep.txt"), b"KEPT\n");
    let two: Edit = |at| {
        write(&at.join("keep.txt"), b"edited\n");
        std::fs::remove_dir_all(at.join("pkg/m1")).unwrap();
        write(&at.join("mine.txt"), b"untracked\n");
    };
    let staged: Edit = |at| {
        write(&at.join("keep.txt"), b"staged\n");
        ok(at, &["add", "keep.txt"]);
        write(&at.join("keep.txt"), b"edited since\n");
    };
    let removed: Edit = |at| {
        ok(at, &["rm", "-q", "keep.txt"]);
    };
    let other: Edit = |at| {
        write(&at.join("pkg/m0/f0.txt"), b"edited\n");
        write(&at.join("keep.txt"), b"edited too\n");
    };
    // An index entry native git made without looking at the file gives its size as zero.
    let unsized_entry: Edit = |at| {
        let blob = ok(at, &["rev-parse", "HEAD:keep.txt"]);
        let entry = format!("100644,{blob},keep.txt");
        ok(at, &["update-index", "--cacheinfo", &entry]);
    };
    let none: Edit = |_| {};
    let fx = wide();
    let head = fx.head.as_str();
    let mut cases: Vec<(&str, Edit, Vec<&str>, usize)> = Vec::new();
    for (name, edit) in [
        ("edited", edited),
        ("deleted", deleted),
        ("emptied", emptied),
        ("same size", same_size),
    ] {
        cases.push((name, edit, vec!["HEAD", "--", "keep.txt"], 1));
        cases.push((name, edit, vec!["--", "keep.txt"], 1));
    }
    cases.extend([
        ("dot slash", edited, vec!["--", "./keep.txt"], 1),
        ("no dashes", edited, vec!["HEAD", "keep.txt"], 1),
        ("all of it", two, vec!["--", "."], 11),
        ("all of HEAD", two, vec!["HEAD", "--", "."], 11),
        ("no size", unsized_entry, vec!["--", "keep.txt"], 0),
        ("staged, HEAD", staged, vec!["HEAD", "--", "keep.txt"], 1),
        ("staged, index", staged, vec!["--", "keep.txt"], 1),
        ("git rm", removed, vec!["HEAD", "--", "keep.txt"], 1),
        ("other", other, vec![head, "--", "pkg/m0/f0.txt"], 1),
        ("nothing to do", none, vec!["HEAD", "--", "."], 0),
    ]);
    let pool_dir = wide_clone(&fx, "restore");
    let wide = pool_dir.join("wide");
    let clean = pool_entries(&wide);
    for (name, edit, args, count) in cases {
        let case = format!("{name}: {args:?}");
        edit(&wide);
        let theirs = twin(&pool_dir, "native");
        let (_, stderr, status) = native(&theirs, &[&["checkout"], &args[..]].concat());
        let stderr = String::from_utf8_lossy(&stderr);
        assert_eq!(status, 0, "{case}: {stderr}");
        // Native git counts them only when there is no `--`.
        assert!(
            args.contains(&"--") || stderr.starts_with(&format!("Updated {count} path")),
            "{case}: {stderr}"
        );
        let (pool, log) = recording(&pool_dir);
        let outcome = run(&pool, &fx, Some("wide"), FetchCommand::Checkout, &args);
        let out = succeeded(&outcome);
        assert!(
            out.starts_with(&format!("Updated {count} files ")),
            "{case}: {out}"
        );
        if name == "other" {
            assert!(
                !log.borrow().iter().any(|call| call.path == "wide/keep.txt"),
                "{case}: a file that isn't named is not looked at"
            );
        }
        assert_eq!(state(&wide), state(&theirs), "{case}");
        std::fs::remove_dir_all(&wide).unwrap();
        for (path, bytes) in &clean {
            match bytes {
                Some(bytes) => write(&wide.join(path), bytes),
                None => std::fs::create_dir_all(wide.join(path)).unwrap(),
            }
        }
    }
}

/// A path part wholly in brackets is a name: every command that takes a PATH does what native git
/// does under `--literal-pathspecs`, and the file it would match as a pattern is left alone.
#[test]
fn a_folder_named_in_brackets_is_a_name() {
    const PAGE: &str = "app/[id]/page.tsx";
    const PAGES: [&str; 5] = [
        PAGE,
        "app/i/page.tsx",
        "app/[...slug]/page.tsx",
        "app/[[...slug]]/page.tsx",
        "app/[file]",
    ];
    let fx = fixture();
    let pool_dir = fx.dir("brackets");
    let wide = pool_dir.join("wide");
    std::fs::create_dir_all(&wide).unwrap();
    ok(&wide, &["init", "-q", "-b", "main"]);
    let mut commits = Vec::new();
    for (path, date) in PAGES.iter().zip(1_700_000_000..) {
        write(&wide.join(path), b"one\n");
        commits.push(commit_all(&wide, path, date));
    }
    for path in PAGES {
        write(&wide.join(path), b"two\n");
    }
    commits.push(commit_all(&wide, "every page", 1_700_001_000));
    let edit = || {
        for path in PAGES {
            write(&wide.join(path), b"edited\n");
        }
    };
    edit();
    let (first, last) = (commits[0].as_str(), commits[5].as_str());
    let pool = Dir::new(&pool_dir);
    let literally = |at: &Path, args: &[&str]| ok(at, &[&["--literal-pathspecs"], args].concat());

    for path in [
        PAGE,
        "app/[id]",
        "app/[id]/",
        "./app/[id]/../[id]/page.tsx",
        "app/[...slug]/page.tsx",
        "app/[[...slug]]",
        "app/[file]",
    ] {
        for args in [
            &["diff", first, last, "--", path][..],
            &["log", "--format=%H %s", "--", path],
            &["status", "--short", "--", path],
        ] {
            let ours = call(&pool, &fx, "wide", args).unwrap();
            assert!(!ours.is_empty(), "{args:?}");
            assert!(!ours.contains("app/i/"), "{args:?}: {ours}");
            assert_eq!(ours.trim_end(), literally(&wide, args), "{args:?}");
        }
        for args in [
            &["checkout", "--", path][..],
            &["checkout", first, "--", PAGE],
            &["checkout", last, "--", path, "app/[file]"],
        ] {
            let theirs = twin(&pool_dir, "native");
            literally(&theirs, args);
            call(&pool, &fx, "wide", args).unwrap();
            assert_eq!(state(&wide), state(&theirs), "{args:?}");
            let left = std::fs::read(wide.join("app/i/page.tsx")).unwrap();
            assert_eq!(left, b"edited\n", "{args:?}");
            ok(&wide, &["reset", "-q"]);
            edit();
        }
    }

    // A pattern is refused as before, beside a bracketed folder too, and nothing is written.
    let before = pool_entries(&pool_dir);
    for path in [
        "src/*.rs",
        "[a].rs",
        "app/[id]/*.tsx",
        "app/[i*]/page.tsx",
        "app/[i]?[d]",
        "app/[i][d]/page.tsx",
        "app/[id/page.tsx",
        "app/\\[id]/page.tsx",
    ] {
        for args in [
            &["diff", first, last, "--", path][..],
            &["log", "--", path],
            &["status", "--", path],
            &["checkout", "--", PAGE, path],
        ] {
            let (code, message) = call(&pool, &fx, "wide", args).unwrap_err();
            assert_eq!(code, 129, "{args:?}: {message}");
            let says = format!("git {}: glob pathspec '{path}'", args[0]);
            assert!(message.contains(&says), "{args:?}: {message}");
        }
    }
    assert_eq!(pool_entries(&pool_dir), before);
}

#[test]
fn checkout_restores_only_the_exact_name() {
    let fx = fixture();
    let pool_dir = fx.dir("literal");
    let wide = pool_dir.join("wide");
    std::fs::create_dir_all(&wide).unwrap();
    ok(&wide, &["init", "-q", "-b", "main"]);
    let paths = [
        "pages/[id].tsx",
        "pages/i.tsx",
        "pages/d.tsx",
        "a*b.txt",
        "a?b.txt",
        r"a\xb.txt",
        "axb.txt",
        "[id]-old/a",
        "[id]-old/sub/b",
        "i-old/a",
        "[id]-older/a",
    ];
    for path in paths {
        write(&wide.join(path), b"committed\n");
    }
    commit_all(&wide, "literal names", 1_700_000_000);
    let pool = Dir::new(&pool_dir);
    for path in [
        "pages/[id].tsx",
        "a*b.txt",
        "a?b.txt",
        r"a\xb.txt",
        "[id]-old",
        "./[id]-old/",
    ] {
        for args in [
            &["checkout", "--", path][..],
            &["checkout", "HEAD", "--", path],
            &["checkout", "HEAD", path],
        ] {
            for deleted in [false, true] {
                for file in paths {
                    write(&wide.join(file), b"staged\n");
                }
                ok(&wide, &["add", "-A"]);
                for file in paths {
                    write(&wide.join(file), b"edited\n");
                }
                if deleted {
                    let named = wide.join(path);
                    if named.is_dir() {
                        std::fs::remove_dir_all(named).unwrap();
                    } else {
                        std::fs::remove_file(named).unwrap();
                    }
                }
                let theirs = twin(&pool_dir, "native");
                ok(&theirs, &[&["--literal-pathspecs"], args].concat());
                call(&pool, &fx, "wide", args).unwrap();
                assert_eq!(state(&wide), state(&theirs), "{args:?}, deleted={deleted}");
            }
        }
    }
}

#[test]
fn checkout_requires_an_exact_name_in_the_selected_source_before_writing() {
    let fx = fixture();
    let pool_dir = fx.dir("unmatched");
    let wide = pool_dir.join("wide");
    write(&wide.join("src/lib.rs"), b"committed\n");
    ok(&wide, &["init", "-q", "-b", "main"]);
    commit_all(&wide, "source", 1_700_000_000);
    write(&wide.join("src/lib.rs"), b"edited\n");
    let pool = Dir::new(&pool_dir);
    let refuse = |args: &[&str], path: &str| {
        let before = pool_entries(&pool_dir);
        let error = call(&pool, &fx, "wide", args).unwrap_err();
        assert_eq!(pool_entries(&pool_dir), before, "{args:?}");
        assert_eq!(
            error,
            (
                129,
                format!(
                    "error: git checkout: glob pathspec '{path}' is not supported by this provider; name files and directories relative to the repository root"
                )
            )
        );
    };
    for path in ["src/*.rs", "src/*.rs/..", "*/..", "*/../src/lib.rs"] {
        refuse(&["checkout", "--", path], path);
        refuse(&["checkout", "--", "src/lib.rs", path], path);
        refuse(&["checkout", "HEAD", "--", "src/lib.rs", path], path);
    }
    // The literal name exists only in the index. HEAD must still refuse it.
    write(&wide.join("src/*.rs"), b"staged\n");
    ok(&wide, &["--literal-pathspecs", "add", "src/*.rs"]);
    write(&wide.join("src/*.rs"), b"edited\n");
    refuse(&["checkout", "HEAD", "--", "src/*.rs"], "src/*.rs");
    call(&pool, &fx, "wide", &["checkout", "--", "src/*.rs"]).unwrap();
    assert_eq!(std::fs::read(wide.join("src/*.rs")).unwrap(), b"staged\n");
    assert_eq!(std::fs::read(wide.join("src/lib.rs")).unwrap(), b"edited\n");
    // Now only HEAD has the name.
    commit_all(&wide, "literal star", 1_700_000_001);
    ok(&wide, &["--literal-pathspecs", "rm", "-q", "src/*.rs"]);
    refuse(&["checkout", "--", "src/*.rs"], "src/*.rs");
    call(&pool, &fx, "wide", &["checkout", "HEAD", "--", "src/*.rs"]).unwrap();
    assert_eq!(std::fs::read(wide.join("src/*.rs")).unwrap(), b"staged\n");
}

/// What a path-limited checkout refuses, it refuses whole, with the edited file it also names
/// left as it was: a path nothing matches, in native git's words, and work it can't bring back.
#[test]
fn a_refused_restore_changes_nothing() {
    let fx = wide();
    let pool_dir = wide_clone(&fx, "refused");
    let wide = pool_dir.join("wide");
    write(&wide.join("keep.txt"), b"edited\n");
    // Untracked work where a named file goes, and where its directory goes.
    std::fs::remove_file(wide.join("drop.txt")).unwrap();
    write(&wide.join("drop.txt/mine"), b"mine\n");
    std::fs::remove_dir_all(wide.join("docs")).unwrap();
    write(&wide.join("docs"), b"mine\n");
    write(&wide.join("add.txt"), b"mine\n");
    // A name the workspace cannot hold.
    let blob = ok(&wide, &["rev-parse", "HEAD:keep.txt"]);
    let entry = format!("100644 {blob}\t\"odd/caf\\351.txt\"\n");
    make_object(&wide, &["update-index", "--add", "--index-info"], &entry);
    let before = pool_entries(&pool_dir);
    let refused = |args: &[&str]| {
        let outcome = run(
            &Dir::new(&pool_dir),
            &fx,
            Some("wide"),
            FetchCommand::Checkout,
            args,
        );
        assert_eq!(pool_entries(&pool_dir), before, "{args:?}");
        failed(&outcome)
    };
    for args in [
        &["HEAD", "--", "keep.txt", "nope", "./nor/this"][..],
        &["--", "keep.txt", "nope", "./nor/this"],
        &["--", "keep.txt/"],
        &["--", "--", "keep.txt"],
        &["HEAD", "keep.txt", "--", "keep.txt"],
        &["--", "keep.txt", ""],
    ] {
        let (_, stderr, status) =
            native(&twin(&pool_dir, "native"), &[&["checkout"], args].concat());
        let theirs = String::from_utf8_lossy(&stderr).trim_end().to_owned();
        assert_eq!(
            refused(args),
            (u8::try_from(status).unwrap(), theirs),
            "{args:?}"
        );
    }
    let head = fx.head.as_str();
    for (args, status, says) in [
        (&["--"][..], 2, "git checkout -- FILE"),
        (&[], 2, "git checkout -- FILE"),
        // Native git restores it; this provider asks for the `--`.
        (&["keep.txt"], 1, "error: pathspec 'keep.txt' did not match"),
        (&["-f", "--", "keep.txt"], 129, "'-f' is not supported"),
        (
            &["--", "keep.txt", "*.txt"],
            129,
            "error: git checkout: glob",
        ),
        (
            &["--", "keep.txt", "drop.txt"],
            1,
            "untracked working tree files would be overwritten by checkout:\n\tdrop.txt\n",
        ),
        (
            &["HEAD", "--", "keep.txt", "docs"],
            1,
            "untracked working tree files would be overwritten by checkout:\n\tdocs\n",
        ),
        (
            &[head, "--", "keep.txt", "add.txt"],
            1,
            "untracked working tree files would be overwritten by checkout:\n\tadd.txt\n",
        ),
        (&["--", "keep.txt", "odd"], 128, "path is not UTF-8"),
    ] {
        let (got, message) = refused(args);
        assert_eq!(got, status, "{args:?}: {message}");
        assert!(message.contains(says), "{args:?}: {message}");
    }
}

/// Another writer's change to a named file after the checkout read it refuses the call, though
/// the file was already edited when it was read, or missing.
#[test]
fn an_edit_during_a_restore_is_kept() {
    let fx = wide();
    let pool_dir = wide_clone(&fx, "raced");
    let wide = pool_dir.join("wide");
    for (missing, why) in [(false, Refusal::Changed), (true, Refusal::AlreadyExists)] {
        write(&wide.join("keep.txt"), b"edited, and longer\n");
        write(&wide.join("drop.txt"), b"edited\n");
        if missing {
            std::fs::remove_file(wide.join("keep.txt")).unwrap();
        }
        let mut expected = pool_entries(&pool_dir);
        let pool = Dir::hooked(
            &pool_dir,
            once_at("usage", "", |writer| {
                writer.put("wide/keep.txt", b"theirs\n");
            }),
        );
        assert_eq!(
            conflict(
                &pool,
                &fx,
                Some("wide"),
                FetchCommand::Checkout,
                &["--", "."]
            ),
            ("/wide/keep.txt".to_owned(), why)
        );
        expected.insert("wide/keep.txt".to_owned(), Some(b"theirs\n".to_vec()));
        assert_eq!(pool_entries(&pool_dir), expected);
    }
}

/// Two edited files of 800 come back within the broker's default calls, and only they and the
/// index are written. A submodule among them is left alone, with the work in it.
#[test]
fn a_restore_of_a_directory_writes_only_what_was_edited() {
    let tmp = TempDir::new("many");
    let app = tmp.0.join("app");
    std::fs::create_dir_all(&app).unwrap();
    ok(&app, &["init", "-q", "-b", "main"]);
    for n in 0..800 {
        let text = format!("// file {n}\n").repeat(n % 40 + 1);
        write(
            &app.join(format!("src/d{}/f{n}.rs", n % 20)),
            text.as_bytes(),
        );
    }
    let first = commit_all(&app, "many", 1_700_000_000);
    let sub = format!("160000,{first},src/sub");
    ok(&app, &["update-index", "--add", "--cacheinfo", &sub]);
    let ident = ["-c", "user.name=A", "-c", "user.email=a@example.com"];
    ok(&app, &[&ident[..], &["commit", "-q", "-m", "sub"]].concat());
    ok(&app, &["repack", "-adq"]);
    write(&app.join("src/sub/work.txt"), b"mine\n");
    let clean = state(&app);
    let edited = ["src/d3/f3.rs", "src/d7/f47.rs"];
    for args in [["HEAD", "--", "src/"], ["HEAD", "--", "."]] {
        write(&app.join(edited[0]), b"edited\n");
        let text = std::fs::read_to_string(app.join(edited[1])).unwrap();
        write(
            &app.join(edited[1]),
            text.replace("file", "FILE").as_bytes(),
        );
        let (pool, log) = recording(&tmp.0);
        let outcome = start(
            &pool,
            "http://127.0.0.1:1",
            Some("app"),
            FetchCommand::Checkout,
            &args,
        );
        let out = succeeded(&outcome);
        let ended = pool.finish(true).unwrap();
        assert!(out.starts_with("Updated 2 files "), "{out}");
        println!(
            "{} workspace calls, {} bytes read",
            ended.operations, ended.read_bytes
        );
        assert!(ended.operations < 4_096, "{}", ended.operations);
        let wrote =
            [edited[0], edited[1], ".git/index"].map(|path| ("write", format!("app/{path}")));
        assert_eq!(queued(&log), BTreeSet::from(wrote));
        assert_eq!(state(&app), clean);
    }
}

/// `status` in `pool_dir/dir` prints what native git prints in a copy of the pool, and exits as
/// it does. The copy is native git's to write its index in.
#[track_caller]
fn same_status(pool_dir: &Path, dir: &str, args: &[&str]) -> String {
    let theirs = pool_dir.with_extension("status");
    let _ = std::fs::remove_dir_all(&theirs);
    std::fs::create_dir_all(&theirs).unwrap();
    for (path, bytes) in pool_entries(pool_dir) {
        match bytes {
            Some(bytes) => write(&theirs.join(path), &bytes),
            None => std::fs::create_dir_all(theirs.join(path)).unwrap(),
        }
    }
    let words = [&["status"], args].concat();
    let (stdout, stderr, status) = native(&theirs.join(dir), &words);
    // Granted read-only, so a write would fail the call.
    let got = git(&dekopon_git_provider::Dir::new(pool_dir), Some(dir), &words);
    let said = got.error.as_ref().map_or(0, |error| error.status());
    assert_eq!(
        (
            i32::from(said),
            String::from_utf8_lossy(&got.stdout).into_owned()
        ),
        (status, String::from_utf8_lossy(&stdout).into_owned()),
        "{dir}: {words:?}: {:?}, native {}",
        got.error,
        String::from_utf8_lossy(&stderr)
    );
    String::from_utf8(got.stdout).unwrap()
}

/// Checkouts of every kind the provider makes, each with whether its `HEAD` is on a branch.
fn checkouts(fx: &Fixture) -> (PathBuf, Vec<(&'static str, bool)>) {
    let pool_dir = fx.dir("pool");
    let pool = Dir::new(&pool_dir);
    let run = |dir: Option<&str>, command, args: &[&str]| {
        succeeded(&run(&pool, fx, dir, command, args));
    };
    run(None, FetchCommand::Clone, &["acme/app", "branch"]);
    let tagged = ["--branch", "v1", "acme/app", "tag"];
    run(None, FetchCommand::Clone, &tagged);
    run(None, FetchCommand::Clone, &["acme/app", "commit"]);
    let fetch = ["origin", &fx.head];
    run(Some("commit"), FetchCommand::Fetch, &fetch);
    run(Some("commit"), FetchCommand::Checkout, &[&fx.head]);
    run(
        None,
        FetchCommand::Clone,
        &["--bare", "acme/app", "app.git"],
    );
    let add = |path| ["add", path, "main"];
    run(Some("app.git"), FetchCommand::Worktree, &add("../tree"));
    run(Some("app.git"), FetchCommand::Worktree, &add("../on-main"));
    run(Some("on-main"), FetchCommand::Checkout, &["main"]);
    let kinds = vec![
        ("branch", true),
        ("tag", false),
        ("commit", false),
        ("tree", false),
        ("on-main", true),
    ];
    (pool_dir, kinds)
}

#[test]
fn status_says_what_native_git_says_of_every_kind_of_checkout() {
    let fx = named_fixture();
    let (pool_dir, kinds) = checkouts(&fx);
    for (dir, on_branch) in kinds {
        let at = pool_dir.join(dir);
        let same = |args: &[&str]| same_status(&pool_dir, dir, args);
        let both = |lines: &str| {
            let long = same(&[]);
            for flag in ["--short", "-s", "--porcelain", "--porcelain=v1"] {
                assert_eq!(same(&[flag]), lines, "{dir}");
            }
            long
        };
        let first = if on_branch {
            "On branch main\n"
        } else {
            "Not currently on any branch.\n"
        };
        assert_eq!(
            both(""),
            format!("{first}nothing to commit, working tree clean\n")
        );
        write(&at.join("mine.txt"), b"mine\n");
        write(&at.join("new/deep/file.txt"), b"mine\n");
        std::fs::create_dir_all(at.join("empty/still")).unwrap();
        both("?? mine.txt\n?? new/\n");
        // One edit of another size, one of the same size, and one that empties the file.
        write(&at.join("README.md"), b"edited, and longer\n");
        write(&at.join("scripts/run.sh"), b"#!/bin/sh\necho RUN\n");
        write(&at.join("link"), b"");
        both(" M README.md\n M link\n M scripts/run.sh\n?? mine.txt\n?? new/\n");
        std::fs::remove_file(at.join("data/bin")).unwrap();
        std::fs::remove_dir_all(at.join("src/lib")).unwrap();
        ok(&at, &["add", "README.md", "mine.txt"]);
        ok(&at, &["rm", "-q", "--cached", "data/big.txt"]);
        write(&at.join("README.md"), b"edited again\n");
        let long = both(
            "MM README.md\nD  data/big.txt\n D data/bin\n M link\nA  mine.txt\n M scripts/run.sh\n D src/lib/deep/mod.rs\n?? data/big.txt\n?? new/\n",
        );
        for line in [
            "Changes to be committed:",
            "\tnew file:   mine.txt",
            "\tdeleted:    src/lib/deep/mod.rs",
            "git add/rm <file>",
            "Untracked files:",
        ] {
            assert!(long.contains(line), "{line}: {long}");
        }
    }
}

/// What isn't an ordinary edit: names git quotes, files and directories in each other's place,
/// submodules, repositories inside the checkout, and an index that never saw a checkout.
#[test]
fn status_of_the_odd_cases_matches_native_git() {
    let fx = fixture();
    let pool_dir = fx.dir("pool");
    let pool = Dir::new(&pool_dir);
    let clone = |args: &[&str]| succeeded(&run(&pool, &fx, None, FetchCommand::Clone, args));
    clone(&["acme/app", "app"]);
    let at = pool_dir.join("app");
    let same = |args: &[&str]| same_status(&pool_dir, "app", args);
    let both = |args: &[&str]| {
        same(args);
        same(&[&["--short"], args].concat())
    };
    for name in ["a b", "caf\u{e9}", "quote\"d", "tab\tname", "a b\u{e9}"] {
        write(&at.join(name), b"x\n");
        write(&at.join(format!("staged {name}")), b"x\n");
        ok(&at, &["add", &format!("staged {name}")]);
        write(&at.join(format!("{name} dir/x")), b"x\n");
    }
    let lines = both(&[]);
    for line in ["?? \"a b\"\n", "?? \"a b dir/\"\n", "A  \"staged a b\"\n"] {
        assert!(lines.contains(line), "{line}: {lines}");
    }
    ok(&at, &["reset", "-q", "--hard"]);
    ok(&at, &["clean", "-qfd"]);

    // A directory where a file was, and a file where a directory was.
    std::fs::remove_file(at.join("gone.txt")).unwrap();
    write(&at.join("gone.txt/inner"), b"x\n");
    std::fs::remove_dir_all(at.join("gone")).unwrap();
    write(&at.join("gone"), b"x\n");
    // Submodules: one absent, one with work in it, one with a file in its place.
    let commit = fx.base.as_str();
    for path in ["sub/absent", "sub/work", "sub/file"] {
        let entry = format!("160000,{commit},{path}");
        ok(&at, &["update-index", "--add", "--cacheinfo", &entry]);
    }
    write(&at.join("sub/work/mine"), b"x\n");
    write(&at.join("sub/file"), b"x\n");
    // Staged with no change to the file: another mode, another type, a size of zero.
    ok(&at, &["update-index", "--chmod=+x", "src/main.rs"]);
    let blob = ok(&at, &["rev-parse", "HEAD:README.md"]);
    for entry in [
        format!("120000,{blob},README.md"),
        format!("100644,{blob},copy.md"),
    ] {
        ok(&at, &["update-index", "--add", "--cacheinfo", &entry]);
    }
    std::fs::copy(at.join("README.md"), at.join("copy.md")).unwrap();
    // Other repositories: clones, a working tree, and a directory that only looks like one.
    clone(&["acme/app", "app/nested/clone"]);
    clone(&["--bare", "acme/app", "app/bare.git"]);
    let add = ["add", "wt", "HEAD"];
    succeeded(&run(&pool, &fx, Some("app"), FetchCommand::Worktree, &add));
    std::fs::create_dir_all(at.join("hollow/.git")).unwrap();
    let lines = both(&[]);
    for line in [
        " D gone.txt\n",
        " D gone/only.txt\n",
        "?? gone\n",
        "AD sub/absent\n",
        "A  sub/work\n",
        "AT sub/file\n",
        "T  README.md\n",
        "M  src/main.rs\n",
        "A  copy.md\n",
        "?? nested/\n",
        "?? bare.git/\n",
        "?? wt/\n",
    ] {
        assert!(lines.contains(line), "{line}: {lines}");
    }
    assert!(
        !lines.contains("hollow") && !lines.contains("inner"),
        "{lines}"
    );
    write(&at.join("new/deep/er/file"), b"x\n");
    write(&at.join("new/other"), b"x\n");
    for paths in [
        &["README.md"][..],
        &["src"],
        &["src/"],
        &["./src/../data/", "copy.md"],
        &["--", "."],
        &["--", "never"],
        &["--", "README.md/"],
        &["--", "new"],
        &["--", "new/"],
        &["--", "new/deep"],
        &["--", "new/deep/er/file", "gone"],
        &["--", "new/deep/never"],
        &["--", "gone.txt"],
        &["--", "gone.txt/inner"],
        &["--", "sub"],
        &["--", "sub/work/mine"],
        &["--", "nested/clone"],
        &["--", "nested/clone/README.md"],
        &["--", "bare.git/HEAD"],
        &["--", ""],
        &["--", "/etc"],
        &["--", "../x"],
    ] {
        both(paths);
    }
    // `--no-checkout` leaves no index: every file is staged as deleted, as native git has it.
    let add = ["add", "--no-checkout", "../later", "HEAD"];
    succeeded(&run(&pool, &fx, Some("app"), FetchCommand::Worktree, &add));
    same_status(&pool_dir, "later", &[]);
    let lines = same_status(&pool_dir, "later", &["--short"]);
    assert!(lines.contains("D  README.md\n"), "{lines}");
    // A branch with no commit yet.
    ok(&pool_dir, &["init", "-q", "-b", "main", "unborn"]);
    for files in [&[][..], &["untracked"], &["staged"]] {
        for file in files {
            write(&pool_dir.join("unborn").join(file), b"x\n");
            if *file == "staged" {
                ok(&pool_dir.join("unborn"), &["add", file]);
            }
        }
        same_status(&pool_dir, "unborn", &[]);
        same_status(&pool_dir, "unborn", &["-s"]);
    }
}

#[test]
fn status_refuses_a_bare_repository_and_names_what_it_takes() {
    let fx = fixture();
    let pool_dir = fx.dir("pool");
    let pool = Dir::new(&pool_dir);
    for args in [&["--bare", "acme/app", "app.git"][..], &["acme/app", "app"]] {
        succeeded(&run(&pool, &fx, None, FetchCommand::Clone, args));
    }
    let status = |dir: &str, args: &[&str]| {
        let words = [&["status"], args].concat();
        let got = git(
            &dekopon_git_provider::Dir::new(&pool_dir),
            Some(dir),
            &words,
        );
        assert!(got.stdout.is_empty());
        let error = got.error.expect("refused");
        (i32::from(error.status()), format!("{error}\n"))
    };
    for dir in ["app.git", "app/.git"] {
        for args in [&[][..], &["--short"], &["--bogus"]] {
            let (_, stderr, code) = native(&pool_dir.join(dir), &[&["status"], args].concat());
            let native = (code, String::from_utf8(stderr).unwrap());
            assert_eq!(status(dir, args), native, "{dir}: {args:?}");
            assert_eq!(
                native.1,
                "fatal: this operation must be run in a work tree\n"
            );
        }
    }
    for option in ["-b", "-sb", "-uall", "-z", "--ignored", "--porcelain=v2"] {
        assert_eq!(
            status("app", &[option]),
            (
                129,
                format!(
                    "error: git status: '{option}' is not supported by this provider; it takes --short, -s or --porcelain, and paths, as in git status --short -- src/\n"
                )
            )
        );
    }
    let (code, message) = status("app", &["--", "*.rs"]);
    assert_eq!(code, 129);
    assert!(message.contains("git status: glob"), "{message}");
}

#[test]
fn status_reads_a_large_checkout_or_part_of_it() {
    let tmp = TempDir::new("large");
    let app = tmp.0.join("app");
    std::fs::create_dir_all(&app).unwrap();
    ok(&app, &["init", "-q", "-b", "main"]);
    for n in 0..1_500 {
        let text = format!("// file {n}\n").repeat(1_000);
        write(
            &app.join(format!("src/d{}/f{n}.rs", n % 20)),
            text.as_bytes(),
        );
    }
    commit_all(&app, "many", 1_700_000_000);
    ok(&app, &["repack", "-adq"]);
    write(&app.join("src/d7/f47.rs"), b"edited\n");
    let pool = dekopon_git_provider::Dir::new(&tmp.0);
    let status = |args: &[&str]| git(&pool, Some("app"), &[&["status", "-s"], args].concat());
    let got = status(&[]);
    assert!(got.error.is_none(), "{:?}", got.error);
    assert_eq!(got.stdout, b" M src/d7/f47.rs\n");
    let part = status(&["--", "src/d0"]);
    assert!(part.error.is_none(), "{:?}", part.error);
    assert!(part.stdout.is_empty());
}

/// `-C /repo` is `-C repo`, for a read and for a fetch, typed as `git.read` and `git.fetch` take
/// it. The command line's own half is in `tests/broker.rs`.
#[test]
fn a_leading_slash_reads_and_fetches_the_same_repository() {
    let fx = fixture();
    let clone = |name: &str| {
        let pool_dir = fx.dir(name);
        let args = ["acme/app", "app"];
        let pool = Dir::new(&pool_dir);
        succeeded(&run(&pool, &fx, None, FetchCommand::Clone, &args));
        write(&pool_dir.join("app/README.md"), b"edited\n");
        pool_dir
    };
    let (plain, rooted) = (clone("plain"), clone("rooted"));
    let fetch = |pool_dir: &Path, dir| {
        let args = ["origin", &fx.head];
        let pool = Dir::new(pool_dir);
        succeeded(&run(&pool, &fx, Some(dir), FetchCommand::Fetch, &args))
    };
    assert_eq!(fetch(&rooted, "/app"), fetch(&plain, "app"));
    let after = refs(&rooted.join("app"));
    assert!(after.contains(&fx.head), "{after}");
    assert_eq!(after, refs(&plain.join("app")));
    for args in [&["status"][..], &["log"], &["rev-parse", "HEAD"]] {
        let [plain, rooted] = [(&plain, "app"), (&rooted, "/app")]
            .map(|(pool_dir, dir)| git(&Dir::new(pool_dir), Some(dir), args));
        assert!(plain.error.is_none() && rooted.error.is_none(), "{args:?}");
        assert!(!plain.stdout.is_empty());
        assert_eq!(plain.stdout, rooted.stdout, "{args:?}");
    }
}

/// Through the built component, under a read-only grant and the host's default fuel and memory:
/// `status` of a tree with a file larger than the memory the guest may have,
/// and `diff --check`, which fails and still prints what it found.
#[test]
fn the_component_prints_status_and_what_check_finds() {
    let tmp = TempDir::new("component");
    let app = tmp.0.join("app");
    std::fs::create_dir_all(&app).unwrap();
    ok(&app, &["init", "-q", "-b", "main"]);
    for n in 0..300 {
        let text = format!("// file {n}\n").repeat(1_400);
        write(&app.join(format!("src/f{n}.rs")), text.as_bytes());
    }
    write(&app.join("large"), &b"0123456789abcde\n".repeat(9 << 19));
    commit_all(&app, "many", 1_700_000_000);
    write(&app.join("src/f7.rs"), b"fine\nnot \n");
    ok(&app, &["add", "src/f7.rs"]);
    write(&app.join("src/f8.rs"), b"edited\n");
    let read = |command: &str, args: &[&str]| {
        let input = serde_json::json!({"repository": "/app", "command": command, "args": args});
        component_read(&Dir::new(&tmp.0), input)
    };
    assert_eq!(
        read("status", &["--short"]),
        (b"M  src/f7.rs\n M src/f8.rs\n".to_vec(), String::new(), 0)
    );
    commit_all(&app, "blank", 1_700_000_001);
    assert_eq!(
        read("diff", &["--check", "HEAD~1", "HEAD"]),
        (
            b"src/f7.rs:2: trailing whitespace.\n+not \n".to_vec(),
            "git diff --check: the added lines have whitespace errors or conflict markers\n"
                .to_owned(),
            2
        )
    );
}
