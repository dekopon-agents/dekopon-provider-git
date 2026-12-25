mod commands;
mod diff;
#[cfg(not(target_arch = "wasm32"))]
mod dir;
mod error;
mod fetch;
mod format;
mod index;
mod input;
mod layout;
#[cfg(not(target_arch = "wasm32"))]
mod net;
mod odb;
mod pack;
mod pkt;
mod pool;
mod remote;
mod rename;
mod repo;
mod revs;
mod run;
mod stat;

use std::io::{Read as _, Write as _};

use dekopon_provider_sdk::provider::endpoint::Base;
use dekopon_provider_sdk::provider::{
    self, Capability, Http, Proposal, Provider, Settings, Stdout, Storage, Usage, Workspace,
};
use dekopon_provider_sdk::{EffectKind, RiskLevel};

#[cfg(not(target_arch = "wasm32"))]
pub use dir::Dir;
pub use error::GitError;
pub use fetch::{FetchCommand, FetchInput, FetchOutcome, run as run_fetch};
pub use input::{HashInput, ReadCommand, ReadInput};
use input::{Outside, repository_dir};
#[cfg(not(target_arch = "wasm32"))]
pub use net::Loopback;
pub use odb::OBJECT_CAP;
pub use pool::{CALL_LIMIT, Op, Pool, READ_LIMIT, Stats};
pub use remote::Transport;
pub use run::OUTPUT_CAP;

pub const HASH_CAP: usize = 16 * 1024 * 1024;

pub struct GitProvider;

pub struct Read;

pub struct Hash;

pub struct Fetch;

const GITHUB: Base = Base::from_static("https://github.com");

/// The owner's `providerSettings.git`: `baseUrl` is the one origin `git.fetch` reaches, as
/// provider-gh's `baseUrl` is for the API. No argument names the origin.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitSettings {
    #[serde(default = "github")]
    base_url: Base,
}

fn github() -> Base {
    GITHUB
}

impl Provider for GitProvider {
    const ID: &'static str = "git";
    const COMMAND_WORDS: &'static [&'static str] = &["git"];
    const DESCRIPTION: &'static str = "git in the conversation's workspace: rev-parse, log [-- PATH], show COMMIT or REV:PATH, and diff read a repository; clone, fetch, checkout and worktree add bring one in from the owner's origin, shallow by default; hash-object --stdin";
    type Args = commands::Git;
    type Capabilities = (Read, Hash, Fetch);

    fn propose(args: Self::Args, stdin_piped: bool) -> Result<Proposal<Self>, Usage> {
        commands::propose(args, stdin_piped)
    }
}

impl Capability for Read {
    type Provider = GitProvider;
    const NAME: &'static str = "read";
    const DESCRIPTION: &'static str = "Run git rev-parse, log [-- PATH], show COMMIT or REV:PATH, or diff on a bare repository in the workspace, read-only, within the per-call workspace read budget";
    const EFFECT: EffectKind = EffectKind::ReadOnly;
    const RISK: RiskLevel = RiskLevel::Low;
    type Input = ReadInput;
    type Needs = Storage<Workspace>;
    type Error = GitError;

    fn run(input: Self::Input, pool: Self::Needs, out: &mut Stdout) -> Result<(), Self::Error> {
        let outcome = read(&pool, &input);
        let keep = outcome.error.as_ref().is_none_or(GitError::keeps_output);
        if keep && !outcome.stdout.is_empty() {
            let _ = out.write_all(&outcome.stdout);
        }
        // The SDK writes stderr only for a call that fails.
        #[cfg(target_arch = "wasm32")]
        if let Some(notice) = &outcome.notice {
            dekopon_provider_sdk::export_bindings::dekopon::stdio::streams::write_stderr(notice);
        }
        outcome.error.map_or(Ok(()), Err)
    }
}

impl Capability for Hash {
    type Provider = GitProvider;
    const NAME: &'static str = "hash";
    const DESCRIPTION: &'static str =
        "Print the git blob id of piped stdin, as git hash-object --stdin; no repository is read";
    const EFFECT: EffectKind = EffectKind::ReadOnly;
    const RISK: RiskLevel = RiskLevel::Low;
    type Input = HashInput;
    type Needs = ();
    type Error = GitError;

    fn run(_: Self::Input, (): Self::Needs, out: &mut Stdout) -> Result<(), Self::Error> {
        let mut data = Vec::new();
        if let Some(stdin) = provider::stdin() {
            stdin
                .take(HASH_CAP as u64 + 1)
                .read_to_end(&mut data)
                .map_err(|error| GitError::fatal(format!("could not read stdin: {error}")))?;
        }
        if data.len() > HASH_CAP {
            return Err(GitError::limit(format!(
                "stdin is over the {HASH_CAP}-byte ({} MiB) limit git.hash takes",
                HASH_CAP / 1024 / 1024
            )));
        }
        let _ = out.write_all(format!("{}\n", hash(&data)).as_bytes());
        Ok(())
    }
}

