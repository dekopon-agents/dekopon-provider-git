use dekopon_provider_sdk::provider::workspace::{
    self, DirEntry, EntryKind, EntryStat, Expect, Failure, File, Listing, PoolUsage, QuotaLimit,
    StageFrom, StagedFile, StorageError,
};
use dekopon_provider_sdk::provider::{Storage, Workspace};

use crate::error::GitError;

const READ_CALL_BYTES: u64 = 256 * 1024;
const WRITE_CALL_BYTES: usize = 1024 * 1024;
const LIST_ENTRIES: u32 = 1_024;

/// A change the broker holds until the call exits 0: then every queued change applies, or none
/// does. The SDK's own `Op`, over any [`Pool`]'s file handle.
pub enum Op<F> {
    /// A directory only this call sees until then. It lands where nothing is, or an empty
    /// directory.
    CreateDirectory(String),
    /// Removes the directory if nothing is in it by then.
    PruneDirectory(String),
    /// Removes the very file the handle opened.
    Remove { path: String, unchanged: F },
    Write {
        path: String,
        bytes: Vec<u8>,
        expect: Expect<F>,
    },
}

impl<F> Op<F> {
    /// Space in the batch for the path and any file contents.
    fn cost(&self) -> usize {
        match self {
            Self::CreateDirectory(path)
            | Self::PruneDirectory(path)
            | Self::Remove { path, .. } => path.len(),
            Self::Write { path, bytes, .. } => path.len() + bytes.len(),
        }
    }
}

impl From<Op<File>> for workspace::Op {
    fn from(op: Op<File>) -> Self {
        match op {
            Op::CreateDirectory(path) => Self::CreateDirectory(path),
            Op::PruneDirectory(path) => Self::PruneDirectory(path),
            Op::Remove { path, unchanged } => Self::remove(path, unchanged),
            Op::Write {
                path,
                bytes,
                expect,
            } => Self::Write {
                path,
                bytes,
                expect,
            },
        }
    }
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
    /// Queues `ops` behind what the call has queued, all of them or none.
    fn queue(&self, ops: Vec<Op<Self::File>>) -> Result<(), StorageError>;
    /// Queues the staged file as a write of its path.
    fn commit(&self, staged: Self::Staged, expect: Expect<Self::File>) -> Result<(), StorageError>;
    fn discard(&self, staged: Self::Staged);
    fn create_directory(&self, path: &str) -> Result<(), StorageError>;
    fn remove(&self, path: &str) -> Result<(), StorageError>;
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
    fn queue(&self, ops: Vec<Op<File>>) -> Result<(), StorageError> {
        let ops: Vec<workspace::Op> = ops.into_iter().map(Into::into).collect();
        self.queue_batched(&ops)
    }
    fn commit(&self, staged: StagedFile, expect: Expect<File>) -> Result<(), StorageError> {
        staged.commit(expect.as_ref())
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
    fn usage(&self) -> PoolUsage {
        Self::usage(self)
    }
}

// Every path read is the repository directory joined to a path built from git's layout or a ref name that passed refname_ok.
pub(crate) struct Io<'a, P: Pool> {
    pool: &'a P,
    gitdir: String,
    pub(crate) object_cap: u64,
}

