use std::cell::Cell;

use dekopon_provider_sdk::provider::workspace::{
    DirEntry, EntryKind, EntryStat, Failure, File, Listing, StorageError,
};
use dekopon_provider_sdk::provider::{Storage, Workspace};

use crate::error::GitError;

pub const READ_LIMIT: u64 = 16 * 1024 * 1024;
pub const CALL_LIMIT: u32 = 4_096;
const READ_CALL_BYTES: u64 = 256 * 1024;
const LIST_ENTRIES: u32 = 1_024;

pub trait Pool {
    type File;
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
}

impl Pool for Storage<Workspace> {
    type File = File;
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
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Stats {
    pub read_bytes: u64,
    pub calls: u32,
    pub reads: u32,
}

// Every path read is the repository directory joined to a path built from git's layout or a ref name that passed refname_ok.
pub(crate) struct Io<'a, P: Pool> {
    pool: &'a P,
    gitdir: String,
    stats: Cell<Stats>,
}

pub(crate) struct Opened<F> {
    pub(crate) file: F,
    pub(crate) size: u64,
}

impl<'a, P: Pool> Io<'a, P> {
    pub(crate) const fn new(pool: &'a P, gitdir: String) -> Self {
        Self {
            pool,
            gitdir,
            stats: Cell::new(Stats {
                read_bytes: 0,
                calls: 0,
                reads: 0,
            }),
        }
    }

    pub(crate) fn stats(&self) -> Stats {
        self.stats.get()
    }

    fn path(&self, rel: &str) -> String {
        match (self.gitdir.is_empty(), rel.is_empty()) {
            (true, _) => rel.to_owned(),
            (false, true) => self.gitdir.clone(),
            (false, false) => format!("{}/{rel}", self.gitdir),
        }
    }

    fn call(&self, path: &str) -> Result<(), GitError> {
        let mut stats = self.stats.get();
        if stats.calls >= CALL_LIMIT {
            return Err(GitError::limit(format!(
                "reading '{path}' would take this git call past the {CALL_LIMIT} workspace calls one invocation may make; narrow it, for example with -- PATH"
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

    pub(crate) fn stat(&self, rel: &str) -> Result<Option<EntryStat>, GitError> {
        let path = self.path(rel);
        self.call(&path)?;
        self.pool
            .stat(&path)
            .map_err(|error| Self::failed(&path, &error))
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
        if used.saturating_add(len) > READ_LIMIT {
            return Err(GitError::limit(format!(
                "reading {len} bytes of '{}' would take this git call past the 16 MiB ({READ_LIMIT} bytes) one invocation may read from the workspace ({used} read so far); narrow it, for example with -- PATH",
                self.path(rel)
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
}

pub(crate) const fn is_dir(stat: &EntryStat) -> bool {
    matches!(stat.kind, EntryKind::Directory)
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
    }
}
