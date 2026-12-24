//! `git.fetch` natively: protocol-v2 fetches through the `dekopon:http/client` shape into a
//! workspace-shaped pool, against `git http-backend` on loopback, each compared with native git
//! fetching the same wants from the same server.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use dekopon_git_provider::{
    Dir, FetchCommand, FetchInput, FetchOutcome, Loopback, Pool, Quota, git, run_fetch,
};
use dekopon_provider_sdk::provider::endpoint::Base;
use dekopon_provider_sdk::provider::workspace::{
    EntryStat, Failure, Listing, PoolUsage, QuotaLimit, QuotaRefusal, StorageError,
};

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

/// The broker's side of a call's end: what the call committed is published when it exits 0,
/// and dropped when it fails.
trait Ends: Pool {
    fn finish(&self, succeeded: bool);
}

impl Ends for Dir {
    fn finish(&self, succeeded: bool) {
        Self::finish(self, succeeded).expect("the committed files publish");
    }
}

fn run(
    pool: &impl Ends,
    fx: &Fixture,
    dir: Option<&str>,
    command: FetchCommand,
    args: &[&str],
) -> FetchOutcome {
    let base = Base::parse(&fx.origin()).unwrap();
    let outcome = run_fetch(
        pool,
        &Loopback::new(),
        &base,
        &FetchInput {
            repository: dir.map(str::to_owned),
            command,
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        },
    );
    pool.finish(outcome.error.is_none());
    outcome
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
        String::from_utf8(got.stdout).unwrap()
    };
    let before = show();
    assert!(!before.contains("diff --git"), "{before}");
    let (_, command) = before.split_once("Run git fetch ").unwrap();
    let (command, _) = command.split_once(',').unwrap();
    let words: Vec<&str> = command.split(' ').collect();
    succeeded(&run(
        &pool,
        &fx,
        Some("app.git"),
        FetchCommand::Fetch,
        &words,
    ));
    let theirs = fx.tmp.0.join("srv/acme/app.git");
    let origin = String::from_utf8(native(&theirs, &["show", &fx.head]).0).unwrap();
    assert!(origin.contains("diff --git"));
    assert_eq!(show(), origin);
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
        vec!["diff".to_owned(), format!("{}...{}", fx.base, fx.head)],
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

    let racing = Racing::new(Dir::new(&pool_dir), 6, false);
    let (_, message) = failed(&run(
        &racing,
        &fx,
        Some("app.git"),
        FetchCommand::Worktree,
        &["add", "../head", &fx.head],
    ));
    assert!(message.contains("pool-bytes"), "{message}");
    assert!(!message.contains("left as it is"), "{message}");
    assert_eq!(files(&pool_dir, &[]), after_fetch, "{message}");
    for left in ["head", "head.incomplete", "app.git/worktrees/head"] {
        assert!(!pool_dir.join(left).exists(), "{left}: {message}");
    }
}

/// A pool where another writer takes the room after a number of writes, and, when
/// `stuck_removes`, where nothing can be removed after that, as when a budget runs out.
/// `meddle` runs once, as the call creates its first directory: another writer at work.
/// `refuse_rename` refuses every rename and every write and removal after it, as when the
/// calls budget runs out at the rename that would publish a clone or worktree. `renamed` runs
/// once, after the first rename: another writer at work in what the call just placed.
struct Racing {
    dir: Dir,
    left: std::cell::Cell<u32>,
    stuck_removes: bool,
    refuse_rename: bool,
    meddle: std::cell::RefCell<Option<Box<dyn FnOnce()>>>,
    renamed: std::cell::RefCell<Option<Box<dyn FnOnce()>>>,
}

impl Racing {
    fn new(dir: Dir, writes: u32, stuck_removes: bool) -> Self {
        Self {
            dir,
            left: std::cell::Cell::new(writes),
            stuck_removes,
            refuse_rename: false,
            meddle: std::cell::RefCell::new(None),
            renamed: std::cell::RefCell::new(None),
        }
    }

    fn meddling_after_rename(dir: Dir, writes: u32, meddle: impl FnOnce() + 'static) -> Self {
        let racing = Self::new(dir, writes, false);
        *racing.renamed.borrow_mut() = Some(Box::new(meddle));
        racing
    }

    fn out_of_calls_at_rename(dir: Dir) -> Self {
        Self {
            refuse_rename: true,
            ..Self::new(dir, u32::MAX, true)
        }
    }

    fn meddling(dir: Dir, writes: u32, meddle: impl FnOnce() + 'static) -> Self {
        let racing = Self::new(dir, writes, false);
        *racing.meddle.borrow_mut() = Some(Box::new(meddle));
        racing
    }
}