/// A file's handle and the bytes read through it.
pub(crate) type Held<F> = (F, Vec<u8>);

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
    pub(crate) fn new(pool: &'a P, object_cap: u64) -> Self {
        Self {
            pool,
            gitdir: String::new(),
            object_cap,
        }
    }

    pub(crate) fn at(&self, dir: &str) -> Self {
        Self {
            gitdir: dir.to_owned(),
            ..*self
        }
    }

    pub(crate) fn path(&self, rel: &str) -> String {
        join(&self.gitdir, rel)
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
        let file = match self.pool.open(&path) {
            Ok(file) => file,
            Err(StorageError {
                failure: Failure::NotFound | Failure::IsADirectory | Failure::NotADirectory,
                ..
            }) => return Ok(None),
            Err(error) => return Err(Self::failed(&path, &error)),
        };
        let size = self
            .pool
            .size(&file)
            .map_err(|error| Self::failed(&path, &error))?;
        Ok(Some(Opened { file, size }))
    }

    pub(crate) fn read(
        &self,
        file: &P::File,
        rel: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, GitError> {
        let mut out = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
        self.read_each(file, rel, offset, len, &mut |chunk| {
            out.extend_from_slice(chunk);
        })?;
        Ok(out)
    }

    /// Hands the bytes to `each` a chunk at a time, for a file the guest need not hold whole.
    pub(crate) fn read_each(
        &self,
        file: &P::File,
        rel: &str,
        offset: u64,
        len: u64,
        each: &mut dyn FnMut(&[u8]),
    ) -> Result<(), GitError> {
        let path = self.path(rel);
        let mut done = 0;
        while done < len {
            let want = (len - done).min(READ_CALL_BYTES);
            let chunk = self
                .pool
                .read_at(file, offset + done, u32::try_from(want).unwrap_or(u32::MAX))
                .map_err(|error| Self::failed(&path, &error))?;
            if chunk.is_empty() {
                return Err(GitError::fatal(format!(
                    "'{path}' ended at {} bytes, before {} were read",
                    offset + done,
                    offset + len
                )));
            }
            each(&chunk);
            done += chunk.len() as u64;
        }
        Ok(())
    }

    pub(crate) fn read_file(&self, rel: &str) -> Result<Option<Vec<u8>>, GitError> {
        Ok(self.read_held(rel)?.map(|(_, bytes)| bytes))
    }

    /// The file at `rel` and its bytes. A queued change that names the handle holds only while
    /// that very file is at the path; opening the path again could name another.
    pub(crate) fn read_held(&self, rel: &str) -> Result<Option<Held<P::File>>, GitError> {
        let Some(opened) = self.open(rel)? else {
            return Ok(None);
        };
        let bytes = self.read(&opened.file, rel, 0, opened.size)?;
        Ok(Some((opened.file, bytes)))
    }

    pub(crate) fn list(&self, rel: &str) -> Result<Option<Vec<DirEntry>>, GitError> {
        let path = self.path(rel);
        let mut entries = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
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

    /// Writes a whole file through a staged write, published at once. Any failure discards the
    /// staged bytes and leaves the committed file as it was.
    pub(crate) fn write_file(&self, rel: &str, bytes: &[u8]) -> Result<(), GitError> {
        let staged = self.stage_whole(rel, bytes)?;
        self.pool
            .publish(staged)
            .map_err(|error| write_failed(&error))
    }

    pub(crate) fn batch(&self) -> Batch<'_, 'a, P> {
        Batch {
            io: self,
            ops: Vec::new(),
            size: 0,
        }
    }

    /// Queues the directory at `rel`, and any missing parents, private to this call until it
    /// succeeds. The outermost one lands with everything under it in one step.
    pub(crate) fn queue_directory(&self, rel: &str) -> Result<(), GitError> {
        let mut batch = self.batch();
        for (at, _) in rel.match_indices('/') {
            let parent = &rel[..at];
            match self.stat(parent)? {
                Some(stat) if is_dir(&stat) => {}
                Some(_) => {
                    return Err(GitError::fatal(format!(
                        "cannot create directory '{}': a file is in the way",
                        self.path(parent)
                    )));
                }
                None => batch.push(Op::CreateDirectory(self.path(parent)))?,
            }
        }
        batch.push(Op::CreateDirectory(self.path(rel)))?;
        batch.flush()
    }

    /// Stages `bytes` at `rel`. Any failure discards the staged bytes.
    fn stage_whole(&self, rel: &str, bytes: &[u8]) -> Result<P::Staged, GitError> {
        let path = self.path(rel);
        let staged = self
            .pool
            .stage(&path)
            .map_err(|error| write_failed(&error))?;
        for (at, chunk) in bytes.chunks(WRITE_CALL_BYTES).enumerate() {
            if let Err(error) = self
                .pool
                .write_at(&staged, (at * WRITE_CALL_BYTES) as u64, chunk)
            {
                self.pool.discard(staged);
                return Err(write_failed(&error));
            }
        }
        Ok(staged)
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
        self.pool
            .create_directory(&path)
            .map_err(|error| write_failed(&error))
    }

    pub(crate) fn remove(&self, rel: &str) -> Result<(), GitError> {
        let path = self.path(rel);
        match self.pool.remove(&path) {
            Ok(())
            | Err(StorageError {
                failure: Failure::NotFound,
                ..
            }) => Ok(()),
            Err(error) => Err(write_failed(&error)),
        }
    }

    pub(crate) fn usage(&self) -> PoolUsage {
        self.pool.usage()
    }
}

/// Queued changes, handed to the broker about [`WRITE_CALL_BYTES`] at a time, so the guest never
/// holds a whole tree.
pub(crate) struct Batch<'io, 'pool, P: Pool> {
    io: &'io Io<'pool, P>,
    ops: Vec<Op<P::File>>,
    size: usize,
}

impl<P: Pool> Batch<'_, '_, P> {
    /// Adds `op`, whose path is relative to the workspace's root. A file too big for one batch
    /// is staged in chunks and committed under its condition.
    pub(crate) fn push(&mut self, op: Op<P::File>) -> Result<(), GitError> {
        let cost = op.cost();
        if self.size + cost > WRITE_CALL_BYTES {
            self.flush()?;
        }
        match op {
            Op::Write {
                path,
                bytes,
                expect,
            } if cost > WRITE_CALL_BYTES => {
                let staged = self.io.at("").stage_whole(&path, &bytes)?;
                self.io
                    .pool
                    .commit(staged, expect)
                    .map_err(|error| write_failed(&error))
            }
            op => {
                self.size += cost;
                self.ops.push(op);
                Ok(())
            }
        }
    }

    pub(crate) fn flush(&mut self) -> Result<(), GitError> {
        if self.ops.is_empty() {
            return Ok(());
        }
        self.size = 0;
        self.io
            .pool
            .queue(std::mem::take(&mut self.ops))
            .map_err(|error| write_failed(&error))
    }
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
