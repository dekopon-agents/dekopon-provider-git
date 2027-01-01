#![cfg(test)]

use dekopon_broker_host::{BrokerHostError, StorageRejection};
use dekopon_git_provider::{Fetch, GitProvider, Hash, Read};
use dekopon_provider_sdk::provider::{self, Capabilities, Capability, ImportSet, Needs, Provider};
use dekopon_provider_sdk::{EffectKind, RiskLevel};
use dekopon_provider_sdk_testkit::{Harness, HarnessError, conformance};
use serde_json::json;
use std::path::PathBuf;

fn component() -> PathBuf {
    std::env::var_os("DEKOPON_PROVIDER_COMPONENT")
        .expect("DEKOPON_PROVIDER_COMPONENT must point at a freshly built component")
        .into()
}

#[test]
fn read_imports_the_workspace_and_hash_imports_nothing() {
    assert_eq!(<Read as Capability>::NAME, "read");
    assert_eq!(<Hash as Capability>::NAME, "hash");
    assert_eq!(
        <<Read as Capability>::Needs as Needs>::IMPORTS,
        ImportSet::WORKSPACE
    );
    assert_eq!(
        <<Hash as Capability>::Needs as Needs>::IMPORTS,
        ImportSet::EMPTY
    );
    let fetch = <<Fetch as Capability>::Needs as Needs>::IMPORTS;
    assert!(fetch.contains(ImportSet::HTTP) && fetch.contains(ImportSet::WORKSPACE));
    assert!(fetch.contains(ImportSet::SETTINGS));
    for read_only in [
        <<Read as Capability>::Needs as Needs>::IMPORTS,
        <<Hash as Capability>::Needs as Needs>::IMPORTS,
    ] {
        assert!(!read_only.contains(ImportSet::HTTP));
        assert!(!read_only.contains(ImportSet::SETTINGS));
    }
    assert_eq!(
        <<GitProvider as Provider>::Capabilities as Capabilities<GitProvider>>::IMPORTS,
        fetch
    );
}

#[test]
fn the_manifest_names_two_read_only_capabilities_and_a_write_one_with_closed_inputs() {
    let manifest = provider::manifest::<GitProvider>().expect("typed manifest");
    let snapshot = format!(
        "{}\n",
        serde_json::to_string_pretty(&manifest).expect("manifest JSON")
    );
    assert_eq!(snapshot, include_str!("fixtures/typed-manifest.json"));
    assert_eq!(manifest.id.as_str(), "git");
    assert_eq!(manifest.command_words, ["git"]);
    let ids: Vec<&str> = manifest
        .capabilities
        .iter()
        .map(|cap| cap.id.as_str())
        .collect();
    assert_eq!(ids, ["git.read", "git.hash", "git.fetch"]);
    for cap in &manifest.capabilities[..2] {
        assert_eq!(cap.effect, EffectKind::ReadOnly, "{}", cap.id.as_str());
        assert_eq!(cap.risk, RiskLevel::Low, "{}", cap.id.as_str());
    }
    for cap in &manifest.capabilities {
        assert_eq!(cap.input_schema["additionalProperties"], false);
    }
    let fetch = &manifest.capabilities[2];
    assert_eq!(fetch.effect, EffectKind::LocalWrite);
    assert_eq!(fetch.risk, RiskLevel::Medium);
    assert_eq!(
        fetch.input_schema["properties"]["command"]["enum"],
        json!(["clone", "fetch", "checkout", "worktree"])
    );
    let read = &manifest.capabilities[0].input_schema;
    assert_eq!(read["required"], json!(["command"]));
    assert_eq!(
        read["properties"]["command"]["enum"],
        json!([
            "rev-parse",
            "log",
            "show",
            "diff",
            "status",
            "ls-files",
            "ls-tree"
        ])
    );
    assert_eq!(read["properties"]["args"]["maxItems"], 256);
    let hash = &manifest.capabilities[1].input_schema;
    assert!(hash.get("required").is_none());
    assert!(hash.get("properties").is_none());
}

