use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use dekopon_provider_sdk::provider::workspace::{
    DirEntry, EntryKind, EntryStat, Expect, Failure, File, Listing, PoolUsage, QuotaLimit,
    StageFrom, StagedFile, StorageError,
};
use dekopon_provider_sdk::provider::{Storage, Workspace};

use gix_hash::ObjectId;

use crate::error::GitError;

pub const READ_LIMIT: u64 = 16 * 1024 * 1024;
pub const CALL_LIMIT: u32 = 4_096;
const READ_CALL_BYTES: u64 = 256 * 1024;
const WRITE_CALL_BYTES: usize = 1024 * 1024;
const LIST_ENTRIES: u32 = 1_024;
/// The most of a file read back at once to check it.
const CHECK_CHUNK_BYTES: u64 = 4 * 1024 * 1024;

/// What one invocation may spend on the workspace. `git.read` keeps the broker's defaults;
/// `git.fetch` takes the pool-sized caps the owner set for clones (D2).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub calls: u32,
    pub object_bytes: u64,
    hint: &'static str,
}

pub const READ_LIMITS: Limits = Limits {
    read_bytes: READ_LIMIT,
    write_bytes: 0,
    calls: CALL_LIMIT,
    object_bytes: crate::odb::OBJECT_CAP,
    hint: "; narrow it, for example with -- PATH",
};

pub const FETCH_LIMITS: Limits = Limits {
    read_bytes: 262_144_000,
    write_bytes: 262_144_000,
    calls: 400_000,
    object_bytes: crate::pack::FETCH_OBJECT_CAP,
    hint: "; check out fewer paths with checkout REV -- PATH...",
};

fn mib(bytes: u64) -> String {
    format!("{} MiB ({bytes} bytes)", bytes / 1024 / 1024)
}

pub trait Pool {
    type File;
    type Staged;
    fn open(&self, path: &str) -> Result<Self::File, StorageError>;
    fn size(&self, file: &Self::File) -> Result<u64, StorageError>;
    fn read_at(
        &self,
        file: &Self::File,
        offset: u64,
        max_bytes: u32,
    ) -> Result<Vec<u8>, StorageError>;
    fn stat(&self, path: &str) -> Result<Option<EntryStat>, StorageError>;
    fn list(&self, dir: &str, cursor: Option<&str>) -> Result<Listing, StorageError>;
    fn stage(&self, path: &str) -> Result<Self::Staged, StorageError>;
    fn write_at(
        &self,
        staged: &Self::Staged,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), StorageError>;
    fn publish(&self, staged: Self::Staged) -> Result<(), StorageError>;
    /// Hands the staged file to the broker, which publishes it when the call exits 0 and drops
    /// it otherwise.
    fn commit(&self, staged: Self::Staged) -> Result<(), StorageError>;
    fn discard(&self, staged: Self::Staged);
    fn create_directory(&self, path: &str) -> Result<(), StorageError>;
    fn remove(&self, path: &str) -> Result<(), StorageError>;
    fn rename(&self, from: &str, to: &str) -> Result<(), StorageError>;
    fn usage(&self) -> PoolUsage;
}

impl Pool for Storage<Workspace> {
    type File = File;
    type Staged = StagedFile;
    fn open(&self, path: &str) -> Result<File, StorageError> {
        Self::open(self, path)
    }
    fn size(&self, file: &File) -> Result<u64, StorageError> {
        file.stat().map(|stat| stat.size)
    }
    fn read_at(&self, file: &File, offset: u64, max_bytes: u32) -> Result<Vec<u8>, StorageError> {
        file.read_at(offset, max_bytes)
    }
    fn stat(&self, path: &str) -> Result<Option<EntryStat>, StorageError> {
        Self::stat(self, path)
    }
    fn list(&self, dir: &str, cursor: Option<&str>) -> Result<Listing, StorageError> {
        Self::list(self, dir, cursor, LIST_ENTRIES)
    }
    fn stage(&self, path: &str) -> Result<StagedFile, StorageError> {
        Self::stage(self, path, StageFrom::Empty)
    }
    fn write_at(&self, staged: &StagedFile, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        staged.write_at(offset, bytes)
    }
    fn publish(&self, staged: StagedFile) -> Result<(), StorageError> {
        staged.publish()
    }
    fn commit(&self, staged: StagedFile) -> Result<(), StorageError> {
        staged.commit(Expect::Any)
    }
    fn discard(&self, staged: StagedFile) {
        staged.discard();
    }
    fn create_directory(&self, path: &str) -> Result<(), StorageError> {
        Self::create_directory(self, path)
    }
    fn remove(&self, path: &str) -> Result<(), StorageError> {
        Self::remove(self, path)
    }
    fn rename(&self, from: &str, to: &str) -> Result<(), StorageError> {
        Self::rename(self, from, to)
    }
    fn usage(&self) -> PoolUsage {
        Self::usage(self)
    }
}

