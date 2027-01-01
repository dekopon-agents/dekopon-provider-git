#![cfg(test)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use dekopon_git_provider::{Dir, GitProvider, Outcome, git};
use dekopon_provider_sdk::{CommandRunOutcome, provider};

const BASE: &str = "62e4b0bc0d29f132db46e0b7d321be300f64c99f";
const HEAD: &str = "a38545633ed74ca37edddab8dac8ff13eca7d93a";
const STUDY_FLAGS: [&str; 5] = [
    "--no-ext-diff",
    "--no-textconv",
    "--no-color",
    "--full-index",
    "--no-renames",
];
const PATHS: [&str; 12] = [
    "crates/dekopon-gatewayd/src/memory/engine.rs",
    "crates/dekopon-gatewayd/src/memory/engine/tests.rs",
    "crates/dekopon-gatewayd/src/session.rs",
    "crates/dekopon-gatewayd/src/tests.rs",
    "crates/dekopon-gatewayd/src/tests/memory.rs",
    "crates/dekopon-model-token-governor/src/metering.rs",
    "crates/dekopon-model-token-governor/src/tests.rs",
    "crates/dekopon-model/src/codex.rs",
    "crates/dekopon-model/src/http.rs",
    "crates/dekopon-model/src/model.rs",
    "crates/dekopon-model/src/openai.rs",
    "crates/dekopon-model/src/openrouter.rs",
];

fn tmp() -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
}

fn native_git() -> Command {
    let mut command = Command::new("git");
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("HOME", tmp())
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("COLUMNS")
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    command
}

struct Native {
    stdout: Vec<u8>,
    stderr: String,
    status: u8,
}

fn native(repo: &Path, args: &[&str]) -> Native {
    let output = native_git()
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("native git runs");
    Native {
        stdout: output.stdout,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        status: u8::try_from(output.status.code().expect("exit code")).expect("status"),
    }
}

fn run(repo: &Path, args: &[&str]) -> Outcome {
    let parent = repo.parent().expect("parent");
    let name = repo.file_name().expect("name").to_str().expect("utf-8");
    git(&Dir::new(parent), Some(name), args)
}

fn status(outcome: &Outcome) -> u8 {
    outcome.error.as_ref().map_or(0, |error| error.status())
}

fn message(outcome: &Outcome) -> String {
    outcome
        .error
        .as_ref()
        .map_or_else(String::new, ToString::to_string)
}

fn written(outcome: &Outcome) -> &[u8] {
    match &outcome.error {
        Some(error) if !error.keeps_output() => &[],
        _ => &outcome.stdout,
    }
}

#[track_caller]
fn same(repo: &Path, args: &[&str]) -> Outcome {
    let mut expected = native(repo, args);
    if args.first() == Some(&"rev-parse") && args.contains(&"--show-toplevel") {
        let root = repo.parent().unwrap().canonicalize().unwrap();
        expected.stdout = expected
            .stdout
            .split_inclusive(|&byte| byte == b'\n')
            .flat_map(|line| {
                line.strip_prefix(root.as_os_str().as_encoded_bytes())
                    .unwrap_or(line)
            })
            .copied()
            .collect();
    }
    let got = run(repo, args);
    assert_eq!(
        status(&got),
        expected.status,
        "exit status of git {args:?}: provider said {:?}, native said {:?}",
        message(&got),
        expected.stderr
    );
    if written(&got) != expected.stdout.as_slice() {
        let got_text = String::from_utf8_lossy(written(&got));
        let want_text = String::from_utf8_lossy(&expected.stdout);
        let at = got_text
            .lines()
            .zip(want_text.lines())
            .position(|(a, b)| a != b);
        panic!(
            "stdout of git {args:?} differs ({} vs native {} bytes); first differing line {at:?}:\nprovider: {:?}\nnative:   {:?}",
            written(&got).len(),
            expected.stdout.len(),
            at.and_then(|line| got_text.lines().nth(line)),
            at.and_then(|line| want_text.lines().nth(line)),
        );
    }
    got
}

#[track_caller]
fn refused(repo: &Path, args: &[&str], status_code: u8, names: &str) -> Outcome {
    let got = run(repo, args);
    assert_eq!(status(&got), status_code, "git {args:?}: {}", message(&got));
    assert!(written(&got).is_empty(), "git {args:?} wrote output");
    assert!(
        message(&got).contains(names),
        "git {args:?}: {:?} does not name {names:?}",
        message(&got)
    );
    got
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, bytes).expect("write");
}

fn pr976() -> &'static Path {
    static REPO: OnceLock<PathBuf> = OnceLock::new();
    REPO.get_or_init(|| {
        let repo = tmp().join("fixture/pr976.git");
        let _ = std::fs::remove_dir_all(&repo);
        for dir in ["objects/pack", "objects/info", "refs/heads", "refs/tags"] {
            std::fs::create_dir_all(repo.join(dir)).expect("mkdir");
        }
        write(&repo.join("HEAD"), b"ref: refs/heads/main\n");
        write(
            &repo.join("config"),
            b"[core]\n\trepositoryformatversion = 0\n\tbare = true\n",
        );
        write(
            &repo.join("refs/heads/main"),
            format!("{HEAD}\n").as_bytes(),
        );
        for entry in std::fs::read_dir(fixtures()).expect("fixtures") {
            let path = entry.expect("entry").path();
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            let bytes = std::fs::read(&path).expect("read fixture");
            if let Some(pack) = name.strip_prefix("pr976-pack-") {
                write(&repo.join(format!("objects/pack/pack-{pack}")), &bytes);
            } else if let Some(id) = name.strip_prefix("pr976-loose-") {
                write(
                    &repo.join(format!("objects/{}/{}", &id[..2], &id[2..])),
                    &bytes,
                );
            } else if name == "pr976.packed-refs" {
                write(&repo.join("packed-refs"), &bytes);
            } else if name == "pr976.shallow" {
                write(&repo.join("shallow"), &bytes);
            }
        }
        repo
    })
}

#[test]
fn rev_parse_matches_native() {
    let repo = pr976();
    for args in [
        vec!["rev-parse", BASE, HEAD],
        vec![
            "rev-parse",
            "HEAD",
            "@",
            "main",
            "refs/heads/main",
            "pr/976",
            "refs/pr/976",
        ],
        vec![
            "rev-parse",
            "base",
            "v0.0.976-base",
            "v0.0.976-base^{}",
            "v0.0.976-base^{commit}",
        ],
        vec![
            "rev-parse",
            "v0.0.976-base^{tag}",
            "HEAD^{tree}",
            "HEAD~1",
            "HEAD^",
            "HEAD^0",
            "HEAD~2^{tree}",
        ],
        vec!["rev-parse", "a385", "a38545633", "62e4b0bc0d29"],
        vec![
            "rev-parse",
            &format!("{HEAD}:crates/dekopon-model/src/http.rs"),
        ],
        vec![
            "rev-parse",
            &format!("{HEAD}:crates/dekopon-model"),
            &format!("{HEAD}:crates/dekopon-model/"),
        ],
        vec!["rev-parse", &format!("{HEAD}:")],
        vec!["rev-parse", &format!("{BASE}..{HEAD}"), "HEAD^@"],
        vec!["rev-parse", "^HEAD~1"],
        vec!["rev-parse", "--short", HEAD, BASE],
        vec!["rev-parse", "--short", HEAD],
        vec!["rev-parse", "--short", "HEAD~1"],
        vec!["rev-parse", "--short=12", HEAD],
        vec!["rev-parse", "--verify", HEAD],
        vec!["rev-parse", "--verify", "HEAD~1^{tree}"],
        vec!["rev-parse", "--verify", "nope"],
        vec!["rev-parse", "nope"],
        vec!["rev-parse", HEAD, "nope"],
        vec!["rev-parse", &format!("{HEAD}:nope")],
        vec!["rev-parse", "nope:x"],
        vec!["rev-parse", &format!("{HEAD}:./x")],
        vec!["rev-parse", "HEAD~999"],
        vec!["rev-parse", "HEAD^3"],
        vec!["rev-parse", "HEAD@{1}"],
        vec!["rev-parse", "0123456789abcdef0123456789abcdef01234567"],
    ] {
        same(repo, &args);
    }
    refused(repo, &["rev-parse", "--all"], 129, "--all");
}

#[test]
fn ls_files_tracks_each_index_independently_of_head_and_disk() -> std::io::Result<()> {
    let root = tmp().join("fixture/list-index");
    if root.exists() {
        std::fs::remove_dir_all(&root)?;
    }
    std::fs::create_dir_all(&root)?;
    piped(&root, &["init", "-q", "-b", "main", "repo"], b"", &[]);
    let repo = root.join("repo");
    let linked = root.join("linked");
    let base = tree(&repo, &[file("dir/keep", b"a"), file("removed", b"b")], "");
    let head = commit(&repo, &base, &[], "base\n", "1700000000 +0000");
    piped(&repo, &["reset", "--hard", &head], b"", &[]);
    piped(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "--relative-paths",
            "--detach",
            "../linked",
        ],
        b"",
        &[],
    );
    for (at, path) in [(&repo, "dir/staged"), (&linked, "other")] {
        write(&at.join(path), b"new");
        piped(at, &["add", path], b"", &[]);
    }
    std::fs::remove_file(repo.join("removed"))?;
    write(&repo.join("untracked"), b"local");
    assert_eq!(
        same(&repo, &["ls-files"]).stdout,
        b"dir/keep\ndir/staged\nremoved\n"
    );
    assert_eq!(
        same(&linked, &["ls-files"]).stdout,
        b"dir/keep\nother\nremoved\n"
    );
    assert_eq!(
        same(&repo, &["ls-tree", "-r", "--name-only", "HEAD"]).stdout,
        b"dir/keep\nremoved\n"
    );
    let link = format!("160000,{head},module");
    piped(
        &repo,
        &["update-index", "--add", "--cacheinfo", &link],
        b"",
        &[],
    );
    same(&repo, &["ls-files", "--", "module/"]);
    for args in [&["ls-files", "--"][..], &["ls-tree", "HEAD", "--"]] {
        for path in ["dir/keep", "dir/", "dir", "removed", "dir/staged"] {
            same(&repo, &[args, &[path]].concat());
        }
        let none = same(&repo, &[args, &["absent"]].concat());
        assert!(none.stdout.is_empty() && none.error.is_none());
    }
    Ok(())
}

#[test]
fn listings_match_literal_names_without_expanding_patterns() {
    let repo = bare("list-literal.git");
    let root = tree(
        &repo,
        &[
            file("pages/[id].tsx", b"route"),
            file("pages/i.tsx", b"i"),
            file("pages/d.tsx", b"d"),
            file("pages/[id]-old/a", b"old"),
            file("pages/i-old/a", b"other"),
        ],
        "",
    );
    let head = commit(&repo, &root, &[], "routes\n", "1700000000 +0000");
    set_ref(&repo, "refs/heads/main", &head);
    piped(&repo, &["read-tree", "HEAD"], b"", &[]);

    for path in ["pages/[id].tsx", "pages/[id]-old/", "pages/*.tsx"] {
        for args in [
            &["ls-tree", "HEAD", "--", path][..],
            &["ls-files", "--", path],
            &["ls-tree", "-r", "--name-only", "HEAD", "--", path],
        ] {
            let expected = native(&repo, &[&["--literal-pathspecs"], args].concat());
            assert_eq!(expected.status, 0, "{}", expected.stderr);
            let got = run(&repo, args);
            assert_eq!(status(&got), 0, "{args:?}: {}", message(&got));
            assert_eq!(got.stdout, expected.stdout, "{args:?}");
        }
    }
}

#[test]
fn ls_tree_lists_bare_revisions_without_blobs() {
    let origin = bare("list-tree.git");
    let base = tree(&origin, &[file("src/old", b"old")], "");
    let first = commit(&origin, &base, &[], "first\n", "1700000000 +0000");
    let root = tree(
        &origin,
        &[
            file("src/a/file", b"missing"),
            file("src/a.txt", b"one"),
            entry("src/run", "100755", b"two"),
            entry("link", "120000", b"src/run"),
            entry("module", "160000", first.as_bytes()),
            file("tab\té", b"three"),
            file("-r", b"four"),
        ],
        "",
    );
    let head = commit(&origin, &root, &[&first], "second\n", "1700000001 +0000");
    set_ref(&origin, "refs/heads/main", &head);
    piped(
        &origin,
        &["config", "uploadpack.allowFilter", "true"],
        b"",
        &[],
    );
    let url = format!("file://{}", origin.display());
    piped(
        &origin,
        &[
            "clone",
            "-q",
            "--bare",
            "--filter=blob:none",
            &url,
            "filtered",
        ],
        b"",
        &[],
    );
    let repo = origin.join("filtered");
    let blob = piped(&origin, &["rev-parse", "HEAD:src/a/file"], b"", &[]);
    assert_eq!(
        native(&repo, &["--no-lazy-fetch", "cat-file", "-e", &blob]).status,
        1
    );
    for rev in ["HEAD", "HEAD~1"] {
        for flags in [&[][..], &["-r"], &["--name-only"], &["-r", "--name-only"]] {
            let args = [&["ls-tree"], flags, &[rev]].concat();
            same(&repo, &args);
            for paths in [
                &["src"][..],
                &["src/"],
                &["src/a/file"],
                &["src/a/", "-r"],
                &["src/a", "link"],
                &["module/"],
            ] {
                same(&repo, &[&args[..], &["--"], paths].concat());
            }
        }
    }
    let names = same(
        &repo,
        &["ls-tree", "-r", "--name-only", "HEAD", "--", "src/a/"],
    );
    assert_eq!(names.stdout, b"src/a/file\n");
    assert!(same(&repo, &["ls-files"]).stdout.is_empty());
}

#[test]
fn listings_over_the_output_limit_suggest_a_path_and_write_nothing() {
    let repo = bare("list-limit.git");
    let blob = piped(&repo, &["hash-object", "-w", "--stdin"], b"", &[]);
    let long = "é".repeat(100);
    let mut entries = String::new();
    for n in 0..11_000 {
        entries.push_str(&format!("100644 blob {blob}\t{n:05}-{long}\0"));
    }
    let tree = piped(&repo, &["mktree", "-z"], entries.as_bytes(), &[]);
    piped(&repo, &["read-tree", &tree], b"", &[]);
    for args in [&["ls-files"][..], &["ls-tree", "--name-only", &tree]] {
        let got = refused(&repo, args, 128, "8 MiB");
        assert!(message(&got).contains("-- PATH"));
        same(&repo, &[args, &["--", &format!("00000-{long}")]].concat());
    }
}

