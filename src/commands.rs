use clap::Parser;
use dekopon_provider_sdk::provider::{Proposal, Usage};

use crate::input::{HashInput, ReadCommand, ReadInput};
use crate::{GitProvider, Hash, Read};

#[derive(Parser)]
#[command(
    name = "git",
    version,
    about = "Read-only git over a bare repository in the conversation's workspace",
    after_help = "Commands: rev-parse, log, show REV:PATH, diff BASE HEAD [-- PATH...], and hash-object --stdin.\nPoint -C at the repository's directory in the workspace, as in `git -C repos/app.git diff main topic -- src/`."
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
    /// rev-parse, log, show, diff or hash-object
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
    let Some(command) = ReadCommand::parse(&git.command) else {
        return Err(Usage::new(format!(
            "git: '{}' is not supported; this provider runs rev-parse, log, show, diff and hash-object --stdin, read-only",
            git.command
        )));
    };
    let mut parts: Vec<String> = git.directory;
    parts.extend(git.git_dir);
    if let Some(part) = parts
        .iter()
        .find(|part| part.starts_with('/') || part.split('/').any(|part| part == ".."))
    {
        return Err(Usage::new(format!(
            "git: repository path '{part}' is refused; -C and --git-dir are relative to the workspace root, with no leading '/' and no '..'"
        )));
    }
    let repository = (!parts.is_empty()).then(|| parts.join("/"));
    Ok(Proposal::to::<Read>(ReadInput {
        repository,
        command,
        args: git.args,
    }))
}