impl Pool for Racing {
    type File = <Dir as Pool>::File;
    type Staged = <Dir as Pool>::Staged;
    fn open(&self, path: &str) -> Result<Self::File, StorageError> {
        self.dir.open(path)
    }
    fn size(&self, file: &Self::File) -> Result<u64, StorageError> {
        self.dir.size(file)
    }
    fn read_at(&self, file: &Self::File, offset: u64, max: u32) -> Result<Vec<u8>, StorageError> {
        self.dir.read_at(file, offset, max)
    }
    fn stat(&self, path: &str) -> Result<Option<EntryStat>, StorageError> {
        self.dir.stat(path)
    }
    fn list(&self, dir: &str, cursor: Option<&str>) -> Result<Listing, StorageError> {
        self.dir.list(dir, cursor)
    }
    fn stage(&self, path: &str) -> Result<Self::Staged, StorageError> {
        self.dir.stage(path)
    }
    fn write_at(
        &self,
        staged: &Self::Staged,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), StorageError> {
        if self.left.get() == 0 {
            return Err(StorageError {
                path: "elsewhere".to_owned(),
                failure: Failure::QuotaExceeded(QuotaRefusal {
                    limit: QuotaLimit::PoolBytes,
                    used: 1,
                    cap: 1,
                    requested: bytes.len() as u64,
                }),
            });
        }
        self.left.set(self.left.get() - 1);
        self.dir.write_at(staged, offset, bytes)
    }
    fn publish(&self, staged: Self::Staged) -> Result<(), StorageError> {
        self.dir.publish(staged)
    }
    fn commit(&self, staged: Self::Staged) -> Result<(), StorageError> {
        self.dir.commit(staged)
    }
    fn discard(&self, staged: Self::Staged) {
        self.dir.discard(staged);
    }
    fn create_directory(&self, path: &str) -> Result<(), StorageError> {
        let meddle = self.meddle.borrow_mut().take();
        if let Some(meddle) = meddle {
            meddle();
        }
        self.dir.create_directory(path)
    }
    fn remove(&self, path: &str) -> Result<(), StorageError> {
        if self.stuck_removes && self.left.get() == 0 {
            return Err(StorageError {
                path: path.to_owned(),
                failure: Failure::Io,
            });
        }
        self.dir.remove(path)
    }
    fn rename(&self, from: &str, to: &str) -> Result<(), StorageError> {
        if self.refuse_rename {
            self.left.set(0);
            return Err(StorageError {
                path: to.to_owned(),
                failure: Failure::Io,
            });
        }
        self.dir.rename(from, to)?;
        let renamed = self.renamed.borrow_mut().take();
        if let Some(renamed) = renamed {
            renamed();
        }
        Ok(())
    }
    fn usage(&self) -> PoolUsage {
        self.dir.usage()
    }
}

impl Ends for Racing {
    fn finish(&self, succeeded: bool) {
        Ends::finish(&self.dir, succeeded);
    }
}

/// A calls budget that runs out leaves what the README says. At the rename, `DIR.incomplete`
/// holds the git directory and the tree's directories, no files and no index, and DIR is as it
/// was, absent or an empty directory; the next attempt builds beside the leftover. After the
/// rename, DIR holds the git directory and no files or index: no committed file is published,
/// as the call fails.
#[test]
fn a_calls_budget_run_out_leaves_what_the_readme_says() {
    let fx = fixture();
    for empty_dir in [false, true] {
        let pool_dir = fx.dir(&format!("out-of-calls-at-rename-{empty_dir}"));
        if empty_dir {
            std::fs::create_dir(pool_dir.join("app")).unwrap();
        }
        let (status, message) = failed(&run(
            &Racing::out_of_calls_at_rename(Dir::new(&pool_dir)),
            &fx,
            None,
            FetchCommand::Clone,
            &["acme/app", "app"],
        ));
        assert_eq!(status, 128, "{message}");
        assert!(
            message.contains("'app.incomplete' holds part of it and was left as it is"),
            "{message}"
        );
        let app = pool_dir.join("app");
        if empty_dir {
            assert_eq!(std::fs::read_dir(&app).unwrap().count(), 0, "{message}");
        } else {
            assert!(!app.exists(), "{message}");
        }
        let staging = pool_dir.join("app.incomplete");
        assert!(staging.join(".git/HEAD").exists(), "{message}");
        assert!(staging.join("src/lib/deep").is_dir(), "{message}");
        assert!(!staging.join(".git/index").exists(), "{message}");
        assert!(files(&staging, &[".git"]).is_empty(), "{message}");

        succeeded(&run(
            &Dir::new(&pool_dir),
            &fx,
            None,
            FetchCommand::Clone,
            &["acme/app", "app"],
        ));
        assert!(app.join(".git/index").exists());
        assert!(staging.exists());
        assert!(!pool_dir.join("app.incomplete-1").exists());
    }

    let pool_dir = fx.dir("out-of-calls-after-rename");
    let (status, message) = failed(&run(
        &Racing::new(Dir::new(&pool_dir), 12, true),
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/app", "app"],
    ));
    assert_eq!(status, 128, "{message}");
    assert!(
        message.contains("'app' holds part of it and was left as it is"),
        "{message}"
    );
    let app = pool_dir.join("app");
    assert!(app.join(".git/HEAD").exists(), "{message}");
    assert!(!app.join(".git/index").exists(), "{message}");
    assert!(files(&app, &[".git"]).is_empty(), "{message}");
    assert!(!pool_dir.join("app.incomplete").exists(), "{message}");

    let pool_dir = fx.dir("out-of-calls-worktree");
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        None,
        FetchCommand::Clone,
        &["--bare", "acme/app", "app.git"],
    ));
    let (status, message) = failed(&run(
        &Racing::out_of_calls_at_rename(Dir::new(&pool_dir)),
        &fx,
        Some("app.git"),
        FetchCommand::Worktree,
        &["add", "../base", &fx.base],
    ));
    assert_eq!(status, 128, "{message}");
    assert!(!pool_dir.join("base").exists(), "{message}");
    assert!(pool_dir.join("app.git/worktrees/base/HEAD").exists());
    assert!(!pool_dir.join("app.git/worktrees/base/index").exists());
    let staging = pool_dir.join("base.incomplete");
    assert!(staging.join(".git").is_file(), "{message}");
    assert!(files(&staging, &[".git"]).is_empty(), "{message}");
}