/// Whether a directory went where it was asked to, or something else was already there.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Placed {
    Done,
    Occupied,
}

/// Whether a directory was removed, or kept because something is in it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Emptied {
    Removed,
    Kept,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Stats {
    pub read_bytes: u64,
    pub calls: u32,
    pub reads: u32,
    pub write_bytes: u64,
    pub writes: u32,
}

// Every path read is the repository directory joined to a path built from git's layout or a ref name that passed refname_ok.
pub(crate) struct Io<'a, P: Pool> {
    pool: &'a P,
    gitdir: String,
    stats: Rc<Cell<Stats>>,
    limits: Limits,
    published: Rc<RefCell<HashMap<String, Content>>>,
}

/// A file's size and the SHA-1 of its bytes: what this call published at a path, or what is
/// there now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Content {
    pub(crate) size: u64,
    digest: ObjectId,
}

pub(crate) struct Opened<F> {
    pub(crate) file: F,
    pub(crate) size: u64,
}

pub(crate) fn join(dir: &str, rel: &str) -> String {
    match (dir.is_empty(), rel.is_empty()) {
        (true, _) => rel.to_owned(),
        (false, true) => dir.to_owned(),
        (false, false) => format!("{dir}/{rel}"),
    }
}

impl<'a, P: Pool> Io<'a, P> {
    pub(crate) fn new(pool: &'a P, gitdir: String) -> Self {
        Self::with_limits(pool, gitdir, READ_LIMITS)
    }

    pub(crate) fn with_limits(pool: &'a P, gitdir: String, limits: Limits) -> Self {
        Self {
            pool,
            gitdir,
            stats: Rc::new(Cell::new(Stats::default())),
            limits,
            published: Rc::default(),
        }
    }

    /// The same pool and budget, rooted at another directory.
    pub(crate) fn at(&self, dir: &str) -> Self {
        Self {
            pool: self.pool,
            gitdir: dir.to_owned(),
            stats: Rc::clone(&self.stats),
            limits: self.limits,
            published: Rc::clone(&self.published),
        }
    }

    pub(crate) fn stats(&self) -> Stats {
        self.stats.get()
    }

    pub(crate) const fn limits(&self) -> Limits {
        self.limits
    }

    pub(crate) fn path(&self, rel: &str) -> String {
        join(&self.gitdir, rel)
    }

    fn call(&self, path: &str) -> Result<(), GitError> {
        let mut stats = self.stats.get();
        if stats.calls >= self.limits.calls {
            return Err(GitError::limit(format!(
                "reading '{path}' would take this git call past the {} workspace calls one invocation may make{}",
                self.limits.calls, self.limits.hint
            )));
        }
        stats.calls += 1;
        self.stats.set(stats);
        Ok(())
    }

    fn failed(path: &str, error: &StorageError) -> GitError {
        GitError::fatal(format!(
            "cannot read '{path}' from the workspace: {}",
            failure(&error.failure)
        ))
    }

    /// A path under a file is not there, as `open` and `list` take it: a checkout asks about
    /// `DIR/FILE` where its tree turns the file `DIR` into a directory.
    pub(crate) fn stat(&self, rel: &str) -> Result<Option<EntryStat>, GitError> {
        let path = self.path(rel);
        self.call(&path)?;
        match self.pool.stat(&path) {
            Ok(stat) => Ok(stat),
            Err(StorageError {
                failure: Failure::NotADirectory,
                ..
            }) => Ok(None),
            Err(error) => Err(Self::failed(&path, &error)),
        }
    }

