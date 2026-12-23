use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use dekopon_provider_sdk::provider::workspace::{
    DirEntry, EntryKind, EntryStat, Failure, Listing, PoolUsage, QuotaLimit, QuotaRefusal,
    StorageError,
};

use crate::pool::Pool;

const READ_CALL_BYTES: u32 = 256 * 1024;
const LIST_ENTRIES: usize = 1_024;

/// A directory standing in for a workspace pool in native tests, with the pool's quota rules:
/// a staged file reserves bytes as it grows and counts beside the file it replaces until it is
/// published, and every file and directory is one entry. A committed file is held, its bytes
/// still reserved, until [`Dir::finish`] publishes or drops it, as the broker does when the
/// call ends.
pub struct Dir {
    root: PathBuf,
    quota: Quota,
    used: Cell<(u64, u64)>,
    staged: Cell<u64>,
    committed: RefCell<Vec<Staged>>,
}

#[derive(Clone, Copy, Debug)]
pub struct Quota {
    pub max_bytes: u64,
    pub max_files: u64,
    pub max_file_bytes: u64,
}

impl Quota {
    /// The workspace's defaults: `perPool.maxBytes` 250 MiB, `maxFiles` 100,000 and
    /// `maxFileBytes` 100 MiB.
    pub const DEFAULT: Self = Self {
        max_bytes: 262_144_000,
        max_files: 100_000,
        max_file_bytes: 104_857_600,
    };
}

pub struct Staged {
    path: String,
    host: PathBuf,
    bytes: RefCell<Vec<u8>>,
}

fn count(path: &Path) -> (u64, u64) {
    let mut total = (0, 0);
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            total.1 += 1;
            if meta.is_dir() {
                let (bytes, files) = count(&entry.path());
                total.0 += bytes;
                total.1 += files;
            } else {
                total.0 += meta.len();
            }
        }
    }
    total
}

impl Dir {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_quota(root, Quota::DEFAULT)
    }

    #[must_use]
    pub fn with_quota(root: impl Into<PathBuf>, quota: Quota) -> Self {
        let root = root.into();
        let used = count(&root);
        Self {
            root,
            quota,
            used: Cell::new(used),
            staged: Cell::new(0),
            committed: RefCell::new(Vec::new()),
        }
    }

    /// Ends the call as the broker does: when it `succeeded`, publishes every committed file in
    /// the order it was committed, after every removal and rename the call made; otherwise
    /// drops them all. Unlike the broker, a publish that fails part-way leaves the files before
    /// it published; the rest are dropped.
    pub fn finish(&self, succeeded: bool) -> Result<(), StorageError> {
        let committed = self.committed.take();
        let mut pending = committed.into_iter();
        if succeeded {
            for staged in pending.by_ref() {
                if let Err(error) = self.publish(staged) {
                    pending.for_each(|staged| self.discard(staged));
                    return Err(error);
                }
            }
        }
        pending.for_each(|staged| self.discard(staged));
        Ok(())
    }

    fn refuse(
        &self,
        path: &str,
        limit: QuotaLimit,
        used: u64,
        cap: u64,
        requested: u64,
    ) -> StorageError {
        let _ = self;
        error(
            path,
            Failure::QuotaExceeded(QuotaRefusal {
                limit,
                used,
                cap,
                requested,
            }),
        )
    }

    fn reserve_entry(&self, path: &str) -> Result<(), StorageError> {
        let (bytes, files) = self.used.get();
        if files + 1 > self.quota.max_files {
            return Err(self.refuse(path, QuotaLimit::PoolFiles, files, self.quota.max_files, 1));
        }
        self.used.set((bytes, files + 1));
        Ok(())
    }

    fn resolve(&self, raw: &str) -> Result<PathBuf, StorageError> {
        let trimmed = raw.strip_prefix('/').unwrap_or(raw);
        let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
        let mut path = self.root.clone();
        if trimmed.is_empty() {
            return Ok(path);
        }
        for part in trimmed.split('/') {
            if matches!(part, "" | "." | "..") || part.contains('\0') {
                return Err(error(raw, Failure::InvalidPath));
            }
            path.push(part);
        }
        Ok(path)
    }
}