/// A bytes budget that runs out after the rename: what the call put at DIR is removed, and DIR
/// is as it was; or, when nothing can be removed any more, the error says what is left there.
/// Either way no committed file is published, and `DIR.incomplete` is gone.
#[test]
fn a_clone_refused_part_way_removes_what_it_made_or_says_what_is_left() {
    let fx = fixture();
    for (stuck_removes, empty_dir) in [(false, false), (false, true), (true, false)] {
        let pool_dir = fx.dir(&format!("refused-{stuck_removes}-{empty_dir}"));
        if empty_dir {
            std::fs::create_dir(pool_dir.join("app")).unwrap();
        }
        let racing = Racing::new(Dir::new(&pool_dir), 12, stuck_removes);
        let (status, message) = failed(&run(
            &racing,
            &fx,
            None,
            FetchCommand::Clone,
            &["acme/app", "app"],
        ));
        assert_eq!(status, 128, "{message}");
        assert!(message.contains("pool-bytes"), "{message}");
        assert!(!pool_dir.join("app.incomplete").exists(), "{message}");
        let app = pool_dir.join("app");
        if stuck_removes {
            assert!(
                message.contains("'app' holds part of it and was left as it is"),
                "{message}"
            );
            assert!(app.join(".git").exists(), "{message}");
            assert!(files(&app, &[".git"]).is_empty(), "{message}");
        } else if empty_dir {
            assert!(!message.contains("was left"), "{message}");
            assert_eq!(std::fs::read_dir(&app).unwrap().count(), 0, "{message}");
        } else {
            assert!(!message.contains("was left"), "{message}");
            assert!(!app.exists(), "{message}");
        }
    }
}

/// Another writer puts a file at the destination after the call checked it was empty. The
/// clone or worktree is built beside it and refused at the one rename that would place it;
/// a refusal before the rename removes only what the call made. The other writer's file is
/// never touched.
#[test]
fn another_writer_at_the_destination_keeps_its_files() {
    let fx = fixture();
    for (writes, theirs) in [(u32::MAX, "app/README.md"), (3, "app/notes.txt")] {
        let pool_dir = fx.dir(&format!("meddled-{writes}"));
        std::fs::create_dir_all(pool_dir.join("app")).unwrap();
        let file = pool_dir.join(theirs);
        let racing = Racing::meddling(Dir::new(&pool_dir), writes, move || {
            std::fs::write(file, b"theirs\n").unwrap();
        });
        let (status, message) = failed(&run(
            &racing,
            &fx,
            None,
            FetchCommand::Clone,
            &["acme/app", "app"],
        ));
        assert_eq!(status, 128, "{message}");
        if writes == u32::MAX {
            assert!(
                message.contains(
                    "destination path 'app' already exists and is not an empty directory"
                ),
                "{message}"
            );
        } else {
            assert!(message.contains("pool-bytes"), "{message}");
        }
        assert_eq!(
            files(&pool_dir, &[]),
            BTreeMap::from([(theirs.to_owned(), b"theirs\n".to_vec())]),
            "{message}"
        );
        assert!(!pool_dir.join("app.incomplete").exists(), "{message}");
    }

    let pool_dir = fx.dir("meddled-worktree");
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        None,
        FetchCommand::Clone,
        &["--bare", "acme/app", "app.git"],
    ));
    let before = files(&pool_dir, &[]);
    let theirs = pool_dir.join("base/notes.txt");
    let racing = Racing::meddling(Dir::new(&pool_dir), u32::MAX, move || {
        write(&theirs, b"theirs\n");
    });
    let (_, message) = failed(&run(
        &racing,
        &fx,
        Some("app.git"),
        FetchCommand::Worktree,
        &["add", "../base", &fx.base],
    ));
    assert!(message.contains("'../base' already exists"), "{message}");
    let mut expected = before;
    expected.insert("base/notes.txt".to_owned(), b"theirs\n".to_vec());
    assert_eq!(files(&pool_dir, &[]), expected, "{message}");
    for left in ["base.incomplete", "app.git/worktrees/base"] {
        assert!(!pool_dir.join(left).exists(), "{left}: {message}");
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

/// After a clone or `worktree add` renames its build into DIR, another writer puts a file at
/// DIR's top level and one in `src/`, a directory the call made; then the call fails on the
/// pool's quota. Its cleanup removes exactly what it placed: both files keep their bytes, with
/// DIR and `src/` on the way to them, nothing else of the call's is left, and the error says DIR
/// was left with entries the call did not place.
#[test]
fn a_failed_call_after_its_rename_removes_only_what_it_placed() {
    let fx = fixture();
    let theirs = |pool_dir: &Path, dir: &str| {
        let (top, inner) = (
            pool_dir.join(dir).join("theirs.txt"),
            pool_dir.join(dir).join("src/theirs.txt"),
        );
        move || {
            std::fs::write(top, b"theirs at the top\n").unwrap();
            std::fs::write(inner, b"theirs inside\n").unwrap();
        }
    };
    let expect = |before: &BTreeMap<String, Option<Vec<u8>>>, dir: &str| {
        let mut expected = before.clone();
        expected.insert(dir.to_owned(), None);
        expected.insert(
            format!("{dir}/theirs.txt"),
            Some(b"theirs at the top\n".to_vec()),
        );
        expected.insert(format!("{dir}/src"), None);
        expected.insert(
            format!("{dir}/src/theirs.txt"),
            Some(b"theirs inside\n".to_vec()),
        );
        expected
    };

    for empty_dir in [false, true] {
        let pool_dir = fx.dir(&format!("placed-{empty_dir}"));
        if empty_dir {
            std::fs::create_dir(pool_dir.join("app")).unwrap();
        }
        let before = pool_entries(&pool_dir);
        let racing =
            Racing::meddling_after_rename(Dir::new(&pool_dir), 12, theirs(&pool_dir, "app"));
        let (status, message) = failed(&run(
            &racing,
            &fx,
            None,
            FetchCommand::Clone,
            &["acme/app", "app"],
        ));
        assert_eq!(status, 128, "{message}");
        assert!(message.contains("pool-bytes"), "{message}");
        assert!(
            message.contains("'app' was left with entries this call did not place"),
            "{message}"
        );
        assert_eq!(pool_entries(&pool_dir), expect(&before, "app"), "{message}");
    }

    // A worktree added before makes `worktrees/`, which a failed `worktree add` keeps, as git does.
    let pool_dir = fx.dir("placed-worktree");
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        None,
        FetchCommand::Clone,
        &["--bare", "acme/app", "app.git"],
    ));
    succeeded(&run(
        &Dir::new(&pool_dir),
        &fx,
        Some("app.git"),
        FetchCommand::Worktree,
        &["add", "../first", &fx.base],
    ));
    let before = pool_entries(&pool_dir);
    let racing = Racing::meddling_after_rename(Dir::new(&pool_dir), 5, theirs(&pool_dir, "base"));
    let (status, message) = failed(&run(
        &racing,
        &fx,
        Some("app.git"),
        FetchCommand::Worktree,
        &["add", "../base", &fx.base],
    ));
    assert_eq!(status, 128, "{message}");
    assert!(message.contains("pool-bytes"), "{message}");
    assert!(
        message.contains("'base' was left with entries this call did not place"),
        "{message}"
    );
    assert_eq!(
        pool_entries(&pool_dir),
        expect(&before, "base"),
        "{message}"
    );
}