    pub(crate) fn open(&self, rel: &str) -> Result<Option<Opened<P::File>>, GitError> {
        let path = self.path(rel);
        self.call(&path)?;
        let file = match self.pool.open(&path) {
            Ok(file) => file,
            Err(StorageError {
                failure: Failure::NotFound | Failure::IsADirectory | Failure::NotADirectory,
                ..
            }) => return Ok(None),
            Err(error) => return Err(Self::failed(&path, &error)),
        };
        self.call(&path)?;
        let size = self
            .pool
            .size(&file)
            .map_err(|error| Self::failed(&path, &error))?;
        Ok(Some(Opened { file, size }))
    }

    // The budget is checked before the host call so the refusal names the limit instead of the host failing the invocation.
    pub(crate) fn read(
        &self,
        file: &P::File,
        rel: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, GitError> {
        let used = self.stats.get().read_bytes;
        if used.saturating_add(len) > self.limits.read_bytes {
            return Err(GitError::limit(format!(
                "reading {len} bytes of '{}' would take this git call past the {} one invocation may read from the workspace ({used} read so far){}",
                self.path(rel),
                mib(self.limits.read_bytes),
                self.limits.hint
            )));
        }
        let mut out = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
        while (out.len() as u64) < len {
            let path = self.path(rel);
            self.call(&path)?;
            let want = (len - out.len() as u64).min(READ_CALL_BYTES);
            let chunk = self
                .pool
                .read_at(
                    file,
                    offset + out.len() as u64,
                    u32::try_from(want).unwrap_or(u32::MAX),
                )
                .map_err(|error| Self::failed(&path, &error))?;
            let mut stats = self.stats.get();
            stats.read_bytes += chunk.len() as u64;
            stats.reads += 1;
            self.stats.set(stats);
            if chunk.is_empty() {
                return Err(GitError::fatal(format!(
                    "'{path}' ended at {} bytes, before {} were read",
                    offset + out.len() as u64,
                    offset + len
                )));
            }
            out.extend_from_slice(&chunk);
        }
        out.truncate(usize::try_from(len).unwrap_or(usize::MAX));
        Ok(out)
    }

    pub(crate) fn read_file(&self, rel: &str) -> Result<Option<Vec<u8>>, GitError> {
        let Some(opened) = self.open(rel)? else {
            return Ok(None);
        };
        self.read(&opened.file, rel, 0, opened.size).map(Some)
    }

    pub(crate) fn list(&self, rel: &str) -> Result<Option<Vec<DirEntry>>, GitError> {
        let path = self.path(rel);
        let mut entries = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            self.call(&path)?;
            let page = match self.pool.list(&path, cursor.as_deref()) {
                Ok(page) => page,
                Err(StorageError {
                    failure: Failure::NotFound | Failure::NotADirectory,
                    ..
                }) => return Ok(None),
                Err(error) => return Err(Self::failed(&path, &error)),
            };
            entries.extend(page.entries);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(Some(entries)),
            }
        }
    }

    fn spend_write(&self, path: &str, len: u64) -> Result<(), GitError> {
        let used = self.stats.get().write_bytes;
        if used.saturating_add(len) > self.limits.write_bytes {
            return Err(GitError::limit(format!(
                "writing {len} bytes to '{path}' would take this git call past the {} one invocation may write to the workspace ({used} written so far){}",
                mib(self.limits.write_bytes),
                self.limits.hint
            )));
        }
        let mut stats = self.stats.get();
        stats.write_bytes += len;
        stats.writes += 1;
        self.stats.set(stats);
        Ok(())
    }

    /// Writes a whole file through a staged write, published at once. Any failure discards the
    /// staged bytes and leaves the committed file as it was.
    /// Records what it published, for [`Self::published`].
    pub(crate) fn write_file(&self, rel: &str, bytes: &[u8]) -> Result<(), GitError> {
        let path = self.path(rel);
        let mut hasher = gix_hash::hasher(gix_hash::Kind::Sha1);
        hasher.update(bytes);
        let content = Content {
            size: bytes.len() as u64,
            digest: finish(hasher, &path)?,
        };
        let staged = self.stage_whole(rel, bytes)?;
        self.pool
            .publish(staged)
            .map_err(|error| write_failed(&error))?;
        self.published.borrow_mut().insert(path, content);
        Ok(())
    }

    /// What this call last published at `rel` with [`Self::write_file`], through this `Io` or
    /// another of the same call.
    pub(crate) fn published(&self, rel: &str) -> Option<Content> {
        self.published.borrow().get(&self.path(rel)).copied()
    }

    /// What the file at `rel` holds now, read back whole; `None` if no file is there.
    pub(crate) fn content(&self, rel: &str) -> Result<Option<Content>, GitError> {
        let Some(opened) = self.open(rel)? else {
            return Ok(None);
        };
        let mut hasher = gix_hash::hasher(gix_hash::Kind::Sha1);
        let mut offset = 0;
        while offset < opened.size {
            let len = (opened.size - offset).min(CHECK_CHUNK_BYTES);
            hasher.update(&self.read(&opened.file, rel, offset, len)?);
            offset += len;
        }
        Ok(Some(Content {
            size: opened.size,
            digest: finish(hasher, &self.path(rel))?,
        }))
    }

    /// Writes a whole file through a staged write committed to the call: the broker publishes it
    /// when the call exits 0, after every removal and rename the call made, and drops it when the
    /// call fails. Its parent directory must exist then.
    pub(crate) fn commit_file(&self, rel: &str, bytes: &[u8]) -> Result<(), GitError> {
        let staged = self.stage_whole(rel, bytes)?;
        self.pool
            .commit(staged)
            .map_err(|error| write_failed(&error))
    }

    /// Stages `bytes` at `rel`. Any failure discards the staged bytes.
    fn stage_whole(&self, rel: &str, bytes: &[u8]) -> Result<P::Staged, GitError> {
        let path = self.path(rel);
        self.call(&path)?;
        let staged = self
            .pool
            .stage(&path)
            .map_err(|error| write_failed(&error))?;
        let written = (|| {
            for (at, chunk) in bytes.chunks(WRITE_CALL_BYTES).enumerate() {
                self.call(&path)?;
                self.spend_write(&path, chunk.len() as u64)?;
                self.pool
                    .write_at(&staged, (at * WRITE_CALL_BYTES) as u64, chunk)
                    .map_err(|error| write_failed(&error))?;
            }
            self.call(&path)
        })();
        match written {
            Ok(()) => Ok(staged),
            Err(error) => {
                self.pool.discard(staged);
                Err(error)
            }
        }
    }

    /// Creates the directory and any missing parents; an existing directory is fine.
    pub(crate) fn create_dirs(&self, rel: &str) -> Result<(), GitError> {
        let mut at = String::new();
        for part in rel.split('/').filter(|part| !part.is_empty()) {
            at = join(&at, part);
            let path = self.path(&at);
            if let Some(stat) = self.stat(&at)? {
                if is_dir(&stat) {
                    continue;
                }
                return Err(GitError::fatal(format!(
                    "cannot create directory '{path}': a file is in the way"
                )));
            }
            self.call(&path)?;
            match self.pool.create_directory(&path) {
                Ok(())
                | Err(StorageError {
                    failure: Failure::AlreadyExists,
                    ..
                }) => {}
                Err(error) => return Err(write_failed(&error)),
            }
        }
        Ok(())
    }

    /// Creates one directory whose parent exists.
    pub(crate) fn create_directory(&self, rel: &str) -> Result<(), GitError> {
        let path = self.path(rel);
        self.call(&path)?;
        self.pool
            .create_directory(&path)
            .map_err(|error| write_failed(&error))
    }

    /// Creates one directory whose parent exists, only where nothing is.
    pub(crate) fn claim_directory(&self, rel: &str) -> Result<Placed, GitError> {
        let path = self.path(rel);
        self.call(&path)?;
        match self.pool.create_directory(&path) {
            Ok(()) => Ok(Placed::Done),
            Err(StorageError {
                failure: Failure::AlreadyExists,
                ..
            }) => Ok(Placed::Occupied),
            Err(error) => Err(write_failed(&error)),
        }
    }

    /// Moves a directory in one step, onto nothing or an empty directory.
    pub(crate) fn rename_into(&self, from: &str, to: &str) -> Result<Placed, GitError> {
        let (from, to) = (self.path(from), self.path(to));
        self.call(&to)?;
        match self.pool.rename(&from, &to) {
            Ok(()) => Ok(Placed::Done),
            Err(StorageError {
                failure:
                    Failure::NotEmpty
                    | Failure::AlreadyExists
                    | Failure::NotADirectory
                    | Failure::IsADirectory,
                ..
            }) => Ok(Placed::Occupied),
            Err(error) => Err(write_failed(&error)),
        }
    }

    pub(crate) fn remove(&self, rel: &str) -> Result<(), GitError> {
        let path = self.path(rel);
        self.call(&path)?;
        match self.pool.remove(&path) {
            Ok(())
            | Err(StorageError {
                failure: Failure::NotFound,
                ..
            }) => Ok(()),
            Err(error) => Err(write_failed(&error)),
        }
    }

    /// Removes a directory if nothing is in it; one that holds an entry is kept.
    pub(crate) fn remove_if_empty(&self, rel: &str) -> Result<Emptied, GitError> {
        let path = self.path(rel);
        self.call(&path)?;
        match self.pool.remove(&path) {
            Ok(())
            | Err(StorageError {
                failure: Failure::NotFound,
                ..
            }) => Ok(Emptied::Removed),
            Err(StorageError {
                failure: Failure::NotEmpty,
                ..
            }) => Ok(Emptied::Kept),
            Err(error) => Err(write_failed(&error)),
        }
    }

    pub(crate) fn usage(&self) -> Result<PoolUsage, GitError> {
        self.call("")?;
        Ok(self.pool.usage())
    }
}

