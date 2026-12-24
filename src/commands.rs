use clap::Parser;
use dekopon_provider_sdk::provider::{Proposal, Usage};

use crate::fetch::{FetchCommand, FetchInput};
use crate::input::{HashInput, ReadCommand, ReadInput, repository_dir};
use crate::{Fetch, GitProvider, Hash, Read};

#[derive(Parser)]
#[command(
    name = "git",
    version,
    about = "git over repositories in the conversation's workspace",
    after_help = "Read: rev-parse, log, show, diff BASE HEAD [-- PATH...], and hash-object --stdin.\n  show COMMIT prints its message and its patch against its parent (a merge prints no patch); show REV:PATH prints a file.\n  diff --stat BASE HEAD and show --stat COMMIT print the size of a change per file; show -s prints only the message.\n  log [RANGE] -- PATH... lists the commits that changed the paths, as in `git -C repos/app.git log -n 5 -- src/lib.rs`. It stops where a file was moved; show that commit for the old name. On a shallow clone the oldest commit is listed for every path it holds; fetch more history first, as git fetch --deepen 50 origin SHA.\n  log --decorate names the branches and tags at each commit, --all starts from every ref, and --date=short, iso or iso-strict sets the dates.\n  diff and show print a moved file as a rename. That reads every added and deleted file; --no-renames skips it.\nFetch: clone [--depth N] [--bare] OWNER/REPO DIR, fetch [--depth N | --deepen N] [origin] REV..., checkout REV [-- PATH...], worktree add [--no-checkout] PATH REV.\nPoint -C at the repository's directory in the workspace, as in `git -C repos/app.git diff main topic -- src/`."
)]
pub struct Git {
    /// Run as if git started in PATH, a directory in the workspace; repeated, each is relative to the last
    #[arg(short = 'C', value_name = "PATH")]
    directory: Vec<String>,
    /// The repository directory, relative to -C
    #[arg(long = "git-dir", value_name = "PATH")]
    git_dir: Option<String>,
    /// Accepted; output is never paged
    #[arg(short = 'P', long = "no-pager")]
    no_pager: bool,
    /// rev-parse, log, show, diff, hash-object, clone, fetch, checkout or worktree
    #[arg(value_name = "COMMAND")]
    command: String,
    /// The command's arguments, as git takes them
    #[arg(
        value_name = "ARG",
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    args: Vec<String>,
}

pub(crate) fn propose(git: Git, _stdin_piped: bool) -> Result<Proposal<GitProvider>, Usage> {
    let _ = git.no_pager;
    if git.command == "hash-object" {
        return match git.args.as_slice() {
            [stdin] if stdin == "--stdin" => Ok(Proposal::to::<Hash>(HashInput {})),
            args if args.iter().any(|arg| arg == "-w") => Err(Usage::new(
                "git hash-object -w writes to the repository; this provider is read-only. Use git hash-object --stdin",
            )),
            _ => Err(Usage::new(
                "git hash-object: this provider hashes piped stdin only; use git hash-object --stdin",
            )),
        };
    }
    let command = match (
        ReadCommand::parse(&git.command),
        FetchCommand::parse(&git.command),
    ) {
        (Some(read), _) => Parsed::Read(read),
        (None, Some(fetch)) => Parsed::Fetch(fetch),
        (None, None) => {
            return Err(Usage::new(format!(
                "git: '{}' is not supported; this provider runs rev-parse, log, show, diff, hash-object --stdin, clone, fetch, checkout and worktree add",
                git.command
            )));
        }
    };
    let mut parts: Vec<String> = git.directory;
    if matches!(command, Parsed::Fetch(_)) && git.git_dir.is_some() {
        return Err(Usage::new(format!(
            "git: --git-dir is not taken by git {}; point -C at the repository or working tree",
            git.command
        )));
    }
    parts.extend(git.git_dir);
    if let Some(part) = parts.iter().find(|part| repository_dir(part).is_err()) {
        return Err(Usage::new(format!(
            "git: repository path '{part}' is refused; -C and --git-dir are relative to the workspace root, with no leading '/' and no '..'"
        )));
    }
    let repository = (!parts.is_empty()).then(|| parts.join("/"));
    Ok(match command {
        Parsed::Fetch(command) => Proposal::to::<Fetch>(FetchInput {
            repository,
            command,
            args: git.args,
        }),
        Parsed::Read(command) => Proposal::to::<Read>(ReadInput {
            repository,
            command,
            args: git.args,
        }),
    })
}

/// The command word, parsed for the capability that runs it.
enum Parsed {
    Read(ReadCommand),
    Fetch(FetchCommand),
}