/// A file the call placed that another writer replaces after the rename is theirs now: a failed
/// clone keeps it, with the directories on the way to it, and removes everything else it placed.
#[test]
fn a_failed_clone_keeps_a_placed_file_another_writer_replaced() {
    let fx = fixture();
    let pool_dir = fx.dir("placed-replaced");
    let config = pool_dir.join("app/.git/config");
    let racing = Racing::meddling_after_rename(Dir::new(&pool_dir), 12, move || {
        std::fs::write(config, b"[core]\n\ttheirs = true\n").unwrap();
    });
    let (status, message) = failed(&run(
        &racing,
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/app", "app"],
    ));
    assert_eq!(status, 128, "{message}");
    assert!(
        message.contains("'app' was left with entries this call did not place"),
        "{message}"
    );
    assert_eq!(
        pool_entries(&pool_dir),
        BTreeMap::from([
            ("app".to_owned(), None),
            ("app/.git".to_owned(), None),
            (
                "app/.git/config".to_owned(),
                Some(b"[core]\n\ttheirs = true\n".to_vec())
            ),
        ]),
        "{message}"
    );
}

/// Changes one byte of the file at `path` and puts its modification time back, as another
/// writer can within the same millisecond.
/// Changes one byte of `path` and keeps its size and modification time, and keeps the bytes it
/// wrote in `wrote` for the test to compare the file with afterwards.
fn edit_keeping_size_and_time(path: &Path, wrote: &std::rc::Rc<std::cell::RefCell<Vec<Vec<u8>>>>) {
    let mut bytes = std::fs::read(path).unwrap();
    let modified = std::fs::metadata(path).unwrap().modified().unwrap();
    let last = bytes.len() - 2;
    bytes[last] ^= 1;
    std::fs::write(path, &bytes).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    wrote.borrow_mut().push(bytes);
}

/// A pool with a bare clone `app.git` and one worktree added from it, for a second
/// `worktree add` to fail in.
fn pool_with_a_worktree(fx: &Fixture, name: &str) -> PathBuf {
    let pool_dir = fx.dir(name);
    succeeded(&run(
        &Dir::new(&pool_dir),
        fx,
        None,
        FetchCommand::Clone,
        &["--bare", "acme/app", "app.git"],
    ));
    succeeded(&run(
        &Dir::new(&pool_dir),
        fx,
        Some("app.git"),
        FetchCommand::Worktree,
        &["add", "../first", &fx.base],
    ));
    pool_dir
}