fn error(path: &str, failure: Failure) -> StorageError {
    StorageError {
        path: path.to_owned(),
        failure,
    }
}

fn io_error(path: &str, err: &std::io::Error) -> StorageError {
    error(
        path,
        match err.kind() {
            std::io::ErrorKind::NotFound => Failure::NotFound,
            std::io::ErrorKind::PermissionDenied => Failure::PermissionDenied,
            std::io::ErrorKind::IsADirectory => Failure::IsADirectory,
            std::io::ErrorKind::NotADirectory => Failure::NotADirectory,
            std::io::ErrorKind::AlreadyExists => Failure::AlreadyExists,
            std::io::ErrorKind::DirectoryNotEmpty => Failure::NotEmpty,
            _ => Failure::Io,
        },
    )
}

fn entry_stat(meta: &fs::Metadata) -> EntryStat {
    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        });
    EntryStat {
        kind: if meta.is_dir() {
            EntryKind::Directory
        } else {
            EntryKind::File
        },
        size: if meta.is_dir() { 0 } else { meta.len() },
        modified_ms,
    }
}

impl Pool for Dir {
    type File = (String, fs::File);
    type Staged = Staged;

    fn stage(&self, path: &str) -> Result<Staged, StorageError> {
        let host = self.resolve(path)?;
        let parent = host.parent().map(fs::metadata);
        if !matches!(parent, Some(Ok(meta)) if meta.is_dir()) {
            return Err(error(path, Failure::NotFound));
        }
        if host.is_dir() {
            return Err(error(path, Failure::IsADirectory));
        }
        Ok(Staged {
            path: path.to_owned(),
            host,
            bytes: RefCell::new(Vec::new()),
        })
    }

    fn write_at(&self, staged: &Staged, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        let mut data = staged.bytes.borrow_mut();
        let end = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .saturating_add(bytes.len());
        let grow = (end as u64).saturating_sub(data.len() as u64);
        if end as u64 > self.quota.max_file_bytes {
            return Err(self.refuse(
                &staged.path,
                QuotaLimit::FileBytes,
                data.len() as u64,
                self.quota.max_file_bytes,
                grow,
            ));
        }
        let used = self.used.get().0 + self.staged.get();
        if used + grow > self.quota.max_bytes {
            return Err(self.refuse(
                &staged.path,
                QuotaLimit::PoolBytes,
                used,
                self.quota.max_bytes,
                grow,
            ));
        }
        self.staged.set(self.staged.get() + grow);
        if data.len() < end {
            data.resize(end, 0);
        }
        let at = usize::try_from(offset).unwrap_or(usize::MAX);
        data[at..end].copy_from_slice(bytes);
        Ok(())
    }

    fn publish(&self, staged: Staged) -> Result<(), StorageError> {
        let data = staged.bytes.into_inner();
        let old = fs::metadata(&staged.host).ok().map(|meta| meta.len());
        if old.is_none()
            && let Err(refused) = self.reserve_entry(&staged.path)
        {
            self.staged.set(self.staged.get() - data.len() as u64);
            return Err(refused);
        }
        fs::write(&staged.host, &data).map_err(|err| io_error(&staged.path, &err))?;
        self.staged.set(self.staged.get() - data.len() as u64);
        let (bytes, files) = self.used.get();
        self.used
            .set((bytes + data.len() as u64 - old.unwrap_or(0), files));
        Ok(())
    }

    fn commit(&self, staged: Staged) -> Result<(), StorageError> {
        self.committed.borrow_mut().push(staged);
        Ok(())
    }

    fn discard(&self, staged: Staged) {
        self.staged
            .set(self.staged.get() - staged.bytes.borrow().len() as u64);
    }

    fn create_directory(&self, path: &str) -> Result<(), StorageError> {
        let host = self.resolve(path)?;
        if host.exists() {
            return Err(error(path, Failure::AlreadyExists));
        }
        self.reserve_entry(path)?;
        fs::create_dir(&host).map_err(|err| io_error(path, &err))
    }

