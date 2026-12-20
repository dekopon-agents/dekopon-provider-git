use std::collections::{BTreeSet, HashSet};

use dekopon_provider_sdk::provider::endpoint::Base;
use gix_hash::ObjectId;
use gix_object::Kind;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::diff;
use crate::error::GitError;
use crate::index::{self, Entries, Tracked};
use crate::layout::{self, Location};
use crate::odb::{Odb, refname_ok};
use crate::pack;
use crate::pool::{
    Content, Emptied, FETCH_LIMITS, Io, Placed, Pool, Stats, is_dir, join, limit_name,
};
use crate::remote::{Depth, Remote, Traffic, Transport, Want};
use crate::repo;

/// Names tried for a directory this call claims before it gives up.
const CLAIM_TRIES: u32 = 100;

/// A tree entry's mode for a submodule's commit.
const GITLINK: u32 = 0o160_000;

/// The commands `git.fetch` runs.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum FetchCommand {
    Clone,
    Fetch,
    Checkout,
    Worktree,
}

impl FetchCommand {
    pub(crate) fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "clone" => Self::Clone,
            "fetch" => Self::Fetch,
            "checkout" => Self::Checkout,
            "worktree" => Self::Worktree,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
#[schemars(
    description = "Clone or fetch a repository from the owner's git origin into the conversation's workspace, or check out a revision into a working tree there. Shallow (depth 1) unless told otherwise."
)]
pub struct FetchInput {
    /// The directory git runs in, relative to the workspace root, as `git -C` takes it; the root when absent. No leading `/` and no `..`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub repository: Option<String>,
    pub command: FetchCommand,
    /// The command's arguments as git takes them, for example `["--depth", "1", "dekopon-agents/dekopon", "repos/dekopon.git"]`.
    #[serde(default)]
    #[schemars(length(max = 256))]
    pub args: Vec<String>,
}

pub struct FetchOutcome {
    pub stdout: Vec<u8>,
    pub error: Option<GitError>,
    pub stats: Stats,
    pub traffic: Traffic,
}

struct Ctx<'a, P: Pool, T: Transport> {
    io: Io<'a, P>,
    transport: &'a T,
    base: &'a Base,
    cwd: String,
    out: String,
    traffic: Traffic,
}

pub fn run<P: Pool, T: Transport>(
    pool: &P,
    transport: &T,
    base: &Base,
    input: &FetchInput,
) -> FetchOutcome {
    let cwd = match input.repository.as_deref() {
        None => Ok(String::new()),
        Some(dir) => crate::input::repository_dir(dir).map_err(|_| {
            GitError::fatal(format!(
                "cannot change to '{dir}': paths are relative to the workspace root, with no leading '/' and no '..'"
            ))
        }),
    };
    let io = Io::with_limits(pool, String::new(), FETCH_LIMITS);
    let mut ctx = Ctx {
        io,
        transport,
        base,
        cwd: cwd.as_ref().cloned().unwrap_or_default(),
        out: String::new(),
        traffic: Traffic::default(),
    };
    let result = cwd.and_then(|_| {
        ctx.check_cwd()?;
        match input.command {
            FetchCommand::Clone => ctx.clone(&input.args),
            FetchCommand::Fetch => ctx.fetch(&input.args),
            FetchCommand::Checkout => ctx.checkout(&input.args),
            FetchCommand::Worktree => ctx.worktree(&input.args),
        }
    });
    FetchOutcome {
        stdout: ctx.out.into_bytes(),
        error: result.err(),
        stats: ctx.io.stats(),
        traffic: ctx.traffic,
    }
}

fn usage(message: impl Into<String>) -> GitError {
    GitError::usage(message)
}

fn number(option: &str, value: Option<&str>) -> Result<u32, GitError> {
    let value = value.ok_or_else(|| usage(format!("error: option `{option}' requires a value")))?;
    value
        .parse::<u32>()
        .ok()
        .filter(|depth| *depth >= 1)
        .ok_or_else(|| GitError::fatal(format!("depth {value} is not a positive number")))
}

/// Pulls `--depth N`, `--depth=N`, `--deepen N` and `--deepen=N` out of `args`.
fn depth_option(args: &[String], allow_deepen: bool) -> Result<(Depth, Vec<String>), GitError> {
    let mut depth = Depth::default();
    let mut seen = false;
    let mut rest = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (option, inline) = match arg.split_once('=') {
            Some((option, value)) if option.starts_with("--") => (option, Some(value)),
            _ => (arg.as_str(), None),
        };
        let deepen = match option {
            "--depth" => false,
            "--deepen" if allow_deepen => true,
            _ => {
                rest.push(arg.clone());
                continue;
            }
        };
        if seen {
            return Err(GitError::fatal(
                "options '--depth' and '--deepen' cannot be used together",
            ));
        }
        seen = true;
        let value = match inline {
            Some(value) => Some(value),
            None => iter.next().map(String::as_str),
        };
        let n = number(option, value)?;
        depth = if deepen {
            Depth::Deepen(n)
        } else {
            Depth::Shallow(n)
        };
    }
    Ok((depth, rest))
}

fn depth_text(depth: Depth) -> String {
    match depth {
        Depth::Shallow(n) => format!("at depth {n}"),
        Depth::Deepen(n) => format!("deepened by {n}"),
    }
}

fn valid_name(part: &str, max: usize, dots: bool) -> bool {
    !part.is_empty()
        && part.len() <= max
        && part != "."
        && part != ".."
        && part.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'-' || (dots && matches!(byte, b'.' | b'_'))
        })
}

/// `OWNER/REPO`, from `OWNER/REPO[.git]` or a URL on the owner's origin.
pub(crate) fn repository_path(base: &Base, spec: &str) -> Result<String, GitError> {
    let rest = if spec.contains("://") {
        spec.strip_prefix(base.as_str())
            .and_then(|rest| rest.strip_prefix('/'))
            .ok_or_else(|| {
                GitError::fatal(format!(
                    "'{spec}' is not on the configured origin {base}; this provider fetches only from there"
                ))
            })?
    } else {
        spec
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    match rest.split_once('/') {
        Some((owner, name)) if valid_name(owner, 39, false) && valid_name(name, 100, true) => {
            Ok(format!("{owner}/{name}"))
        }
        _ => Err(GitError::fatal(format!(
            "repository '{spec}' is not OWNER/REPO or a URL on {base}"
        ))),
    }
}

fn url(base: &Base, path: &str) -> Result<String, GitError> {
    base.join(&format!("/{path}.git"))
        .map_err(|error| GitError::fatal(error.to_string()))
}

fn subject(raw: &[u8]) -> String {
    let message = raw
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .map_or(&[][..], |at| &raw[at + 2..]);
    let line = message
        .split(|&byte| byte == b'\n')
        .next()
        .unwrap_or_default();
    String::from_utf8_lossy(line).into_owned()
}

/// A tree entry's path is checked as git's verify_path does before anything is written.
fn checked_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name != b"."
        && name != b".."
        && !name.eq_ignore_ascii_case(b".git")
        && !name.contains(&b'/')
        && !name.contains(&0)
}