/// After the rename another writer changes one byte of files the call placed, keeping each
/// file's size and modification time. A failed clone or `worktree add` reads each placed file
/// back before removing it, so it keeps these, with the directories on the way to them.
#[test]
fn a_failed_call_keeps_a_placed_file_another_writer_edited_at_the_same_size_and_time() {
    let fx = fixture();
    let pool_dir = fx.dir("placed-edited");
    let config = pool_dir.join("app/.git/config");
    let wrote = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let racing = Racing::meddling_after_rename(Dir::new(&pool_dir), 12, {
        let (config, wrote) = (config.clone(), wrote.clone());
        move || edit_keeping_size_and_time(&config, &wrote)
    });
    let (status, message) = failed(&run(
        &racing,
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/app", "app"],
    ));
    assert_eq!(status, 128, "{message}");
    assert!(message.contains("pool-bytes"), "{message}");
    assert!(
        message.contains("'app' was left with entries this call did not place"),
        "{message}"
    );
    assert_eq!(
        pool_entries(&pool_dir),
        BTreeMap::from([
            ("app".to_owned(), None),
            ("app/.git".to_owned(), None),
            (
                "app/.git/config".to_owned(),
                Some(wrote.borrow()[0].clone())
            ),
        ]),
        "{message}"
    );

    let pool_dir = pool_with_a_worktree(&fx, "placed-edited-worktree");
    let before = pool_entries(&pool_dir);
    let (dotgit, head) = (
        pool_dir.join("base/.git"),
        pool_dir.join("app.git/worktrees/base/HEAD"),
    );
    let wrote = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let racing = Racing::meddling_after_rename(Dir::new(&pool_dir), 5, {
        let (dotgit, head, wrote) = (dotgit.clone(), head.clone(), wrote.clone());
        move || {
            edit_keeping_size_and_time(&dotgit, &wrote);
            edit_keeping_size_and_time(&head, &wrote);
        }
    });
    let (status, message) = failed(&run(
        &racing,
        &fx,
        Some("app.git"),
        FetchCommand::Worktree,
        &["add", "../base", &fx.base],
    ));
    assert_eq!(status, 128, "{message}");
    assert!(message.contains("pool-bytes"), "{message}");
    for left in ["'base'", "'app.git/worktrees/base'"] {
        assert!(
            message.contains(&format!(
                "{left} was left with entries this call did not place"
            )),
            "{message}"
        );
    }
    let mut expected = before;
    expected.insert("base".to_owned(), None);
    expected.insert("base/.git".to_owned(), Some(wrote.borrow()[0].clone()));
    expected.insert("app.git/worktrees/base".to_owned(), None);
    expected.insert(
        "app.git/worktrees/base/HEAD".to_owned(),
        Some(wrote.borrow()[1].clone()),
    );
    assert_eq!(pool_entries(&pool_dir), expected, "{message}");
}

/// Writes the file at `path` again with the same bytes, a second later, as another writer
/// that rewrites it unchanged.
/// Rewrites `path` with the bytes it holds and a later modification time, and keeps those bytes
/// in `wrote` for the test to compare the file with afterwards.
fn rewrite_later(path: &Path, wrote: &std::rc::Rc<std::cell::RefCell<Vec<Vec<u8>>>>) {
    let bytes = std::fs::read(path).unwrap();
    let modified = std::fs::metadata(path).unwrap().modified().unwrap();
    std::fs::write(path, &bytes).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(modified + std::time::Duration::from_secs(1))
        .unwrap();
    wrote.borrow_mut().push(bytes);
}

/// After the rename another writer rewrites files the call placed with the same bytes and a
/// later modification time. A failed clone or `worktree add` takes a file as its own only while
/// its size, time and bytes are what it placed, so it keeps these, with the directories on the
/// way to them.
#[test]
fn a_failed_call_keeps_a_placed_file_another_writer_rewrote_later_with_the_same_bytes() {
    let fx = fixture();
    let pool_dir = fx.dir("placed-rewritten");
    let (config, head) = (
        pool_dir.join("app/.git/config"),
        pool_dir.join("app/.git/HEAD"),
    );
    let wrote = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let racing = Racing::meddling_after_rename(Dir::new(&pool_dir), 12, {
        let (config, head, wrote) = (config.clone(), head.clone(), wrote.clone());
        move || {
            rewrite_later(&config, &wrote);
            rewrite_later(&head, &wrote);
        }
    });
    let (status, message) = failed(&run(
        &racing,
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/app", "app"],
    ));
    assert_eq!(status, 128, "{message}");
    assert!(message.contains("pool-bytes"), "{message}");
    assert!(
        message.contains("'app' was left with entries this call did not place"),
        "{message}"
    );
    assert_eq!(
        pool_entries(&pool_dir),
        BTreeMap::from([
            ("app".to_owned(), None),
            ("app/.git".to_owned(), None),
            ("app/.git/HEAD".to_owned(), Some(wrote.borrow()[1].clone())),
            (
                "app/.git/config".to_owned(),
                Some(wrote.borrow()[0].clone())
            ),
        ]),
        "{message}"
    );

    let pool_dir = pool_with_a_worktree(&fx, "placed-rewritten-worktree");
    let before = pool_entries(&pool_dir);
    let (dotgit, head) = (
        pool_dir.join("base/.git"),
        pool_dir.join("app.git/worktrees/base/HEAD"),
    );
    let wrote = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let racing = Racing::meddling_after_rename(Dir::new(&pool_dir), 5, {
        let (dotgit, head, wrote) = (dotgit.clone(), head.clone(), wrote.clone());
        move || {
            rewrite_later(&dotgit, &wrote);
            rewrite_later(&head, &wrote);
        }
    });
    let (status, message) = failed(&run(
        &racing,
        &fx,
        Some("app.git"),
        FetchCommand::Worktree,
        &["add", "../base", &fx.base],
    ));
    assert_eq!(status, 128, "{message}");
    assert!(message.contains("pool-bytes"), "{message}");
    for left in ["'base'", "'app.git/worktrees/base'"] {
        assert!(
            message.contains(&format!(
                "{left} was left with entries this call did not place"
            )),
            "{message}"
        );
    }
    let mut expected = before;
    expected.insert("base".to_owned(), None);
    expected.insert("base/.git".to_owned(), Some(wrote.borrow()[0].clone()));
    expected.insert("app.git/worktrees/base".to_owned(), None);
    expected.insert(
        "app.git/worktrees/base/HEAD".to_owned(),
        Some(wrote.borrow()[1].clone()),
    );
    assert_eq!(pool_entries(&pool_dir), expected, "{message}");
}