#[test]
fn listing_refusals_name_the_argument_or_missing_revision() {
    let repo = bare("list-errors.git");
    refused(&repo, &["ls-files", "-s"], 129, "-s");
    refused(&repo, &["ls-tree", "-l", "HEAD"], 129, "-l");
    refused(&repo, &["ls-tree"], 129, "REV");
    refused(&repo, &["ls-tree", "unknown"], 128, "unknown");
    write(&repo.join("index"), b"broken");
    refused(&repo, &["ls-files"], 128, "index file corrupt");
}

#[test]
fn rev_parse_describes_the_checkout_as_native() {
    let (origin, _) = moves();
    let root = tmp().join("fixture/queries");
    if root.exists() {
        std::fs::remove_dir_all(&root).unwrap();
    }
    std::fs::create_dir_all(&root).unwrap();
    let url = format!("file://{}", origin.display());
    piped(&root, &["clone", "-q", &url, "repo"], b"", &[]);
    piped(&root, &["clone", "-q", "--bare", &url, "bare"], b"", &[]);
    piped(
        &root,
        &["clone", "-q", "--depth=2", &url, "shallow"],
        b"",
        &[],
    );
    let repo = root.join("repo");
    piped(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "--relative-paths",
            "-b",
            "topic",
            "../linked",
            "HEAD~1",
        ],
        b"",
        &[],
    );
    let queries = [
        "rev-parse",
        "--is-shallow-repository",
        "HEAD",
        "--is-bare-repository",
        "--abbrev-ref",
        "HEAD",
        "--is-inside-work-tree",
    ];
    same(&repo.join(".git"), &queries);
    for name in ["repo", "bare", "shallow", "linked"] {
        let checkout = root.join(name);
        same(&checkout, &queries);
        same(&checkout, &["log", "--format=%H %D %s"]);
        let top = same(&checkout, &["rev-parse", "--show-toplevel"]);
        let mixed = [
            "rev-parse",
            "HEAD",
            "--show-toplevel",
            "--abbrev-ref",
            "HEAD",
        ];
        same(&checkout, &mixed);
        if name == "bare" {
            assert_eq!(
                message(&top),
                "fatal: this operation must be run in a work tree"
            );
            continue;
        }
        let path = std::str::from_utf8(&top.stdout)
            .unwrap()
            .strip_suffix('\n')
            .unwrap();
        let argv = ["-C", path, "log", "-1"].map(str::to_owned);
        let CommandRunOutcome::Proposed {
            capability, input, ..
        } = provider::command::<GitProvider>(&argv, false)
        else {
            panic!("git -C {path} log -1");
        };
        assert_eq!(capability.as_str(), "git.read");
        let got =
            dekopon_git_provider::read(&Dir::new(&root), &serde_json::from_value(input).unwrap());
        assert_eq!(status(&got), 0, "{}", message(&got));
        assert_eq!(got.stdout, native(&checkout, &["log", "-1"]).stdout);
    }
    same(
        &repo,
        &[
            "rev-parse",
            "--abbrev-ref",
            "@",
            "origin/HEAD",
            "origin/main",
        ],
    );
    let unnamed = same(&repo, &["log", "-1", "--format=%D%d", "HEAD~2"]);
    assert_eq!(unnamed.stdout, b"\n");
    let top = git(&Dir::new(&repo), None, &["rev-parse", "--show-toplevel"]);
    assert_eq!(top.stdout, b"/\n");
    piped(&repo, &["checkout", "-q", "--detach"], b"", &[]);
    same(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]);
    same(&repo, &["log", "-1", "--format=%h%d"]);
    let error = refused(&repo, &["rev-parse", "--git-dir"], 129, "--git-dir");
    assert!(message(&error).contains("--show-toplevel"));
}

#[test]
fn abbreviated_refs_and_log_decorations_match_native() {
    let repo = shallow_clone("names.git");
    for tag in ["v1", "v2"] {
        piped(&repo, &["tag", tag], b"", &[]);
    }
    for args in [
        &["rev-parse", "--abbrev-ref", "v1"][..],
        &[
            "rev-parse",
            "HEAD",
            "--abbrev-ref",
            "HEAD",
            "v1",
            "refs/tags/v2",
            "HEAD~1",
        ],
        &["rev-parse", "--abbrev-ref", "v1..HEAD"],
        &[
            "rev-parse",
            "--verify",
            "HEAD",
            "--abbrev-ref",
            "--is-shallow-repository",
        ],
        &["rev-parse", "--abbrev-ref", "missing"],
        &["log", "--format=%H %D %s"],
        &["log", "--no-decorate", "--pretty=format:%h%d|%D"],
        &["log", "--decorate", "--format=%D%d"],
        &["show", "-s", "--format=%D%d"],
    ] {
        same(&repo, args);
    }
    let head = same(&repo, &["log", "-1", "--format=%D"]);
    assert_eq!(head.stdout, b"HEAD -> main, tag: v2, tag: v1\n");
    piped(&repo, &["tag", "main"], b"", &[]);
    let ambiguous = [
        "rev-parse",
        "--abbrev-ref",
        "HEAD",
        "main",
        "refs/tags/main",
    ];
    let got = same(&repo, &ambiguous);
    assert_eq!(
        got.notice.as_deref(),
        Some(native(&repo, &ambiguous).stderr.as_str())
    );
    refused(
        &repo,
        &["log", "--simplify-by-decoration"],
        129,
        "--simplify-by-decoration",
    );
    let error = refused(&repo, &["log", "--format=%ar"], 129, "%ar");
    assert!(message(&error).contains("%D %d"));
}

#[test]
fn only_requested_decorations_read_unrelated_tags() {
    let repo = shallow_clone("tag-scan.git");
    let id = "1".repeat(40);
    set_ref(&repo, "refs/tags/broken", &id);
    write(&repo.join("objects/11").join(&id[2..]), b"broken");
    same(&repo, &["log", "--format=%D", "--format=%%D %%d %s"]);
    for option in ["--format=%D", "--format=%d", "--decorate", "--all"] {
        refused(&repo, &["log", option], 128, "corrupt");
    }
}

#[test]
fn twenty_four_blobs_match_native() {
    let repo = pr976();
    for path in PATHS {
        for rev in [BASE, HEAD] {
            let got = same(repo, &["show", &format!("{rev}:{path}")]);
            assert!(!got.stdout.is_empty());
        }
    }
}

#[test]
fn show_trees_and_errors_match_native() {
    let repo = pr976();
    let model = format!("{HEAD}:crates/dekopon-model");
    let http = format!("{HEAD}:crates/dekopon-model/src/http.rs");
    for args in [
        vec!["show", &format!("{HEAD}:")],
        vec!["show", &model],
        vec!["show", &format!("{model}/")],
        vec!["show", &model, &format!("{model}/src")],
        vec!["show", &model, &http],
        vec!["show", &http, &model],
        vec!["show", "HEAD^{tree}"],
        vec!["show", "0962721541726bab9fc582506856dce329d760ff"],
        vec!["show", &format!("{HEAD}:crates/does/not/exist.rs")],
        vec!["show", "nope:x"],
        vec!["show", &format!("{HEAD}:./x")],
        vec!["show", "nope"],
    ] {
        same(repo, &args);
    }
    refused(
        repo,
        &["show", "v0.0.976-base"],
        129,
        "git show 'v0.0.976-base^{commit}'",
    );
    same(repo, &["show", &http, "--", "x"]);
    refused(repo, &["show", "HEAD~1..HEAD"], 129, "git log A..B");
    for option in ["--name-only", "--name-status", "--numstat"] {
        refused(
            repo,
            &["show", option, HEAD],
            129,
            &format!("git log -1 {option} COMMIT"),
        );
    }
    for option in ["-U1", "--decorate"] {
        refused(
            repo,
            &["show", option, HEAD],
            129,
            "show COMMIT [-- PATH...]",
        );
    }
    for option in ["--stat=40", "--stat-width=40", "--shortstat"] {
        let got = refused(repo, &["show", option, HEAD], 129, "use --stat for");
        assert!(message(&got).contains("git log -1 --numstat COMMIT"));
    }
    refused(repo, &["show", "--format=%ar"], 129, "%ar");
    refused(repo, &["show", "--date=relative"], 129, "--date=iso-strict");
}

fn study(extra: &[&str]) -> Vec<String> {
    let mut args = vec!["diff".to_owned()];
    args.extend(STUDY_FLAGS.iter().map(|flag| (*flag).to_owned()));
    args.extend(extra.iter().map(|arg| (*arg).to_owned()));
    args
}

fn refs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

#[test]
fn the_pr_diff_matches_native() {
    let repo = pr976();
    let got = same(repo, &refs(&study(&[BASE, HEAD])));
    let text = String::from_utf8(got.stdout).expect("utf-8");
    assert_eq!(text.len(), 22_984);
    assert_eq!(text.matches("\ndiff --git ").count() + 1, 12);
    assert_eq!(
        text.lines().filter(|line| line.starts_with("@@ ")).count(),
        20
    );
    same(repo, &refs(&study(&[&format!("{BASE}..{HEAD}")])));
    same(repo, &["diff", BASE, HEAD]);
    same(repo, &["diff", "base", "pr/976"]);
    same(repo, &["diff", "v0.0.976-base", "HEAD"]);
    same(repo, &["diff", &format!("^{BASE}"), HEAD]);
    same(repo, &["diff", HEAD, BASE]);
    same(repo, &["diff", HEAD, HEAD]);
    same(repo, &["diff", "HEAD~1", "HEAD", "--", "crates"]);
}

#[test]
fn log_matches_native() {
    let repo = pr976();
    let range = format!("{BASE}..{HEAD}");
    for args in [
        vec!["log", "--format=%H %s", &range],
        vec!["log", "--pretty=format:%H %s", &range],
        vec!["log", &range],
        vec!["log", "HEAD", &format!("^{BASE}")],
        vec!["log", "--oneline", "-n", "5"],
        vec!["log"],
        vec!["log", "--pretty=short", "-3"],
        vec!["log", "--pretty=full", "-n3"],
        vec!["log", "--pretty=fuller", "--max-count=3"],
        vec!["log", "--pretty=oneline", "--max-count", "4"],
        vec![
            "log",
            "--first-parent",
            "--no-merges",
            "--format=%H",
            "HEAD",
        ],
        vec!["log", "--merges", "--format=%h %p %P", "HEAD"],
        vec!["log", "--reverse", "--format=%H", "-n", "7"],
        vec!["log", "--skip=3", "--format=%H", "-n", "4"],
        vec![
            "log",
            "--format=%H%n%T %t%n%an <%ae> %ad %at %ai %aI %as%n%cn <%ce> %cd %ct%n%s%n%b%%%x41%Q",
            "-n",
            "12",
        ],
        vec!["log", "--format=%B", &range],
        vec!["log", "--abbrev-commit", "-n", "2"],
        vec!["log", "--format=%H", "HEAD~3..HEAD~1"],
        vec!["log", "--format=%H", "HEAD~10..", "-n", "3"],
        vec!["log", "--format=%H", "..HEAD~2"],
        vec!["log", "--format=%H", "-n", "0"],
        vec!["log", "--format=%H", "nope..HEAD"],
        vec!["log", "--format=%H", &range, "extra"],
        vec![
            "log",
            "--format=%H",
            "0123456789abcdef0123456789abcdef01234567..HEAD",
        ],
    ] {
        same(repo, &args);
    }
    refused(repo, &["log", &format!("{BASE}...{HEAD}")], 129, "...");
    refused(repo, &["log", "--", "*.rs"], 129, "git log: glob");
    for (flag, hint) in [("--shortstat", "use --stat"), ("-p", "git show COMMIT")] {
        let got = refused(repo, &["log", flag], 129, &format!("'{flag}'"));
        assert!(message(&got).contains(hint));
    }
    refused(repo, &["log", "--graph"], 129, "it takes -n N");
    refused(repo, &["log", "--decorate=full"], 129, "use --decorate or");
    for date in ["--date=relative", "--date=iso8601", "--date=", "--date"] {
        let got = refused(repo, &["log", date], 129, date);
        for style in ["--date=short", "--date=iso ", "--date=iso-strict"] {
            assert!(message(&got).contains(style), "{}", message(&got));
        }
    }
    refused(repo, &["log", "--format=%ar"], 129, "%ar");
    refused(repo, &["log", "--no-pager"], 129, "--no-pager");
    refused(
        repo,
        &["show", "--no-pager", &format!("{HEAD}:Cargo.toml")],
        129,
        "--no-pager",
    );
}

#[test]
fn diff_pathspecs_match_native() {
    let repo = pr976();
    for path in PATHS {
        same(repo, &refs(&study(&[BASE, HEAD, "--", path])));
        same(
            repo,
            &refs(&study(&[&format!("{BASE}..{HEAD}"), "--", path])),
        );
    }
    for dir in [
        "crates/dekopon-model",
        "crates/dekopon-model/",
        "crates/dekopon-gatewayd/src/memory",
        "crates/dekopon-gatewayd/src/memory/",
        "crates",
        ".",
        "./crates/dekopon-model",
        "crates//dekopon-model",
        "crates/dekopon-model/src/../src",
    ] {
        same(repo, &refs(&study(&[BASE, HEAD, "--", dir])));
    }
    same(repo, &refs(&study(&[BASE, HEAD, "--", PATHS[2], PATHS[9]])));
    same(
        repo,
        &refs(&study(&[BASE, HEAD, "--", PATHS[9], PATHS[2], PATHS[9]])),
    );
    for nothing in [
        "crates/dekopon-gateway",
        "crates/dekopon-mode",
        "no/such/path.rs",
        "crates/dekopon-model/src/http.rs/",
    ] {
        let got = same(repo, &refs(&study(&[BASE, HEAD, "--", nothing])));
        assert!(got.stdout.is_empty() && got.error.is_none());
    }
    same(repo, &refs(&study(&[BASE, HEAD, "--", "--name-only"])));
}

