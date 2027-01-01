#![cfg(test)]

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
        &["-C", "repos/../app.git", "log"][..],
        &["-C", "/repos/../app.git", "log"],
        &["-C", "/..", "log"],
        &["-C", "repos", "--git-dir", "..", "log"],
        &["-C", "..", "-C", "repos", "log"],
        &["-C", "..", "-C", "/repos", "log"],
        &["-C", "../x", "status"],
        &["-C", "../x", "fetch", "origin", "main"],
    ] {
        assert!(usage(words).contains("with no '..'"), "{words:?}");
    }
}

#[test]
fn a_leading_slash_names_the_workspace_root_for_every_command() {
    for (selectors, repository) in [
        (&["-C", "/repo"][..], Some("repo")),
        (&["-C", "//repos/./app/"], Some("repos/app")),
        (&["-C", "a", "-C", "/b"], Some("b")),
        (&["-C", "/a", "-C", "b"], Some("a/b")),
        (&["-C", "/"], None),
        (&["-C", "/", "-C", "a"], Some("a")),
        (&["-C", "a", "-C", "/"], None),
        (&["-C", "."], None),
    ] {
        for (word, capability) in [
            ("rev-parse", "git.read"),
            ("log", "git.read"),
            ("show", "git.read"),
            ("diff", "git.read"),
            ("status", "git.read"),
            ("ls-files", "git.read"),
            ("ls-tree", "git.read"),
            ("clone", "git.fetch"),
            ("fetch", "git.fetch"),
            ("checkout", "git.fetch"),
            ("worktree", "git.fetch"),
        ] {
            let words = [selectors, &[word]].concat();
            let mut input = json!({"command": word, "args": []});
            if let Some(repository) = repository {
                input["repository"] = json!(repository);
            }
            assert_eq!(
                proposed(&words),
                (capability.to_owned(), input),
                "{words:?}"
            );
        }
    }
    for (selectors, repository) in [
        (&["--git-dir", "/app.git"][..], "app.git"),
        (&["-C", "repos", "--git-dir", "/app.git"], "app.git"),
        (&["-C", "/repos", "--git-dir", "app.git"], "repos/app.git"),
    ] {
        let words = [selectors, &["log"]].concat();
        assert_eq!(proposed(&words).1["repository"], repository, "{words:?}");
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
        proposed(&["-C", "repos/head", "checkout", "--", "README.md", "-C"]).1,
        json!({"repository": "repos/head", "command": "checkout", "args": ["--", "README.md", "-C"]})
    );
    assert_eq!(
        proposed(&["checkout", "README.md"]).1["args"],
        json!(["README.md"])
    );
    assert_eq!(
        proposed(&["log", "--", "src/"]).1["args"],
        json!(["--", "src/"])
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
    assert!(usage(&["--git-dir", "x/.git", "status"]).contains("point -C at"));
}

#[test]
fn hash_object_stdin_is_its_own_capability() {
    match propose(&["hash-object", "--stdin"], true) {
        CommandRunOutcome::Proposed {
            capability, input, ..
        } => assert_eq!((capability.as_str(), input), ("git.hash", json!({}))),
        other => panic!("{other:?}"),
    }
    match propose(&["hash-object", "--stdin"], false) {
        CommandRunOutcome::Failed { error } => {
            assert_eq!(error.code, "usage");
            assert!(
                error
                    .message
                    .starts_with("git hash-object --stdin: nothing was piped in"),
                "{}",
                error.message
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(usage(&["hash-object", "-w", "--stdin"]).contains("read-only"));
    assert!(usage(&["hash-object", "README.md"]).contains("--stdin"));
}

#[test]
fn other_git_commands_are_refused_by_name() {
    let supported = usage(&["push"]);
    for name in ["ls-files", "ls-tree"] {
        assert!(supported.contains(name), "{supported}");
    }
    for command in ["push", "commit", "add", "blame", "pull", "switch"] {
        assert!(
            usage(&[command]).contains(&format!("'{command}'")),
            "{command}"
        );
    }
    match propose(&["-c", "core.pager=less", "log"], false) {
        CommandRunOutcome::Rendered { status, .. } => assert_eq!(status, 2),
        other => panic!("{other:?}"),
    }
    for words in [
        &["--help"][..],
        &["clone", "--help"],
        &["checkout", "--help"],
        &["log", "-h"],
        &["ls-files", "-h"],
        &["ls-tree", "--help"],
    ] {
        let CommandRunOutcome::Rendered { status, stdout, .. } = propose(words, false) else {
            panic!("{words:?} prints the help page");
        };
        assert_eq!(status, 0);
        assert!(stdout.starts_with("git over repositories"), "{stdout}");
        for line in [
            "hash-object --stdin",
            "show COMMIT [-- PATH...]",
            "git log -5 --oneline --name-only",
            "--name-status, --numstat or --stat",
            "log [RANGE] -- PATH...",
            "--no-renames",
            "diff --stat BASE HEAD and show --stat COMMIT",
            "show -s",
            "status [--short] [-- PATH...]",
            "git ls-files",
            "git ls-tree -r --name-only HEAD",
            "diff --check BASE HEAD",
            "It doesn't read .gitignore",
            "A leading / is the workspace root",
            "rev-parse --is-shallow-repository --abbrev-ref HEAD",
            "--show-toplevel",
            "--is-bare-repository",
            "--is-inside-work-tree",
            "log --decorate",
            "log --format='%H %D %s'",
            "%d",
            "checkout -- FILE",
            "git checkout -- 'pages/[id].tsx'",
            "A folder restores every tracked file under it.",
            "HEAD fetches the default branch",
            "git clone --depth 1 --revision=refs/pull/N/head OWNER/REPO DIR",
            "git clone --filter=blob:limit=100k OWNER/REPO DIR",
            "leaves out files of 100 KiB or more",
            "worktree add",
        ] {
            assert!(stdout.contains(line), "{line}: {stdout}");
        }
    }
}