/// Where a full `checkout REV` points HEAD once its files are committed.
enum Head {
    /// At the local branch REV names.
    Branch(String),
    /// At the commit itself.
    Detached,
}

/// What a checkout adds beside its tree: a new worktree's admin files and `.git` file, written
/// by `setup` once the checkout is known to fit, or the HEAD a full `checkout REV` writes last.
struct Extra<'a> {
    bytes: u64,
    entries: u64,
    setup: &'a dyn Fn() -> Result<(), GitError>,
}

#[derive(Default)]
struct Written {
    files: u64,
    bytes: u64,
    removed: u64,
}

/// A checkout that fits, with its removals done and its directories made. What is left is to
/// commit its files and then its index.
struct Prepared {
    files: Vec<(String, ObjectId)>,
    index: Vec<u8>,
    removed: u64,
}

/// What a clone or a new worktree found at its destination, which it may take.
#[derive(Clone, Copy)]
enum Destination {
    Missing,
    Empty,
}

/// What a clone or new worktree placed at `root` up to its rename, for a failure after it to
/// remove: `root` itself, as `found` says, and each entry under it, by its path relative to `root`,
/// as it was just before the rename. The call publishes nothing there after the rename; the
/// files it commits are never published, as the call fails.
struct Placement {
    root: String,
    found: Destination,
    entries: Vec<(String, Mine)>,
}

/// An entry a clone or new worktree placed.
enum Mine {
    Directory,
    /// A file, with what the call published there and its modification time, in milliseconds,
    /// just before the rename.
    File {
        content: Content,
        modified_ms: u64,
    },
}

/// What removing a [`Placement`] left at its root.
enum Left {
    Nothing,
    /// The root, kept for entries another writer put in it.
    Others,
    /// Another writer's file in place of the root directory.
    Replaced,
}

/// The error of a checkout stopped part-way in an existing tree.
fn incomplete(error: GitError, worktree: &str, commit: ObjectId) -> GitError {
    error.context(format!(
        "'{worktree}' is incomplete: the paths that leave its tree for {commit}'s were removed, and its other files, its index and HEAD are as they were, so git shows the removed paths as deleted"
    ))
}