/// After the rename another writer moves the directory the call placed aside and puts a file
/// at its path, which fails the call's next write there. A failed clone (DIR missing or empty before) or `worktree add` keeps that file,
/// at DIR and at the worktree's entry under `worktrees/`, and the error says so.
#[test]
fn a_failed_call_keeps_a_file_another_writer_put_in_place_of_its_directory() {
    let fx = fixture();
    let swap = |root: PathBuf| {
        move || {
            let mut aside = root.clone().into_os_string();
            aside.push(".aside");
            std::fs::rename(&root, aside).unwrap();
            std::fs::write(&root, b"theirs\n").unwrap();
        }
    };
    for empty_dir in [false, true] {
        let pool_dir = fx.dir(&format!("placed-swapped-{empty_dir}"));
        if empty_dir {
            std::fs::create_dir(pool_dir.join("app")).unwrap();
        }
        let racing =
            Racing::meddling_after_rename(Dir::new(&pool_dir), 12, swap(pool_dir.join("app")));
        let (status, message) = failed(&run(
            &racing,
            &fx,
            None,
            FetchCommand::Clone,
            &["acme/app", "app"],
        ));
        assert_eq!(status, 128, "{message}");
        assert!(
            message.contains("'app' was left as it is: another writer put a file in place"),
            "{message}"
        );
        assert_eq!(
            std::fs::read(pool_dir.join("app")).unwrap(),
            b"theirs\n",
            "{message}"
        );
    }

    let pool_dir = pool_with_a_worktree(&fx, "placed-swapped-worktree");
    let (target, admin) = (
        pool_dir.join("base"),
        pool_dir.join("app.git/worktrees/base"),
    );
    let racing = Racing::meddling_after_rename(Dir::new(&pool_dir), 5, {
        let (target, admin) = (swap(target.clone()), swap(admin.clone()));
        move || {
            target();
            admin();
        }
    });
    let (status, message) = failed(&run(
        &racing,
        &fx,
        Some("app.git"),
        FetchCommand::Worktree,
        &["add", "../base", &fx.base],
    ));
    assert_eq!(status, 128, "{message}");
    for (left, path) in [("'base'", &target), ("'app.git/worktrees/base'", &admin)] {
        assert!(
            message.contains(&format!(
                "{left} was left as it is: another writer put a file in place"
            )),
            "{message}"
        );
        assert_eq!(std::fs::read(path).unwrap(), b"theirs\n", "{message}");
    }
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

/// A pool that logs the paths it publishes and commits and counts its calls, each one host
/// call to the workspace. `fail_commit` refuses that commit, counted from 1.
struct Counting {
    dir: Dir,
    calls: std::cell::Cell<u64>,
    published: std::cell::RefCell<Vec<String>>,
    committed: std::cell::RefCell<Vec<String>>,
    fail_commit: Option<usize>,
}

impl Counting {
    fn new(dir: Dir) -> Self {
        Self {
            dir,
            calls: std::cell::Cell::new(0),
            published: std::cell::RefCell::new(Vec::new()),
            committed: std::cell::RefCell::new(Vec::new()),
            fail_commit: None,
        }
    }

    fn failing_at(dir: Dir, commit: usize) -> Self {
        Self {
            fail_commit: Some(commit),
            ..Self::new(dir)
        }
    }

    fn call(&self) {
        self.calls.set(self.calls.get() + 1);
    }

    /// The calls made, and the paths published and committed, since the last time.
    fn take(&self) -> (u64, Vec<String>, Vec<String>) {
        (
            self.calls.replace(0),
            self.published.take(),
            self.committed.take(),
        )
    }
}

impl Pool for Counting {
    type File = <Dir as Pool>::File;
    type Staged = (String, <Dir as Pool>::Staged);
    fn open(&self, path: &str) -> Result<Self::File, StorageError> {
        self.call();
        self.dir.open(path)
    }
    fn size(&self, file: &Self::File) -> Result<u64, StorageError> {
        self.call();
        self.dir.size(file)
    }
    fn read_at(&self, file: &Self::File, offset: u64, max: u32) -> Result<Vec<u8>, StorageError> {
        self.call();
        self.dir.read_at(file, offset, max)
    }
    fn stat(&self, path: &str) -> Result<Option<EntryStat>, StorageError> {
        self.call();
        self.dir.stat(path)
    }
    fn list(&self, dir: &str, cursor: Option<&str>) -> Result<Listing, StorageError> {
        self.call();
        self.dir.list(dir, cursor)
    }
    fn stage(&self, path: &str) -> Result<Self::Staged, StorageError> {
        self.call();
        self.dir.stage(path).map(|staged| (path.to_owned(), staged))
    }
    fn write_at(
        &self,
        (_, staged): &Self::Staged,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), StorageError> {
        self.call();
        self.dir.write_at(staged, offset, bytes)
    }
    fn publish(&self, (path, staged): Self::Staged) -> Result<(), StorageError> {
        self.call();
        self.published.borrow_mut().push(path);
        self.dir.publish(staged)
    }
    fn commit(&self, (path, staged): Self::Staged) -> Result<(), StorageError> {
        self.call();
        let mut committed = self.committed.borrow_mut();
        if self.fail_commit == Some(committed.len() + 1) {
            self.dir.discard(staged);
            return Err(StorageError {
                path,
                failure: Failure::Io,
            });
        }
        committed.push(path);
        self.dir.commit(staged)
    }
    fn discard(&self, (_, staged): Self::Staged) {
        self.call();
        self.dir.discard(staged);
    }
    fn create_directory(&self, path: &str) -> Result<(), StorageError> {
        self.call();
        self.dir.create_directory(path)
    }
    fn remove(&self, path: &str) -> Result<(), StorageError> {
        self.call();
        self.dir.remove(path)
    }
    fn rename(&self, from: &str, to: &str) -> Result<(), StorageError> {
        self.call();
        self.dir.rename(from, to)
    }
    fn usage(&self) -> PoolUsage {
        self.call();
        self.dir.usage()
    }
}

impl Ends for Counting {
    fn finish(&self, succeeded: bool) {
        Ends::finish(&self.dir, succeeded);
    }
}

/// `paths` under `dir`, sorted, then `index`: what a checkout commits.
fn checkout_commits<'a>(
    dir: &str,
    paths: impl Iterator<Item = &'a String>,
    index: &str,
) -> Vec<String> {
    let mut out: Vec<String> = paths.map(|path| format!("{dir}/{path}")).collect();
    out.sort();
    out.push(index.to_owned());
    out
}

