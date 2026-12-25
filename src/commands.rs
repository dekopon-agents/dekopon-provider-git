use clap::error::ErrorKind;
use clap::{ArgMatches, Command, CommandFactory as _, FromArgMatches, Parser, Subcommand};
use dekopon_provider_sdk::provider::{Proposal, Usage};

use crate::fetch::{FetchCommand, FetchInput};
use crate::input::{HashInput, ReadCommand, ReadInput, repository_dir};
use crate::{Fetch, GitProvider, Hash, Read};

#[derive(Parser)]
#[command(
    name = "git",
    version,
    about = "git over repositories in the conversation's workspace",
    override_usage = "git [OPTIONS] <COMMAND> [ARG]...",
    after_help = "Read: rev-parse, log, show, diff BASE HEAD [-- PATH...], and hash-object --stdin, which hashes what is piped straight into it.\n  show COMMIT prints its message and its patch against its parent (a merge prints no patch); show REV:PATH prints a file.\n  diff --stat BASE HEAD and show --stat COMMIT print the size of a change per file; show -s prints only the message.\n  log [RANGE] -- PATH... lists the commits that changed the paths, as in `git -C repos/app.git log -n 5 -- src/lib.rs`. It stops where a file was moved; show that commit for the old name. On a shallow clone the oldest commit is listed for every path it holds. When log reaches that commit it says so on stderr, with the git fetch --deepen command that brings older history.\n  log --decorate names the branches and tags at each commit, --all starts from every ref, and --date=short, iso or iso-strict sets the dates.\n  diff and show print a moved file as a rename. That reads every added and deleted file; --no-renames skips it.\nFetch: clone [--depth N] [--branch NAME] [--bare] OWNER/REPO DIR, fetch [--depth N | --deepen N] [origin] REV..., checkout REV, checkout [REV] -- PATH..., worktree add [--no-checkout] PATH REV.\n  clone --branch NAME starts from that branch or tag, as in `git clone --branch v1.2.0 OWNER/REPO DIR`; on a tag, HEAD is detached.\n  checkout -- FILE undoes your changes to a file, edited or deleted: it comes back as it was last staged, or as REV has it with checkout REV -- FILE. `checkout HEAD -- .` does it for every tracked file. What was in the file is lost.\nPoint -C at the repository's directory in the workspace, as in `git -C repos/app.git diff main topic -- src/`."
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
    #[command(subcommand)]
    words: Words,
}

/// The command word and what follows it, whole. As arguments of its own, clap would drop a `--`
/// that comes first, and `checkout -- FILE` would read as `checkout FILE`.
struct Words {
    command: String,
    args: Vec<String>,
}

impl Subcommand for Words {
    fn augment_subcommands(grammar: Command) -> Command {
        grammar
            .allow_external_subcommands(true)
            .external_subcommand_value_parser(clap::value_parser!(String))
    }

    fn augment_subcommands_for_update(grammar: Command) -> Command {
        Self::augment_subcommands(grammar)
    }

    fn has_subcommand(_: &str) -> bool {
        true
    }
}

impl FromArgMatches for Words {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        let (command, rest) = matches
            .subcommand()
            .ok_or_else(|| clap::Error::new(ErrorKind::MissingSubcommand))?;
        let args: Vec<String> = rest
            .get_many::<String>("")
            .unwrap_or_default()
            .cloned()
            .collect();
        // `git COMMAND --help` prints the one help page, which clap returns as an error.
        if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
            Git::command()
                .no_binary_name(true)
                .try_get_matches_from(["--help"])?;
        }
        Ok(Self {
            command: command.to_owned(),
            args,
        })
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

pub(crate) fn propose(git: Git, stdin_piped: bool) -> Result<Proposal<GitProvider>, Usage> {
    let _ = git.no_pager;
    let Words {
        command: word,
        args,
    } = git.words;
    if word == "hash-object" {
        return match args.as_slice() {
            [stdin] if stdin == "--stdin" && stdin_piped => Ok(Proposal::to::<Hash>(HashInput {})),
            [stdin] if stdin == "--stdin" => Err(Usage::new(
                "git hash-object --stdin: nothing was piped in. A command inside braces, a function or an if gets no pipe; put git right after it, as in printf 'abc\\n' | git hash-object --stdin",
            )),
            args if args.iter().any(|arg| arg == "-w") => Err(Usage::new(
                "git hash-object -w writes to the repository; this provider is read-only. Use git hash-object --stdin",
            )),
            _ => Err(Usage::new(
                "git hash-object: this provider hashes piped stdin only; use git hash-object --stdin",
            )),
        };
    }
    let command = match (ReadCommand::parse(&word), FetchCommand::parse(&word)) {
        (Some(read), _) => Parsed::Read(read),
        (None, Some(fetch)) => Parsed::Fetch(fetch),
        (None, None) => {
            return Err(Usage::new(format!(
                "git: '{}' is not supported; this provider runs rev-parse, log, show, diff, hash-object --stdin, clone, fetch, checkout and worktree add",
                word
            )));
        }
    };
    let mut parts: Vec<String> = git.directory;
    if matches!(command, Parsed::Fetch(_)) && git.git_dir.is_some() {
        return Err(Usage::new(format!(
            "git: --git-dir is not taken by git {}; point -C at the repository or working tree",
            word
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
            args,
        }),
        Parsed::Read(command) => Proposal::to::<Read>(ReadInput {
            repository,
            command,
            args,
        }),
    })
}

/// The command word, parsed for the capability that runs it.
enum Parsed {
    Read(ReadCommand),
    Fetch(FetchCommand),
}
