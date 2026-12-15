//! The provider against native git on the PR #976 fixture and on small synthetic repositories.
//! Every comparison is byte for byte on stdout, and on the exit status.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use dekopon_git_provider::{Dir, GitProvider, Outcome, READ_LIMIT, git};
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

/// Stdout written: what the capability would have written before failing.
fn written(outcome: &Outcome) -> &[u8] {
    match &outcome.error {
        Some(error) if !error.keeps_output() => &[],
        _ => &outcome.stdout,
    }
}

#[track_caller]
fn same(repo: &Path, args: &[&str]) -> Outcome {
    let expected = native(repo, args);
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

/// The committed PR #976 fixture, laid out as a bare repository once per test run.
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
    refused(repo, &["show", HEAD], 129, HEAD);
    refused(repo, &["show"], 129, "show");
    refused(repo, &["show", "v0.0.976-base"], 129, "tag");
    refused(repo, &["show", &http, "--", "x"], 129, "pathspec");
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
    refused(repo, &["log", "--", "crates"], 129, "pathspec");
    refused(repo, &["log", "--stat"], 129, "--stat");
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
    refused(repo, &["diff", "--stat", BASE, HEAD], 129, "--stat");
    refused(repo, &["diff", "--stat", BASE, HEAD], 129, "--numstat");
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
    refused(repo, &["diff", "-M", BASE, HEAD], 129, "-M");
    refused(
        repo,
        &["diff", "--find-renames", BASE, HEAD],
        129,
        "--find-renames",
    );
    refused(repo, &["diff", "--bogus", BASE, HEAD], 129, "--bogus");
    refused(repo, &["diff", "-z", BASE, HEAD], 129, "-z");
    for flag in [
        "-p",
        "-u",
        "--patch",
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
    // `diff A...B` diffs the merge base against B, as native git does.
    same(repo, &["diff", &format!("{BASE}...{HEAD}")]);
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

/// Files and directories whose names end in what would be revision operators in a revision.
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
        assert_eq!(typed.error.is_some(), refused, "{path}");
    }
}