#[test]
fn diff_flags_match_native() {
    let repo = pr976();
    let path = "crates/dekopon-model/src/http.rs";
    let dir = "crates/dekopon-gatewayd/";
    for flags in [
        vec!["--name-only"],
        vec!["--name-status"],
        vec!["--numstat"],
        vec!["-U0"],
        vec!["-U10"],
        vec!["--unified=1"],
        vec!["-U1", "-U5"],
        vec!["--numstat", "-U0"],
        vec!["-U0", "--numstat"],
        vec!["--numstat", "-U3"],
        vec!["--name-only", "--numstat"],
        vec!["--numstat", "--name-only"],
        vec!["--name-status", "-U0"],
        vec!["--name-only", "--name-status"],
        vec!["--stat"],
        vec!["--stat", "-p"],
        vec!["-u", "--stat"],
        vec!["--patch"],
        vec!["-p", "--numstat"],
        vec!["--numstat", "--stat"],
        vec!["--stat", "--numstat", "-p"],
        vec!["--stat", "-U0"],
        vec!["--stat", "--name-only"],
        vec!["--name-status", "--stat", "-p"],
    ] {
        let flags: Vec<&str> = flags.into_iter().collect();
        for spec in [&[][..], &["--", path][..], &["--", dir][..]] {
            let mut args = study(&flags);
            args.extend([BASE.to_owned(), HEAD.to_owned()]);
            args.extend(spec.iter().map(|arg| (*arg).to_owned()));
            same(repo, &refs(&args));
            let mut plain = vec!["diff"];
            plain.extend(&flags);
            plain.extend([BASE, HEAD]);
            plain.extend(spec);
            same(repo, &plain);
        }
    }
    same(repo, &["diff", BASE, HEAD, "--name-only", "--", path]);
    same(repo, &["diff", "--unified=x", BASE, HEAD]);
    same(repo, &["diff", "-U-1", BASE, HEAD]);
}

#[test]
fn diff_refusals_name_the_form() {
    let repo = pr976();
    let path = "crates/dekopon-model/src/http.rs";
    let got = same(repo, &["diff", BASE, HEAD, path]);
    let native_stderr = native(repo, &["diff", BASE, HEAD, path]).stderr;
    assert_eq!(format!("{}\n", message(&got)), native_stderr);
    assert!(message(&got).contains("Use '--' to separate paths from revisions"));
    same(repo, &["diff", "nope", HEAD]);
    same(repo, &["diff", BASE]);
    same(repo, &["diff"]);
    same(repo, &["diff", BASE, HEAD, "--", "/abs"]);
    same(repo, &["diff", BASE, HEAD, "--", "../x"]);
    for form in [
        "--stat=40",
        "--stat-width=40",
        "--stat-count=1",
        "--shortstat",
        "--compact-summary",
        "--summary",
        "--dirstat",
    ] {
        let got = refused(repo, &["diff", form, BASE, HEAD], 129, form);
        assert!(message(&got).contains("use --stat for native git's summary at 80 columns"));
        assert!(message(&got).contains("--numstat"));
    }
    refused(repo, &["diff", BASE, HEAD, "--", "*.rs"], 129, "*.rs");
    refused(
        repo,
        &["diff", BASE, HEAD, "--", "crates/*/src"],
        129,
        "glob",
    );
    refused(repo, &["diff", BASE, HEAD, "--", "src/?.rs"], 129, "glob");
    refused(repo, &["diff", BASE, HEAD, "--", "[a].rs"], 129, "glob");
    refused(repo, &["diff", BASE, HEAD, "--", ":!x"], 129, ":!x");
    refused(repo, &["diff", BASE, HEAD, "--", ":(glob)x"], 129, "magic");
    refused(repo, &["diff", "-M", BASE, HEAD], 129, "--no-renames");
    refused(
        repo,
        &["diff", "--find-renames", BASE, HEAD],
        129,
        "--find-renames",
    );
    refused(repo, &["diff", "--bogus", BASE, HEAD], 129, "--bogus");
    refused(repo, &["diff", "-z", BASE, HEAD], 129, "-z");
    for flag in [
        "--color",
        "--color=never",
        "--no-pager",
        "-U",
        "--unified",
        "--unified=",
    ] {
        refused(repo, &["diff", flag, BASE, HEAD], 129, &format!("'{flag}'"));
    }
    refused(
        repo,
        &["diff", &format!("{BASE}:{path}"), &format!("{HEAD}:{path}")],
        129,
        "not blobs",
    );
    let got = same(repo, &["diff", BASE, HEAD, "--", ""]);
    let native_stderr = native(repo, &["diff", BASE, HEAD, "--", ""]).stderr;
    assert_eq!(format!("{}\n", message(&got)), native_stderr);
    same(repo, &["diff", BASE, HEAD, "--", "crates", ""]);
    same(repo, &["diff", &format!("{BASE}...{HEAD}")]);
    same(repo, &["diff", "--stat", &format!("{BASE}...{HEAD}")]);
    refused(
        repo,
        &["diff", "HEAD~2", "HEAD~1", "HEAD"],
        129,
        "two revisions",
    );
}

#[test]
fn malformed_revisions_fail_as_native() {
    let repo = pr976();
    let path = "crates/dekopon-model/src/http.rs";
    for spec in [
        "HEAD~1x",
        "HEAD^x",
        "HEAD~1foo",
        "HEAD^{commit}garbage",
        "HEAD^{nope}",
        "HEAD~1\u{e9}",
        "HEAD^\u{e9}",
        "HEAD~~x",
        "HEAD^-x",
        "HEAD^{tree}~1",
    ] {
        same(repo, &["rev-parse", spec]);
        same(repo, &["rev-parse", "--verify", spec]);
        same(repo, &["log", "--format=%H", spec]);
        same(repo, &["diff", spec, HEAD]);
        same(repo, &["show", &format!("{spec}:{path}")]);
    }
    same(
        repo,
        &[
            "rev-parse",
            "HEAD~",
            "HEAD^",
            "HEAD~0",
            "HEAD^0",
            "HEAD~2^1~1",
        ],
    );
}

#[test]
fn parent_shorthands_are_refused_by_name() {
    let repo = pr976();
    same(repo, &["rev-parse", "HEAD^@"]);
    for spec in ["HEAD^!", "HEAD^-", "HEAD^-1"] {
        refused(repo, &["rev-parse", spec], 129, spec);
    }
    for spec in ["HEAD^@", "HEAD^!", "HEAD^-", "HEAD^-2", "^HEAD^@"] {
        refused(repo, &["log", spec], 129, spec);
        refused(repo, &["diff", spec], 129, spec);
        refused(repo, &["show", spec], 129, spec);
    }
}

const LITERAL_NAMES: [&str; 7] = [
    "file^-1", "file^@", "file^!", "file^-2", "file^-", "a..b", "a...b",
];

fn literal_names() -> &'static Path {
    static REPO: OnceLock<PathBuf> = OnceLock::new();
    REPO.get_or_init(|| {
        let repo = bare("literal-names.git");
        let mut entries: Vec<Entry<'_>> = LITERAL_NAMES
            .iter()
            .map(|name| file(name, name.as_bytes()))
            .collect();
        entries.extend([
            file("a", b"a\n"),
            file("a..HEAD", b"a range's spelling\n"),
            file("dir^-1/x", b"one\n"),
            file("dir^@/x", b"two\n"),
            file("dir^!/x", b"three\n"),
            file("dir^-2/x", b"four\n"),
            file("dir..a/x", b"five\n"),
            file("dir...b/x", b"six\n"),
        ]);
        let root = tree(&repo, &entries, "");
        let main = commit(&repo, &root, &[], "Literal names\n", "1700000000 +0000");
        set_ref(&repo, "refs/heads/main", &main);
        repo
    })
}

#[test]
fn literal_paths_are_not_revision_operators() {
    let repo = literal_names();
    for name in LITERAL_NAMES {
        let spec = format!("HEAD:{name}");
        let got = same(repo, &["show", &spec]);
        assert_eq!(got.stdout, name.as_bytes());
        same(repo, &["rev-parse", &spec]);
        same(repo, &["rev-parse", "--verify", &spec]);
    }
    same(
        repo,
        &["rev-parse", "HEAD:file^-1", "HEAD:a..b", "HEAD:a...b"],
    );
    for (old, new) in [
        ("dir^-1", "dir^-2"),
        ("dir^@", "dir^!"),
        ("dir^!", "dir^-1"),
        ("dir..a", "dir...b"),
    ] {
        let got = same(
            repo,
            &["diff", &format!("HEAD:{old}"), &format!("HEAD:{new}")],
        );
        assert!(!got.stdout.is_empty(), "diff {old} {new}");
    }
    for spec in [
        "HEAD^!:file^-1",
        "HEAD^@:file^@",
        "HEAD:dir..a..HEAD:dir...b",
        "HEAD...nope",
        "HEAD..HEAD^!",
    ] {
        same(repo, &["rev-parse", spec]);
        same(repo, &["diff", spec, "HEAD"]);
    }
    for spec in ["HEAD...nope", "HEAD..HEAD^!"] {
        same(repo, &["log", "--format=%H", spec]);
    }
    for args in [
        &["rev-parse", "HEAD:."][..],
        &["rev-parse", "^HEAD:.."],
        &["rev-parse", "--verify", "HEAD:."],
        &["rev-parse", "HEAD^-"],
        &["rev-parse", "--verify", "HEAD^-1"],
        &["show", "HEAD:."],
        &["diff", "HEAD:.", "HEAD"],
    ] {
        same(repo, args);
    }
    refused(repo, &["rev-parse", "HEAD^!"], 129, "HEAD^!");
    for command in ["rev-parse", "log"] {
        refused(repo, &[command, "HEAD...HEAD"], 129, "...");
    }
    same(repo, &["diff", "HEAD...HEAD"]);
}

#[test]
fn verification_mode_classifies_ranges_before_paths_as_native() {
    let repo = literal_names();
    for mode in ["--verify", "--short", "--short=10"] {
        for spec in ["HEAD:a..HEAD", "HEAD:a..b", "HEAD:nope..HEAD", "^HEAD"] {
            same(repo, &["rev-parse", mode, spec]);
        }
    }
    let repo = pr976();
    for args in [
        &["HEAD~1..HEAD"][..],
        &["HEAD~1..HEAD", "HEAD"],
        &["HEAD", "HEAD~1..HEAD"],
        &["HEAD~1..HEAD", "nope"],
        &["nope", "HEAD~1..HEAD"],
        &["HEAD^@"],
        &["HEAD^@", "HEAD"],
        &["nope^@"],
        &["HEAD", "HEAD"],
        &["HEAD:./x"],
    ] {
        for mode in ["--verify", "--short"] {
            let mut argv = vec!["rev-parse", mode];
            argv.extend(args);
            same(repo, &argv);
        }
    }
}

#[test]
fn rev_parse_classifies_a_shorthand_before_removing_its_negation() {
    let repo = pr976();
    for args in [
        &["^HEAD^@"][..],
        &["^HEAD^@", "HEAD"],
        &["HEAD", "^HEAD^@"],
        &["^HEAD^!"],
        &["^HEAD^-"],
        &["^HEAD^-1", "HEAD"],
        &["^HEAD~1..HEAD", "HEAD"],
        &["^HEAD^"],
        &["nope^@"],
        &["nope^!"],
        &["HEAD^-2"],
        &["HEAD^-9", "HEAD"],
    ] {
        for mode in [&[][..], &["--verify"], &["--short"], &["--short=10"]] {
            let mut argv = vec!["rev-parse"];
            argv.extend(mode);
            argv.extend(args);
            same(repo, &argv);
        }
    }
}

#[test]
fn a_bare_dotdot_is_a_range_only_after_a_double_dash() {
    let repo = pr976();
    let path = "crates/dekopon-model/src/http.rs";
    for args in [
        &["rev-parse", "--verify", ".."][..],
        &["rev-parse", "--verify", "HEAD", ".."],
        &["rev-parse", "--short", "HEAD", ".."],
        &["rev-parse", "--short=10", "..", "HEAD"],
        &["log", "--format=%H", ".."],
        &["diff", ".."],
    ] {
        same(repo, args);
    }
    for args in [
        &["log", "--format=%H", "..", "--"][..],
        &["diff", "..", "--", path],
        &["diff", "--numstat", "..", "--", path],
    ] {
        let got = same(repo, args);
        assert!(got.stdout.is_empty(), "{args:?}");
    }
}

#[test]
fn the_command_line_and_the_typed_input_refuse_the_same_repository_paths() {
    let repo = bare("selectors/app.git");
    let root = Dir::new(repo.parent().expect("parent"));
    for path in [
        "app.git",
        "./app.git",
        "app.git/",
        ".//app.git/.",
        "/app.git",
        "/",
        "..",
        "../app.git",
        "app.git/..",
        "x/../app.git",
        "./../app.git",
    ] {
        let argv = ["-C", path, "rev-parse"].map(str::to_owned);
        let refused = match provider::command::<GitProvider>(&argv, false) {
            CommandRunOutcome::Proposed { .. } => false,
            CommandRunOutcome::Failed { .. } => true,
            other => panic!("{path}: {other:?}"),
        };
        let typed = git(&root, Some(path), &["rev-parse"]);
        assert_eq!(message(&typed).contains("'..'"), refused, "{path}");
    }
}

#[test]
fn repository_paths_stay_in_the_workspace() {
    let repo = pr976();
    let root = Dir::new(repo.parent().unwrap());
    for (path, names) in [
        ("../pr976.git", ".."),
        ("/../pr976.git", ".."),
        ("x/../pr976.git", ".."),
    ] {
        let got = git(&root, Some(path), &["rev-parse", "HEAD"]);
        assert_eq!(status(&got), 128, "{path}");
        assert!(message(&got).contains(names), "{}", message(&got));
    }
    for path in ["./pr976.git/", "/pr976.git"] {
        let got = git(&root, Some(path), &["rev-parse", "HEAD"]);
        assert_eq!(got.stdout, format!("{HEAD}\n").as_bytes(), "{path}");
    }
    let got = git(&root, Some("missing.git"), &["rev-parse", "HEAD"]);
    assert!(message(&got).contains("cannot change to 'missing.git'"));
    let got = git(
        &Dir::new(repo.join("objects")),
        None,
        &["rev-parse", "HEAD"],
    );
    assert_eq!(
        message(&got),
        "fatal: not a git repository: the workspace root. Parent directories aren't searched"
    );
}

struct Entry<'a> {
    path: &'a str,
    mode: &'a str,
    bytes: &'a [u8],
}