    fn remove(&self, path: &str) -> Result<(), StorageError> {
        let host = self.resolve(path)?;
        let meta = fs::metadata(&host).map_err(|err| io_error(path, &err))?;
        if meta.is_dir() {
            fs::remove_dir(&host).map_err(|_| error(path, Failure::NotEmpty))?;
        } else {
            fs::remove_file(&host).map_err(|err| io_error(path, &err))?;
        }
        let (bytes, files) = self.used.get();
        self.used.set((
            bytes - if meta.is_dir() { 0 } else { meta.len() },
            files - 1,
        ));
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), StorageError> {
        let source = self.resolve(from)?;
        let target = self.resolve(to)?;
        let replaced = fs::metadata(&target).ok();
        fs::rename(&source, &target).map_err(|err| io_error(from, &err))?;
        if let Some(meta) = replaced {
            let (bytes, files) = self.used.get();
            self.used.set((
                bytes - if meta.is_dir() { 0 } else { meta.len() },
                files - 1,
            ));
        }
        Ok(())
    }

    fn usage(&self) -> PoolUsage {
        let (bytes, files) = self.used.get();
        let used = bytes + self.staged.get();
        PoolUsage {
            used_bytes: used,
            max_bytes: self.quota.max_bytes,
            files,
            max_files: self.quota.max_files,
            max_file_bytes: self.quota.max_file_bytes,
            broker_headroom_bytes: u64::MAX,
            headroom_bytes: self.quota.max_bytes.saturating_sub(used),
            limiting: QuotaLimit::PoolBytes,
            max_call_bytes: u64::MAX,
        }
    }

    fn open(&self, path: &str) -> Result<Self::File, StorageError> {
        let host = self.resolve(path)?;
        let meta = fs::metadata(&host).map_err(|err| io_error(path, &err))?;
        if meta.is_dir() {
            return Err(error(path, Failure::IsADirectory));
        }
        let file = fs::File::open(&host).map_err(|err| io_error(path, &err))?;
        Ok((path.to_owned(), file))
    }

    fn size(&self, (path, file): &Self::File) -> Result<u64, StorageError> {
        file.metadata()
            .map(|meta| meta.len())
            .map_err(|err| io_error(path, &err))
    }

    fn read_at(
        &self,
        (path, file): &Self::File,
        offset: u64,
        max_bytes: u32,
    ) -> Result<Vec<u8>, StorageError> {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let mut handle = file;
        handle
            .seek(SeekFrom::Start(offset))
            .map_err(|err| io_error(path, &err))?;
        let mut buffer = Vec::new();
        handle
            .take(u64::from(max_bytes.min(READ_CALL_BYTES)))
            .read_to_end(&mut buffer)
            .map_err(|err| io_error(path, &err))?;
        Ok(buffer)
    }

    fn stat(&self, path: &str) -> Result<Option<EntryStat>, StorageError> {
        let host = self.resolve(path)?;
        match fs::metadata(&host) {
            Ok(meta) => Ok(Some(entry_stat(&meta))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(io_error(path, &err)),
        }
    }

    fn list(&self, dir: &str, cursor: Option<&str>) -> Result<Listing, StorageError> {
        let host = self.resolve(dir)?;
        let meta = fs::metadata(&host).map_err(|err| io_error(dir, &err))?;
        if !meta.is_dir() {
            return Err(error(dir, Failure::NotADirectory));
        }
        let mut entries = Vec::new();
        for entry in fs::read_dir(&host).map_err(|err| io_error(dir, &err))? {
            let entry = entry.map_err(|err| io_error(dir, &err))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if cursor.is_some_and(|after| name.as_str() <= after) {
                continue;
            }
            let meta = entry.metadata().map_err(|err| io_error(dir, &err))?;
            entries.push(DirEntry {
                name,
                stat: entry_stat(&meta),
            });
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        let next_cursor = (entries.len() > LIST_ENTRIES).then(|| {
            entries.truncate(LIST_ENTRIES);
            entries[LIST_ENTRIES - 1].name.clone()
        });
        Ok(Listing {
            entries,
            next_cursor,
        })
    }
}