#[test]
fn repository_paths_stay_in_the_workspace() {
    let repo = pr976();
    let root = Dir::new(repo.parent().unwrap());
    for (path, names) in [
        ("/pr976.git", "relative"),
        ("../pr976.git", ".."),
        ("x/../pr976.git", ".."),
    ] {
        let got = git(&root, Some(path), &["rev-parse", "HEAD"]);
        assert_eq!(status(&got), 128, "{path}");
        assert!(message(&got).contains(names), "{}", message(&got));
    }
    let got = git(&root, Some("./pr976.git/"), &["rev-parse", "HEAD"]);
    assert_eq!(got.stdout, format!("{HEAD}\n").as_bytes());
    let got = git(&root, Some("missing.git"), &["rev-parse", "HEAD"]);
    assert!(message(&got).contains("cannot change to 'missing.git'"));
    let got = git(
        &Dir::new(repo.join("objects")),
        None,
        &["rev-parse", "HEAD"],
    );
    assert!(message(&got).contains("not a git repository"));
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

/// Builds a tree from entries; `160000` entries name a commit that need not exist.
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

/// A repository whose two commits change files in every way a diff prints differently.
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

#[test]
fn hash_matches_native() {
    for data in [&b""[..], b"hello\n", b"\0\x01\x02", X_RS_OLD] {
        let repo = tmp();
        let expected = piped(&repo, &["hash-object", "--stdin"], data, &[]);
        assert_eq!(dekopon_git_provider::hash(data), expected);
    }
}

/// Three incompressible, binary 6 MiB files, all changed: a diff of them reads 36 MiB.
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
fn the_16_mib_read_limit_refuses_and_the_next_call_serves() {
    let repo = heavy();
    let got = refused(repo, &["diff", "main~1", "main"], 128, "16 MiB");
    assert!(message(&got).contains(&READ_LIMIT.to_string()));
    assert!(got.stats.read_bytes <= READ_LIMIT);
    let narrowed = same(repo, &["diff", "main~1", "main", "--", "small.txt"]);
    assert!(narrowed.stats.read_bytes < 1024 * 1024);
    same(
        repo,
        &["diff", "--numstat", "main~1", "main", "--", "one.bin"],
    );
    same(repo, &["log", "--format=%H %s"]);
}

#[test]
fn stats_count_every_range_read() {
    let repo = pr976();
    let got = run(repo, &refs(&study(&[BASE, HEAD])));
    assert!(got.error.is_none());
    assert!(got.stats.read_bytes > 0 && got.stats.read_bytes < READ_LIMIT);
    assert!(got.stats.reads > 0 && got.stats.calls >= got.stats.reads);
    let narrow = run(repo, &refs(&study(&[BASE, HEAD, "--", PATHS[8]])));
    assert!(narrow.stats.read_bytes < got.stats.read_bytes);
}

/// The study's sweep: `diff c~1 c` for the last 500 first-parent, non-merge commits of main at
/// 20cc387a, and `log v0.9.0..main`, on a full staged clone named by `GIT_PROVIDER_SWEEP_REPO`.
/// The study's one exception, 8a5a41bb, is a 4,456,069-byte diff its 4 MiB output cap refused;
/// under this provider's 8 MiB output cap it is byte-identical, so all 500 must match.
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
    let pr = run(&repo, &refs(&study(&[BASE, HEAD])));
    println!(
        "pr976 diff: {} bytes out, {} bytes read in {} calls ({} reads)",
        pr.stdout.len(),
        pr.stats.read_bytes,
        pr.stats.calls,
        pr.stats.reads
    );
    let mut zero_context = 0;
    let mut identical = 0;
    let mut refusals = Vec::new();
    let mut worst = (0_u64, 0_u32, String::new());
    let mut all = Vec::new();
    for commit in &commits {
        let parent = format!("{commit}~1");
        let args = study(&[&parent, commit]);
        let args = refs(&args);
        let expected = native(&repo, &args);
        let got = run(&repo, &args);
        all.push((got.stats.read_bytes, got.stats.calls));
        if got.stats.read_bytes > worst.0 {
            worst = (got.stats.read_bytes, got.stats.calls, commit.clone());
        }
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
    println!(
        "most read: {} bytes in {} calls, {}",
        worst.0, worst.1, worst.2
    );
    let mut bytes: Vec<u64> = all.iter().map(|(bytes, _)| *bytes).collect();
    let mut calls: Vec<u32> = all.iter().map(|(_, calls)| *calls).collect();
    bytes.sort_unstable();
    calls.sort_unstable();
    let pick = |len: usize, q: usize| (len * q / 100).min(len - 1);
    println!(
        "read bytes p50 {} p95 {} max {}; calls p50 {} p95 {} max {}",
        bytes[pick(bytes.len(), 50)],
        bytes[pick(bytes.len(), 95)],
        bytes[bytes.len() - 1],
        calls[pick(calls.len(), 50)],
        calls[pick(calls.len(), 95)],
        calls[calls.len() - 1]
    );
    for refusal in &refusals {
        println!("refused {refusal}");
    }
    let long = same(
        &repo,
        &["log", "--format=%H %s", &format!("v0.9.0..{main}")],
    );
    println!(
        "log v0.9.0..main: {} commits, {} bytes read in {} calls",
        long.stdout.iter().filter(|&&byte| byte == b'\n').count(),
        long.stats.read_bytes,
        long.stats.calls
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
        let got = same(&repo, &args);
        println!(
            "{args:?}: {} bytes out, {} bytes read in {} calls",
            got.stdout.len(),
            got.stats.read_bytes,
            got.stats.calls
        );
    }
    let mut blob_bytes = 0;
    for path in PATHS {
        for rev in [BASE, HEAD] {
            let got = same(&repo, &["show", &format!("{rev}:{path}")]);
            blob_bytes = blob_bytes.max(got.stats.read_bytes);
        }
    }
    println!("24 blobs byte-identical; the most one show read: {blob_bytes} bytes");
    assert_eq!(identical, commits.len());
}