fn sorted_but_last(mut paths: Vec<String>) -> Vec<String> {
    let last = paths.pop();
    paths.sort();
    paths.extend(last);
    paths
}

/// Clone, `checkout REV` and `worktree add` commit each worktree file and then the index, and
/// publish nothing in the worktree; the git metadata the call reads back is still published.
/// Each tree matches `git archive`, and native git reads it as clean.
#[test]
fn a_checkout_commits_its_files_and_index_and_publishes_only_git_metadata() {
    let fx = wide();
    let srv = fx.tmp.0.join("srv/acme/wide.git");
    let scratch = fx.dir("scratch");
    let pool_dir = fx.dir("pool");
    let pool = Counting::new(Dir::new(&pool_dir));
    let clean = |dir: &Path| ok(dir, &["status", "--porcelain"]);

    succeeded(&run(
        &pool,
        &fx,
        None,
        FetchCommand::Clone,
        &["acme/wide", "wide"],
    ));
    let (calls, published, committed) = pool.take();
    let base = archive(&srv, &fx.base, &scratch.join("base"));
    assert!(base.len() >= 50, "{}", base.len());
    assert_eq!(
        sorted_but_last(committed.clone()),
        checkout_commits("wide", base.keys(), "wide/.git/index")
    );
    let metadata: Vec<&str> = published
        .iter()
        .map(|path| {
            path.strip_prefix("wide.incomplete/.git/")
                .unwrap_or_else(|| panic!("a publish outside the git directory: {path}"))
        })
        .collect();
    for name in [
        "config",
        "HEAD",
        "shallow",
        "refs/heads/main",
        "refs/remotes/origin/main",
        "refs/remotes/origin/HEAD",
    ] {
        assert!(metadata.contains(&name), "{name}: {metadata:?}");
    }
    for suffix in [".pack", ".idx"] {
        assert!(
            metadata
                .iter()
                .any(|name| name.starts_with("objects/pack/") && name.ends_with(suffix)),
            "{suffix}: {metadata:?}"
        );
    }
    let wide = pool_dir.join("wide");
    assert_eq!(files(&wide, &[".git"]), base);
    assert_eq!(clean(&wide), "");
    println!(
        "clone: {calls} workspace calls, {} publishes, {} commits",
        published.len(),
        committed.len()
    );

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
    pool.take();
    succeeded(&run(
        &pool,
        &fx,
        Some("wide"),
        FetchCommand::Checkout,
        &[&fx.head],
    ));
    let (calls, published, committed) = pool.take();
    let head = archive(&srv, &fx.head, &scratch.join("head"));
    let changed = head
        .iter()
        .filter(|(path, bytes)| base.get(*path) != Some(*bytes))
        .map(|(path, _)| path);
    assert_eq!(
        sorted_but_last(committed.clone()),
        checkout_commits("wide", changed, "wide/.git/index")
    );
    assert_eq!(published, ["wide/.git/HEAD"]);
    assert_eq!(files(&wide, &[".git"]), head);
    assert!(wide.join("kind").is_dir() && wide.join("tree").is_file());
    assert_eq!(clean(&wide), "");
    println!(
        "checkout REV: {calls} workspace calls, {} publishes, {} commits",
        published.len(),
        committed.len()
    );

    succeeded(&run(
        &pool,
        &fx,
        Some("wide"),
        FetchCommand::Worktree,
        &["add", "../wt", &fx.base],
    ));
    let (calls, mut published, committed) = pool.take();
    assert_eq!(
        sorted_but_last(committed.clone()),
        checkout_commits("wt", base.keys(), "wide/.git/worktrees/wt/index")
    );
    published.sort();
    assert_eq!(
        published,
        [
            "wide/.git/worktrees/wt/HEAD",
            "wide/.git/worktrees/wt/commondir",
            "wide/.git/worktrees/wt/gitdir",
            "wt.incomplete/.git",
        ]
    );
    let wt = pool_dir.join("wt");
    assert_eq!(files(&wt, &[".git"]), base);
    assert_eq!(clean(&wt), "");
    assert!(!pool_dir.join("wt.incomplete").exists());
    println!(
        "worktree add: {calls} workspace calls, {} publishes, {} commits",
        published.len(),
        committed.len()
    );
}