const fn file<'a>(path: &'a str, bytes: &'a [u8]) -> Entry<'a> {
    Entry {
        path,
        mode: "100644",
        bytes,
    }
}

const fn entry<'a>(path: &'a str, mode: &'a str, bytes: &'a [u8]) -> Entry<'a> {
    Entry { path, mode, bytes }
}

fn piped(repo: &Path, args: &[&str], input: &[u8], env: &[(&str, &str)]) -> String {
    use std::io::Write as _;
    let mut child = native_git()
        .arg("-C")
        .arg(repo)
        .args(args)
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("git");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input)
        .expect("write");
    let output = child.wait_with_output().expect("git");
    assert!(output.status.success(), "git {args:?}");
    String::from_utf8(output.stdout)
        .expect("utf-8")
        .trim()
        .to_owned()
}

fn tree(repo: &Path, entries: &[Entry<'_>], prefix: &str) -> String {
    let mut lines: Vec<u8> = Vec::new();
    let mut dirs: Vec<&str> = Vec::new();
    for item in entries {
        let Some(rest) = item.path.strip_prefix(prefix) else {
            continue;
        };
        if let Some((dir, _)) = rest.split_once('/') {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
            continue;
        }
        let (kind, id) = if item.mode == "160000" {
            ("commit", String::from_utf8(item.bytes.to_vec()).unwrap())
        } else {
            (
                "blob",
                piped(repo, &["hash-object", "-w", "--stdin"], item.bytes, &[]),
            )
        };
        lines.extend(format!("{} {kind} {id}\t", item.mode).as_bytes());
        lines.extend(rest.as_bytes());
        lines.push(0);
    }
    for dir in dirs {
        let id = tree(repo, entries, &format!("{prefix}{dir}/"));
        lines.extend(format!("040000 tree {id}\t{dir}\0").as_bytes());
    }
    piped(repo, &["mktree", "--missing", "-z"], &lines, &[])
}

fn commit(repo: &Path, tree: &str, parents: &[&str], message: &str, when: &str) -> String {
    let mut args = vec!["commit-tree", tree];
    for parent in parents {
        args.extend(["-p", parent]);
    }
    let env = [
        ("GIT_AUTHOR_NAME", "Ada Author"),
        ("GIT_AUTHOR_EMAIL", "ada@example.com"),
        ("GIT_AUTHOR_DATE", when),
        ("GIT_COMMITTER_NAME", "Cy Committer"),
        ("GIT_COMMITTER_EMAIL", "cy@example.com"),
        ("GIT_COMMITTER_DATE", when),
    ];
    piped(repo, &args, message.as_bytes(), &env)
}

fn bare(name: &str) -> PathBuf {
    let repo = tmp().join("fixture").join(name);
    let _ = std::fs::remove_dir_all(&repo);
    std::fs::create_dir_all(&repo).unwrap();
    let init = native_git()
        .args(["init", "-q", "--bare", "-b", "main"])
        .arg(&repo)
        .status()
        .unwrap();
    assert!(init.success());
    repo
}

fn set_ref(repo: &Path, name: &str, id: &str) {
    write(&repo.join(name), format!("{id}\n").as_bytes());
}

const X_RS_OLD: &[u8] = b"use std::fmt;\n\nfn helper(value: u32) -> u32 {\n    value + 1\n}\n\npub fn a_function_with_a_very_long_name_that_goes_past_the_eighty_byte_funcname_cap\xc3\xa9(x: u32) {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n    let d = 4;\n    let e = 5;\n    let f = 6;\n    println!(\"{a}{b}{c}{d}{e}{f}{x}\");\n}\n\n\tfn tabbed() {}\n";
const X_RS_NEW: &[u8] = b"use std::fmt;\n\nfn helper(value: u32) -> u32 {\n    value + 2\n}\n\npub fn a_function_with_a_very_long_name_that_goes_past_the_eighty_byte_funcname_cap\xc3\xa9(x: u32) {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n    let d = 40;\n    let e = 5;\n    let f = 6;\n    println!(\"{a}{b}{c}{d}{e}{f}{x}\");\n}\n\n\tfn tabbed() { }\n";

fn slide(run: usize) -> Vec<u8> {
    let mut text = b"start\n".to_vec();
    text.extend(b"x\n".repeat(run));
    text.extend(b"end\n");
    for line in 0..300 {
        text.extend(format!("filler {line}\n").into_bytes());
    }
    text
}

fn synthetic() -> &'static (PathBuf, String, String) {
    static REPO: OnceLock<(PathBuf, String, String)> = OnceLock::new();
    REPO.get_or_init(|| {
        let repo = bare("synthetic.git");
        let gitlink_old = "1111111111111111111111111111111111111111";
        let gitlink_new = "2222222222222222222222222222222222222222";
        let (slide_old, slide_new) = (slide(1000), slide(1001));
        let old = [
            file("a.txt", b"one\ntwo\nthree\n"),
            file("mode.sh", b"echo hi\n"),
            file("gone.txt", b"bye\n"),
            file("link", b"target\n"),
            file("bin.dat", b"\0\x01binary"),
            file("dir file.txt", b"space\n"),
            file("caf\u{e9}.txt", b"accent\n"),
            file("tab\tname", b"tab\n"),
            file("quote\"d", b"q\n"),
            file("noeol.txt", b"a\nb"),
            file("df", b"file then dir\n"),
            file("sub/x.rs", X_RS_OLD),
            file("sub/deep/y.txt", b"y\n"),
            file("empty-gone", b""),
            file("grows", b""),
            entry("module", "160000", gitlink_old.as_bytes()),
            file("binary-mode", b"\0bin"),
            file("slide.txt", &slide_old),
        ];
        let new = [
            file("a.txt", b"one\n2\nthree\nfour\n"),
            entry("mode.sh", "100755", b"echo hi\n"),
            entry("link", "120000", b"target"),
            file("bin.dat", b"\0\x02binary"),
            file("dir file.txt", b"space changed\n"),
            file("caf\u{e9}.txt", b"accent changed\n"),
            file("tab\tname", b"tab changed\n"),
            file("quote\"d", b"q2\n"),
            file("noeol.txt", b"a\nc"),
            file("df/inner.txt", b"now a dir\n"),
            file("sub/x.rs", X_RS_NEW),
            file("sub/deep/y.txt", b"y\n"),
            file("new-empty", b""),
            file("added.txt", b"new\n"),
            file("grows", b"now\nhas\nlines\n"),
            entry("module", "160000", gitlink_new.as_bytes()),
            entry("binary-mode", "100755", b"\0bin"),
            file("slide.txt", &slide_new),
        ];
        let old_tree = tree(&repo, &old, "");
        let new_tree = tree(&repo, &new, "");
        let first = commit(
            &repo,
            &old_tree,
            &[],
            "\n\nFirst commit\twith a tab   \n\n   \nBody line one.\n\tIndented\twith tabs.\n\n\n",
            "1700000000 +0130",
        );
        let second = commit(
            &repo,
            &new_tree,
            &[&first],
            "Second commit\nwraps its subject\n\nTrailer: yes\n",
            "1700003600 -0800",
        );
        let side = commit(&repo, &old_tree, &[&first], "Side\n", "1700001800 +0000");
        let merge = commit(
            &repo,
            &new_tree,
            &[&second, &side],
            "Merge side into main\n",
            "1700007200 +0545",
        );
        set_ref(&repo, "refs/heads/main", &merge);
        (repo, first, second)
    })
}

#[test]
fn synthetic_diffs_match_native() {
    let (repo, first, second) = synthetic();
    let (first, second) = (first.as_str(), second.as_str());
    for flags in [
        vec![],
        vec!["--full-index"],
        vec!["--name-only"],
        vec!["--name-status"],
        vec!["--numstat"],
        vec!["-U0"],
        vec!["-U1"],
        vec!["-U10"],
        vec!["--numstat", "-U2"],
        vec!["--stat"],
        vec!["--stat", "-p"],
    ] {
        let mut args = vec!["diff"];
        args.extend(&flags);
        args.extend(["--no-renames", first, second]);
        same(repo, &args);
        let mut reverse = vec!["diff"];
        reverse.extend(&flags);
        reverse.extend(["--no-renames", second, first]);
        same(repo, &reverse);
    }
    for path in [
        "df",
        "df/",
        "sub",
        "sub/deep",
        "link",
        "dir file.txt",
        "caf\u{e9}.txt",
        "module",
    ] {
        same(repo, &["diff", "--no-renames", first, second, "--", path]);
        same(
            repo,
            &[
                "diff",
                "--no-renames",
                "--name-status",
                first,
                second,
                "--",
                path,
            ],
        );
    }
}

#[test]
fn a_missing_subtree_fails_only_walks_that_need_it() -> std::io::Result<()> {
    let repo = &bare("missing-subtree.git");
    let old = tree(repo, &[file("a", b"before")], "");
    let new = tree(repo, &[file("a", b"after"), file("z/file", b"added")], "");
    let first = commit(repo, &old, &[], "first\n", "1700000000 +0000");
    let second = commit(repo, &new, &[&first], "second\n", "1700000001 +0000");
    set_ref(repo, "refs/heads/main", &second);
    let loose = |id: &str| repo.join("objects").join(&id[..2]).join(&id[2..]);
    let subtree = piped(repo, &["rev-parse", "HEAD:z"], &[], &[]);
    std::fs::remove_file(loose(&subtree))?;

    let filtered = same(
        repo,
        &["diff", "--name-status", "HEAD~1", "HEAD", "--", "a"],
    );
    assert_eq!(filtered.stdout, b"M\ta\n");
    let log = run(repo, &["log", "-1", "--format=%s", "--", "a", "z"]);
    assert_eq!(status(&log), 0, "{}", message(&log));
    assert_eq!(log.stdout, b"second\n");

    same(repo, &["ls-tree", "HEAD"]);
    same(repo, &["ls-tree", "-r", "HEAD", "--", "a"]);
    let missing = format!("unable to read tree ({subtree})");
    refused(repo, &["ls-tree", "-r", "HEAD", "--", "z"], 128, &missing);
    refused(repo, &["diff", "HEAD~1", "HEAD"], 128, &missing);
    refused(repo, &["diff", "HEAD", "HEAD~1", "--", "z"], 128, &missing);
    refused(repo, &["log", "--", "z"], 128, &missing);
    same(repo, &["show", "HEAD", "--", "a"]);
    same(repo, &["log", "--name-only", "--", "a"]);

    std::fs::remove_file(loose(&new))?;
    same(repo, &["log", "--format=%s"]);
    let got = run(repo, &["log", "--name-only"]);
    assert_eq!(status(&got), 128);
    assert!(message(&got).contains(&format!("unable to read tree ({new})")));

    std::fs::remove_file(loose(&first))?;
    refused(
        repo,
        &["log"],
        128,
        &format!("Failed to traverse parents of commit {second}"),
    );
    Ok(())
}

#[test]
fn zero_context_trims_the_common_tail_as_native() {
    let (repo, first, second) = synthetic();
    let (first, second) = (first.as_str(), second.as_str());
    let got = same(repo, &["diff", "-U0", first, second, "--", "slide.txt"]);
    let text = String::from_utf8_lossy(&got.stdout);
    assert!(text.contains("@@ -39,0 +40 @@ x\n"), "{text}");
    let wider = same(repo, &["diff", "-U1", first, second, "--", "slide.txt"]);
    assert!(String::from_utf8_lossy(&wider.stdout).contains("@@ -1001,2 +1001,3 @@ x\n"));
    same(
        repo,
        &["diff", "-U0", "--numstat", "--no-renames", first, second],
    );
    same(
        repo,
        &["diff", "--unified=0", second, first, "--", "slide.txt"],
    );
}

fn counted(objects: usize) -> PathBuf {
    let repo = bare(&format!("abbrev-{objects}.git"));
    let mut stream = String::new();
    let data = |stream: &mut String, text: &str| {
        stream.push_str(&format!("data {}\n{text}\n", text.len()));
    };
    for blob in 0..objects - 6 {
        stream.push_str("blob\n");
        data(&mut stream, &format!("filler {blob}\n"));
    }
    for (round, when) in [(1, 1_700_000_000), (2, 1_700_000_100)] {
        stream.push_str(&format!(
            "commit refs/heads/main\ncommitter A <a@example.com> {when} +0000\n"
        ));
        data(&mut stream, &format!("round {round}\n"));
        stream.push_str("M 100644 inline a.txt\n");
        data(&mut stream, &format!("{round}\n"));
    }
    piped(&repo, &["fast-import", "--quiet"], stream.as_bytes(), &[]);
    let count = native(&repo, &["count-objects", "-v"]);
    let in_pack = String::from_utf8(count.stdout).unwrap();
    assert!(
        in_pack.contains(&format!("in-pack: {objects}\n")),
        "{in_pack}"
    );
    repo
}

#[test]
fn default_abbreviation_matches_native_at_band_edges() {
    for (objects, digits) in [(8_191, 7), (8_192, 7), (16_383, 7), (16_384, 8)] {
        let repo = counted(objects);
        let got = same(&repo, &["rev-parse", "--short", "HEAD"]);
        assert_eq!(got.stdout.len(), digits + 1, "{objects} objects");
        same(&repo, &["log", "--oneline"]);
        same(&repo, &["log", "--format=%h %t %p"]);
        same(&repo, &["diff", "HEAD~1", "HEAD"]);
    }
}

#[test]
fn synthetic_logs_and_shows_match_native() {
    let (repo, first, _) = synthetic();
    for args in [
        vec!["log"],
        vec!["log", "--pretty=short"],
        vec!["log", "--pretty=full"],
        vec!["log", "--pretty=fuller"],
        vec!["log", "--oneline"],
        vec!["log", "--format=%s|%b|%B|%ad|%ai|%aI|%cd|%cI|%as"],
        vec!["log", "--pretty=format:%h %p"],
        vec!["log", "--first-parent"],
        vec!["log", "--no-merges", "--format=%H"],
        vec!["log", "--merges", "--format=%H"],
        vec!["log", "main~1..main"],
        vec!["rev-parse", "main^@", "main^2", "main~1^{tree}"],
        vec!["show", "main:"],
        vec!["show", "main:sub", "main:df", "main:link", "main:module"],
        vec!["show", "main:bin.dat"],
        vec!["show", &format!("{first}:df")],
    ] {
        same(repo, &args);
    }
}

