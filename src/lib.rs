mod commands;
mod diff;
#[cfg(not(target_arch = "wasm32"))]
mod dir;
mod error;
mod format;
mod input;
mod odb;
mod pool;
mod revs;
mod run;

use std::io::{Read as _, Write as _};

use dekopon_provider_sdk::provider::{
    self, Capability, Proposal, Provider, Stdout, Storage, Usage, Workspace,
};
use dekopon_provider_sdk::{EffectKind, RiskLevel};

#[cfg(not(target_arch = "wasm32"))]
pub use dir::Dir;
pub use error::GitError;
pub use input::{HashInput, ReadCommand, ReadInput};
pub use odb::OBJECT_CAP;
pub use pool::{CALL_LIMIT, Pool, READ_LIMIT, Stats};
pub use run::OUTPUT_CAP;

/// The most piped stdin `git.hash` takes.
pub const HASH_CAP: usize = 16 * 1024 * 1024;

pub struct GitProvider;

/// `git rev-parse`, `log`, `show REV:PATH` and `diff` over a bare repository in the workspace.
pub struct Read;

/// `git hash-object --stdin`, with no workspace.
pub struct Hash;

impl Provider for GitProvider {
    const ID: &'static str = "git";
    const COMMAND_WORDS: &'static [&'static str] = &["git"];
    const DESCRIPTION: &'static str = "Read-only git: rev-parse, log, show REV:PATH and diff over a bare repository in the conversation's workspace, and hash-object --stdin";
    type Args = commands::Git;
    type Capabilities = (Read, Hash);

    fn propose(args: Self::Args, stdin_piped: bool) -> Result<Proposal<Self>, Usage> {
        commands::propose(args, stdin_piped)
    }
}

impl Capability for Read {
    type Provider = GitProvider;
    const NAME: &'static str = "read";
    const DESCRIPTION: &'static str = "Run git rev-parse, log, show REV:PATH or diff on a bare repository in the workspace, read-only, within the per-call workspace read budget";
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

#[allow(unsafe_code)]
mod export {
    dekopon_provider_sdk::export!(super::GitProvider);
}

/// What one `git.read` call printed, how it failed, and what it took from the workspace.
pub struct Outcome {
    pub stdout: Vec<u8>,
    pub error: Option<GitError>,
    pub stats: Stats,
}

/// The git blob id of `data`.
#[must_use]
pub fn hash(data: &[u8]) -> String {
    gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, data)
        .map_or_else(|_| String::new(), |id| id.to_hex().to_string())
}

/// Runs `git -C repository argv...`, where `argv[0]` is rev-parse, log, show or diff.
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
        error: Some(error),
        stats: Stats::default(),
    }
}

/// Runs one `git.read` input against a pool.
pub fn read<P: Pool>(pool: &P, input: &ReadInput) -> Outcome {
    let shown = input.repository.as_deref().unwrap_or(".");
    let gitdir = match gitdir(input.repository.as_deref()) {
        Ok(gitdir) => gitdir,
        Err(error) => return failed(error),
    };
    let io = pool::Io::new(pool, gitdir);
    let mut out = run::Out::new();
    let (result, stats) = match odb::Odb::open(io, shown) {
        Err(error) => (Err(error), Stats::default()),
        Ok(mut odb) => {
            let result = match input.command {
                ReadCommand::RevParse => run::rev_parse(&mut odb, &input.args, &mut out),
                ReadCommand::Log => run::log(&mut odb, &input.args, &mut out),
                ReadCommand::Show => run::show(&mut odb, &input.args, &mut out),
                ReadCommand::Diff => diff::diff(&mut odb, &input.args, &mut out),
            };
            (result, odb.io.stats())
        }
    };
    Outcome {
        stdout: out.bytes,
        error: result.err(),
        stats,
    }
}

/// The repository's directory in the pool: relative, without `..`.
fn gitdir(repository: Option<&str>) -> Result<String, GitError> {
    let Some(repository) = repository else {
        return Ok(String::new());
    };
    if repository.starts_with('/') {
        return Err(GitError::fatal(format!(
            "cannot change to '{repository}': repository paths are relative to the workspace root"
        )));
    }
    let mut parts = Vec::new();
    for part in repository.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                return Err(GitError::fatal(format!(
                    "cannot change to '{repository}': '..' is not allowed in a repository path"
                )));
            }
            part => parts.push(part),
        }
    }
    Ok(parts.join("/"))
}