/// A commit refused part-way through a checkout publishes none of its files: a fresh clone or
/// worktree leaves nothing at its destination, or the empty directory it found there; an
/// existing tree keeps its old files, less the paths that left the tree, and its old index.
#[test]
fn a_checkout_that_fails_part_way_publishes_none_of_its_files() {
    let fx = wide();
    for empty_dir in [false, true] {
        let pool_dir = fx.dir(&format!("clone-{empty_dir}"));
        if empty_dir {
            std::fs::create_dir(pool_dir.join("wide")).unwrap();
        }
        let pool = Counting::failing_at(Dir::new(&pool_dir), 30);
        let (status, message) = failed(&run(
            &pool,
            &fx,
            None,
            FetchCommand::Clone,
            &["acme/wide", "wide"],
        ));
        assert_eq!(status, 128, "{message}");
        assert!(!message.contains("was left"), "{message}");
        assert_eq!(pool.take().2.len(), 29, "{message}");
        let left: Vec<String> = std::fs::read_dir(&pool_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        if empty_dir {
            assert_eq!(left, ["wide"], "{message}");
            assert_eq!(
                std::fs::read_dir(pool_dir.join("wide")).unwrap().count(),
                0,
                "{message}"
            );
        } else {
            assert!(left.is_empty(), "{left:?}: {message}");
        }
    }

    let pool_dir = fx.dir("existing");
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
    let before = files(&wide, &[".git"]);
    let head_before = std::fs::read(wide.join(".git/HEAD")).unwrap();
    let index_before = std::fs::read(wide.join(".git/index")).unwrap();
    let pool = Counting::failing_at(Dir::new(&pool_dir), 3);
    let (status, message) = failed(&run(
        &pool,
        &fx,
        Some("wide"),
        FetchCommand::Checkout,
        &[&fx.head],
    ));
    assert_eq!(status, 128, "{message}");
    assert!(message.contains("'wide' is incomplete"), "{message}");
    assert_eq!(pool.take().2.len(), 2, "{message}");
    let mut expected = before;
    for gone in ["kind", "tree/leaf.txt", "docs/old.md", "drop.txt"] {
        expected.remove(gone);
    }
    assert_eq!(files(&wide, &[".git"]), expected, "{message}");
    assert_eq!(
        std::fs::read(wide.join(".git/index")).unwrap(),
        index_before,
        "{message}"
    );
    assert_eq!(std::fs::read(wide.join(".git/HEAD")).unwrap(), head_before);

    let (status, message) = failed(&run(
        &Counting::failing_at(Dir::new(&pool_dir), 30),
        &fx,
        Some("wide"),
        FetchCommand::Worktree,
        &["add", "../wt", &fx.base],
    ));
    assert_eq!(status, 128, "{message}");
    assert!(!message.contains("was left"), "{message}");
    for left in ["wt", "wt.incomplete", "wide/.git/worktrees/wt"] {
        assert!(!pool_dir.join(left).exists(), "{left}: {message}");
    }
}

/// A checkout that rewrites files keeps each old file until the call ends, beside its new copy,
/// and moves HEAD while they are held. Its up-front check counts all three: one byte short is
/// refused before anything is removed, and exactly enough succeeds, detached or on a branch.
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

/// A checkout that fails part-way keeps the index it found, staged changes to paths it does
/// not name included, so git still holds them.
#[test]
fn a_failed_checkout_keeps_the_index() {
    let fx = wide();
    let pool_dir = wide_clone(&fx, "failed-keeps-index");
    let wide = pool_dir.join("wide");
    write(&wide.join("keep.txt"), b"staged edit\n");
    ok(&wide, &["add", "keep.txt"]);
    ok(&wide, &["update-index", "--chmod=+x", "keep.txt"]);
    write(&wide.join("keep.txt"), b"edited again\n");
    let staged = ok(&wide, &["ls-files", "-s", "--", "keep.txt"]);
    assert!(staged.starts_with("100755 "), "{staged}");
    let (status, message) = failed(&run(
        &Counting::failing_at(Dir::new(&pool_dir), 1),
        &fx,
        Some("wide"),
        FetchCommand::Checkout,
        &[&fx.head, "--", "pkg/m0/f0.txt"],
    ));
    assert_eq!(status, 128, "{message}");
    assert!(message.contains("'wide' is incomplete"), "{message}");
    assert_eq!(
        ok(&wide, &["ls-files", "-s", "--", "keep.txt"]),
        staged,
        "{message}"
    );
    assert_eq!(
        std::fs::read(wide.join("keep.txt")).unwrap(),
        b"edited again\n"
    );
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

/// A tracked file already deleted locally frees neither bytes nor an entry when the checkout
/// removes it, so the quota check counts neither, and exactly the room it asks for is enough.
#[test]
fn a_tracked_file_already_gone_is_not_counted_as_room_a_checkout_frees() {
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
    let dropped = std::fs::read(wide.join("drop.txt")).unwrap();
    std::fs::remove_file(wide.join("drop.txt")).unwrap();
    let (bytes_gone, entries_gone) = refused();
    assert_eq!(bytes_gone, bytes + dropped.len() as u64);
    assert_eq!(entries_gone, entries + 1);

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
        &quota(bytes_gone - 1),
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
        &quota(bytes_gone),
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
    assert!(message.contains("no '..'"), "{message}");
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
        pool.finish(outcome.error.is_none()).unwrap();
        let elapsed = started.elapsed();
        let out = succeeded(&outcome);
        println!(
            "git {command:?} {args:?}: {:.0} ms; {} requests, {} bytes received; workspace: {} calls, {} bytes read, {} bytes written in {} writes\n  {}",
            elapsed.as_secs_f64() * 1000.0,
            outcome.traffic.requests,
            outcome.traffic.received,
            outcome.stats.calls,
            outcome.stats.read_bytes,
            outcome.stats.write_bytes,
            outcome.stats.writes,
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
    let ours_ids: std::collections::BTreeSet<&str> =
        ours_objects.iter().map(|line| &line[..40]).collect();
    let theirs_ids: std::collections::BTreeSet<&str> =
        theirs_objects.iter().map(|line| &line[..40]).collect();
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