// A generated history: files moved, edited, split by name, duplicated and emptied, on two branches
// that merge now and then, with commit times that tie and run backwards.
fn generated(seed: u64, commits: usize) -> (PathBuf, Vec<String>) {
    use std::collections::BTreeMap;
    const DIRS: [&str; 5] = ["", "src/", "src/deep/", "docs/", "src/deep/er/"];
    const NAMES: [&str; 6] = ["mod.rs", "lib.rs", "a b.txt", "caf\u{e9}", "notes", "x"];
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut roll = move |sides: usize| -> usize {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state >> 33).unwrap() % sides
    };
    let mut fresh = 0;
    let mut content = |roll: &mut dyn FnMut(usize) -> usize| -> Vec<u8> {
        fresh += 1;
        let end = ["\n", "\n", "\n", "\r\n"][roll(4)];
        let mut bytes = Vec::new();
        for line in 0..roll(24) {
            let text = match roll(4) {
                0 => "}".to_owned(),
                1 => format!("shared line {line}"),
                _ => format!("file {fresh} line {line} {}", "long ".repeat(roll(30))),
            };
            bytes.extend(text.bytes());
            bytes.extend(end.bytes());
        }
        if roll(12) == 0 {
            bytes.push(0);
        }
        bytes
    };
    type Files = BTreeMap<String, (&'static str, Vec<u8>)>;
    let mut heads: [Files; 2] = [Files::new(), Files::new()];
    let mut tips: [Option<usize>; 2] = [None, None];
    let mut stream: Vec<u8> = Vec::new();
    let mut when = 1_700_000_000;
    for mark in 1..=commits {
        let side = usize::from(mark > 3 && roll(3) == 0);
        if tips[side].is_none() {
            heads[side] = heads[0].clone();
            tips[side] = tips[0];
        }
        let merged = tips[1 - side].filter(|other| Some(*other) != tips[side] && roll(5) == 0);
        if merged.is_some() {
            let other = heads[1 - side].clone();
            let whole = roll(3);
            for (path, file) in other {
                if whole == 0 || roll(2) == 0 {
                    heads[side].insert(path, file);
                }
            }
        }
        let files = &mut heads[side];
        for _ in 0..(if merged.is_some() { roll(2) } else { roll(7) }) {
            let picked =
                (!files.is_empty()).then(|| files.keys().nth(roll(files.len())).unwrap().clone());
            let place = format!("{}{}", DIRS[roll(5)], NAMES[roll(6)]);
            match (roll(6), picked) {
                (0 | 1, Some(from)) => {
                    let (mode, mut bytes) = files.remove(&from).unwrap();
                    for _ in 0..roll(4) {
                        let at = roll(bytes.len() + 1);
                        let end = (at + roll(200)).min(bytes.len());
                        bytes.splice(at..end, b"an edited line\n".iter().copied());
                    }
                    files.insert(place, (mode, bytes));
                }
                (2, Some(from)) => {
                    files.remove(&from);
                }
                (3, Some(from)) => {
                    let twin = files[&from].clone();
                    files.insert(place, twin);
                }
                (4, Some(from)) => {
                    let (mode, bytes) = files.get_mut(&from).unwrap();
                    *mode = ["100644", "100755"][roll(2)];
                    bytes.extend(b"appended\n");
                }
                _ => {
                    files.insert(place, ("100644", content(&mut roll)));
                }
            }
        }
        when += [0, 0, 60, 3600, -100][roll(5)];
        stream.extend(
            format!("commit refs/heads/side{side}\nmark :{mark}\ncommitter A <a@example.com> {when} +0000\ndata <<END\ncommit {mark}\nEND\n")
                .bytes(),
        );
        if let Some(tip) = tips[side] {
            stream.extend(format!("from :{tip}\n").bytes());
        }
        if let Some(other) = merged {
            stream.extend(format!("merge :{other}\n").bytes());
        }
        stream.extend(b"deleteall\n");
        for (path, (mode, bytes)) in files.iter() {
            stream.extend(format!("M {mode} inline {path}\ndata {}\n", bytes.len()).bytes());
            stream.extend(bytes);
            stream.push(b'\n');
        }
        tips[side] = Some(mark);
    }
    let repo = bare(&format!("generated-{seed}.git"));
    piped(&repo, &["fast-import", "--quiet"], &stream, &[]);
    let list = native(&repo, &["rev-list", "--branches"]);
    let ids: Vec<String> = String::from_utf8(list.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    set_ref(&repo, "refs/heads/main", &ids[0]);
    (repo, ids)
}

#[test]
fn a_generated_history_matches_native() {
    let (repo, ids) = generated(20, 60);
    let repo = &repo;
    for id in &ids {
        let parents = String::from_utf8(native(repo, &["log", "-1", "--format=%P", id]).stdout)
            .unwrap()
            .split_whitespace()
            .count();
        if parents < 2 {
            same(repo, &["show", id]);
            same(repo, &["show", "--no-renames", id]);
        }
        same(repo, &["show", "--stat", id]);
        same(repo, &["show", "--stat", "--no-renames", "--oneline", id]);
        if parents > 0 {
            let parent = format!("{id}~1");
            for flags in [
                &[][..],
                &["--name-status"],
                &["--numstat"],
                &["--name-only"],
                &["--stat"],
                &["--check"],
                &["--check", "--no-renames"],
            ] {
                let mut args = vec!["diff"];
                args.extend(flags);
                args.extend([parent.as_str(), id]);
                same(repo, &args);
            }
            same(repo, &["diff", "--name-status", &parent, id, "--", "src"]);
        }
    }
    let (old, new) = (ids[ids.len() / 2].as_str(), ids[0].as_str());
    let range = format!("{old}..{new}");
    let exclude = format!("^{old}");
    for paths in [
        &["src/lib.rs"][..],
        &["mod.rs"],
        &["src"],
        &["src/deep/"],
        &["docs", "notes"],
        &["src/lib.rs/"],
        &["never"],
        &["."],
    ] {
        for flags in [
            &[][..],
            &["-n", "2"],
            &["--first-parent"],
            &["--merges"],
            &["--no-merges", "--skip=1"],
            &["--reverse", "side0", "side1"],
            &[&range],
            &["--first-parent", &range],
            &["side0", "side1", &exclude],
            &["side0..side1"],
            &["side1..side0"],
        ] {
            let mut args = vec!["log", "--format=%H %P"];
            args.extend(flags);
            args.push("--");
            args.extend(paths);
            same(repo, &args);
        }
    }
}

fn moves() -> &'static (PathBuf, Vec<String>) {
    static REPO: OnceLock<(PathBuf, Vec<String>)> = OnceLock::new();
    REPO.get_or_init(|| {
        let repo = bare("moves.git");
        let lines = |from: usize, to: usize| -> Vec<u8> {
            (from..to)
                .flat_map(|line| format!("line number {line:03}\n").into_bytes())
                .collect()
        };
        let (whole, edited, half, under) = (
            lines(0, 40),
            [lines(0, 30), lines(100, 110)].concat(),
            [lines(0, 20), lines(100, 120)].concat(),
            [lines(0, 19), lines(100, 121)].concat(),
        );
        let steps: Vec<(&str, Vec<Entry<'_>>)> = vec![
            (
                "root",
                vec![file("src/a.rs", b"one\n"), file("keep", b"k\n")],
            ),
            (
                "several files",
                vec![
                    file("src/a.rs", &whole),
                    file("keep", b"kept\n"),
                    file("new", b"n\n"),
                ],
            ),
            (
                "pure rename",
                vec![file("src/b.rs", &whole), file("keep", b"kept\n")],
            ),
            (
                "rename with edits",
                vec![file("lib/deep/c.rs", &edited), file("keep", b"kept\n")],
            ),
            ("back", vec![file("a.rs", &whole), file("keep", b"kept\n")]),
            (
                "half alike",
                vec![file("d.rs", &half), file("keep", b"kept\n")],
            ),
            (
                "back again",
                vec![file("a.rs", &whole), file("keep", b"kept\n")],
            ),
            (
                "under half",
                vec![file("e.rs", &under), file("keep", b"kept\n")],
            ),
            (
                "mode and quoted name",
                vec![
                    entry("caf\u{e9}/e.rs", "100755", &under),
                    entry("link", "120000", b"keep"),
                    file("keep", b"kept\n"),
                ],
            ),
            (
                "link and binary",
                vec![
                    entry("moved link", "120000", b"keep"),
                    file("caf\u{e9}/e.rs", b"\0binary"),
                ],
            ),
        ];
        let mut commits: Vec<String> = Vec::new();
        for (message, entries) in &steps {
            let root = tree(&repo, entries, "");
            let parent: Vec<&str> = commits.last().map(String::as_str).into_iter().collect();
            let when = format!("{} +0000", 1_700_000_000 + commits.len());
            let id = commit(&repo, &root, &parent, &format!("{message}\n"), &when);
            commits.push(id);
        }
        set_ref(&repo, "refs/heads/main", commits.last().unwrap());
        (repo, commits)
    })
}

const LISTS: [&str; 4] = ["--name-only", "--name-status", "--numstat", "--stat"];

fn compare_lists(repo: &Path) {
    for flag in LISTS {
        for format in [
            &[][..],
            &["--oneline"],
            &["--format=%s"],
            &["--format="],
            &["--pretty=format:"],
            &["--pretty=format:%s"],
        ] {
            same(repo, &[&["log", flag][..], format].concat());
        }
    }
}

#[test]
fn log_lists_changed_files_as_native() {
    let (repo, _) = moves();
    compare_lists(repo);
    for flag in LISTS {
        same(repo, &["log", flag, "--format=", "--", "src/"]);
        same(repo, &["log", flag, "--reverse", "--", "keep", "a.rs"]);
        same(repo, &["log", "-1", flag, "main~7"]);
    }
    same(repo, &["log", "--name-status", "--no-renames"]);
    same(repo, &["log", "--numstat", "--stat", "--oneline", "-5"]);
    same(repo, &["log", "--name-status", "--name-only"]);
}

#[test]
fn show_of_paths_matches_native() {
    let (repo, ids) = moves();
    for flags in [
        &[][..],
        &["--stat", "--oneline"],
        &["-s"],
        &["-p", "--stat"],
    ] {
        for specs in [
            &[ids[0].as_str(), "--", "src/"][..],
            &[&ids[1], "--", "keep", "src/a.rs"],
            &[&ids[2], "--", "src"],
            &[&ids[2], "--", "src/b.rs"],
            &[&ids[3], "--", "keep"],
            &[&ids[3], &ids[1], &ids[2], &ids[0], "--", "keep"],
            &["--", "link"],
            &["HEAD", "--", "never"],
            &["HEAD", "--", "--stat"],
            &["HEAD", "--"],
        ] {
            same(repo, &[&["show"][..], flags, specs].concat());
        }
    }
    same(
        repo,
        &["show", "--format=%D%d", "HEAD~2", "HEAD", "--", "link"],
    );
    same(repo, &["show", "HEAD", "--", ""]);
    same(repo, &["show", "HEAD", "--", "../outside"]);
    refused(repo, &["show", "HEAD", "--", "*.rs"], 129, "git show: glob");
    refused(repo, &["show", "--", ":/src"], 129, "pathspec magic");
}

#[test]
fn show_of_a_commit_matches_native() {
    let (repo, commits) = moves();
    for id in commits {
        let got = same(repo, &["show", id]);
        assert!(!got.stdout.is_empty());
        same(repo, &["show", "--no-renames", "--no-color", id]);
    }
    let text = |id: &str| String::from_utf8(same(repo, &["show", id]).stdout).unwrap();
    assert_eq!(text(&commits[0]).matches("new file mode").count(), 2);
    assert_eq!(text(&commits[1]).matches("diff --git").count(), 3);
    for args in [
        &["show"][..],
        &["show", "main~3", "main", "main~3"],
        &["show", "main:keep", "main~1", "main:", "main~2"],
        &["show", &commits[2][..9]],
    ] {
        same(repo, args);
    }
}

#[test]
fn show_of_empty_and_merge_commits_matches_native() {
    let (repo, first, second) = synthetic();
    for spec in [first, second, "main^2", "main"] {
        same(repo, &["show", spec]);
    }
    same(repo, &["show", "main", "main^2", "main~1"]);

    let repo = &bare("conflict.git");
    let trees = [&b"base\n"[..], b"ours\n", b"theirs\n", b"both\n"]
        .map(|bytes| tree(repo, &[file("f", bytes)], ""));
    let when = "1700000000 +0000";
    let base = commit(repo, &trees[0], &[], "Base\n", when);
    let ours = commit(repo, &trees[1], &[&base], "Ours\n", when);
    let theirs = commit(repo, &trees[2], &[&base], "Theirs\n", when);
    let merge = commit(repo, &trees[3], &[&ours, &theirs], "Merge\n", when);
    let native = String::from_utf8(native(repo, &["show", &merge]).stdout).unwrap();
    let got = String::from_utf8(run(repo, &["show", &merge]).stdout).unwrap();
    assert_eq!(native.split_once("diff --cc").unwrap().0, got);
    same(repo, &["show", "--stat", &merge]);
    same(repo, &["show", "--stat", "--oneline", &merge, &ours]);
    let stat = run(repo, &["show", "--stat", &merge]).stdout;
    assert_eq!(run(repo, &["show", "-p", "--stat", &merge]).stdout, stat);
}

#[test]
fn renames_match_native() {
    let (repo, commits) = moves();
    let show = |flag: &str, at: usize| {
        let (old, new) = (&commits[at - 1], &commits[at]);
        let mut text = String::new();
        for (old, new) in [(old, new), (new, old)] {
            same(repo, &["diff", old, new]);
            same(repo, &["diff", "--no-renames", old, new]);
            for flag in ["--name-status", "--name-only", "--numstat", "--stat"] {
                same(repo, &["diff", flag, old, new]);
            }
        }
        let got = run(repo, &["diff", flag, old, new]);
        text.push_str(&String::from_utf8(got.stdout).unwrap());
        text
    };
    assert_eq!(
        show("--name-status", 2),
        "D\tnew\nR100\tsrc/a.rs\tsrc/b.rs\n"
    );
    assert!(show("--numstat", 2).contains("0\t0\tsrc/{a.rs => b.rs}\n"));
    assert_eq!(show("--name-status", 3), "R075\tsrc/b.rs\tlib/deep/c.rs\n");
    assert_eq!(show("--name-status", 5), "R050\ta.rs\td.rs\n");
    assert_eq!(show("--name-status", 7), "D\ta.rs\nA\te.rs\n");
    assert!(show("--name-status", 8).contains("R100\te.rs\t\"caf\\303\\251/e.rs\"\n"));
    assert!(show("--name-status", 9).contains("R100\tlink\tmoved link\n"));
    let got = same(
        repo,
        &[
            "diff",
            "--name-status",
            &commits[1],
            &commits[2],
            "--",
            "src/b.rs",
        ],
    );
    assert_eq!(got.stdout, b"A\tsrc/b.rs\n");
}