#[test]
fn listing_paths_proposes_only_git_read() {
    for (command, args) in [
        ("ls-files", &["--", "src/", "-r"][..]),
        ("ls-tree", &["-r", "--name-only", "HEAD", "--", "src/"]),
    ] {
        let argv = [&["-C", "repo", command], args].concat();
        let argv = argv.into_iter().map(str::to_owned).collect::<Vec<_>>();
        let dekopon_provider_sdk::CommandRunOutcome::Proposed {
            capability,
            input,
            secret_use,
        } = provider::command::<GitProvider>(&argv, false)
        else {
            panic!("expected git.read for {argv:?}");
        };
        assert_eq!(capability.as_str(), "git.read");
        assert!(secret_use.is_none());
        assert_eq!(
            input,
            json!({"repository":"repo", "command":command, "args":args})
        );
    }
}

#[test]
fn the_component_conforms() {
    conformance::<GitProvider>(&component()).expect("conformance");
}

#[test]
fn hash_runs_with_no_storage_host() {
    let hashed = Harness::<GitProvider>::get(component())
        .stdin(b"hello\n".to_vec())
        .call("git.hash", json!({}))
        .expect("git.hash runs");
    assert_eq!(hashed.status, 0, "{}", hashed.stderr);
    assert_eq!(hashed.stdout, b"ce013625030ba8dba906f756967f9e9ca394464a\n");
    let empty = Harness::<GitProvider>::get(component())
        .call("git.hash", json!({}))
        .expect("git.hash runs without stdin");
    assert_eq!(empty.stdout, b"e69de29bb2d1d6434b8b29ae775ad8c2e48c5391\n");
    let empty_pipe = Harness::<GitProvider>::get(component())
        .stdin(Vec::new())
        .call("git.hash", json!({}))
        .expect("git.hash runs over an empty pipe");
    assert_eq!(empty_pipe.status, 0, "{}", empty_pipe.stderr);
    assert_eq!(empty_pipe.stdout, empty.stdout);
    let closed = Harness::<GitProvider>::get(component())
        .call("git.hash", json!({"path": "x"}))
        .expect("schema refusal is a guest exit");
    assert_eq!(closed.status, 2);
    assert!(closed.stdout.is_empty());
}

#[test]
fn read_without_a_storage_grant_is_refused_by_the_host() {
    let denied = Harness::<GitProvider>::get(component()).call(
        "git.read",
        json!({"repository": "repo.git", "command": "rev-parse", "args": ["HEAD"]}),
    );
    assert_storage_disabled(denied, "git.read");
}

fn assert_storage_disabled(
    outcome: Result<dekopon_provider_sdk_testkit::ComponentOutput, HarnessError>,
    capability: &str,
) {
    let Err(HarnessError::Invocation(failure)) = outcome else {
        panic!("{capability} without a storage grant must be a host refusal: {outcome:?}")
    };
    assert!(
        matches!(
            *failure.error,
            BrokerHostError::StorageCallRejected {
                reason: StorageRejection::Disabled,
                ..
            }
        ),
        "{capability}: {}",
        failure.error
    );
}

#[test]
fn fetch_without_its_own_grant_is_refused_by_the_host() {
    for (command, args) in [
        ("clone", json!(["owner/repo", "repo"])),
        ("fetch", json!(["origin", "main"])),
        ("checkout", json!(["HEAD"])),
        ("worktree", json!(["add", "../head", "HEAD"])),
    ] {
        let denied = Harness::<GitProvider>::get(component()).call(
            "git.fetch",
            json!({"repository": "repo", "command": command, "args": args}),
        );
        assert_storage_disabled(denied, &format!("git.fetch {command}"));
    }
}

#[test]
fn read_and_hash_cannot_fetch() {
    for command in ["clone", "fetch", "checkout", "worktree"] {
        let read = Harness::<GitProvider>::get(component())
            .call(
                "git.read",
                json!({"repository": "repo", "command": command, "args": ["owner/repo", "repo"]}),
            )
            .expect("a schema refusal is a guest exit");
        assert_eq!(read.status, 2, "git.read {command}");
        assert!(read.stdout.is_empty(), "git.read {command}");
        let hash = Harness::<GitProvider>::get(component())
            .call("git.hash", json!({"command": command}))
            .expect("a schema refusal is a guest exit");
        assert_eq!(hash.status, 2, "git.hash {command}");
    }
}
