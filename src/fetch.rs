use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use dekopon_provider_sdk::provider::endpoint::Base;
use dekopon_provider_sdk::provider::workspace::Expect;
use gix_hash::ObjectId;
use gix_object::Kind;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::diff::{self, Pathspec};
use crate::error::GitError;
use crate::index::{self, Entries, GITLINK, Tracked};
use crate::layout::{self, Location};
use crate::odb::{Odb, refname_ok};
use crate::pack;
use crate::pool::{Io, Op, Pool, is_dir, join, limit_name};
use crate::remote::{Depth, Remote, RemoteRef, Traffic, Transport, Want};
use crate::repo;
use crate::revs::Miss;

/// Names tried for a new worktree's entry before it gives up.
const ENTRY_TRIES: u32 = 100;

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
    /// The directory git runs in, as `git -C` takes it; the workspace root when absent. A leading `/` is the workspace root, so `/repo` is `repo`. No `..`.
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
    pub notice: Option<String>,
    pub error: Option<GitError>,
    pub traffic: Traffic,
}

struct Ctx<'a, P: Pool, T: Transport> {
    io: Io<'a, P>,
    transport: &'a T,
    base: &'a Base,
    cwd: String,
    out: String,
    notice: String,
    traffic: Traffic,
}

pub fn run<P: Pool, T: Transport>(
    pool: &P,
    transport: &T,
    base: &Base,
    input: &FetchInput,
) -> FetchOutcome {
    let cwd = crate::input::directory(input.repository.as_deref());
    let io = Io::new(pool, pack::FETCH_OBJECT_CAP);
    let mut ctx = Ctx {
        io,
        transport,
        base,
        cwd: cwd.as_ref().cloned().unwrap_or_default(),
        out: String::new(),
        notice: String::new(),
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
        notice: (result.is_ok() && !ctx.notice.is_empty()).then_some(ctx.notice),
        error: result.err(),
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

/// `prefix` and a tree or index entry's `name` under it, refused unless a checkout can write it.
fn checked_path(prefix: &[u8], name: &[u8]) -> Result<Vec<u8>, GitError> {
    if !checked_name(name) {
        return Err(GitError::fatal(format!(
            "invalid path '{}{}'",
            String::from_utf8_lossy(prefix),
            String::from_utf8_lossy(name)
        )));
    }
    let path = [prefix, name].concat();
    // The workspace names its files in UTF-8. A name that is not would be written under its
    // lossy form while the index records its bytes, and git would see the file as deleted and
    // another as untracked.
    if std::str::from_utf8(name).is_err() {
        return Err(GitError::fatal(format!(
            "path is not UTF-8, which the workspace's file names must be: {}",
            String::from_utf8_lossy(&diff::quote(&path))
        )));
    }
    Ok(path)
}

/// What a checkout writes, and into what.
enum Scope<'a, F> {
    /// A clone counts omitted paths even when bare.
    Clone(ObjectId, Option<&'a repo::BlobLimit>, bool),
    /// A new worktree in a directory only this call sees.
    Fresh(ObjectId),
    /// A commit into all of a worktree, moving its HEAD.
    Full(ObjectId, Head<F>),
    /// The paths named, over whatever a worktree has there; HEAD stays.
    Paths(Source, &'a [String]),
}

/// Where a path-limited checkout takes its blobs from.
#[derive(Clone, Copy)]
enum Source {
    Commit(ObjectId),
    Index,
}

/// What a clone starts from and which refs it keeps.
enum Start {
    /// The remote's HEAD, and the branch it is on, if any.
    Head(Option<String>),
    /// The branch `--branch` named.
    Branch(String),
    /// The full ref of the tag `--branch` named.
    Tag(String),
    /// A ref or full object id to detach at without keeping any refs.
    Revision(String),
}

/// The HEAD a full checkout writes, over the one it read.
struct Head<F> {
    path: String,
    text: String,
    expect: Expect<F>,
}

#[derive(Default)]
struct Written {
    files: u64,
    bytes: u64,
    removed: u64,
}

fn is_blob(bytes: &[u8], id: ObjectId) -> bool {
    gix_object::compute_hash(gix_hash::Kind::Sha1, Kind::Blob, bytes).is_ok_and(|hash| hash == id)
}

/// A queued write replaces the very file that was read, or lands only where nothing is.
fn over<F>(held: Option<F>) -> Expect<F> {
    held.map_or(Expect::Absent, Expect::Unchanged)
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
            layout::not_repository(
                &self.io.at(&self.cwd),
                if self.cwd.is_empty() { "." } else { &self.cwd },
            )
        })
    }

    /// Whether a clone or a new worktree may take `dir`: nothing is there, or an empty directory.
    fn vacant(&self, dir: &str) -> Result<bool, GitError> {
        if dir.is_empty() {
            return Ok(false);
        }
        match self.io.stat(dir)? {
            None => Ok(true),
            Some(stat) => Ok(is_dir(&stat) && self.io.list(dir)?.unwrap_or_default().is_empty()),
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
        let data = format!("{stem}.pack");
        let index = format!("{stem}.idx");
        // A filtered fetch can return the very same pack. Only a new pack
        // belongs to this call to remove if writing the index fails.
        if gitdir.open(&data)?.is_some() {
            if gitdir.open(&index)?.is_none() {
                gitdir.write_file(&index, &indexed.idx)?;
            }
            return Ok(());
        }
        gitdir.write_file(&data, pack)?;
        if let Err(error) = gitdir.write_file(&index, &indexed.idx) {
            return Err(match gitdir.remove(&data) {
                Ok(()) => error,
                Err(left) => error.context(format!("its pack was left without an index: {left}")),
            });
        }
        Ok(())
    }

    /// The first name for `target`'s entry under `dir` that nothing has: its own, or with a
    /// number after it.
    fn worktree_entry(&self, dir: &str, target: &str) -> Result<String, GitError> {
        let name = target.rsplit('/').next().unwrap_or("worktree");
        let first = join(dir, name);
        for n in 0..ENTRY_TRIES {
            let path = if n == 0 {
                first.clone()
            } else {
                format!("{first}{n}")
            };
            if self.io.stat(&path)?.is_none() {
                return Ok(path);
            }
        }
        Err(GitError::fatal(format!(
            "cannot name the new worktree: '{first}' and the next {} names after it already exist",
            ENTRY_TRIES - 1
        )))
    }

    /// A revision needs only its own lookup. With `--branch`, a branch wins over a tag.
    fn start(
        remote: &Remote<'_, T>,
        named: Option<String>,
        revision: Option<String>,
    ) -> Result<(ObjectId, Start), GitError> {
        if let Some(rev) = revision {
            let missing = || {
                GitError::fatal(format!(
                    "Remote revision {rev} not found in upstream origin"
                ))
            };
            let id = if let Some(id) = full_id(&rev)? {
                id
            } else if fetchable(&rev) {
                let found = remote.ls_refs(&candidates(&rev))?;
                remote_ref(&found, &rev).ok_or_else(missing)?.id
            } else {
                return Err(missing());
            };
            return Ok((id, Start::Revision(rev)));
        }
        let mut prefixes = vec!["HEAD".to_owned()];
        if let Some(name) = &named {
            prefixes.extend(["heads", "tags"].map(|kind| format!("refs/{kind}/{name}")));
        }
        let found = remote.ls_refs(&prefixes)?;
        // A prefix also matches longer names, so only the exact one counts.
        let find = |full: &str| found.iter().find(|found| found.name == full);
        if let Some(name) = named {
            return if let Some(branch) = find(&format!("refs/heads/{name}")) {
                Ok((branch.id, Start::Branch(name)))
            } else if let Some(tag) = find(&format!("refs/tags/{name}")) {
                Ok((tag.id, Start::Tag(tag.name.clone())))
            } else {
                Err(GitError::fatal(format!(
                    "Remote branch {name} not found in upstream origin"
                )))
            };
        }
        let head = find("HEAD").ok_or_else(|| GitError::fatal("You appear to have cloned an empty repository; this provider clones a repository with a HEAD"))?;
        let branch = head.branch().map(str::to_owned);
        Ok((head.id, Start::Head(branch)))
    }

    fn clone(&mut self, args: &[String]) -> Result<(), GitError> {
        let (depth, rest) = depth_option(args, false)?;
        let mut bare = false;
        let mut named = None;
        let mut revision = None;
        let mut filter = None;
        let mut positional = Vec::new();
        let mut dashdash = false;
        let mut rest = rest.into_iter();
        while let Some(arg) = rest.next() {
            match arg.as_str() {
                "--bare" if !dashdash => bare = true,
                "--branch" | "-b" | "--revision" | "--filter" if !dashdash => {
                    let value = rest
                        .next()
                        .ok_or_else(|| usage(format!("error: option `{arg}' requires a value")))?;
                    if arg == "--filter" {
                        filter = Some(repo::BlobLimit::parse(&value)?);
                    } else if arg == "--revision" {
                        revision = Some(value);
                    } else {
                        named = Some(value);
                    }
                }
                option if !dashdash && option.starts_with("--filter=") => {
                    filter = Some(repo::BlobLimit::parse(&option["--filter=".len()..])?);
                }
                option if !dashdash && option.starts_with("--revision=") => {
                    revision = option.strip_prefix("--revision=").map(str::to_owned);
                }
                option if !dashdash && option.starts_with("--branch=") => {
                    named = option.strip_prefix("--branch=").map(str::to_owned);
                }
                option if !dashdash && option.starts_with("-b") => {
                    named = option.strip_prefix("-b").map(str::to_owned);
                }
                "--" if !dashdash => dashdash = true,
                "-q" | "--quiet" | "--no-tags" | "--single-branch" if !dashdash => {}
                option if option.starts_with('-') && !dashdash => {
                    return Err(GitError::unsupported(format!(
                        "error: git clone: '{option}' is not supported by this provider; it takes --depth N, --branch NAME or --revision REV, --filter=blob:limit=N and --bare"
                    )));
                }
                _ => positional.push(arg),
            }
        }
        if named.is_some() && revision.is_some() {
            return Err(GitError::fatal(
                "options '--revision' and '--branch' cannot be used together",
            ));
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
        if !self.vacant(&target)? {
            return Err(GitError::fatal(format!(
                "destination path '{dir}' already exists and is not an empty directory."
            )));
        }
        let remote = Remote::new(self.transport, url(self.base, &path)?);
        let fetched = (|| {
            remote.discover(filter.is_some())?;
            let (id, start) = Self::start(&remote, named, revision)?;
            let fetched = remote.fetch(&Want {
                wants: vec![id],
                depth,
                blob_limit: filter.as_ref().map(|limit| limit.bytes),
                ..Want::default()
            })?;
            Ok::<_, GitError>((id, start, fetched))
        })();
        self.note(&remote);
        let (id, start, fetched) = fetched?;
        let wire = fetched.pack.len();
        let (pack_bytes, indexed) = pack::index(fetched.pack, &mut |_| Ok(None))?;
        self.out.push_str(&format!(
            "Cloning into {}'{dir}'...\n",
            if bare { "bare repository " } else { "" }
        ));
        // Everything below is written into DIR while only this call sees it, and DIR lands whole
        // when the call exits 0. A failed call has nothing to clean up.
        self.io.queue_directory(&target)?;
        let gitdir_path = if bare {
            target.clone()
        } else {
            join(&target, ".git")
        };
        if !bare {
            self.io.create_directory(&gitdir_path)?;
        }
        let gitdir = self.io.at(&gitdir_path);
        repo::init(&gitdir, bare, &url(self.base, &path)?, filter.as_ref())?;
        self.write_pack(&gitdir, &pack_bytes, &indexed)?;
        repo::update_shallow(&gitdir, &[], &fetched.shallow, &fetched.unshallow)?;
        // HEAD isn't written yet, and nothing here reads it through `odb`.
        let mut odb = Odb::with_head(self.io.at(&gitdir_path), Vec::new());
        let (head, branch) = match &start {
            Start::Head(branch) => (id, branch.as_deref()),
            Start::Branch(branch) => (id, Some(branch.as_str())),
            Start::Tag(name) | Start::Revision(name) => {
                if matches!(start, Start::Tag(_)) {
                    repo::write_ref(&gitdir, name, &id)?;
                }
                let commit = odb.peel(id, Kind::Commit)?.ok_or_else(|| {
                    GitError::fatal(format!(
                        "could not parse {name}: it doesn't stand for a commit"
                    ))
                })?;
                (commit, None)
            }
        };
        match branch {
            Some(branch) => {
                let local = format!("refs/heads/{branch}");
                repo::write_symref(&gitdir, "HEAD", &local)?;
                repo::write_ref(&gitdir, &local, &id)?;
                if !bare {
                    let tracking = format!("refs/remotes/origin/{branch}");
                    repo::write_ref(&gitdir, &tracking, &id)?;
                    // As native git, which leaves it out when `--branch` names the branch.
                    if matches!(start, Start::Head(_)) {
                        repo::write_symref(&gitdir, "refs/remotes/origin/HEAD", &tracking)?;
                    }
                }
            }
            None => gitdir.write_file("HEAD", format!("{head}\n").as_bytes())?,
        }
        let written = if bare && filter.is_none() {
            Written::default()
        } else {
            self.check_out(
                &mut odb,
                &target,
                &join(&gitdir_path, "index"),
                Scope::Clone(head, filter.as_ref(), bare),
            )?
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
        let repo::Origin {
            url: origin,
            filter,
        } = repo::origin(&common)?;
        let origin = origin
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
            if let Some(id) = full_id(rev)? {
                shas.push(id);
            } else {
                if !fetchable(rev) {
                    return Err(GitError::fatal(format!("invalid refspec '{rev}'")));
                }
                names.push(rev.clone());
            }
        }
        let mut odb = Odb::open_at(&self.io, &location, &location.common)?;
        // A filtered commit cannot promise every delta base in its tree.
        let mut haves = BTreeSet::new();
        if filter.is_none() {
            haves.extend(odb.refs()?.into_values());
            // A --revision clone has no refs under refs/, only a detached HEAD.
            if odb.head_branch().is_none()
                && let Some(id) = odb.read_ref("HEAD", 0)?
                && let Some(commit) = odb.peel(id, Kind::Commit)?
            {
                haves.insert(commit);
            }
        }
        let shallow = odb.shallow_ids()?;
        let remote = Remote::new(self.transport, url(self.base, &path)?);
        let result = (|| {
            remote.discover(filter.is_some())?;
            let mut wants: Vec<(ObjectId, String)> = shas
                .iter()
                .map(|id| (*id, format!("refs/fetched/{id}")))
                .collect();
            let mut default_branch = None;
            if !names.is_empty() {
                let mut prefixes = Vec::new();
                for name in &names {
                    prefixes.extend(candidates(name));
                }
                let found = remote.ls_refs(&prefixes)?;
                for name in &names {
                    let hit = remote_ref(&found, name).ok_or_else(|| {
                        GitError::fatal(format!("couldn't find remote ref {name}"))
                    })?;
                    let local = if hit.name == "HEAD" {
                        let branch = hit.branch().ok_or_else(|| {
                            let git = crate::run::git_command(Some(&self.cwd));
                            GitError::fatal(format!(
                                "remote HEAD does not name a branch. Run {git} fetch origin {}",
                                hit.id
                            ))
                        })?;
                        let tracking = format!("refs/remotes/origin/{branch}");
                        default_branch = Some(tracking.clone());
                        tracking
                    } else {
                        local_name(&hit.name)
                    };
                    wants.push((hit.id, local));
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
                blob_limit: filter.as_ref().map(|limit| limit.bytes),
            })?;
            Ok::<_, GitError>((wants, default_branch, fetched))
        })();
        self.note(&remote);
        let (wants, default_branch, fetched) = result?;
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
        if let Some(target) = default_branch {
            repo::write_symref(&common, "refs/remotes/origin/HEAD", &target)?;
        }
        self.out.push_str(&format!(
            "Fetched {} objects ({} bytes of pack) {} in {} requests, sending {} have{}; {} delta bases completed the pack from the repository.\n",
            indexed.received,
            wire,
            depth_text(depth),
            self.traffic.requests,
            haves.len(),
            if haves.len() == 1 { "" } else { "s" },
            indexed.objects.len() - indexed.received as usize
        ));
        for (id, name) in &wants {
            self.out.push_str(&format!("{id} {name}\n"));
        }
        Ok(())
    }

    fn commit_of(&self, odb: &mut Odb<'_, P>, rev: &str) -> Result<Option<ObjectId>, GitError> {
        match odb.revision(rev)? {
            Ok(id) => odb.peel(id, Kind::Commit),
            Err(miss @ Miss::Cut { .. }) => {
                let repository = (!self.cwd.is_empty()).then_some(self.cwd.as_str());
                Err(miss.error(odb, rev, repository))
            }
            Err(_) => Ok(None),
        }
    }

    fn checkout(&mut self, args: &[String]) -> Result<(), GitError> {
        let location = self.locate()?;
        let Some(worktree) = location.worktree.clone() else {
            return Err(GitError::fatal("this operation must be run in a work tree"));
        };
        let (before, named) = match args.iter().position(|arg| arg == "--") {
            Some(at) => (&args[..at], Some(&args[at + 1..])),
            None => (args, None),
        };
        if let Some(option) = before.iter().find(|arg| arg.starts_with('-')) {
            return Err(GitError::unsupported(format!(
                "error: git checkout: '{option}' is not supported by this provider; it takes REV, or [REV] -- PATH..."
            )));
        }
        let (rev, paths) = match (before, named) {
            ([], None) => {
                return Err(usage(
                    "error: git checkout: name the revision to check out, or the files to restore, as in git checkout -- FILE",
                ));
            }
            ([], Some([])) => {
                return Err(usage(
                    "error: git checkout: name the files to restore after --, as in git checkout -- FILE",
                ));
            }
            ([], Some(paths)) => (None, paths),
            ([rev], Some(paths)) => (Some(rev), paths),
            ([rev, paths @ ..], None) => (Some(rev), paths),
            (revs, Some(_)) => {
                return Err(GitError::fatal(format!(
                    "only one reference expected, {} given.",
                    revs.len()
                )));
            }
        };
        let head_path = join(&location.gitdir, "HEAD");
        let (held, head) = self.io.read_held(&head_path)?.unzip();
        let mut odb = Odb::with_head(self.io.at(&location.common), head.unwrap_or_default());
        let index_path = join(&location.gitdir, "index");
        let Some(rev) = rev else {
            let scope = Scope::Paths(Source::Index, paths);
            let written = self.check_out(&mut odb, &worktree, &index_path, scope)?;
            self.report(&written, &worktree);
            return Ok(());
        };
        // A full checkout of a local branch's name takes the branch's commit, as native git does,
        // even where a tag of the same name resolves first as a revision.
        let local = format!("refs/heads/{rev}");
        let branch = if paths.is_empty() && refname_ok(&local) {
            odb.read_ref(&local, 0)?
        } else {
            None
        };
        let commit = match branch {
            Some(id) => odb.peel(id, Kind::Commit)?,
            None => self.commit_of(&mut odb, rev)?,
        }
        .ok_or_else(|| {
            let error = GitError::exit1(format!(
                "error: pathspec '{rev}' did not match any file(s) known to git"
            ));
            odb.missing(rev, Some(&self.cwd), error)
        })?;
        let raw = odb
            .commit(&commit)?
            .map(|commit| commit.raw)
            .unwrap_or_default();
        let scope = if paths.is_empty() {
            let text = match branch {
                Some(_) => format!("ref: {local}\n"),
                None => format!("{commit}\n"),
            };
            Scope::Full(
                commit,
                Head {
                    path: head_path,
                    text,
                    expect: over(held),
                },
            )
        } else {
            Scope::Paths(Source::Commit(commit), paths)
        };
        let written = self.check_out(&mut odb, &worktree, &index_path, scope)?;
        if paths.is_empty() {
            self.out.push_str(&format!(
                "HEAD is now at {} {}\n",
                &commit.to_hex().to_string()[..7],
                subject(&raw)
            ));
        }
        self.report(&written, &worktree);
        if paths.is_empty() && written.files == 0 && written.removed == 0 {
            let git = crate::run::git_command(Some(&self.cwd));
            self.out.push_str(&format!(
                "Files you edited or deleted stay as they are: {git} status lists them, {git} checkout -- FILE restores one.\n"
            ));
        }
        Ok(())
    }

    fn report(&mut self, written: &Written, worktree: &str) {
        self.out.push_str(&format!(
            "Updated {} files ({} bytes) and removed {} in '{worktree}'.\n",
            written.files, written.bytes, written.removed
        ));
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
        if !self.vacant(&target)? {
            return Err(GitError::fatal(format!("'{path}' already exists")));
        }
        let head = self
            .io
            .at(&location.gitdir)
            .read_file("HEAD")?
            .unwrap_or_default();
        let mut odb = Odb::with_head(self.io.at(&location.common), head);
        let commit = self.commit_of(&mut odb, &rev)?.ok_or_else(|| {
            odb.missing(
                &rev,
                Some(&self.cwd),
                GitError::fatal(format!("invalid reference: {rev}")),
            )
        })?;
        let raw = odb
            .commit(&commit)?
            .map(|commit| commit.raw)
            .unwrap_or_default();
        let wt_gitdir = self.worktree_entry(&join(&location.common, "worktrees"), &target)?;
        // Each lands on its own, so neither can be in the other.
        let within = |inner: &str, outer: &str| {
            inner
                .strip_prefix(outer)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        if within(&target, &wt_gitdir) || within(&wt_gitdir, &target) {
            return Err(GitError::fatal(format!(
                "'{path}' overlaps '{wt_gitdir}', where the repository keeps the new worktree's own files; choose a path outside it"
            )));
        }
        self.io.queue_directory(&wt_gitdir)?;
        self.io.queue_directory(&target)?;
        let gitdir = self.io.at(&wt_gitdir);
        for (file, text) in [
            ("HEAD", commit.to_string()),
            ("commondir", layout::relative(&wt_gitdir, &location.common)),
            (
                "gitdir",
                layout::relative(&wt_gitdir, &join(&target, ".git")),
            ),
        ] {
            gitdir.write_file(file, format!("{text}\n").as_bytes())?;
        }
        let dotgit = format!("gitdir: {}\n", layout::relative(&target, &wt_gitdir));
        self.io.at(&target).write_file(".git", dotgit.as_bytes())?;
        let short = commit.to_hex().to_string()[..7].to_owned();
        let written = if no_checkout {
            None
        } else {
            let index_path = join(&wt_gitdir, "index");
            Some(self.check_out(&mut odb, &target, &index_path, Scope::Fresh(commit))?)
        };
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

    fn flatten(odb: &mut Odb<'_, P>, commit: ObjectId) -> Result<Entries, GitError> {
        let tree = odb
            .peel(commit, Kind::Tree)?
            .ok_or_else(|| GitError::fatal(format!("reference is not a tree: {commit}")))?;
        let mut entries = Entries::new();
        let mut stack = vec![(Vec::new(), tree)];
        while let Some((prefix, tree)) = stack.pop() {
            for (name, mode, id) in odb.tree(&tree)? {
                let mut path = checked_path(&prefix, &name)?;
                if mode == 0o040_000 {
                    path.push(b'/');
                    stack.push((path, id));
                } else {
                    entries.insert(
                        path,
                        Tracked {
                            mode,
                            id,
                            size: 0,
                            skip_worktree: false,
                        },
                    );
                }
            }
        }
        Ok(entries)
    }

    /// Checks out what `scope` names into `worktree` and records it in `index_path`. Whatever
    /// refuses it, the pool's headroom included, does so before anything is queued. In a worktree
    /// that exists, each replace and remove holds only while the path has the very file read here,
    /// and a new file only while its path is vacant.
    #[allow(clippy::too_many_lines)]
    fn check_out(
        &mut self,
        odb: &mut Odb<'_, P>,
        worktree: &str,
        index_path: &str,
        scope: Scope<'_, P::File>,
    ) -> Result<Written, GitError> {
        let configured;
        let (filter, cloning, bare) = if let Scope::Clone(_, filter, bare) = scope {
            (filter, true, bare)
        } else {
            configured = repo::origin(&odb.io)?;
            (configured.filter.as_ref(), false, false)
        };
        let (source, fresh, partial, head) = match scope {
            Scope::Clone(commit, ..) | Scope::Fresh(commit) => {
                (Source::Commit(commit), true, None, None)
            }
            Scope::Full(commit, head) => (Source::Commit(commit), false, None, Some(head)),
            Scope::Paths(source, paths) => (source, false, Some(paths), None),
        };
        let (held_index, old_index) = if fresh {
            (None, None)
        } else {
            self.io.read_held(index_path)?.unzip()
        };
        let old = old_index
            .as_deref()
            .map_or_else(|| Ok(Entries::new()), index::read)?;
        let mut target = match source {
            Source::Commit(commit) => Self::flatten(odb, commit)?,
            Source::Index => old.clone(),
        };
        // A full checkout of a worktree with an index keeps what is staged: an index entry that
        // HEAD's tree lacks, or holds with another blob or mode. A path-limited checkout
        // replaces the entries it names, as native git's does.
        let staged: BTreeSet<Vec<u8>> = if partial.is_none() && old_index.is_some() {
            let head = match self.commit_of(odb, "HEAD")? {
                Some(head) => Self::flatten(odb, head)?,
                None => Entries::new(),
            };
            old.iter()
                .filter(|(path, was)| {
                    // The index is replaced even if the blob is omitted and no
                    // working file needs to be written or removed.
                    let differs = |entry: &Tracked| entry.id != was.id || entry.mode != was.mode;
                    head.get(*path).is_none_or(differs) && target.get(*path).is_none_or(differs)
                })
                .map(|(path, _)| path.clone())
                .collect()
        } else {
            BTreeSet::new()
        };
        if let Some(args) = partial {
            let spec = Pathspec::checkout(args, &target)?;
            target.retain(|path, _| spec.file(path));
        }
        if matches!(source, Source::Index) {
            for path in target.keys() {
                let mut prefix = Vec::new();
                for name in path.split(|&byte| byte == b'/') {
                    prefix = checked_path(&prefix, name)?;
                    prefix.push(b'/');
                }
            }
        }
        // Decide what we can write before planning any writes or removals.
        if let Some(filter) = filter {
            let mut count = 0usize;
            for (path, entry) in &mut target {
                entry.skip_worktree = entry.mode != GITLINK && !odb.contains(&entry.id)?;
                if entry.skip_worktree {
                    count += 1;
                    if !cloning {
                        filter.notice(&mut self.notice, path)?;
                    }
                }
            }
            if count > 0 && cloning {
                let (noun, verb, pronoun) = if count == 1 {
                    ("file", "is", "it")
                } else {
                    ("files", "are", "them")
                };
                self.notice = format!(
                    "{count} {noun} of {} or more {verb} not here. git show REV:PATH can't print {pronoun}. For text, try gh repo read-file PATH -R OWNER/REPO --ref REV. Larger files may exceed its limit.\n",
                    filter.label
                );
            }
            if bare {
                return Ok(Written::default());
            }
            // Only HEAD can fill gaps in a partial index without staging a change.
            if partial.is_some()
                && count > 0
                && !matches!(source, Source::Commit(id) if Some(id) == self.commit_of(odb, "HEAD")?)
            {
                target.retain(|_, entry| !entry.skip_worktree);
            }
        }
        let display = |path: &[u8]| join(worktree, &String::from_utf8_lossy(path));
        // The files read here and below, by path, for the changes that name them.
        let mut held: BTreeMap<Vec<u8>, P::File> = BTreeMap::new();
        let mut writes: Vec<Vec<u8>> = Vec::new();
        for (path, now) in &target {
            if now.skip_worktree {
                continue;
            }
            let was = old.get(path).filter(|was| !was.skip_worktree);
            let listed = was.is_some_and(|was| was.id == now.id && was.mode == now.mode);
            let stands = match was {
                Some(was) if partial.is_some() && was.mode != GITLINK && now.mode != GITLINK => {
                    match self.io.open(&display(path))? {
                        Some(found)
                            if listed && was.is_in(odb, &self.io, &display(path), &found)? =>
                        {
                            true
                        }
                        Some(found) => {
                            held.insert(path.clone(), found.file);
                            false
                        }
                        None => false,
                    }
                }
                _ => listed,
            };
            if !stands {
                writes.push(path.clone());
            }
        }
        let removes: Vec<Vec<u8>> = if partial.is_some() {
            Vec::new()
        } else {
            old.iter()
                .filter(|(path, was)| {
                    !was.skip_worktree && target.get(*path).is_none_or(|now| now.skip_worktree)
                })
                .map(|(path, _)| path.clone())
                .collect()
        };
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
        let mut new_dirs: Vec<&String> = Vec::new();
        if fresh {
            new_dirs.extend(&dirs);
        } else {
            let mut changed: Vec<_> = staged
                .iter()
                .map(|path| String::from_utf8_lossy(path).into_owned())
                .collect();
            let mut untracked = Vec::new();
            let mut tracked_in_way = Vec::new();
            // Directories are made after the removals, so a file where one goes must be a path
            // the checkout removes, or a file that becomes a submodule (removed too), and
            // nothing else may stand there.
            for dir in &dirs {
                match self.io.stat(&join(worktree, dir))? {
                    None => new_dirs.push(dir),
                    // Whatever is there now: another writer can put the tracked file back before
                    // it is read below, and its removal then needs the directory made.
                    Some(_)
                        if old
                            .get(dir.as_bytes())
                            .is_some_and(|was| was.mode != GITLINK)
                            && target
                                .get(dir.as_bytes())
                                .is_some_and(|now| now.mode == GITLINK) =>
                    {
                        new_dirs.push(dir);
                    }
                    Some(stat) if is_dir(&stat) => {}
                    Some(_) if removes.binary_search(&dir.as_bytes().to_vec()).is_ok() => {
                        new_dirs.push(dir);
                    }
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
                if staged.contains(path) {
                    continue;
                }
                let host = display(path);
                match old.get(path).filter(|was| !was.skip_worktree) {
                    // A named file is replaced whatever is in it, but a directory in its place
                    // could hold somebody's only copy.
                    Some(was)
                        if partial.is_some()
                            && was.mode != GITLINK
                            && target.get(path).is_some_and(|now| now.mode != GITLINK) =>
                    {
                        if !held.contains_key(path) && self.io.stat(&host)?.is_some() {
                            untracked.push(String::from_utf8_lossy(path).into_owned());
                        }
                    }
                    // A submodule's directory stays when only its commit moves.
                    Some(was)
                        if was.mode == GITLINK
                            && target.get(path).is_some_and(|now| now.mode == GITLINK) => {}
                    // It goes when the submodule leaves the tree or becomes a file: only an
                    // empty directory may go, as the provider checks out no submodule.
                    Some(was) if was.mode == GITLINK => match self.io.stat(&host)? {
                        None => self.absent(worktree, path, &mut untracked)?,
                        Some(stat)
                            if is_dir(&stat)
                                && self.io.list(&host)?.is_some_and(|in_it| in_it.is_empty()) => {}
                        Some(_) => changed.push(String::from_utf8_lossy(path).into_owned()),
                    },
                    Some(was) => match self.io.read_held(&host)? {
                        Some((file, bytes)) if is_blob(&bytes, was.id) => {
                            held.insert(path.clone(), file);
                        }
                        // A directory where the file was is a local change too.
                        None if self.io.stat(&host)?.is_some() => {
                            changed.push(String::from_utf8_lossy(path).into_owned());
                        }
                        None => self.absent(worktree, path, &mut untracked)?,
                        Some(_) => changed.push(String::from_utf8_lossy(path).into_owned()),
                    },
                    None => match self.io.stat(&host)? {
                        None => {}
                        // A directory the tree turns into a file goes when the checkout removes
                        // everything in it.
                        Some(stat)
                            if is_dir(&stat) && self.only_leaving(&host, path, &removes)? => {}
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
        // Each written file, the index and HEAD hold their bytes and an entry until the call ends,
        // beside what they replace, and a queued removal frees nothing until then.
        // An entry whose file stays keeps the size it has; a written one takes its blob's below.
        for (path, tracked) in &mut target {
            if let Some(was) = old.get(path)
                && was.id == tracked.id
            {
                tracked.size = was.size;
            }
        }
        let mut need_bytes: u64 = 0;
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
        }
        let files: Vec<(&Vec<u8>, ObjectId)> = writes
            .iter()
            .filter(|path| target[*path].mode != GITLINK)
            .map(|path| (path, target[path].id))
            .collect();
        let all: Entries = if partial.is_some() {
            // Each checked-out entry displaces an old one at a directory above it, or beneath
            // it, as in native git's index, so no path is also a directory above another.
            let mut merged = old.clone();
            for (path, entry) in &target {
                let mut above = path
                    .iter()
                    .enumerate()
                    .filter(|(_, byte)| **byte == b'/')
                    .map(|(at, _)| &path[..at]);
                let mut under = path.clone();
                under.push(b'/');
                let mut beneath = merged
                    .range(under.clone()..)
                    .take_while(|(old_path, _)| old_path.starts_with(&under))
                    .map(|(old_path, _)| old_path.clone());
                // An omitted path can fill an empty slot, never displace staged work.
                if entry.skip_worktree {
                    if !above.any(|prefix| merged.contains_key(prefix)) && beneath.next().is_none()
                    {
                        merged.entry(path.clone()).or_insert(*entry);
                    }
                    continue;
                }
                let beneath: Vec<_> = beneath.collect();
                for prefix in above {
                    merged.remove(prefix);
                }
                for old_path in beneath {
                    merged.remove(&old_path);
                }
                merged.insert(path.clone(), *entry);
            }
            merged
        } else {
            target.clone()
        };
        let index_bytes = index::write(&all)?;
        let usage = self.io.usage();
        let what = match source {
            Source::Commit(commit) => commit.to_string(),
            Source::Index => "the index".to_owned(),
        };
        let (head_bytes, head_entries) = head
            .as_ref()
            .map_or((0, 0), |head| (head.text.len() as u64, 1));
        let bytes_needed = need_bytes + index_bytes.len() as u64 + head_bytes;
        let entries_needed = (new_dirs.len() + files.len()) as u64 + 1 + head_entries;
        let entries_free = usage.max_files.saturating_sub(usage.files);
        if bytes_needed > usage.headroom_bytes {
            return Err(GitError::quota(format!(
                "checking out {what} into '{worktree}' needs {bytes_needed} bytes; the workspace has {} bytes of headroom under its {} limit, {} short; nothing was written",
                usage.headroom_bytes,
                limit_name(usage.limiting),
                bytes_needed - usage.headroom_bytes
            )));
        }
        if entries_needed > entries_free {
            return Err(GitError::quota(format!(
                "checking out {what} into '{worktree}' needs {entries_needed} entries; the workspace has {entries_free} free under its {} limit, {} short; nothing was written",
                limit_name(dekopon_provider_sdk::provider::workspace::QuotaLimit::PoolFiles),
                entries_needed - entries_free
            )));
        }
        let mut batch = self.io.batch();
        let mut prune: BTreeSet<String> = BTreeSet::new();
        let submodules = writes.iter().filter(|path| target[*path].mode == GITLINK);
        for path in removes.iter().chain(submodules) {
            // One already gone gets no removal, which would take a file put there since.
            if let Some(unchanged) = held.remove(path.as_slice()) {
                batch.push(Op::Remove {
                    path: display(path),
                    unchanged,
                })?;
            }
        }
        for path in &removes {
            let text = String::from_utf8_lossy(path);
            prune.extend(text.match_indices('/').map(|(at, _)| text[..at].to_owned()));
        }
        // A submodule that leaves the tree, or becomes a file, was an empty directory above.
        prune.extend(
            removes
                .iter()
                .chain(&writes)
                .filter(|path| old.get(*path).is_some_and(|was| was.mode == GITLINK))
                .map(|path| String::from_utf8_lossy(path).into_owned()),
        );
        // In reverse a directory comes after those in it.
        for dir in prune.iter().rev().filter(|dir| !dirs.contains(*dir)) {
            batch.push(Op::PruneDirectory(join(worktree, dir)))?;
        }
        for dir in new_dirs {
            batch.push(Op::CreateDirectory(join(worktree, dir)))?;
        }
        let mut written = Written {
            removed: removes.len() as u64,
            ..Written::default()
        };
        for (path, id) in files {
            let bytes = Rc::unwrap_or_clone(odb.blob(&id)?);
            written.files += 1;
            written.bytes += bytes.len() as u64;
            batch.push(Op::Write {
                path: display(path),
                bytes,
                expect: over(held.remove(path.as_slice())),
            })?;
        }
        batch.push(Op::Write {
            path: index_path.to_owned(),
            bytes: index_bytes,
            expect: over(held_index),
        })?;
        if let Some(head) = head {
            batch.push(Op::Write {
                path: head.path,
                bytes: head.text.into_bytes(),
                expect: head.expect,
            })?;
        }
        batch.flush()?;
        Ok(written)
    }

    /// Looks for what hides a tracked `path` the worktree no longer has: an ancestor that is not
    /// a directory is untracked work in the checkout's way.
    fn absent(
        &self,
        worktree: &str,
        path: &[u8],
        untracked: &mut Vec<String>,
    ) -> Result<(), GitError> {
        let text = String::from_utf8_lossy(path);
        let mut at = String::new();
        let mut parts: Vec<&str> = text.split('/').collect();
        parts.pop();
        for part in parts {
            at = join(&at, part);
            match self.io.stat(&join(worktree, &at))? {
                Some(stat) if is_dir(&stat) => {}
                Some(_) => {
                    untracked.push(at);
                    return Ok(());
                }
                None => break,
            }
        }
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
            let leaves = if is_dir(&entry.stat) {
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
}

pub(crate) fn fetchable(name: &str) -> bool {
    !name.starts_with(['-', '+']) && refname_ok(&format!("refs/{name}"))
}

fn full_id(rev: &str) -> Result<Option<ObjectId>, GitError> {
    if rev.len() != 40 || !rev.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(None);
    }
    ObjectId::from_hex(rev.to_ascii_lowercase().as_bytes())
        .map(Some)
        .map_err(|error| GitError::fatal(format!("invalid object name '{rev}': {error}")))
}

fn remote_ref<'a>(found: &'a [RemoteRef], name: &str) -> Option<&'a RemoteRef> {
    candidates(name)
        .into_iter()
        .find_map(|candidate| found.iter().find(|found| found.name == candidate))
}

fn candidates(name: &str) -> Vec<String> {
    if name == "HEAD" || name.starts_with("refs/") {
        return vec![name.to_owned()];
    }
    vec![
        format!("refs/{name}"),
        format!("refs/tags/{name}"),
        format!("refs/heads/{name}"),
    ]
}

/// Where a fetched ref is kept, so the next fetch sends it as a have.
pub(crate) fn local_name(remote: &str) -> String {
    let name = remote.strip_prefix("refs/").unwrap_or(remote);
    if let Some(branch) = name.strip_prefix("heads/") {
        format!("refs/remotes/origin/{branch}")
    } else if name.starts_with("tags/") {
        format!("refs/{name}")
    } else {
        format!("refs/remotes/origin/{name}")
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