fn sized() -> &'static PathBuf {
    static REPO: OnceLock<PathBuf> = OnceLock::new();
    REPO.get_or_init(|| {
        let repo = bare("sized.git");
        let lines = |count: usize, text: &str| format!("{text}\n").repeat(count).into_bytes();
        let mut old: Vec<(String, Vec<u8>)> = Vec::new();
        let mut new: Vec<(String, Vec<u8>)> = Vec::new();
        for (name, before, after) in [
            ("ten", 0, 10),
            ("one-each", 1, 1),
            ("big", 900, 1200),
            ("lopsided", 1, 700),
            ("only-gone", 45, 0),
        ] {
            old.push((name.to_owned(), lines(before, "old")));
            new.push((name.to_owned(), lines(after, "new")));
        }
        for len in 30..=90_usize {
            let name = match len % 3 {
                0 => format!("len/{}", "n".repeat(len - 4)),
                1 => format!("len/{}/{}", "d".repeat(len - 14), "n".repeat(9)),
                _ => format!("len/{}/{}", "d".repeat(9), "n".repeat(len - 14)),
            };
            assert_eq!(name.len(), len);
            old.push((name.clone(), lines(len % 7, "old")));
            new.push((name, lines(len * len % 131 + 1, "new")));
        }
        old.push(("binary/changed".to_owned(), b"\0 23456789".to_vec()));
        new.push((
            "binary/changed".to_owned(),
            b"\0 234567890123456789".to_vec(),
        ));
        old.push(("binary/gone".to_owned(), [0; 123_456].to_vec()));
        new.push(("binary/new".to_owned(), vec![0, 1, 2]));
        old.push(("binary/grown".to_owned(), vec![0; 9]));
        new.push(("binary/grown".to_owned(), vec![0; 100_000]));
        old.push(("binary/moved-from".to_owned(), b"\0 moved".to_vec()));
        new.push(("binary/moved-to".to_owned(), b"\0 moved".to_vec()));
        old.push(("binary/became-text".to_owned(), b"\0".to_vec()));
        new.push(("binary/became-text".to_owned(), b"text\n".to_vec()));
        new.push(("empty/new".to_owned(), Vec::new()));
        old.push(("empty/changed".to_owned(), Vec::new()));
        new.push(("empty/changed".to_owned(), lines(3, "new")));
        let deep = "a/long/way/down/the/tree/of/a/large/project/src";
        old.push((format!("{deep}/old/name.rs"), lines(30, "moved")));
        new.push((format!("{deep}/new/name.rs"), lines(30, "moved")));
        old.push((format!("{deep}/caf\u{e9}/quoted.rs"), lines(2, "old")));
        new.push((format!("{deep}/caf\u{e9}/quoted.rs"), lines(2, "new")));
        let when = "1700000000 +0000";
        let mut parent: Option<String> = None;
        for files in [&old, &new] {
            let entries: Vec<Entry<'_>> =
                files.iter().map(|(name, data)| file(name, data)).collect();
            let root = tree(&repo, &entries, "");
            let parents: Vec<&str> = parent.iter().map(String::as_str).collect();
            parent = Some(commit(&repo, &root, &parents, "Sizes\n", when));
        }
        set_ref(&repo, "refs/heads/main", &parent.unwrap());
        repo
    })
}

#[test]
fn stat_matches_native_at_every_size_and_name_length() {
    let repo = sized();
    let stat = |old: &str, new: &str, paths: &[&str]| {
        let mut args = vec!["diff", "--stat", old, new, "--"];
        args.extend(paths);
        String::from_utf8(same(repo, &args).stdout).unwrap()
    };
    let names = native(repo, &["ls-tree", "-r", "--name-only", "-z", "main"]).stdout;
    let names = String::from_utf8(names).unwrap();
    let (mut cut, mut names_seen) = (0, 0);
    for name in names.split_terminator('\0') {
        names_seen += 1;
        cut += usize::from(stat("main~1", "main", &[name]).contains(" ..."));
        stat("main", "main~1", &[name]);
        stat("main~1", "main", &[name, "big"]);
        stat("main~1", "main", &[name, "binary/changed"]);
        stat("main~1", "main", &[name, "binary/gone", "ten"]);
    }
    assert!(cut > 5 && cut < names_seen - 20, "{cut} of {names_seen}");
    for (old, new) in [("main~1", "main"), ("main", "main~1")] {
        for paths in [
            &[][..],
            &["binary"],
            &["empty"],
            &["a"],
            &["ten", "one-each"],
        ] {
            stat(old, new, paths);
        }
        same(repo, &["diff", "--stat", "--no-renames", old, new]);
        same(repo, &["diff", "--stat", "-p", old, new]);
    }
    let binary = stat("main~1", "main", &["binary"]);
    assert!(binary.contains("| Bin 10 -> 20 bytes\n"), "{binary}");
    assert!(binary.contains("{moved-from => moved-to} | Bin\n"));
    let empty = stat("main~1", "main", &["empty/new"]);
    assert!(empty.ends_with("1 file changed, 0 insertions(+), 0 deletions(-)\n"));
    assert!(stat("main~1", "main", &["a"]).contains("{old => new}/name.rs"));
    assert_eq!(stat("main", "main", &[]), "");
}

#[test]
fn show_prints_what_its_options_ask_for_as_native() {
    let repo = &bare("shown.git");
    let when = "1700000000 +0000";
    let root = tree(repo, &[file("f", b"f\n")], "");
    let left = tree(repo, &[file("f", b"f\n"), file("dir/left", b"l\n")], "");
    let right = tree(repo, &[file("f", b"changed\n")], "");
    let both = tree(
        repo,
        &[file("f", b"changed\n"), file("dir/left", b"l\n")],
        "",
    );
    let root = &commit(repo, &root, &[], "Root\n\nWith a body.\n", when);
    let ours = &commit(repo, &left, &[root], "Ours\n", when);
    let theirs = &commit(repo, &right, &[root], "Theirs\n", when);
    let merge = &commit(repo, &both, &[ours, theirs], "Merge\n", when);
    let kept = &commit(repo, &left, &[ours, theirs], "Keep ours\n", when);
    let idle = &commit(repo, &both, &[merge], "Nothing\n", when);
    let [root, ours, theirs, merge, kept, idle] =
        [root, ours, theirs, merge, kept, idle].map(String::as_str);
    set_ref(repo, "refs/heads/main", idle);
    compare_lists(repo);
    same(repo, &["log", "--first-parent", "--stat"]);
    same(repo, &["log", "--name-status", "--", "f", "dir"]);
    for path in ["f", "dir", ".", "never"] {
        same(repo, &["show", merge, "--", path]);
        same(repo, &["show", "--stat", "--oneline", merge, "--", path]);
    }
    for args in [
        &["show", merge][..],
        &["show", "-p", merge],
        &["show", "--stat", "-p", merge],
    ] {
        assert_eq!(
            same(repo, args).notice,
            Some(format!(
                "git show: a merge prints no patch. For what it brought in: git -C shown.git diff {merge}^1 {merge}\n"
            ))
        );
    }
    assert!(same(repo, &["show", "-s", merge]).notice.is_none());
    assert!(same(repo, &["show", "--stat", merge]).notice.is_none());
    assert!(
        !same(repo, &["diff", &format!("{merge}^1"), merge])
            .stdout
            .is_empty()
    );
    let formats = [
        &[][..],
        &["--oneline"],
        &["--format="],
        &["--format=%h"],
        &["--format=%b"],
        &["--pretty=format:%h"],
        &["--pretty=format:"],
        &["--pretty=tformat:"],
        &["--pretty=short", "--abbrev-commit"],
        &["--pretty=fuller", "--date=short"],
        &["--date=iso"],
        &["--date=iso-strict", "--format=%ad %cd %ai"],
        &["--no-decorate", "--no-notes", "--pretty"],
    ];
    for format in formats {
        for flags in [
            &[][..],
            &["--stat"],
            &["-p"],
            &["-u"],
            &["--patch"],
            &["--stat", "-p"],
            &["-s"],
            &["--no-patch"],
            &["-s", "--stat"],
            &["--stat", "-s"],
            &["--stat", "-s", "-p"],
            &["-p", "-s", "--stat", "--no-renames"],
        ] {
            for specs in [
                &[ours][..],
                &[merge],
                &[root, merge, idle, kept, theirs, root],
                &[ours, "main:", "main:f", merge, "main:dir"],
            ] {
                let mut args = vec!["show"];
                args.extend(flags);
                args.extend(format);
                args.extend(specs);
                same(repo, &args);
            }
        }
    }
    let got = same(repo, &["show", "-s", "--format=%h", ours]);
    assert_eq!(got.stdout, format!("{}\n", &ours[..7]).as_bytes());
    let got = same(repo, &["show", "--stat", "--format=", merge]);
    assert_eq!(
        String::from_utf8(got.stdout).unwrap(),
        " f | 2 +-\n 1 file changed, 1 insertion(+), 1 deletion(-)\n"
    );
}

fn decorated() -> PathBuf {
    let (origin, commits) = moves();
    let repo = tmp().join("fixture/decorated.git");
    let _ = std::fs::remove_dir_all(&repo);
    let cloned = native_git()
        .args(["clone", "-q", "--bare"])
        .arg(origin)
        .arg(&repo)
        .status()
        .unwrap();
    assert!(cloned.success());
    let (tip, older) = (commits[9].as_str(), commits[4].as_str());
    let who = [
        ("GIT_COMMITTER_NAME", "Cy Committer"),
        ("GIT_COMMITTER_EMAIL", "cy@example.com"),
        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
    ];
    for (name, target) in [
        ("v1", tip),
        ("nested", "v1"),
        ("v0", older),
        ("words", "main~1:keep"),
    ] {
        piped(
            &repo,
            &[
                "-c",
                "advice.nestedTag=false",
                "tag",
                "-a",
                name,
                "-m",
                "x",
                target,
            ],
            b"",
            &who,
        );
    }
    let root = tree(&repo, &[file("f", b"f\n")], "");
    let apart = commit(&repo, &root, &[older], "Apart\n", "1700000005 +0000");
    for (name, id) in [
        ("refs/tags/light", tip),
        ("refs/heads/alike", tip),
        ("refs/heads/topic/deep", older),
        ("refs/remotes/origin/main", tip),
        ("refs/remotes/origin/topic", older),
        ("refs/stash", older),
        ("refs/notes/commits", older),
        ("refs/pull/7/head", tip),
        (&format!("refs/fetched/{apart}"), &apart),
    ] {
        piped(&repo, &["update-ref", name, id], b"", &[]);
    }
    piped(&repo, &["pack-refs", "--all"], b"", &[]);
    write(
        &repo.join("refs/remotes/origin/HEAD"),
        b"ref: refs/remotes/origin/main\n",
    );
    set_ref(&repo, "refs/heads/loose", tip);
    repo
}

#[test]
fn log_decorates_and_starts_from_every_ref_as_native() {
    let repo = &decorated();
    let decorated = |args: &[&str]| String::from_utf8(same(repo, args).stdout).unwrap();
    let head = decorated(&["log", "--oneline", "--decorate", "-1"]);
    assert!(
        head.contains(
            " (HEAD -> main, tag: v1, tag: nested, tag: light, origin/main, origin/HEAD, loose, alike) "
        ),
        "{head}"
    );
    let every = [
        &["--decorate"][..],
        &["--all"],
        &["--date=short"],
        &["--date=iso"],
        &["--date=iso-strict"],
        &["--decorate", "--all", "--date=short"],
        &["--no-decorate", "--decorate"],
        &["--decorate", "--no-decorate"],
        &["--all", "-n", "3"],
        &["--all", "--reverse", "--skip=1"],
        &["main~8", "--all", "--no-merges"],
        &["--all", "^main~3"],
        &["--all", "--decorate", "--", "keep"],
    ];
    let formats = [
        &[][..],
        &["--oneline"],
        &["--pretty=short"],
        &["--pretty=fuller"],
        &["--abbrev-commit"],
        &["--format=%h %ad %cd %ai %as"],
        &["--format=%H %D %s"],
        &["--pretty=format:%h%d %s"],
        &["--format="],
        &["--pretty=format:"],
    ];
    let matrix = |repo: &Path| {
        for flags in every {
            for format in formats {
                let mut args = vec!["log"];
                args.extend(format);
                args.extend(flags);
                same(repo, &args);
            }
        }
    };
    matrix(repo);
    assert!(decorated(&["log", "--all", "--format=%s"]).contains("Apart\n"));
    assert!(!decorated(&["log", "--format=%s"]).contains("Apart\n"));

    let root = tree(repo, &[file("f", b"detached\n")], "");
    let detached = commit(repo, &root, &["main"], "Detached\n", "1700000100 +0000");
    write(&repo.join("HEAD"), format!("{detached}\n").as_bytes());
    matrix(repo);
    assert!(decorated(&["log", "--all", "--decorate", "--oneline"]).contains(" (HEAD) Detached"));

    set_ref(repo, "refs/heads/broken", &"1".repeat(40));
    same(repo, &["log", "--all"]);
    same(repo, &["log", "--decorate"]);

    let empty = &bare("empty.git");
    same(empty, &["log", "--all"]);
    same(empty, &["log", "--decorate"]);
}

