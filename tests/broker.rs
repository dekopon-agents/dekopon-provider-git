//! The command line the agent types, as the broker proposes it.

use dekopon_git_provider::GitProvider;
use dekopon_provider_sdk::{CommandRunOutcome, provider};
use serde_json::{Value, json};

fn propose(words: &[&str], piped: bool) -> CommandRunOutcome {
    let argv: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
    provider::command::<GitProvider>(&argv, piped)
}

fn proposed(words: &[&str]) -> (String, Value) {
    match propose(words, false) {
        CommandRunOutcome::Proposed {
            capability,
            input,
            secret_use,
        } => {
            assert!(secret_use.is_none());
            (capability.as_str().to_owned(), input)
        }
        other => panic!("{words:?}: {other:?}"),
    }
}

fn usage(words: &[&str]) -> String {
    match propose(words, true) {
        CommandRunOutcome::Failed { error } => {
            assert_eq!(error.code, "usage");
            error.message
        }
        other => panic!("{words:?}: {other:?}"),
    }
}

#[test]
fn read_commands_keep_every_argument_and_the_double_dash() {
    assert_eq!(
        proposed(&[
            "-C",
            "repos/app.git",
            "diff",
            "--numstat",
            "BASE",
            "HEAD",
            "--",
            "src/",
            "--name-only"
        ]),
        (
            "git.read".to_owned(),
            json!({
                "repository": "repos/app.git",
                "command": "diff",
                "args": ["--numstat", "BASE", "HEAD", "--", "src/", "--name-only"]
            })
        )
    );
    assert_eq!(
        proposed(&["log", "--format=%H %s", "A..B"]),
        (
            "git.read".to_owned(),
            json!({"command": "log", "args": ["--format=%H %s", "A..B"]})
        )
    );
    assert_eq!(
        proposed(&[
            "-C",
            "repos",
            "--git-dir",
            "app.git",
            "--no-pager",
            "show",
            "HEAD:README.md"
        ])
        .1,
        json!({"repository": "repos/app.git", "command": "show", "args": ["HEAD:README.md"]})
    );
    assert_eq!(
        proposed(&["rev-parse", "--verify", "HEAD"]).1["args"],
        json!(["--verify", "HEAD"])
    );
}

#[test]
fn every_repository_selector_is_checked_before_joining() {
    for words in [
        &["-C", "/repos/app.git", "log"][..],
        &["-C", "repos", "-C", "/app.git", "log"],
        &["-C", "repos", "--git-dir", "/app.git", "log"],
        &["--git-dir", "/app.git", "log"],
        &["-C", "repos/../app.git", "log"],
        &["-C", "repos", "--git-dir", "..", "log"],
        &["-C", "..", "-C", "repos", "log"],
    ] {
        assert!(
            usage(words).contains("no leading '/' and no '..'"),
            "{words:?}"
        );
    }
}

#[test]
fn clone_fetch_checkout_and_worktree_add_go_to_git_fetch() {
    assert_eq!(
        proposed(&[
            "clone",
            "--depth",
            "1",
            "dekopon-agents/dekopon",
            "repos/dekopon.git",
            "--bare"
        ]),
        (
            "git.fetch".to_owned(),
            json!({"command": "clone", "args": ["--depth", "1", "dekopon-agents/dekopon", "repos/dekopon.git", "--bare"]})
        )
    );
    assert_eq!(
        proposed(&[
            "-C",
            "repos/dekopon.git",
            "fetch",
            "origin",
            "pull/1062/head"
        ]),
        (
            "git.fetch".to_owned(),
            json!({"repository": "repos/dekopon.git", "command": "fetch", "args": ["origin", "pull/1062/head"]})
        )
    );
    assert_eq!(
        proposed(&["-C", "repos/head", "checkout", "HEAD", "--", "src/"]).1,
        json!({"repository": "repos/head", "command": "checkout", "args": ["HEAD", "--", "src/"]})
    );
    assert_eq!(
        proposed(&[
            "-C",
            "repos/dekopon.git",
            "worktree",
            "add",
            "--no-checkout",
            "../base",
            "BASE"
        ])
        .1,
        json!({"repository": "repos/dekopon.git", "command": "worktree", "args": ["add", "--no-checkout", "../base", "BASE"]})
    );
    assert!(usage(&["--git-dir", "x.git", "fetch", "origin", "main"]).contains("--git-dir"));
    assert!(
        usage(&["-C", "../x", "fetch", "origin", "main"]).contains("no leading '/' and no '..'")
    );
}

#[test]
fn hash_object_stdin_is_its_own_capability() {
    assert_eq!(
        proposed(&["hash-object", "--stdin"]),
        ("git.hash".to_owned(), json!({}))
    );
    assert!(usage(&["hash-object", "-w", "--stdin"]).contains("read-only"));
    assert!(usage(&["hash-object", "README.md"]).contains("--stdin"));
}

#[test]
fn other_git_commands_are_refused_by_name() {
    for command in ["push", "commit", "status", "blame", "pull", "switch"] {
        assert!(
            usage(&[command]).contains(&format!("'{command}'")),
            "{command}"
        );
    }
    match propose(&["-c", "core.pager=less", "log"], false) {
        CommandRunOutcome::Rendered { status, .. } => assert_eq!(status, 2),
        other => panic!("{other:?}"),
    }
    match propose(&["--help"], false) {
        CommandRunOutcome::Rendered { status, stdout, .. } => {
            assert_eq!(status, 0);
            assert!(stdout.contains("hash-object --stdin"));
            for line in [
                "show COMMIT",
                "log [RANGE] -- PATH...",
                "--no-renames",
                "diff --stat BASE HEAD and show --stat COMMIT",
                "show -s",
                "log --decorate",
            ] {
                assert!(stdout.contains(line), "{line}: {stdout}");
            }
        }
        other => panic!("{other:?}"),
    }
}
