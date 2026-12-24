use std::convert::Infallible;
use std::fs;
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use dekopon_provider_sdk::provider::workspace::{
    DirEntry, EntryKind, EntryStat, Expect, Failure, Listing, PoolUsage, QuotaLimit, StorageError,
};

use crate::pool::{Op, Pool};

const READ_CALL_BYTES: u32 = 256 * 1024;
const LIST_ENTRIES: usize = 1_024;

/// A directory standing in for a workspace pool granted read-only, for native tests of
/// `git.read`: every write is refused, as the broker refuses it.
pub struct Dir {
    root: PathBuf,
}

impl Dir {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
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
    type Staged = Infallible;

    fn stage(&self, path: &str) -> Result<Infallible, StorageError> {
        Err(error(path, Failure::PermissionDenied))
    }

    fn write_at(&self, staged: &Infallible, _: u64, _: &[u8]) -> Result<(), StorageError> {
        match *staged {}
    }

    fn publish(&self, staged: Infallible) -> Result<(), StorageError> {
        match staged {}
    }

    fn queue(&self, _: Vec<Op<Self::File>>) -> Result<(), StorageError> {
        Err(error("", Failure::PermissionDenied))
    }

    fn commit(&self, staged: Infallible, _: Expect<Self::File>) -> Result<(), StorageError> {
        match staged {}
    }

    fn discard(&self, staged: Infallible) {
        match staged {}
    }

    fn create_directory(&self, path: &str) -> Result<(), StorageError> {
        Err(error(path, Failure::PermissionDenied))
    }

    fn remove(&self, path: &str) -> Result<(), StorageError> {
        Err(error(path, Failure::PermissionDenied))
    }

    fn usage(&self) -> PoolUsage {
        PoolUsage {
            used_bytes: 0,
            max_bytes: 0,
            files: 0,
            max_files: 0,
            max_file_bytes: 0,
            broker_headroom_bytes: 0,
            headroom_bytes: 0,
            limiting: QuotaLimit::PoolBytes,
            max_call_bytes: 0,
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
