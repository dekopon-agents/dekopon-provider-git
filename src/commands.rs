use clap::error::ErrorKind;
use clap::{ArgMatches, Command, CommandFactory as _, FromArgMatches, Parser, Subcommand};
use dekopon_provider_sdk::provider::{Proposal, Usage};

use crate::fetch::{FetchCommand, FetchInput};
use crate::input::{HashInput, ReadCommand, ReadInput, repository_dir};
use crate::pool::join;
use crate::{Fetch, GitProvider, Hash, Read};

#[derive(Parser)]
#[command(
    name = "git",
    version,
    about = "git over repositories in the conversation's workspace",
    override_usage = "git [OPTIONS] <COMMAND> [ARG]...",
    after_help = "Read: rev-parse, log, show, diff BASE HEAD [-- PATH...], status [--short] [-- PATH...], ls-files, ls-tree [-r] [--name-only] REV, and hash-object --stdin, which hashes what is piped straight into it.\n  `git -C repos/app rev-parse --is-shallow-repository --abbrev-ref HEAD` prints true or false, then the branch name or HEAD when detached. --is-bare-repository and --is-inside-work-tree also print true or false. --show-toplevel prints the checkout path for -C and fails in a bare repository.\n  show COMMIT [-- PATH...] prints the message and patch. `git show HEAD -- src/` prints nothing if src/ was unchanged. A merge prints no patch. show REV:PATH prints a file.\n  diff --stat BASE HEAD and show --stat COMMIT print the size of a change per file; show -s prints only the message.\n  diff --check BASE HEAD lists whitespace errors and conflict markers in the added lines, and exits 2 when there are any.\n  `git ls-files` lists this checkout's index. ls-tree REV lists immediate entries with mode, type, object ID and name. `git ls-tree -r --name-only HEAD` lists all committed paths, even in a bare clone. Both skip file contents. Limit either with literal paths after --, as in `git ls-tree HEAD -- src/`.\n  status says what changed in a checkout. `git -C repos/app status --short` prints a line per file: M edited, D deleted, ?? not tracked; nothing means nothing changed. It reads every tracked file, so in a large checkout name a part, as in git status --short -- src/. It doesn't read .gitignore, so ignored files show as not tracked. git add, commit and restore, which its long form suggests, don't run here; checkout -- FILE undoes an edit.\n  log [RANGE] -- PATH... lists the commits that changed the paths, as in `git -C repos/app.git log -n 5 -- src/lib.rs`. It stops where a file was moved; show that commit for the old name. On a shallow clone the oldest commit is listed for every path it holds. When log reaches that commit it says so on stderr, with the git fetch --deepen command that brings older history.\n  `git log -5 --oneline --name-only` lists changed files per commit. Try --name-status, --numstat or --stat for more detail. -- PATH... limits the list. Merges have no list by default. If a shallow clone lacks the parent, log skips the list and says why on stderr.\n  log --decorate names the branches and tags at each commit, --all starts from every ref, and --date=short, iso or iso-strict sets the dates.\n  `git -C repos/app log --format='%H %D %s'` prints the commit id, names and subject. %d adds a leading space and parentheses around the names. Omit %D, %d and --decorate to skip reading every ref for decorations.\n  log, show and diff read added and deleted files to find renames. --no-renames skips that work. Counts read changed files too. Limit log with -n N or a range.\nFetch: clone [--depth N] [--branch NAME | --revision REV] [--filter=blob:limit=N] [--bare] OWNER/REPO DIR, fetch [--depth N | --deepen N] [origin] REV... (HEAD fetches the default branch), checkout REV, checkout [REV] -- PATH..., worktree add [--no-checkout] PATH REV.\n  clone --branch NAME starts from that branch or tag, as in `git clone --branch v1.2.0 OWNER/REPO DIR`; on a tag, HEAD is detached.\n  clone --revision REV fetches only that ref or full commit ID and detaches HEAD without creating branches. For a pull request in one download, use `git clone --depth 1 --revision=refs/pull/N/head OWNER/REPO DIR`.\n  `git clone --filter=blob:limit=100k OWNER/REPO DIR` leaves out files of 100 KiB or more (N takes bytes, k or m). Reads stay local. Each fetch downloads the filtered tree again.\n  checkout -- FILE restores an edited or deleted file as it was last staged. Use checkout REV -- FILE for the version in REV. Quote the exact name, as in `git checkout -- 'pages/[id].tsx'`. Patterns never expand. A folder restores every tracked file under it. `checkout HEAD -- .` restores every tracked file. Your edits to the restored files are lost.\nPoint -C at the repository's directory in the workspace, as in `git -C repos/app.git diff main topic -- src/`. A leading / is the workspace root, so /repos/app.git is the same directory."
)]
pub struct Git {
    /// Run as if git started in PATH, a directory in the workspace; repeated, each is relative to the last. A leading / is the workspace root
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

// Whole, because clap would drop a `--` that comes first, and `checkout -- FILE` would read as
// `checkout FILE`.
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
                "git: '{}' is not supported; this provider runs rev-parse, log, show, diff, status, ls-files, ls-tree, hash-object --stdin, clone, fetch, checkout and worktree add",
                word
            )));
        }
    };
    let mut parts: Vec<String> = git.directory;
    let in_a_tree = matches!(
        command,
        Parsed::Fetch(_) | Parsed::Read(ReadCommand::Status)
    );
    if in_a_tree && git.git_dir.is_some() {
        return Err(Usage::new(format!(
            "git: --git-dir is not taken by git {}; point -C at the repository or working tree",
            word
        )));
    }
    parts.extend(git.git_dir);
    let mut at = String::new();
    for part in &parts {
        let Some(dir) = repository_dir(part) else {
            return Err(Usage::new(format!(
                "git: repository path '{part}' is refused; -C and --git-dir take a directory in the workspace, as repos/app or /repos/app, with no '..'"
            )));
        };
        at = if part.starts_with('/') {
            dir
        } else {
            join(&at, &dir)
        };
    }
    let repository = (!at.is_empty()).then_some(at);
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

enum Parsed {
    Read(ReadCommand),
    Fetch(FetchCommand),
}