impl Capability for Fetch {
    type Provider = GitProvider;
    const NAME: &'static str = "fetch";
    const DESCRIPTION: &'static str = "Clone or fetch a repository from the owner's origin into the workspace, shallow by default, and check revisions out into working trees there; writes the workspace within its quota, never pushes";
    const EFFECT: EffectKind = EffectKind::LocalWrite;
    const RISK: RiskLevel = RiskLevel::Medium;
    type Input = FetchInput;
    type Needs = (Http, Storage<Workspace>, Settings<GitSettings>);
    type Error = GitError;

    fn run(
        input: Self::Input,
        (http, pool, settings): Self::Needs,
        out: &mut Stdout,
    ) -> Result<(), Self::Error> {
        let settings = settings.into_inner();
        let outcome = fetch::run(&pool, &http, &settings.base_url, &input);
        if !outcome.stdout.is_empty() {
            let _ = out.write_all(&outcome.stdout);
        }
        outcome.error.map_or(Ok(()), Err)
    }
}

#[allow(unsafe_code)]
mod export {
    dekopon_provider_sdk::export!(super::GitProvider);
}

pub struct Outcome {
    pub stdout: Vec<u8>,
    /// What a call that succeeded says on stderr.
    pub notice: Option<String>,
    pub error: Option<GitError>,
    pub stats: Stats,
}

#[must_use]
pub fn hash(data: &[u8]) -> String {
    gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, data)
        .map_or_else(|_| String::new(), |id| id.to_hex().to_string())
}

pub fn git<P: Pool>(pool: &P, repository: Option<&str>, argv: &[&str]) -> Outcome {
    let Some((command, args)) = argv.split_first() else {
        return failed(GitError::fatal("no git command"));
    };
    let Some(command) = ReadCommand::parse(command) else {
        return failed(GitError::fatal(format!(
            "'{command}' is not a read command"
        )));
    };
    read(
        pool,
        &ReadInput {
            repository: repository.map(str::to_owned),
            command,
            args: args.iter().map(|&arg| arg.to_owned()).collect(),
        },
    )
}

fn failed(error: GitError) -> Outcome {
    Outcome {
        stdout: Vec::new(),
        notice: None,
        error: Some(error),
        stats: Stats::default(),
    }
}

pub fn read<P: Pool>(pool: &P, input: &ReadInput) -> Outcome {
    let shown = input.repository.as_deref().unwrap_or(".");
    let gitdir = match gitdir(input.repository.as_deref()) {
        Ok(gitdir) => gitdir,
        Err(error) => return failed(error),
    };
    let hint = input.command.narrower();
    let limits = pool::Limits {
        hint,
        ..pool::READ_LIMITS
    };
    let io = pool::Io::with_limits(pool, String::new(), limits);
    let opened = match layout::discover(&io, &gitdir) {
        Ok(Some(location)) if location.gitdir != location.common => io
            .at(&location.gitdir)
            .read_file("HEAD")
            .map(|head| odb::Odb::with_head(io.at(&location.common), head.unwrap_or_default())),
        Ok(Some(location)) => odb::Odb::open(io.at(&location.common), shown),
        Ok(None) => odb::Odb::open(io.at(&gitdir), shown),
        Err(error) => Err(error),
    };
    let mut out = run::Out::new(hint);
    let (result, stats) = match opened {
        Err(error) => (Err(error), Stats::default()),
        Ok(mut odb) => {
            let result = match input.command {
                ReadCommand::RevParse => {
                    run::rev_parse(&mut odb, &input.args, &mut out).map(|()| None)
                }
                ReadCommand::Log => run::log(&mut odb, &input.args, &mut out),
                ReadCommand::Show => run::show(&mut odb, &input.args, &mut out).map(|()| None),
                ReadCommand::Diff => diff::diff(&mut odb, &input.args, &mut out).map(|()| None),
            };
            (result, odb.io.stats())
        }
    };
    let (cut, error) = match result {
        Ok(cut) => (cut, None),
        Err(error) => (None, Some(error)),
    };
    Outcome {
        stdout: out.bytes,
        notice: cut.map(|cut| cut.notice(input.repository.as_deref())),
        error,
        stats,
    }
}

fn gitdir(repository: Option<&str>) -> Result<String, GitError> {
    let Some(repository) = repository else {
        return Ok(String::new());
    };
    repository_dir(repository).map_err(|outside| {
        GitError::fatal(match outside {
            Outside::Absolute => format!(
                "cannot change to '{repository}': repository paths are relative to the workspace root"
            ),
            Outside::Parent => format!(
                "cannot change to '{repository}': '..' is not allowed in a repository path"
            ),
        })
    })
}