/// gix's hasher detects collision attacks and refuses the input.
fn finish(hasher: gix_hash::Hasher, path: &str) -> Result<ObjectId, GitError> {
    hasher
        .try_finalize()
        .map_err(|error| GitError::fatal(format!("cannot hash '{path}': {error}")))
}

pub(crate) const fn is_dir(stat: &EntryStat) -> bool {
    matches!(stat.kind, EntryKind::Directory)
}

pub(crate) const fn limit_name(limit: QuotaLimit) -> &'static str {
    match limit {
        QuotaLimit::FileBytes => "file-bytes (perPool.maxFileBytes)",
        QuotaLimit::PoolBytes => "pool-bytes (perPool.maxBytes)",
        QuotaLimit::PoolFiles => "pool-files (perPool.maxFiles)",
        QuotaLimit::TotalBytes => "total-bytes (maxTotalBytes)",
        QuotaLimit::FreeDisk => "free-disk (minFreeDiskBytes)",
    }
}

/// A workspace refusal, passed on unchanged: the limit, used, cap, requested and the path.
pub(crate) fn write_failed(error: &StorageError) -> GitError {
    match &error.failure {
        Failure::QuotaExceeded(refusal) => GitError::quota(format!(
            "cannot write '{}': the workspace refused it at its {} limit: used {}, cap {}, requested {}; nothing was evicted",
            error.path,
            limit_name(refusal.limit),
            refusal.used,
            refusal.cap,
            refusal.requested
        )),
        other => GitError::fatal(format!(
            "cannot write '{}' to the workspace: {}",
            error.path,
            failure(other)
        )),
    }
}

const fn failure(failure: &Failure) -> &'static str {
    match failure {
        Failure::NotFound => "not-found",
        Failure::AlreadyExists => "already-exists",
        Failure::InvalidPath => "invalid-path",
        Failure::NameTooLong => "name-too-long",
        Failure::NotADirectory => "not-a-directory",
        Failure::IsADirectory => "is-a-directory",
        Failure::NotEmpty => "not-empty",
        Failure::PermissionDenied => "permission-denied",
        Failure::QuotaExceeded(_) => "quota-exceeded",
        Failure::Closed => "closed",
        Failure::Io => "io",
        Failure::Changed => "changed",
    }
}