impl<P: Pool, T: Transport> Ctx<'_, P, T> {
    fn check_cwd(&self) -> Result<(), GitError> {
        if self.cwd.is_empty() {
            return Ok(());
        }
        match self.io.stat(&self.cwd)? {
            Some(stat) if crate::pool::is_dir(&stat) => Ok(()),
            Some(_) => Err(GitError::fatal(format!(
                "cannot change to '{}': Not a directory",
                self.cwd
            ))),
            None => Err(GitError::fatal(format!(
                "cannot change to '{}': No such file or directory",
                self.cwd
            ))),
        }
    }

    fn place(&self, path: &str) -> Result<String, GitError> {
        layout::resolve(&self.cwd, path)
            .ok_or_else(|| GitError::fatal(format!("'{path}' is outside the workspace")))
    }

    fn locate(&self) -> Result<Location, GitError> {
        layout::discover(&self.io, &self.cwd)?.ok_or_else(|| {
            GitError::fatal("not a git repository (or any of the parent directories): .git")
        })
    }

    /// What is at `dir`, if a clone or a new worktree may take it; `None` when something is.
    fn destination(&self, dir: &str) -> Result<Option<Destination>, GitError> {
        if dir.is_empty() {
            return Ok(None);
        }
        match self.io.stat(dir)? {
            None => Ok(Some(Destination::Missing)),
            Some(stat)
                if crate::pool::is_dir(&stat)
                    && self.io.list(dir)?.unwrap_or_default().is_empty() =>
            {
                Ok(Some(Destination::Empty))
            }
            Some(_) => Ok(None),
        }
    }

    fn note(&mut self, remote: &Remote<'_, T>) {
        let traffic = remote.traffic();
        self.traffic.requests += traffic.requests;
        self.traffic.received += traffic.received;
    }

    /// Writes the pack and then its index, so a reader never sees an unindexed pack. A refusal
    /// of either discards what this call wrote and touches nothing else.
    fn write_pack(
        &self,
        gitdir: &Io<'_, P>,
        pack: &[u8],
        indexed: &pack::Indexed,
    ) -> Result<(), GitError> {
        let stem = format!("objects/pack/pack-{}", indexed.checksum);
        gitdir.write_file(&format!("{stem}.pack"), pack)?;
        if let Err(error) = gitdir.write_file(&format!("{stem}.idx"), &indexed.idx) {
            return Err(match gitdir.remove(&format!("{stem}.pack")) {
                Ok(()) => error,
                Err(left) => error.context(format!("its pack was left without an index: {left}")),
            });
        }
        Ok(())
    }

    fn remove_tree(&self, dir: &str) -> Result<(), GitError> {
        for entry in self.io.list(dir)?.unwrap_or_default() {
            let path = join(dir, &entry.name);
            if is_dir(&entry.stat) {
                self.remove_tree(&path)?;
            } else {
                self.io.remove(&path)?;
            }
        }
        self.io.remove(dir)
    }

    /// Claims a new directory beside `target`, `NAME.incomplete`, for this call to build its git
    /// directory and the tree's directories in. One rename puts it at `target`, so nothing
    /// another writer puts at `target` before then is overwritten or removed. The staging
    /// directory, like a new worktree's entry under `worktrees/` before the rename, is the
    /// call's own, removed whole on failure, and, as with native git, no lock keeps another
    /// writer out of it while the call runs. After the rename a failure removes only what the
    /// call placed ([`Self::discard_placed`]).
    fn claim_beside(&self, target: &str) -> Result<String, GitError> {
        let (parent, leaf) = target.rsplit_once('/').unwrap_or(("", target));
        self.io.create_dirs(parent)?;
        self.claim_named(parent, &format!("{leaf}.incomplete"), "-")
    }

    /// Claims `dir/NAME`, or `dir/NAME{sep}1` and on while those exist.
    fn claim_named(&self, dir: &str, name: &str, sep: &str) -> Result<String, GitError> {
        for n in 0..CLAIM_TRIES {
            let path = join(
                dir,
                &if n == 0 {
                    name.to_owned()
                } else {
                    format!("{name}{sep}{n}")
                },
            );
            if self.io.claim_directory(&path)? == Placed::Done {
                return Ok(path);
            }
        }
        Err(GitError::fatal(format!(
            "cannot claim a directory: '{}' and the next {} names after it already exist",
            join(dir, name),
            CLAIM_TRIES - 1
        )))
    }

    /// Removes directories this call claimed, with everything in them, after `error`. If that
    /// fails too, the error says what is left.
    fn discard_claimed(&self, error: GitError, claimed: &[&str]) -> GitError {
        for dir in claimed {
            if let Err(left) = self.remove_tree(dir) {
                return error.context(format!(
                    "'{dir}' holds part of it and was left as it is: {left}"
                ));
            }
        }
        error
    }

    /// Every directory under `root`, and every file this call published there, by its path
    /// relative to `root`. A file the call did not publish is another writer's.
    fn walk(&self, root: &str) -> Result<Vec<(String, Mine)>, GitError> {
        let mut entries = Vec::new();
        let mut stack = vec![String::new()];
        while let Some(dir) = stack.pop() {
            for entry in self.io.list(&join(root, &dir))?.unwrap_or_default() {
                let path = join(&dir, &entry.name);
                if is_dir(&entry.stat) {
                    stack.push(path.clone());
                    entries.push((path, Mine::Directory));
                } else if let Some(content) = self.io.published(&join(root, &path)) {
                    let modified_ms = entry.stat.modified_ms;
                    entries.push((
                        path,
                        Mine::File {
                            content,
                            modified_ms,
                        },
                    ));
                }
            }
        }
        Ok(entries)
    }

    /// Removes, after `error`, each entry of each placement that is still as the call placed it,
    /// deepest first, then its root if the call made it and nothing is left in it. A file is the
    /// call's only while its size and modification time are what they were just before the
    /// rename and it holds the bytes the call published there, read back to check. An
    /// entry another writer put there stays, with every directory on the way to it, and so does
    /// a file in place of the root; the error says which root was left. If a removal or a check
    /// fails, the error says what is left and the placements after it stay as they are.
    fn discard_placed(&self, mut error: GitError, placements: &[Placement]) -> GitError {
        for placement in placements {
            match self.remove_placed(placement) {
                Ok(Left::Nothing) => {}
                Ok(Left::Others) => {
                    error = error.context(format!(
                        "'{}' was left with entries this call did not place",
                        placement.root
                    ));
                }
                Ok(Left::Replaced) => {
                    error = error.context(format!(
                        "'{}' was left as it is: another writer put a file in place of the directory this call placed",
                        placement.root
                    ));
                }
                Err(left) => {
                    return error.context(format!(
                        "'{}' holds part of it and was left as it is: {left}",
                        placement.root
                    ));
                }
            }
        }
        error
    }

    fn remove_placed(&self, placement: &Placement) -> Result<Left, GitError> {
        let mut entries: Vec<&(String, Mine)> = placement.entries.iter().collect();
        // A path sorts after the directories on the way to it, so in reverse it comes first.
        entries.sort_by(|a, b| b.0.cmp(&a.0));
        for (rel, placed) in entries {
            let path = join(&placement.root, rel);
            let Some(now) = self.io.stat(&path)? else {
                continue;
            };
            match placed {
                Mine::Directory if is_dir(&now) => {
                    self.io.remove_if_empty(&path)?;
                }
                // Size and time are checked first, so a file another writer touched is not read.
                Mine::File {
                    content,
                    modified_ms,
                } if !is_dir(&now)
                    && now.size == content.size
                    && now.modified_ms == *modified_ms
                    && self.io.content(&path)? == Some(*content) =>
                {
                    self.io.remove(&path)?;
                }
                // Another writer's entry in its place.
                Mine::Directory | Mine::File { .. } => {}
            }
        }
        let root = &placement.root;
        let Some(now) = self.io.stat(root)? else {
            return Ok(Left::Nothing);
        };
        if !is_dir(&now) {
            return Ok(Left::Replaced);
        }
        let kept = match placement.found {
            Destination::Missing => self.io.remove_if_empty(root)? == Emptied::Kept,
            Destination::Empty => self
                .io
                .list(root)?
                .is_some_and(|entries| !entries.is_empty()),
        };
        Ok(if kept { Left::Others } else { Left::Nothing })
    }

    fn clone(&mut self, args: &[String]) -> Result<(), GitError> {
        let (depth, rest) = depth_option(args, false)?;
        let mut bare = false;
        let mut positional = Vec::new();
        let mut dashdash = false;
        for arg in rest {
            match arg.as_str() {
                "--bare" if !dashdash => bare = true,
                "--" if !dashdash => dashdash = true,
                "-q" | "--quiet" | "--no-tags" | "--single-branch" if !dashdash => {}
                option if option.starts_with('-') && !dashdash => {
                    return Err(GitError::unsupported(format!(
                        "error: git clone: '{option}' is not supported by this provider; it takes --depth N and --bare"
                    )));
                }
                _ => positional.push(arg),
            }
        }
        let (spec, dir) = match positional.as_slice() {
            [spec] => (spec, None),
            [spec, dir] => (spec, Some(dir)),
            [] => return Err(usage("fatal: You must specify a repository to clone.")),
            _ => return Err(usage("fatal: Too many arguments.")),
        };
        let path = repository_path(self.base, spec)?;
        let name = path
            .rsplit_once('/')
            .map_or(path.as_str(), |(_, name)| name);
        let dir = match dir {
            Some(dir) => dir.clone(),
            None if bare => format!("{name}.git"),
            None => name.to_owned(),
        };
        let target = self.place(&dir)?;
        let Some(found) = self.destination(&target)? else {
            return Err(GitError::fatal(format!(
                "destination path '{dir}' already exists and is not an empty directory."
            )));
        };
        let remote = Remote::new(self.transport, url(self.base, &path)?);
        let fetched = (|| {
            remote.discover()?;
            let head = remote
                .ls_refs(&["HEAD".to_owned()])?
                .into_iter()
                .find(|found| found.name == "HEAD")
                .ok_or_else(|| GitError::fatal("You appear to have cloned an empty repository; this provider clones a repository with a HEAD"))?;
            let branch = head
                .symref_target
                .as_deref()
                .and_then(|target| target.strip_prefix("refs/heads/"))
                .filter(|branch| refname_ok(&format!("refs/heads/{branch}")))
                .map(str::to_owned);
            let fetched = remote.fetch(&Want {
                wants: vec![head.id],
                depth,
                ..Want::default()
            })?;
            Ok::<_, GitError>((head.id, branch, fetched))
        })();
        self.note(&remote);
        let (head, branch, fetched) = fetched?;
        let wire = fetched.pack.len();
        let (pack_bytes, indexed) = pack::index(fetched.pack, &mut |_| Ok(None))?;
        self.out.push_str(&format!(
            "Cloning into {}'{dir}'...\n",
            if bare { "bare repository " } else { "" }
        ));
        let staging = self.claim_beside(&target)?;
        let gitdir_path = if bare {
            staging.clone()
        } else {
            join(&staging, ".git")
        };
        // The git directory and the tree's directories are built in `staging` and renamed into
        // place; the files and the index are then committed at their paths under `target`, as
        // the broker publishes a committed file where it was staged, after the rename.
        let built = (|| {
            if !bare {
                self.io.create_directory(&gitdir_path)?;
            }
            let gitdir = self.io.at(&gitdir_path);
            repo::init(&gitdir, bare, &url(self.base, &path)?)?;
            match &branch {
                Some(branch) => {
                    repo::write_symref(&gitdir, "HEAD", &format!("refs/heads/{branch}"))?
                }
                None => gitdir.write_file("HEAD", format!("{head}\n").as_bytes())?,
            }
            self.write_pack(&gitdir, &pack_bytes, &indexed)?;
            repo::update_shallow(&gitdir, &[], &fetched.shallow, &fetched.unshallow)?;
            if let Some(branch) = &branch {
                repo::write_ref(&gitdir, &format!("refs/heads/{branch}"), &head)?;
                if !bare {
                    repo::write_ref(&gitdir, &format!("refs/remotes/origin/{branch}"), &head)?;
                    repo::write_symref(
                        &gitdir,
                        "refs/remotes/origin/HEAD",
                        &format!("refs/remotes/origin/{branch}"),
                    )?;
                }
            }
            if bare {
                return Ok(None);
            }
            let gitdir = self.io.at(&gitdir_path);
            let mut odb = Odb::open(gitdir, &gitdir_path)?;
            let prepared = self.prepare(
                &mut odb,
                &staging,
                &join(&gitdir_path, "index"),
                head,
                None,
                true,
                None,
            )?;
            Ok(Some((odb, prepared)))
        })()
        .and_then(|built| {
            // What the rename places, for a failure after it to remove.
            let entries = match built {
                Some(_) => self.walk(&staging)?,
                None => Vec::new(),
            };
            match self.io.rename_into(&staging, &target)? {
                Placed::Done => Ok((built, entries)),
                Placed::Occupied => Err(GitError::fatal(format!(
                    "destination path '{dir}' already exists and is not an empty directory."
                ))),
            }
        });
        // Native git removes what a failed clone made, and only that.
        let (built, entries) = built.map_err(|error| self.discard_claimed(error, &[&staging]))?;
        let written = match built {
            None => Written::default(),
            Some((mut odb, prepared)) => {
                let gitdir_path = join(&target, ".git");
                // Its pack is open already; anything read by path is read at its new place.
                odb.io = self.io.at(&gitdir_path);
                let placed = Placement {
                    root: target.clone(),
                    found,
                    entries,
                };
                self.fill(&mut odb, prepared, &target, &join(&gitdir_path, "index"))
                    .map_err(|error| self.discard_placed(error, &[placed]))?
            }
        };
        self.out.push_str(&format!(
            "Fetched {} objects ({} bytes of pack) {} in {} requests.\n",
            indexed.received,
            wire,
            depth_text(depth),
            self.traffic.requests
        ));
        if !bare {
            self.out.push_str(&format!(
                "Checked out {} files ({} bytes) of {head} into '{dir}'.\n",
                written.files, written.bytes
            ));
        }
        Ok(())
    }

    fn fetch(&mut self, args: &[String]) -> Result<(), GitError> {
        let (depth, rest) = depth_option(args, true)?;
        let mut revs = Vec::new();
        for arg in rest {
            match arg.as_str() {
                "-q" | "--quiet" | "--no-tags" => {}
                option if option.starts_with('-') => {
                    return Err(GitError::unsupported(format!(
                        "error: git fetch: '{option}' is not supported by this provider; it takes --depth N or --deepen N"
                    )));
                }
                _ => revs.push(arg),
            }
        }
        if revs.first().is_some_and(|first| first == "origin") {
            revs.remove(0);
        }
        if revs.is_empty() {
            return Err(usage(
                "error: git fetch: name the revisions to fetch, as git fetch origin SHA or git fetch origin pull/N/head",
            ));
        }
        let location = self.locate()?;
        let common = self.io.at(&location.common);
        let origin = repo::origin_url(&common)?
            .ok_or_else(|| GitError::fatal("'origin' does not appear to be a git repository"))?;
        let path = repository_path(self.base, &origin)?;
        let mut shas = Vec::new();
        let mut names = Vec::new();
        for rev in &revs {
            if rev.contains(':') || rev.starts_with('+') {
                return Err(GitError::unsupported(format!(
                    "error: git fetch: refspec '{rev}' is not supported; name the SHA or ref, and the provider keeps it as a ref"
                )));
            }
            if rev.len() == 40 && rev.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                let id =
                    ObjectId::from_hex(rev.to_ascii_lowercase().as_bytes()).map_err(|error| {
                        GitError::fatal(format!("invalid object name '{rev}': {error}"))
                    })?;
                shas.push(id);
            } else {
                let full = if rev.starts_with("refs/") {
                    rev.clone()
                } else {
                    format!("refs/{rev}")
                };
                if !refname_ok(&full) {
                    return Err(GitError::fatal(format!("invalid refspec '{rev}'")));
                }
                names.push(rev.clone());
            }
        }
        let mut odb = Odb::open(self.io.at(&location.common), &location.common)?;
        let haves: BTreeSet<ObjectId> = odb.refs()?.into_values().collect();
        let shallow = odb.shallow_ids()?;
        let remote = Remote::new(self.transport, url(self.base, &path)?);
        let result = (|| {
            remote.discover()?;
            let mut wants: Vec<(ObjectId, String)> = shas
                .iter()
                .map(|id| (*id, format!("refs/fetched/{id}")))
                .collect();
            if !names.is_empty() {
                let mut prefixes = Vec::new();
                for name in &names {
                    prefixes.extend(candidates(name));
                }
                let found = remote.ls_refs(&prefixes)?;
                for name in &names {
                    let hit = candidates(name)
                        .into_iter()
                        .find_map(|candidate| found.iter().find(|found| found.name == candidate))
                        .ok_or_else(|| {
                            GitError::fatal(format!("couldn't find remote ref {name}"))
                        })?;
                    wants.push((hit.id, local_name(&hit.name)));
                }
            }
            let fetched = remote.fetch(&Want {
                wants: wants
                    .iter()
                    .map(|(id, _)| *id)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
                haves: haves.iter().copied().collect(),
                shallow: shallow.clone(),
                depth,
            })?;
            Ok::<_, GitError>((wants, fetched))
        })();
        self.note(&remote);
        let (wants, fetched) = result?;
        let wire = fetched.pack.len();
        let (pack_bytes, indexed) = pack::index(fetched.pack, &mut |id| {
            Ok(odb
                .find(id)?
                .map(|object| (object.kind, object.data.to_vec())))
        })?;
        drop(odb);
        let common = self.io.at(&location.common);
        if !indexed.objects.is_empty() {
            self.write_pack(&common, &pack_bytes, &indexed)?;
        }
        repo::update_shallow(&common, &shallow, &fetched.shallow, &fetched.unshallow)?;
        for (id, name) in &wants {
            repo::write_ref(&common, name, id)?;
        }
        self.out.push_str(&format!(
            "Fetched {} objects ({} bytes of pack) {} in {} requests, sending {} refs as haves; {} delta bases completed the pack from the repository.\n",
            indexed.received,
            wire,
            depth_text(depth),
            self.traffic.requests,
            haves.len(),
            indexed.objects.len() - indexed.received as usize
        ));
        for (id, name) in &wants {
            self.out.push_str(&format!("{id} {name}\n"));
        }
        Ok(())
    }

    fn commit_of(odb: &mut Odb<'_, P>, rev: &str) -> Result<Option<ObjectId>, GitError> {
        let Ok(id) = odb.revision(rev)? else {
            return Ok(None);
        };
        odb.peel(id, Kind::Commit)
    }

    fn checkout(&mut self, args: &[String]) -> Result<(), GitError> {
        let location = self.locate()?;
        let Some(worktree) = location.worktree.clone() else {
            return Err(GitError::fatal("this operation must be run in a work tree"));
        };
        let (rev, paths) = match args.split_first() {
            Some((rev, rest)) if !rev.starts_with('-') || rev == "--" => {
                let paths: Vec<String> = rest.iter().filter(|arg| *arg != "--").cloned().collect();
                (rev.clone(), paths)
            }
            Some((option, _)) => {
                return Err(GitError::unsupported(format!(
                    "error: git checkout: '{option}' is not supported by this provider; it takes REV [-- PATH...]"
                )));
            }
            None => return Err(usage("error: git checkout: name the revision to check out")),
        };
        let head = self
            .io
            .at(&location.gitdir)
            .read_file("HEAD")?
            .unwrap_or_default();
        let mut odb = Odb::with_head(self.io.at(&location.common), head);
        let partial = (!paths.is_empty()).then_some(paths.as_slice());
        // A full checkout of a local branch's name takes the branch's commit, as native git does,
        // even where a tag of the same name resolves first as a revision.
        let local = format!("refs/heads/{rev}");
        let branch = match partial {
            None if refname_ok(&local) => odb.refs()?.get(&local).copied(),
            _ => None,
        };
        let commit = match branch {
            Some(id) => odb.peel(id, Kind::Commit)?,
            None => Self::commit_of(&mut odb, &rev)?,
        }
        .ok_or_else(|| {
            GitError::exit1(format!(
                "error: pathspec '{rev}' did not match any file(s) known to git"
            ))
        })?;
        // A full checkout moves HEAD after its files are committed, while their bytes are still
        // held, so its staged copy is counted with them. What it reads is read before any write.
        let head = match (partial, branch) {
            (Some(_), _) => None,
            (None, Some(_)) => Some(Head::Branch(local)),
            (None, None) => Some(Head::Detached),
        };
        let raw = odb
            .commit(&commit)?
            .map(|commit| commit.raw)
            .unwrap_or_default();
        let no_setup = || Ok(());
        let extra = head.as_ref().map(|head| Extra {
            bytes: match head {
                Head::Branch(local) => format!("ref: {local}\n").len() as u64,
                Head::Detached => format!("{commit}\n").len() as u64,
            },
            entries: 1,
            setup: &no_setup,
        });
        let index_path = join(&location.gitdir, "index");
        let prepared = self.prepare(
            &mut odb,
            &worktree,
            &index_path,
            commit,
            partial,
            false,
            extra,
        )?;
        // Until the call exits 0 the committed files and index are not in the tree, so any
        // failure from here leaves the old files and index, less the paths removed.
        let written = self
            .fill(&mut odb, prepared, &worktree, &index_path)
            .map_err(|error| incomplete(error, &worktree, commit))?;
        if let Some(head) = head {
            let gitdir = self.io.at(&location.gitdir);
            match head {
                Head::Branch(local) => repo::write_symref(&gitdir, "HEAD", &local),
                Head::Detached => gitdir.write_file("HEAD", format!("{commit}\n").as_bytes()),
            }
            .map_err(|error| incomplete(error, &worktree, commit))?;
            self.out.push_str(&format!(
                "HEAD is now at {} {}\n",
                &commit.to_hex().to_string()[..7],
                subject(&raw)
            ));
        }
        self.out.push_str(&format!(
            "Updated {} files ({} bytes) and removed {} in '{worktree}'.\n",
            written.files, written.bytes, written.removed
        ));
        Ok(())
    }

    fn worktree(&mut self, args: &[String]) -> Result<(), GitError> {
        let Some((sub, rest)) = args.split_first() else {
            return Err(usage("usage: git worktree add [--no-checkout] PATH REV"));
        };
        if sub != "add" {
            return Err(GitError::unsupported(format!(
                "error: git worktree {sub} is not supported by this provider; it runs worktree add"
            )));
        }
        let mut no_checkout = false;
        let mut positional = Vec::new();
        for arg in rest {
            match arg.as_str() {
                "--no-checkout" => no_checkout = true,
                "--detach" | "-q" | "--quiet" => {}
                option if option.starts_with('-') => {
                    return Err(GitError::unsupported(format!(
                        "error: git worktree add: '{option}' is not supported by this provider; it takes --no-checkout PATH REV"
                    )));
                }
                _ => positional.push(arg.clone()),
            }
        }
        let (path, rev) = match positional.as_slice() {
            [path, rev] => (path.clone(), rev.clone()),
            [path] => (path.clone(), "HEAD".to_owned()),
            _ => return Err(usage("usage: git worktree add [--no-checkout] PATH REV")),
        };
        let location = self.locate()?;
        let target = self.place(&path)?;
        let Some(found) = self.destination(&target)? else {
            return Err(GitError::fatal(format!("'{path}' already exists")));
        };
        let head = self
            .io
            .at(&location.gitdir)
            .read_file("HEAD")?
            .unwrap_or_default();
        let mut odb = Odb::with_head(self.io.at(&location.common), head);
        let commit = Self::commit_of(&mut odb, &rev)?
            .ok_or_else(|| GitError::fatal(format!("invalid reference: {rev}")))?;
        // Read before any write, so nothing can fail on it after the tree is placed.
        let raw = odb
            .commit(&commit)?
            .map(|commit| commit.raw)
            .unwrap_or_default();
        let base = target.rsplit('/').next().unwrap_or("worktree").to_owned();
        let admin_root = join(&location.common, "worktrees");
        self.io.create_dirs(&admin_root)?;
        let wt_gitdir = self.claim_named(&admin_root, &base, "")?;
        let staging = self
            .claim_beside(&target)
            .map_err(|error| self.discard_claimed(error, &[&wt_gitdir]))?;
        let admin = [
            ("HEAD".to_owned(), format!("{commit}\n")),
            (
                "commondir".to_owned(),
                format!("{}\n", layout::relative(&wt_gitdir, &location.common)),
            ),
            (
                "gitdir".to_owned(),
                format!("{}\n", layout::relative(&wt_gitdir, &join(&target, ".git"))),
            ),
        ];
        // `staging` is `target`'s sibling, so a path relative to one is relative to the other.
        let dotgit = format!("gitdir: {}\n", layout::relative(&target, &wt_gitdir));
        let setup = || -> Result<(), GitError> {
            let gitdir = self.io.at(&wt_gitdir);
            for (file, text) in &admin {
                gitdir.write_file(file, text.as_bytes())?;
            }
            self.io.at(&staging).write_file(".git", dotgit.as_bytes())
        };
        let short = commit.to_hex().to_string()[..7].to_owned();
        let index_path = join(&wt_gitdir, "index");
        let prepared = (|| {
            if no_checkout {
                setup()?;
                return Ok(None);
            }
            let extra = Extra {
                bytes: admin.iter().map(|(_, text)| text.len() as u64).sum::<u64>()
                    + dotgit.len() as u64,
                entries: (admin.len() + 1) as u64,
                setup: &setup,
            };
            self.prepare(
                &mut odb,
                &staging,
                &index_path,
                commit,
                None,
                true,
                Some(extra),
            )
            .map(Some)
        })()
        .and_then(|prepared| {
            // What the rename places, and the entry under `worktrees/`, for a failure after it
            // to remove.
            let placed = match prepared {
                Some(_) => vec![
                    Placement {
                        root: target.clone(),
                        found,
                        entries: self.walk(&staging)?,
                    },
                    Placement {
                        root: wt_gitdir.clone(),
                        found: Destination::Missing,
                        entries: self.walk(&wt_gitdir)?,
                    },
                ],
                None => Vec::new(),
            };
            match self.io.rename_into(&staging, &target)? {
                Placed::Done => Ok((prepared, placed)),
                Placed::Occupied => Err(GitError::fatal(format!("'{path}' already exists"))),
            }
        })
        .map_err(|error| self.discard_claimed(error, &[&staging, &wt_gitdir]))?;
        let (prepared, placed) = prepared;
        let written = prepared
            .map(|prepared| self.fill(&mut odb, prepared, &target, &index_path))
            .transpose()
            .map_err(|error| self.discard_placed(error, &placed))?;
        self.out
            .push_str(&format!("Preparing worktree (detached HEAD {short})\n"));
        let Some(written) = written else {
            return Ok(());
        };
        self.out
            .push_str(&format!("HEAD is now at {short} {}\n", subject(&raw)));
        self.out.push_str(&format!(
            "Checked out {} files ({} bytes) into '{path}'.\n",
            written.files, written.bytes
        ));
        Ok(())
    }

    fn flatten(odb: &mut Odb<'_, P>, tree: ObjectId) -> Result<Entries, GitError> {
        let mut entries = Entries::new();
        let mut stack = vec![(Vec::new(), tree)];
        while let Some((prefix, tree)) = stack.pop() {
            for (name, mode, id) in odb.tree(&tree)? {
                if !checked_name(&name) {
                    return Err(GitError::fatal(format!(
                        "invalid path '{}{}'",
                        String::from_utf8_lossy(&prefix),
                        String::from_utf8_lossy(&name)
                    )));
                }
                let mut path = prefix.clone();
                path.extend_from_slice(&name);
                // The workspace names its files in UTF-8. A name that is not would be written
                // under its lossy form while the index records its bytes, and git would see the
                // file as deleted and another as untracked.
                if std::str::from_utf8(&name).is_err() {
                    return Err(GitError::fatal(format!(
                        "path is not UTF-8, which the workspace's file names must be: {}",
                        String::from_utf8_lossy(&diff::quote(&path))
                    )));
                }
                if mode == 0o040_000 {
                    path.push(b'/');
                    stack.push((path, id));
                } else {
                    entries.insert(path, Tracked { mode, id, size: 0 });
                }
            }
        }
        Ok(entries)
    }

    /// Plans the checkout of `commit`'s tree, or the paths under `partial`, into `worktree`, to be
    /// recorded in `index_path`. The bytes and entries needed are compared with the pool's
    /// headroom before the first write; then paths that left the tree are removed, at once, and
    /// the directories the new paths need are made. Only paths whose blob changed are kept to
    /// be written, by [`Self::fill`].
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    fn prepare(
        &self,
        odb: &mut Odb<'_, P>,
        worktree: &str,
        index_path: &str,
        commit: ObjectId,
        partial: Option<&[String]>,
        fresh: bool,
        extra: Option<Extra<'_>>,
    ) -> Result<Prepared, GitError> {
        let tree = odb
            .peel(commit, Kind::Tree)?
            .ok_or_else(|| GitError::fatal(format!("reference is not a tree: {commit}")))?;
        let mut target = Self::flatten(odb, tree)?;
        let old_index = match self.io.read_file(index_path)? {
            Some(bytes) if !fresh => Some(bytes),
            _ => None,
        };
        let old = old_index
            .as_deref()
            .map_or_else(|| Ok(Entries::new()), index::read)?;
        // A full checkout of a worktree with an index keeps what is staged: an index entry that
        // HEAD's tree lacks, or holds with another blob or mode. A path-limited checkout
        // replaces the entries it names, as native git's does.
        let staged: BTreeSet<Vec<u8>> = if partial.is_none() && old_index.is_some() {
            let head = match Self::commit_of(odb, "HEAD")? {
                Some(head) => {
                    let tree = odb.peel(head, Kind::Tree)?.ok_or_else(|| {
                        GitError::fatal(format!("reference is not a tree: {head}"))
                    })?;
                    Self::flatten(odb, tree)?
                }
                None => Entries::new(),
            };
            old.iter()
                .filter(|(path, was)| {
                    head.get(*path)
                        .is_none_or(|then| then.id != was.id || then.mode != was.mode)
                })
                .map(|(path, _)| path.clone())
                .collect()
        } else {
            BTreeSet::new()
        };
        if let Some(specs) = partial {
            for spec in specs {
                let spec = spec.trim_end_matches('/');
                let hit = target.keys().any(|path| {
                    path == spec.as_bytes() || path.starts_with(format!("{spec}/").as_bytes())
                });
                if spec.is_empty() || !hit {
                    return Err(GitError::exit1(format!(
                        "error: pathspec '{spec}' did not match any file(s) known to git"
                    )));
                }
            }
            target.retain(|path, _| {
                specs.iter().any(|spec| {
                    let spec = spec.trim_end_matches('/');
                    path == spec.as_bytes() || path.starts_with(format!("{spec}/").as_bytes())
                })
            });
        }
        let writes: Vec<Vec<u8>> = target
            .iter()
            .filter(|(path, tracked)| {
                old.get(*path)
                    .is_none_or(|was| was.id != tracked.id || was.mode != tracked.mode)
            })
            .map(|(path, _)| path.clone())
            .collect();
        let removes: Vec<Vec<u8>> = if partial.is_some() {
            Vec::new()
        } else {
            old.keys()
                .filter(|path| !target.contains_key(*path))
                .cloned()
                .collect()
        };
        let display = |path: &[u8]| join(worktree, &String::from_utf8_lossy(path));
        let mut dirs: BTreeSet<String> = BTreeSet::new();
        for path in &writes {
            let text = String::from_utf8_lossy(path).into_owned();
            let mut parts: Vec<&str> = text.split('/').collect();
            parts.pop();
            let mut at = String::new();
            for part in parts {
                at = join(&at, part);
                dirs.insert(at.clone());
            }
            if target[path].mode == GITLINK {
                dirs.insert(text.clone());
            }
        }
        let mut new_dirs = 0_u64;
        // Tracked paths already gone from the worktree: removing them frees nothing.
        let mut missing: BTreeSet<&[u8]> = BTreeSet::new();
        if fresh {
            new_dirs = dirs.len() as u64;
        } else {
            let mut changed = Vec::new();
            let mut untracked = Vec::new();
            let mut tracked_in_way = Vec::new();
            // Directories are made after the removals, so a file where one goes must be a path
            // the checkout removes, or a file that becomes a submodule (removed below), and
            // nothing else may stand there.
            for dir in &dirs {
                match self.io.stat(&join(worktree, dir))? {
                    None => new_dirs += 1,
                    Some(stat) if crate::pool::is_dir(&stat) => {}
                    Some(_) if removes.binary_search(&dir.as_bytes().to_vec()).is_ok() => {
                        new_dirs += 1;
                    }
                    Some(_)
                        if old
                            .get(dir.as_bytes())
                            .is_some_and(|was| was.mode != GITLINK)
                            && target
                                .get(dir.as_bytes())
                                .is_some_and(|now| now.mode == GITLINK) => {}
                    Some(_) if old.contains_key(dir.as_bytes()) => tracked_in_way.push(dir.clone()),
                    Some(_) => untracked.push(dir.clone()),
                }
            }
            if !tracked_in_way.is_empty() {
                return Err(GitError::exit1(format!(
                    "error: checking out these paths would replace the tracked files {} with directories; check out the whole revision instead\nAborting",
                    tracked_in_way.join(", ")
                )));
            }
            for path in writes.iter().chain(&removes) {
                let host = display(path);
                match old.get(path) {
                    // A staged change would be replaced or removed with the index entry.
                    Some(_) if staged.contains(path) => {
                        changed.push(String::from_utf8_lossy(path).into_owned());
                    }
                    // A submodule's directory stays when only its commit moves.
                    Some(was)
                        if was.mode == GITLINK
                            && target.get(path).is_some_and(|now| now.mode == GITLINK) => {}
                    // It goes when the submodule leaves the tree or becomes a file: only an
                    // empty directory may go, as the provider checks out no submodule.
                    Some(was) if was.mode == GITLINK => match self.io.stat(&host)? {
                        None => self.absent(worktree, path, &mut missing, &mut untracked)?,
                        Some(stat)
                            if crate::pool::is_dir(&stat)
                                && self.io.list(&host)?.is_some_and(|in_it| in_it.is_empty()) => {}
                        Some(_) => changed.push(String::from_utf8_lossy(path).into_owned()),
                    },
                    Some(was) => match self.io.read_file(&host)? {
                        Some(bytes)
                            if gix_object::compute_hash(
                                gix_hash::Kind::Sha1,
                                Kind::Blob,
                                &bytes,
                            )
                            .is_ok_and(|id| id == was.id) => {}
                        // A directory where the file was is a local change too.
                        None if self.io.stat(&host)?.is_some() => {
                            changed.push(String::from_utf8_lossy(path).into_owned());
                        }
                        None => self.absent(worktree, path, &mut missing, &mut untracked)?,
                        Some(_) => changed.push(String::from_utf8_lossy(path).into_owned()),
                    },
                    None => match self.io.stat(&host)? {
                        None => {}
                        // A directory the tree turns into a file goes when the checkout removes
                        // everything in it.
                        Some(stat)
                            if crate::pool::is_dir(&stat)
                                && self.only_leaving(&host, path, &removes)? => {}
                        Some(_) => untracked.push(String::from_utf8_lossy(path).into_owned()),
                    },
                }
            }
            if !changed.is_empty() {
                return Err(GitError::exit1(format!(
                    "error: Your local changes to the following files would be overwritten by checkout:\n{}Please commit your changes or stash them before you switch branches.\nAborting",
                    changed
                        .iter()
                        .map(|path| format!("\t{path}\n"))
                        .collect::<String>()
                )));
            }
            // A new submodule's path is checked both as a path and as a directory.
            untracked.sort();
            untracked.dedup();
            if !untracked.is_empty() {
                return Err(GitError::exit1(format!(
                    "error: The following untracked working tree files would be overwritten by checkout:\n{}Please move or remove them before you switch branches.\nAborting",
                    untracked
                        .iter()
                        .map(|path| format!("\t{path}\n"))
                        .collect::<String>()
                )));
            }
        }
        // Each written file is committed, so it holds its bytes and an entry until the call ends,
        // beside the file it replaces; so does the index, which stays until the new one replaces
        // it. Only removals free room during the call: the paths that left the tree, and a file
        // that becomes a submodule's directory, each only where it is still in the worktree.
        let mut need_bytes: u64 = 0;
        let mut freed: u64 = 0;
        for path in &writes {
            let tracked = target.get_mut(path).ok_or_else(|| {
                GitError::fatal(format!(
                    "checkout planned a path outside its tree: {}",
                    display(path)
                ))
            })?;
            if tracked.mode != GITLINK {
                let size = odb
                    .header(&tracked.id)?
                    .ok_or_else(|| GitError::fatal(format!("unable to read {}", tracked.id)))?;
                tracked.size = u32::try_from(size).unwrap_or(u32::MAX);
                need_bytes += size;
            }
            if let Some(was) = old.get(path)
                && was.mode != GITLINK
                && tracked.mode == GITLINK
                && !missing.contains(path.as_slice())
            {
                freed += u64::from(was.size);
            }
        }
        let mut freed_entries: u64 = 0;
        for path in removes
            .iter()
            .filter(|path| !missing.contains(path.as_slice()))
        {
            freed += u64::from(old[path].size);
            freed_entries += 1;
        }
        for (path, tracked) in &mut target {
            if let Some(was) = old.get(path)
                && was.id == tracked.id
            {
                tracked.size = was.size;
            }
        }
        let files: Vec<(String, ObjectId)> = writes
            .iter()
            .filter(|path| target[*path].mode != GITLINK)
            .map(|path| (String::from_utf8_lossy(path).into_owned(), target[path].id))
            .collect();
        let all: Entries = if partial.is_some() {
            // Each checked-out entry displaces an old one at a directory above it, or beneath
            // it, as in native git's index, so no path is also a directory above another.
            let mut merged = old.clone();
            for path in target.keys() {
                for (at, _) in path.iter().enumerate().filter(|(_, byte)| **byte == b'/') {
                    merged.remove(&path[..at]);
                }
                let mut under = path.clone();
                under.push(b'/');
                let beneath: Vec<Vec<u8>> = merged
                    .range(under.clone()..)
                    .take_while(|(old_path, _)| old_path.starts_with(&under))
                    .map(|(old_path, _)| old_path.clone())
                    .collect();
                for old_path in beneath {
                    merged.remove(&old_path);
                }
            }
            merged.extend(
                target
                    .iter()
                    .map(|(path, tracked)| (path.clone(), *tracked)),
            );
            merged
        } else {
            target.clone()
        };
        let index_bytes = index::write(&all)?;
        let usage = self.io.usage()?;
        let (extra_bytes, extra_entries) = extra
            .as_ref()
            .map_or((0, 0), |extra| (extra.bytes, extra.entries));
        let bytes_needed =
            (need_bytes + index_bytes.len() as u64 + extra_bytes).saturating_sub(freed);
        let entries_needed =
            (new_dirs + files.len() as u64 + 1 + extra_entries).saturating_sub(freed_entries);
        let entries_free = usage.max_files.saturating_sub(usage.files);
        if bytes_needed > usage.headroom_bytes {
            return Err(GitError::quota(format!(
                "checking out {commit} into '{worktree}' needs {bytes_needed} bytes; the workspace has {} bytes of headroom under its {} limit, {} short; nothing was written",
                usage.headroom_bytes,
                limit_name(usage.limiting),
                bytes_needed - usage.headroom_bytes
            )));
        }
        if entries_needed > entries_free {
            return Err(GitError::quota(format!(
                "checking out {commit} into '{worktree}' needs {entries_needed} entries; the workspace has {entries_free} free under its {} limit, {} short; nothing was written",
                limit_name(dekopon_provider_sdk::provider::workspace::QuotaLimit::PoolFiles),
                entries_needed - entries_free
            )));
        }
        // A fresh checkout is built in a directory its caller claimed and removes on failure.
        let incomplete = |error: GitError| {
            if fresh {
                error
            } else {
                incomplete(error, worktree, commit)
            }
        };
        if let Some(extra) = &extra {
            (extra.setup)()?;
        }
        let mut removed = 0;
        for path in &removes {
            self.io.remove(&display(path)).map_err(incomplete)?;
            removed += 1;
        }
        // A file that becomes a submodule, or a submodule that becomes a file, goes first; both
        // were checked above to hold nothing local.
        for path in &writes {
            if old
                .get(path)
                .is_some_and(|was| (was.mode == GITLINK) != (target[path].mode == GITLINK))
            {
                self.io.remove(&display(path)).map_err(incomplete)?;
            }
        }
        let mut emptied: BTreeSet<String> = BTreeSet::new();
        for path in &removes {
            let text = String::from_utf8_lossy(path).into_owned();
            let mut parts: Vec<&str> = text.split('/').collect();
            parts.pop();
            while !parts.is_empty() {
                emptied.insert(parts.join("/"));
                parts.pop();
            }
        }
        for dir in emptied.iter().rev() {
            if !dirs.contains(dir)
                && self
                    .io
                    .list(&join(worktree, dir))?
                    .is_some_and(|entries| entries.is_empty())
            {
                self.io.remove(&join(worktree, dir)).map_err(incomplete)?;
            }
        }
        let mut made: HashSet<String> = HashSet::new();
        self.io.create_dirs(worktree).map_err(incomplete)?;
        for dir in &dirs {
            if made.insert(dir.clone()) {
                if fresh {
                    self.io
                        .create_directory(&join(worktree, dir))
                        .map_err(incomplete)?;
                } else {
                    self.io
                        .create_dirs(&join(worktree, dir))
                        .map_err(incomplete)?;
                }
            }
        }
        Ok(Prepared {
            files,
            index: index_bytes,
            removed,
        })
    }

    /// Sorts a tracked `path` the worktree no longer has: gone, so its removal frees nothing, or
    /// hidden under an ancestor that is not a directory, which the checkout would fail to remove
    /// it through, so that ancestor is untracked work in its way.
    fn absent<'p>(
        &self,
        worktree: &str,
        path: &'p [u8],
        missing: &mut BTreeSet<&'p [u8]>,
        untracked: &mut Vec<String>,
    ) -> Result<(), GitError> {
        let text = String::from_utf8_lossy(path);
        let mut at = String::new();
        let mut parts: Vec<&str> = text.split('/').collect();
        parts.pop();
        for part in parts {
            at = join(&at, part);
            match self.io.stat(&join(worktree, &at))? {
                Some(stat) if crate::pool::is_dir(&stat) => {}
                Some(_) => {
                    untracked.push(at);
                    return Ok(());
                }
                None => break,
            }
        }
        missing.insert(path);
        Ok(())
    }

    /// Whether the directory at `host`, the worktree's `prefix`, holds files and only files at
    /// paths in `removes`, which is sorted.
    fn only_leaving(
        &self,
        host: &str,
        prefix: &[u8],
        removes: &[Vec<u8>],
    ) -> Result<bool, GitError> {
        let entries = self.io.list(host)?.unwrap_or_default();
        if entries.is_empty() {
            return Ok(false);
        }
        for entry in entries {
            let mut path = prefix.to_vec();
            path.push(b'/');
            path.extend_from_slice(entry.name.as_bytes());
            let leaves = if crate::pool::is_dir(&entry.stat) {
                self.only_leaving(&join(host, &entry.name), &path, removes)?
            } else {
                removes.binary_search(&path).is_ok()
            };
            if !leaves {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Commits a prepared checkout's files under `worktree`, then its index at `index_path`, so
    /// the broker publishes the index after every file, and none of them if the call fails.
    fn fill(
        &self,
        odb: &mut Odb<'_, P>,
        prepared: Prepared,
        worktree: &str,
        index_path: &str,
    ) -> Result<Written, GitError> {
        let mut written = Written {
            removed: prepared.removed,
            ..Written::default()
        };
        for (path, id) in &prepared.files {
            let blob = odb.blob(id)?;
            self.io.commit_file(&join(worktree, path), &blob)?;
            written.files += 1;
            written.bytes += blob.len() as u64;
        }
        self.io.commit_file(index_path, &prepared.index)?;
        Ok(written)
    }
}

fn candidates(name: &str) -> Vec<String> {
    if name.starts_with("refs/") {
        return vec![name.to_owned()];
    }
    vec![
        format!("refs/{name}"),
        format!("refs/tags/{name}"),
        format!("refs/heads/{name}"),
    ]
}

/// Where a fetched ref is kept, so the next fetch sends it as a have.
fn local_name(remote: &str) -> String {
    if let Some(branch) = remote.strip_prefix("refs/heads/") {
        format!("refs/remotes/origin/{branch}")
    } else if remote.starts_with("refs/tags/") {
        remote.to_owned()
    } else {
        format!(
            "refs/remotes/origin/{}",
            remote.strip_prefix("refs/").unwrap_or(remote)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{local_name, repository_path};
    use dekopon_provider_sdk::provider::endpoint::Base;

    #[test]
    fn repositories_are_owner_and_name_on_the_configured_origin() {
        let base = Base::from_static("https://github.com");
        for spec in [
            "dekopon-agents/dekopon",
            "dekopon-agents/dekopon.git",
            "https://github.com/dekopon-agents/dekopon",
            "https://github.com/dekopon-agents/dekopon.git",
            "https://github.com/dekopon-agents/dekopon/",
        ] {
            assert_eq!(
                repository_path(&base, spec).unwrap(),
                "dekopon-agents/dekopon",
                "{spec}"
            );
        }
        for spec in [
            "https://evil.example/dekopon-agents/dekopon",
            "https://github.com.evil.example/a/b",
            "http://github.com/a/b",
            "a/b/c",
            "../b",
            "a/..",
            "a",
            "a b/c",
            "https://github.com/a/b?x",
        ] {
            assert!(repository_path(&base, spec).is_err(), "{spec}");
        }
        assert_eq!(local_name("refs/heads/main"), "refs/remotes/origin/main");
        assert_eq!(
            local_name("refs/pull/1062/head"),
            "refs/remotes/origin/pull/1062/head"
        );
        assert_eq!(local_name("refs/tags/v1"), "refs/tags/v1");
    }
}