#[test]
fn of_two_equally_alike_sources_the_one_native_picks_wins() {
    let repo = bare("rename-ties.git");
    let lines = |kept: usize, name: &str| -> Vec<u8> {
        (0..40)
            .map(|line| {
                let owner = if line < kept { "same" } else { name };
                format!("{owner:<8} {line:02}\n")
            })
            .collect::<String>()
            .into_bytes()
    };
    let files = |names: &[(&str, usize)]| -> Vec<(String, Vec<u8>)> {
        names
            .iter()
            .map(|(name, kept)| ((*name).to_owned(), lines(*kept, name)))
            .collect()
    };
    let new = files(&[("z", 40)]);
    // `a` to `d` fill git's four slots; `e` and `f` tie, and land where the worst of them were.
    for (at, old) in [
        files(&[("a", 8), ("b", 0), ("c", 8), ("d", 8), ("e", 24), ("f", 24)]),
        files(&[("a", 8), ("b", 8), ("c", 8), ("d", 0), ("e", 24), ("f", 24)]),
        files(&[("e", 24), ("f", 24)]),
    ]
    .iter()
    .enumerate()
    {
        let of = |files: &[(String, Vec<u8>)]| {
            let entries: Vec<Entry<'_>> =
                files.iter().map(|(name, data)| file(name, data)).collect();
            tree(&repo, &entries, "")
        };
        let when = "1700000000 +0000";
        let first = commit(&repo, &of(old), &[], "old\n", when);
        let second = commit(&repo, &of(&new), &[&first], "new\n", when);
        let got = same(&repo, &["diff", "--name-status", &first, &second]);
        let text = String::from_utf8(got.stdout).unwrap();
        let winner = if at < 2 { "f" } else { "e" };
        assert!(
            text.contains(&format!("R060\t{winner}\tz\n")),
            "{at}: {text}"
        );
    }
}

#[test]
fn past_the_rename_limit_only_identical_and_uniquely_named_files_pair() {
    for (count, found) in [(1_000, 3), (1_001, 2)] {
        let repo = bare(&format!("rename-limit-{count}.git"));
        let (long, edited) = ("a longer line\n".repeat(9), "b line\n".repeat(9));
        let mut stream = String::new();
        for (side, pad) in [("old", ""), ("new", "far longer than the old files are\n")] {
            stream.push_str(
                "commit refs/heads/main\ncommitter A <a@example.com> 1700000000 +0000\ndata 2\nm\ndeleteall\n",
            );
            let mut put = |path: &str, text: &str| {
                stream.push_str(&format!(
                    "M 100644 inline {side}{path}\ndata {}\n{text}\n",
                    text.len()
                ));
            };
            for at in 1..count {
                put(&format!("{at}/x"), &format!("{at}\n{pad}"));
            }
            put("same/x", &long);
            put("named/only", &format!("{edited}{side}\n"));
            put("alike/x", &format!("{long}{edited}{side}\n"));
        }
        piped(&repo, &["fast-import", "--quiet"], stream.as_bytes(), &[]);
        let got = same(&repo, &["diff", "--name-status", "main~1", "main"]);
        let text = String::from_utf8(got.stdout).unwrap();
        let pairs = text.lines().filter(|line| line.starts_with('R')).count();
        assert_eq!(pairs, found, "{count}");
    }
}

#[test]
fn log_of_a_path_matches_native() {
    let (repo, _) = moves();
    let listed = |path: &str| {
        let got = same(repo, &["log", "--format=%s", "--", path]);
        String::from_utf8(got.stdout).unwrap()
    };
    assert_eq!(listed("src/a.rs"), "pure rename\nseveral files\nroot\n");
    assert_eq!(listed("never"), "");
    for args in [
        &["log", "--", "src/a.rs"][..],
        &["log", "--oneline", "-n", "1", "--", "src"],
        &["log", "--reverse", "--", "keep", "a.rs"],
        &["log", "main~7..main", "--", "a.rs"],
        &["log", "main~7", "--", "src/"],
        &["log", "--"],
        &["log", "--", ""],
        &["log", "--", "../x"],
        &["log", "src/a.rs"],
    ] {
        same(repo, args);
    }
}

fn shallow_clone(name: &str) -> PathBuf {
    let (origin, _) = moves();
    let repo = tmp().join("fixture").join(name);
    let _ = std::fs::remove_dir_all(&repo);
    let cloned = native_git()
        .args(["clone", "-q", "--bare", "--depth", "2"])
        .arg(format!("file://{}", origin.display()))
        .arg(&repo)
        .status()
        .unwrap();
    assert!(cloned.success());
    repo
}

#[test]
fn lists_and_show_use_the_linked_worktrees_head() {
    let (repo, ids) = moves();
    let linked = tmp().join("fixture/linked");
    let gitdir = repo.join("worktrees/linked");
    write(
        &linked.join(".git"),
        b"gitdir: ../moves.git/worktrees/linked\n",
    );
    write(&gitdir.join("commondir"), b"../..\n");
    set_ref(&gitdir, "HEAD", &ids[2]);
    for flag in LISTS {
        same(&linked, &["log", flag, "--oneline", "--", "src"]);
    }
    same(&linked, &["show", "HEAD", "--", "src"]);
    same(
        &linked,
        &["show", "--stat", "--oneline", "HEAD", "--", "src"],
    );
}

#[test]
fn shallow_log_omits_only_the_unavailable_list() {
    let repo = shallow_clone("shallow-log.git");
    let (_, ids) = moves();
    let oldest = &ids[ids.len() - 2];
    for flag in LISTS {
        let got = run(&repo, &["log", flag, "--format=%s"]);
        assert_eq!(status(&got), 0, "{}", message(&got));
        let mut expected = native(&repo, &["log", "-1", flag, "--format=%s"]).stdout;
        expected.extend(native(&repo, &["log", "-1", "--format=%s", oldest]).stdout);
        assert_eq!(got.stdout, expected);
        let notice = got.notice.unwrap();
        assert!(
            notice.contains("this clone stops here (2 commits)"),
            "{notice}"
        );
        assert!(notice.contains("parent"), "{notice}");
        assert!(
            notice.contains(&format!("fetch --deepen 200 origin {oldest}")),
            "{notice}"
        );
    }
    assert!(same(&repo, &["log", "-1", "--name-only"]).notice.is_none());
}

#[test]
fn a_shallow_clones_oldest_commit_says_to_deepen() {
    let repo = shallow_clone("shallow.git");
    let (_, commits) = moves();
    let (oldest, newest) = (&commits[commits.len() - 2], &commits[commits.len() - 1]);
    same(&repo, &["show", newest]);
    let message = native(&repo, &["log", "-1", oldest]).stdout;
    let hint = format!(
        "This clone is shallow and does not hold this commit's parent, so there is no patch to show. Run git fetch --deepen 1 origin {oldest}, then show it again.\n"
    );
    let root = git(&Dir::new(&repo), None, &["show", oldest]);
    assert!(root.stdout.ends_with(hint.as_bytes()));
    let hint = hint.replace("git fetch", "git -C shallow.git fetch");
    for spec in [oldest.as_str(), &oldest[..8], "main~1"] {
        let got = run(&repo, &["show", spec]);
        assert_eq!(status(&got), 0);
        let rest = got.stdout.strip_prefix(message.as_slice()).unwrap();
        assert_eq!(String::from_utf8_lossy(rest), format!("\n{hint}"));
    }
    let shown = |args: &[&str]| String::from_utf8(run(&repo, args).stdout).unwrap();
    let message = String::from_utf8(message).unwrap();
    assert_eq!(
        shown(&["show", "--stat", "main~1"]),
        format!("{message}\n{hint}")
    );
    assert_eq!(shown(&["show", "--format=", "--stat", "main~1"]), hint);
    assert_eq!(
        shown(&["show", "--oneline", "main~1"]),
        format!("{} mode and quoted name\n{hint}", &oldest[..7])
    );
    let got = same(&repo, &["show", "-s", "main~1"]);
    assert_eq!(got.stdout, message.as_bytes());
    same(&repo, &["show", "--stat", newest]);

    set_ref(&repo, &format!("refs/fetched/{oldest}"), oldest);
    let got = same(&repo, &["log", "--oneline", "--decorate"]);
    assert!(String::from_utf8_lossy(&got.stdout).contains(" (grafted) mode and quoted"));
    set_ref(&repo, "refs/tags/cut", oldest);
    set_ref(&repo, "refs/heads/main", oldest);
    let got = same(&repo, &["log", "--decorate", "--all"]);
    assert!(String::from_utf8_lossy(&got.stdout).contains(" (grafted, HEAD -> main, tag: cut)"));
    set_ref(&repo, "refs/heads/main", newest);
    let got = same(&repo, &["log", "--format=%H", "--", "keep"]);
    assert_eq!(got.stdout, format!("{newest}\n{oldest}\n").as_bytes());
    same(&repo, &["show", "main~1:keep"]);

    let root = bare("shallow-root.git");
    let only = tree(&root, &[file("f", b"f\n")], "");
    let only = commit(&root, &only, &[], "Root\n", "1700000000 +0000");
    write(&root.join("shallow"), format!("{only}\n").as_bytes());
    let got = same(&root, &["show", &only]);
    assert!(String::from_utf8_lossy(&got.stdout).contains("new file mode"));
}

#[test]
fn a_revision_past_the_end_of_a_shallow_clone_says_how_far_to_deepen() {
    let repo = &shallow_clone("edge.git");
    let cut = std::fs::read_to_string(repo.join("shallow")).unwrap();
    let cut = cut.trim_end();
    assert_eq!(cut.len(), 40, "the fixture is cut at one commit");
    for (rev, missing) in [
        ("HEAD~999".to_owned(), 998),
        (format!("{cut}^"), 1),
        (format!("{}~", &cut[..8]), 1),
        (format!("{cut}^2"), 1),
        (format!("{cut}~5"), 5),
        (format!("{cut}^0^^"), 2),
        (format!("{cut}~2^2^{{commit}}~3^0^{{}}"), 6),
        (format!("{cut}^{{commit}}^^{{tree}}"), 1),
        (format!("{cut}~4294967295"), u32::MAX),
    ] {
        let refusal = format!(
            "fatal: This clone is shallow and does not hold the parent of commit {cut}. Run git fetch --deepen {missing} origin {cut}, then try again."
        );
        let root = git(&Dir::new(repo), None, &["diff", &rev, "HEAD"]);
        assert_eq!(message(&root), refusal);
        let refusal = refusal.replace("git fetch", "git -C edge.git fetch");
        let (not, path) = (format!("^{rev}"), format!("{rev}:README.md"));
        for args in [
            &["rev-parse", &rev][..],
            &["rev-parse", "--verify", &rev],
            &["rev-parse", "--short", &path],
            &["log", "-n", "1", &rev],
            &["log", "HEAD", &not],
            &["show", "-s", &rev],
            &["show", &path],
            &["diff", &rev, "HEAD"],
            &["diff", "HEAD", &not, "--", "README.md"],
        ] {
            let got = run(repo, args);
            assert_eq!((status(&got), message(&got)), (128, refusal.clone()));
        }
    }

    for range in [format!("{cut}~1..HEAD"), format!("HEAD...{cut}^")] {
        let got = same(repo, &["rev-parse", &range]);
        let error = message(&got);
        assert!(error.starts_with(&native(repo, &["rev-parse", &range]).stderr));
        assert!(error.contains(&format!("git -C edge.git fetch --deepen 1 origin {cut}")));
    }

    for tail in [
        "~1x",
        "~1^{nope}",
        "~1^{blob}",
        "~1^{commit",
        "~1^@",
        "~4294967295^",
        "~99999999999999999999",
    ] {
        let rev = format!("{cut}{tail}");
        let got = same(repo, &["rev-parse", &rev]);
        let theirs = native(repo, &["rev-parse", &rev]).stderr;
        assert_eq!(format!("{}\n", message(&got)), theirs);
    }

    let (whole, commits) = moves();
    let root = bare("shallow-first.git");
    let only = tree(&root, &[file("f", b"f\n")], "");
    let only = commit(&root, &only, &[], "Root\n", "1700000000 +0000");
    set_ref(&root, "refs/heads/main", &only);
    write(&root.join("shallow"), format!("{only}\n").as_bytes());
    let past = format!("main~{}", commits.len());
    for (repo, rev) in [
        (whole, past.as_str()),
        (whole, &format!("{}^", commits[0])),
        (&root, "main~1"),
        (&root, "main^"),
    ] {
        for args in [
            &["rev-parse", rev][..],
            &["rev-parse", "--verify", rev],
            &["log", rev],
            &["show", rev],
            &["diff", rev, "main"],
        ] {
            let got = same(repo, args);
            assert_eq!(
                format!("{}\n", message(&got)),
                native(repo, args).stderr,
                "{args:?}"
            );
        }
    }
}

#[test]
fn hash_matches_native() {
    for data in [&b""[..], b"hello\n", b"\0\x01\x02", X_RS_OLD] {
        let repo = tmp();
        let expected = piped(&repo, &["hash-object", "--stdin"], data, &[]);
        assert_eq!(dekopon_git_provider::hash(data), expected);
    }
}

// `diff --check` over each whitespace error and marker, alone and together, then over 300 random
// edits, where the lines that count as added depend on how the diff is taken.
#[test]
fn diff_check_matches_native() {
    let repo = &bare("check.git");
    let when = "1700000000 +0000";
    let pair = |old: &[Entry<'_>], new: &[Entry<'_>]| {
        let old = tree(repo, old, "");
        let new = tree(repo, new, "");
        [
            commit(repo, &old, &[], "old\n", when),
            commit(repo, &new, &[], "new\n", when),
        ]
    };
    let gitlink = "1111111111111111111111111111111111111111";
    let moved = b"a line\n".repeat(20);
    let moved_and_edited = [&moved[..], b"end \n"].concat();
    let markers: String = ["<<<<<<<", ">>>>>>>", "=======", "|||||||"]
        .iter()
        .flat_map(|marker| {
            ["", " ", " x", "\t", "\r", "x", &marker[..1]].map(|end| format!("{marker}{end}\n"))
        })
        .collect::<String>()
        + "=======";
    let old = [
        file("edited", b"one\nbad already \ntwo\n"),
        file("moved from", &moved),
        file("binary now", b"text\n"),
        file("was binary", b"\0\n"),
        file("deleted", b"was bad \n"),
        file("blank before", b"a\n\n"),
        file("more blank", b"a\n\n"),
        file("kind", b"target"),
    ];
    let new = [
        file("edited", b"zero\t\none\nbad already \n<<<<<<< ours\ntwo\n"),
        file("moved to", &moved_and_edited),
        file("binary now", b"text \n\0"),
        file("was binary", b"now text \n"),
        file("blank before", b"b\n\n"),
        file("more blank", b"a\n\n \n\t\n"),
        file("markers", markers.as_bytes()),
        file("indent", b" \tx\n\t \tx \n\t\t x\n x \t y\n  \t\n"),
        file("cr", b"dos\r\n"),
        file("no newline", b"end "),
        file("only blank", b"\n"),
        file("only blanks", b"\n\n\n"),
        file("no text", b""),
        file("sub/caf\u{e9} \"x\"", b"bad \n"),
        entry("kind", "120000", b"tar get "),
        entry("module", "160000", gitlink.as_bytes()),
    ];
    let [old, new] = pair(&old, &new);
    let (old, new) = (old.as_str(), new.as_str());
    let got = same(repo, &["diff", "--check", old, new]);
    assert_eq!(status(&got), 2);
    assert!(message(&got).starts_with("git diff --check: "));
    let text = String::from_utf8_lossy(&got.stdout);
    for line in [
        "edited:1: trailing whitespace.\n+zero\t\n",
        "edited:4: leftover conflict marker\n",
        "indent:2: trailing whitespace, space before tab in indent.\n",
        "more blank:2: new blank line at EOF.\n",
        "moved to:21: trailing whitespace.\n+end \n",
        "sub/caf\u{e9} \"x\":1: trailing whitespace.\n",
    ] {
        assert!(text.contains(line), "{line:?}: {text}");
    }
    assert!(!text.contains("bad already"), "{text}");
    for args in [
        &["--check", "--stat", old, new][..],
        &["--check", "-p", "-U0", old, new],
        &["--check", "--numstat", old, new],
        &["--check", "--no-renames", old, new],
        &["--check", &format!("{old}..{new}")],
        &["--check", new, old],
        &["--check", old, old],
        &["--check", old, new, "--", "edited", "sub"],
        &["--check", old, new, "--", "no text", "binary now"],
        &["--check", "--name-only", old, new],
        &["--name-status", "--check", old, new],
        &["--check"],
    ] {
        same(repo, &[&["diff"], args].concat());
    }
    let said = message(&run(repo, &["diff", "--check"]));
    assert!(said.contains("BASE HEAD"), "{said}");
    assert!(said.contains("use git status"), "{said}");

    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut roll = |sides: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state >> 33).unwrap() % sides
    };
    const LINES: [&str; 10] = [
        "\n",
        "\n",
        "x\n",
        "x\n",
        "  x\n",
        "}\n",
        "} \n",
        " \n",
        " \tx\n",
        "=======\n",
    ];
    let texts: Vec<[String; 2]> = (0..300)
        .map(|_| {
            let old: Vec<&str> = (0..roll(14)).map(|_| LINES[roll(10)]).collect();
            let mut new = old.clone();
            for _ in 0..=roll(4) {
                let at = roll(new.len() + 1);
                let end = (at + roll(3)).min(new.len());
                let with: Vec<&str> = (0..roll(4)).map(|_| LINES[roll(10)]).collect();
                new.splice(at..end, with);
            }
            let cut = |lines: Vec<&str>, no_newline: bool| {
                let text = lines.concat();
                if no_newline {
                    text.trim_end_matches('\n').to_owned()
                } else {
                    text
                }
            };
            [cut(old, roll(6) == 0), cut(new, roll(6) == 0)]
        })
        .collect();
    let names: Vec<String> = (0..texts.len()).map(|n| format!("f{n:03}")).collect();
    let side = |at: usize| -> Vec<Entry<'_>> {
        let texts = texts.iter().map(|text| text[at].as_bytes());
        names
            .iter()
            .zip(texts)
            .map(|(name, text)| file(name, text))
            .collect()
    };
    let [old, new] = pair(&side(0), &side(1));
    let got = same(repo, &["diff", "--check", "--no-renames", &old, &new]);
    assert!(got.stdout.len() > 5_000, "{}", got.stdout.len());
}

// Three incompressible, binary 6 MiB files, all changed: a diff of them reads 36 MiB.
fn heavy() -> &'static PathBuf {
    static REPO: OnceLock<PathBuf> = OnceLock::new();
    REPO.get_or_init(|| {
        let repo = bare("heavy.git");
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut noise = |len: usize| -> Vec<u8> {
            (0..len)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    state.to_le_bytes()[3]
                })
                .collect()
        };
        let size = 6 * 1024 * 1024;
        let old_data: Vec<Vec<u8>> = (0..3).map(|_| noise(size)).collect();
        let new_data: Vec<Vec<u8>> = (0..3).map(|_| noise(size)).collect();
        let names = ["one.bin", "two.bin", "three.bin"];
        let mut old: Vec<Entry<'_>> = names
            .iter()
            .zip(&old_data)
            .map(|(name, data)| file(name, data))
            .collect();
        old.push(file("small.txt", b"small\n"));
        let mut new: Vec<Entry<'_>> = names
            .iter()
            .zip(&new_data)
            .map(|(name, data)| file(name, data))
            .collect();
        new.push(file("small.txt", b"smaller\n"));
        let old_tree = tree(&repo, &old, "");
        let new_tree = tree(&repo, &new, "");
        let first = commit(&repo, &old_tree, &[], "big\n", "1700000000 +0000");
        let second = commit(&repo, &new_tree, &[&first], "bigger\n", "1700000001 +0000");
        set_ref(&repo, "refs/heads/main", &second);
        let repack = native_git()
            .arg("-C")
            .arg(&repo)
            .args(["repack", "-adq"])
            .status()
            .unwrap();
        assert!(repack.success());
        repo
    })
}

#[test]
fn diff_and_show_of_large_binary_changes_match_git() {
    let repo = heavy();
    same(repo, &["diff", "main~1", "main"]);
    same(repo, &["show", "main"]);
}

fn repack(repo: &Path) {
    let done = native_git()
        .arg("-C")
        .arg(repo)
        .args(["-c", "pack.compression=9", "repack", "-adq"])
        .status()
        .unwrap();
    assert!(done.success());
}

#[test]
fn log_reports_a_damaged_pack_entry() -> std::io::Result<()> {
    let repo = &bare("damaged-pack.git");
    let root = tree(repo, &[file("a", b"contents")], "");
    let head = commit(repo, &root, &[], "packed\n", "1700000000 +0000");
    set_ref(repo, "refs/heads/main", &head);
    repack(repo);
    let args = ["log", "--format=%s"];
    assert_eq!(same(repo, &args).stdout, b"packed\n");
    for entry in std::fs::read_dir(repo.join("objects/pack"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "pack") {
            let pack = std::fs::read(&path)?;
            std::fs::remove_file(&path)?;
            std::fs::write(path, &pack[..32])?;
        }
    }
    refused(repo, &args, 128, ".pack: no entry at");
    Ok(())
}

#[test]
fn only_a_cut_on_the_compared_histories_calls_for_deepening() {
    let repo = &bare("separate.git");
    let when = "1700000000 +0000";
    let tree = tree(repo, &[file("f", b"f\n")], "");
    let first = commit(repo, &tree, &[], "First\n", when);
    let other = commit(repo, &tree, &[], "Other\n", when);
    let cut = commit(repo, &tree, &[&first], "Cut\n", when);
    write(
        &repo.join("shallow"),
        format!("{first}\n{cut}\n").as_bytes(),
    );
    write(
        &repo.join("config"),
        b"[remote \"origin\"]\nurl = acme/app\n",
    );
    let unrelated = format!("{first}...{other}");
    assert_eq!(
        message(&same(repo, &["diff", &unrelated])),
        format!("fatal: {unrelated}: no merge base")
    );
    for range in [format!("{cut}...{other}"), format!("{other}...{cut}")] {
        refused(repo, &["diff", &range], 128, "fetch --deepen 200");
    }
}

#[test]
fn a_patch_names_the_oversized_file_and_how_to_see_the_rest() {
    let repo = &bare("large.git");
    let when = "1700000000 +0000";
    let first = tree(repo, &[file("small", b"one\n")], "");
    let first = commit(repo, &first, &[], "First\n", when);
    let big = vec![0; dekopon_git_provider::OBJECT_CAP as usize + 1];
    let last = tree(repo, &[file("small", b"two\n"), file("dir/huge", &big)], "");
    let root = commit(repo, &last, &[], "Root\n", when);
    let last = commit(repo, &last, &[&first], "Last\n", when);
    set_ref(repo, "refs/heads/main", &last);
    repack(repo);
    for args in [
        &["diff", &first, &last][..],
        &["show", &last],
        &["show", "-p", "--stat", &last],
    ] {
        let error = message(&refused(repo, args, 128, "object limit"));
        assert!(error.contains("dir/huge"), "{error}");
        assert!(!error.contains("--no-renames"), "{error}");
        assert!(error.contains("after --"), "{error}");
        if args[0] == "show" {
            assert!(
                error.contains(&format!(
                    "git -C large.git diff --name-only {last}^1 {last}"
                )),
                "{error}"
            );
        } else {
            assert!(error.contains("--name-only lists what changed"), "{error}");
        }
    }
    let base = format!("{last}^1");
    same(repo, &["ls-tree", "-r", "HEAD"]);
    refused(
        repo,
        &["ls-tree", "HEAD:dir/huge"],
        128,
        "not a tree object",
    );
    assert_eq!(
        same(repo, &["diff", "--name-only", &base, &last]).stdout,
        b"dir/huge\nsmall\n"
    );
    same(repo, &["diff", &base, &last, "--", "small"]);
    refused(repo, &["log", "--stat"], 128, "dir/huge");
    same(repo, &["log", "--stat", "--", "small"]);
    same(repo, &["show", &last, "--", "small"]);
    refused(
        repo,
        &["show", &root],
        128,
        &format!("git -C large.git show {root}: lists the root tree"),
    );
    same(repo, &["show", &format!("{root}:")]);
    assert_eq!(
        same(repo, &["show", &format!("{root}:small")]).stdout,
        b"two\n"
    );
}

#[test]
fn a_limit_met_while_finding_renames_names_no_renames() {
    let repo = &bare("big-moves.git");
    let big = b"0123456789abcde\n".repeat(9 * 64 * 1024);
    let bigger = [&big[..], b"more\n"].concat();
    let when = "1700000000 +0000";
    let mut parent: Vec<String> = Vec::new();
    for entries in [
        vec![file("old", &big), file("small", b"s\n")],
        vec![file("new", &bigger), file("small", b"s\n")],
        vec![file("new", &bigger), file("tiny", b"t\n")],
        vec![file("far", &big)],
    ] {
        let root = tree(repo, &entries, "");
        let parents: Vec<&str> = parent.iter().map(String::as_str).collect();
        parent = vec![commit(repo, &root, &parents, "Step\n", when)];
    }
    set_ref(repo, "refs/heads/main", &parent[0]);
    repack(repo);
    let args = ["diff", "--name-status", "main~3", "main~2"];
    let got = refused(repo, &args, 128, "object limit");
    assert!(message(&got).contains("--no-renames skips that"));
    same(
        repo,
        &["diff", "--no-renames", "--name-status", "main~3", "main~2"],
    );
    refused(repo, &["show", "main~2"], 128, "--no-renames");
    let id = native(repo, &["rev-parse", "main~2"]).stdout;
    let id = std::str::from_utf8(&id).unwrap().trim();
    refused(
        repo,
        &["show", "--no-renames", "main~2"],
        128,
        &format!("git -C big-moves.git diff --no-renames --name-only {id}^1 {id}"),
    );
    same(
        repo,
        &[
            "diff",
            "--no-renames",
            "--name-only",
            &format!("{id}^1"),
            id,
        ],
    );
    same(repo, &["diff", "--name-status", "main~2", "main~1"]);
}

// `GIT_PROVIDER_SWEEP_REPO` names a full clone of dekopon with its packs staged. One of the 500
// diffs, 8a5a41bb, is 4,456,069 bytes, more than a 4 MiB output cap allows.
#[test]
#[ignore = "needs a staged dekopon clone in GIT_PROVIDER_SWEEP_REPO"]
fn study_sweep() {
    let repo =
        PathBuf::from(std::env::var("GIT_PROVIDER_SWEEP_REPO").expect("GIT_PROVIDER_SWEEP_REPO"));
    let main = "20cc387ad8b1ea5d1a50a86954db4084a95150b8";
    let list = native(
        &repo,
        &["rev-list", "--first-parent", "--no-merges", "-500", main],
    );
    let commits: Vec<String> = String::from_utf8(list.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(commits.len(), 500);
    let mut zero_context = 0;
    let mut identical = 0;
    let mut refusals = Vec::new();
    for commit in &commits {
        let parent = format!("{commit}~1");
        let args = study(&[&parent, commit]);
        let args = refs(&args);
        let expected = native(&repo, &args);
        let got = run(&repo, &args);
        for flags in [&["-U0"][..], &["-U0", "--numstat"]] {
            let mut args = study(flags);
            args.extend([parent.clone(), commit.clone()]);
            let args = refs(&args);
            let got = run(&repo, &args);
            assert!(got.error.is_none(), "{commit} {flags:?}: {:?}", got.error);
            assert!(
                got.stdout == native(&repo, &args).stdout,
                "{commit} {flags:?}: provider output differs from native"
            );
        }
        zero_context += 1;
        match &got.error {
            None if got.stdout == expected.stdout => identical += 1,
            None => panic!("{commit}: provider output differs from native"),
            Some(error) => refusals.push(format!(
                "{commit}: exit {} ({} native bytes): {error}",
                error.status(),
                expected.stdout.len()
            )),
        }
    }
    println!("sweep: {identical} of {} byte-identical", commits.len());
    println!(
        "sweep -U0 and -U0 --numstat: {zero_context} of {} byte-identical",
        commits.len()
    );
    for refusal in &refusals {
        println!("refused {refusal}");
    }
    same(
        &repo,
        &["log", "--format=%H %s", &format!("v0.9.0..{main}")],
    );
    for args in [
        vec!["log"],
        vec!["log", "--oneline"],
        vec!["log", "-n", "20"],
        vec![
            "rev-parse",
            BASE,
            HEAD,
            "pr/976",
            "v0.9.0",
            "v0.9.0^{}",
            "main",
        ],
    ] {
        same(&repo, &args);
    }
    for path in PATHS {
        for rev in [BASE, HEAD] {
            same(&repo, &["show", &format!("{rev}:{path}")]);
        }
    }
    assert_eq!(identical, commits.len());
}
