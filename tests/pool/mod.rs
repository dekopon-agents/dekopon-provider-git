//! A directory served to the provider as a workspace pool by the broker's own storage host, so
//! the queue, its conditions, private directories and quota are the real ones.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use dekopon_capability::{
    ConversationLevel, StorageAccess, StorageInterface, StorageIsolation, StorageScope,
};
use dekopon_git_provider::{Op, Pool};
use dekopon_provider_sdk::provider::workspace as ws;
use dekopon_storage_host::{
    self as host, GrantContinuity, StorageEvidence, StorageGrantRequest, StorageHost,
    StorageHostError, StorageLimits, WorkspaceSession,
};

use super::{TempDir, pool_entries};

const MIB: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct Quota {
    pub max_bytes: u64,
    pub max_files: u64,
}

impl Quota {
    /// The workspace's defaults: `perPool.maxBytes` 250 MiB and `maxFiles` 100,000.
    pub const DEFAULT: Self = Self {
        max_bytes: 250 * MIB,
        max_files: 100_000,
    };
}

/// A workspace call about to be made; a queued change is one of its own, before its `queue`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Call {
    pub name: &'static str,
    pub path: String,
}

/// Runs before each call: it can record it, refuse it, or be another writer at work.
type Hook = Box<dyn FnMut(&Call, &Writer) -> Result<(), ws::StorageError>>;

/// The directory `root` as a pool. The host starts at a call's first use of it, with what `root`
/// holds, and [`Dir::finish`] ends the call and puts what the pool then holds back in `root`.
pub struct Dir {
    root: PathBuf,
    quota: Quota,
    hook: RefCell<Option<Hook>>,
    live: RefCell<Option<Live>>,
}

struct Live {
    session: WorkspaceSession,
    writer: Writer,
    /// The host's root, unless the call runs beside another on its pool.
    storage: Option<TempDir>,
}

/// Another invocation on the same pool.
#[derive(Clone)]
pub struct Writer(StorageHost);

/// `invocation`'s claim on the pool every call here shares.
pub fn claim(invocation: &str, capability: &str, access: StorageAccess) -> StorageGrantRequest {
    StorageGrantRequest::new(
        invocation.parse().unwrap(),
        capability.parse().unwrap(),
        "git".parse().unwrap(),
        StorageInterface::Workspace,
        access,
        StorageScope::SharedConversation,
        "reviewer".parse().unwrap(),
        "drn:slack:user:t0123abc:u9xyz".parse().unwrap(),
        "slack",
        "t0123abc",
        "c0123abc",
        "1700000000.000100",
        GrantContinuity::Relaxed,
    )
    .with_workspace(ConversationLevel::Channel, StorageIsolation::Shared, None)
}

fn session(host: &StorageHost) -> WorkspaceSession {
    let request = claim("test", "git.fetch", StorageAccess::ReadWrite);
    host.begin_workspace(host.grant(request).unwrap()).unwrap()
}

impl Writer {
    /// Writes `path` at once, making its missing parents.
    pub fn put(&self, path: &str, bytes: &[u8]) {
        let mut session = session(&self.0);
        for (at, _) in path.match_indices('/') {
            if session.stat(&path[..at]).unwrap().is_none() {
                session.create_directory(&path[..at]).unwrap();
            }
        }
        let mut staged = session.stage(path, host::StageFrom::Empty).unwrap();
        staged.write_at(0, bytes).unwrap();
        session.publish(staged).unwrap();
    }

    pub fn rename(&self, from: &str, to: &str) {
        session(&self.0).rename(from, to).unwrap();
    }

    /// Every entry another invocation sees: a file's bytes, or `None` for a directory.
    pub fn entries(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        let session = session(&self.0);
        let mut out = BTreeMap::new();
        let mut stack = vec![String::new()];
        while let Some(dir) = stack.pop() {
            let mut cursor = None;
            loop {
                let page = session.list(&dir, cursor.as_deref(), 1_024).unwrap();
                for entry in page.entries {
                    let path = if dir.is_empty() {
                        entry.name
                    } else {
                        format!("{dir}/{}", entry.name)
                    };
                    let bytes = match entry.stat.kind {
                        host::EntryKind::Directory => {
                            stack.push(path.clone());
                            None
                        }
                        host::EntryKind::File => {
                            let file = session.open(&path).unwrap();
                            let mut bytes = Vec::new();
                            while (bytes.len() as u64) < entry.stat.size {
                                let at = bytes.len() as u64;
                                bytes.extend(file.read_at(at, 1024 * 1024).unwrap());
                            }
                            Some(bytes)
                        }
                    };
                    out.insert(path, bytes);
                }
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
        }
        out
    }

    /// Bytes and entries the pool counts against its quota.
    pub fn used(&self) -> (u64, u64) {
        let usage = session(&self.0).pool().usage();
        (usage.used_bytes, usage.files)
    }
}

impl Live {
    fn open(root: &Path, quota: Quota) -> Self {
        let storage = TempDir::new("host");
        let mut limits = StorageLimits {
            max_host_calls_per_invocation: 1_000_000,
            max_read_bytes_per_invocation: 1024 * MIB,
            max_write_bytes_per_invocation: 1024 * MIB,
            ..StorageLimits::default()
        };
        limits.fs.min_free_disk_bytes = 0;
        limits.fs.per_pool.max_bytes = quota.max_bytes;
        limits.fs.per_pool.max_files = quota.max_files;
        limits.fs.per_pool.max_file_bytes = quota.max_bytes.min(100 * MIB);
        let writer = Writer(StorageHost::open(storage.0.join("storage"), limits).unwrap());
        for (path, bytes) in pool_entries(root) {
            match bytes {
                Some(bytes) => writer.put(&path, &bytes),
                None => session(&writer.0).create_directory(&path).unwrap(),
            }
        }
        Self {
            session: session(&writer.0),
            writer,
            storage: Some(storage),
        }
    }
}

impl Dir {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_quota(root, Quota::DEFAULT)
    }

    pub fn with_quota(root: impl Into<PathBuf>, quota: Quota) -> Self {
        Self {
            root: root.into(),
            quota,
            hook: RefCell::new(None),
            live: RefCell::new(None),
        }
    }

    pub fn hooked(
        root: impl Into<PathBuf>,
        hook: impl FnMut(&Call, &Writer) -> Result<(), ws::StorageError> + 'static,
    ) -> Self {
        let dir = Self::new(root);
        *dir.hook.borrow_mut() = Some(Box::new(hook));
        dir
    }

    /// Another call on the pool `writer` writes, while the call that opened it runs.
    pub fn beside(writer: &Writer) -> Self {
        let dir = Self::new("");
        *dir.live.borrow_mut() = Some(Live {
            session: session(&writer.0),
            writer: writer.clone(),
            storage: None,
        });
        dir
    }

    /// The storage host that serves the pool, for a component run on it.
    pub fn host(&self) -> StorageHost {
        self.begin();
        self.live.borrow().as_ref().unwrap().writer.0.clone()
    }

    /// Ends the call as the broker does: when it `succeeded` its queue applies, all of it or
    /// none, and otherwise it is dropped, as it is for a call the broker kills.
    pub fn finish(&self, succeeded: bool) -> Result<StorageEvidence, StorageHostError> {
        self.begin();
        let live = self.live.take().unwrap();
        let ended = live.session.finish(succeeded);
        if live.storage.is_none() {
            return ended;
        }
        let after = live.writer.entries();
        let bytes = after.values().flatten().map(|file| file.len() as u64).sum();
        assert_eq!(
            live.writer.used(),
            (bytes, after.len() as u64),
            "the pool counts what it holds and nothing a call left"
        );
        let before = pool_entries(&self.root);
        // In reverse a directory comes after those in it.
        for (path, was) in before.iter().rev() {
            let path_on_disk = self.root.join(path);
            match (was, after.get(path)) {
                (None, Some(None)) | (Some(_), Some(Some(_))) => {}
                (None, _) => std::fs::remove_dir(path_on_disk).unwrap(),
                (Some(_), _) => std::fs::remove_file(path_on_disk).unwrap(),
            }
        }
        for (path, now) in &after {
            match now {
                _ if before.get(path) == Some(now) => {}
                Some(bytes) => std::fs::write(self.root.join(path), bytes).unwrap(),
                None => std::fs::create_dir(self.root.join(path)).unwrap(),
            }
        }
        ended
    }

    fn begin(&self) {
        let mut live = self.live.borrow_mut();
        if live.is_none() {
            *live = Some(Live::open(&self.root, self.quota));
        }
    }

    fn before(&self, name: &'static str, path: &str) -> Result<(), ws::StorageError> {
        self.begin();
        let writer = self.live.borrow().as_ref().unwrap().writer.clone();
        match self.hook.borrow_mut().as_mut() {
            Some(hook) => hook(
                &Call {
                    name,
                    path: path.to_owned(),
                },
                &writer,
            ),
            None => Ok(()),
        }
    }

    fn with<T>(&self, call: impl FnOnce(&mut WorkspaceSession) -> T) -> T {
        call(&mut self.live.borrow_mut().as_mut().unwrap().session)
    }

    /// One host call, counted as the broker counts it.
    fn call<T>(
        &self,
        name: &'static str,
        path: &str,
        call: impl FnOnce(&mut WorkspaceSession) -> Result<T, host::WorkspaceError>,
    ) -> Result<T, ws::StorageError> {
        self.before(name, path)?;
        self.with(|session| {
            session.charge_call().unwrap();
            call(session)
        })
        .map_err(failed)
    }
}

const fn expect(expect: &ws::Expect<host::WorkspaceFile>) -> host::Expect<'_> {
    match expect {
        ws::Expect::Any => host::Expect::Any,
        ws::Expect::Absent => host::Expect::Absent,
        ws::Expect::Unchanged(file) => host::Expect::Unchanged(file),
    }
}

fn queued(error: host::QueueError) -> ws::StorageError {
    match error {
        host::QueueError::Entry(error) => failed(error),
        host::QueueError::Limit { path, source } => panic!("{path}: {source}"),
    }
}

impl Pool for Dir {
    type File = host::WorkspaceFile;
    type Staged = RefCell<(String, host::StagedFile)>;

    fn open(&self, path: &str) -> Result<Self::File, ws::StorageError> {
        self.call("open", path, |session| session.open(path))
    }

    fn size(&self, file: &Self::File) -> Result<u64, ws::StorageError> {
        self.call("size", "", |_| file.stat().map(|stat| stat.size))
    }

    fn read_at(
        &self,
        file: &Self::File,
        offset: u64,
        max: u32,
    ) -> Result<Vec<u8>, ws::StorageError> {
        self.before("read-at", "")?;
        self.with(|session| {
            let allowed = session.charge_read(max).unwrap();
            let bytes = file.read_at(offset, allowed)?;
            session.note_read(bytes.len());
            Ok(bytes)
        })
        .map_err(failed)
    }

    fn stat(&self, path: &str) -> Result<Option<ws::EntryStat>, ws::StorageError> {
        self.call("stat", path, |session| session.stat(path))
            .map(|found| found.map(stat))
    }

    fn list(&self, dir: &str, cursor: Option<&str>) -> Result<ws::Listing, ws::StorageError> {
        let page = self.call("list", dir, |session| session.list(dir, cursor, 1_024))?;
        Ok(ws::Listing {
            entries: page
                .entries
                .into_iter()
                .map(|entry| ws::DirEntry {
                    name: entry.name,
                    stat: stat(entry.stat),
                })
                .collect(),
            next_cursor: page.next_cursor,
        })
    }

    fn stage(&self, path: &str) -> Result<Self::Staged, ws::StorageError> {
        self.call("stage", path, |session| {
            session.stage(path, host::StageFrom::Empty)
        })
        .map(|staged| RefCell::new((path.to_owned(), staged)))
    }

    fn write_at(
        &self,
        staged: &Self::Staged,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), ws::StorageError> {
        let (path, staged) = &mut *staged.borrow_mut();
        self.before("write-at", path)?;
        self.with(|session| session.charge_write(bytes.len()).unwrap());
        staged.write_at(offset, bytes).map_err(failed)
    }

    fn publish(&self, staged: Self::Staged) -> Result<(), ws::StorageError> {
        let (path, staged) = staged.into_inner();
        self.call("publish", &path, |session| session.publish(staged))
    }

    fn queue(&self, ops: Vec<Op<Self::File>>) -> Result<(), ws::StorageError> {
        for op in &ops {
            let (name, path) = match op {
                Op::CreateDirectory(path) => ("queue create-directory", path),
                Op::PruneDirectory(path) => ("queue prune-directory", path),
                Op::Remove { path, .. } => ("queue remove", path),
                Op::Write { path, .. } => ("queue write", path),
            };
            self.before(name, path)?;
        }
        // The SDK reads the pool's limit on one call before it queues.
        self.call("usage", "", |_| Ok(()))?;
        self.before("queue", "")?;
        let ops: Vec<host::Op<'_>> = ops
            .iter()
            .map(|op| match op {
                Op::CreateDirectory(path) => host::Op::CreateDirectory(path),
                Op::PruneDirectory(path) => host::Op::PruneDirectory(path),
                Op::Remove { path, unchanged } => host::Op::Remove {
                    path,
                    unchanged: Some(unchanged),
                },
                Op::Write {
                    path,
                    bytes,
                    expect: condition,
                } => host::Op::Write {
                    path,
                    bytes,
                    expect: expect(condition),
                },
            })
            .collect();
        self.with(|session| session.queue(&ops)).map_err(queued)
    }

    fn commit(
        &self,
        staged: Self::Staged,
        condition: ws::Expect<Self::File>,
    ) -> Result<(), ws::StorageError> {
        let (path, staged) = staged.into_inner();
        self.before("commit", &path)?;
        self.with(|session| session.commit(staged, expect(&condition)))
            .map_err(|refusal| queued(refusal.error))
    }

    fn discard(&self, staged: Self::Staged) {
        staged.into_inner().1.discard();
    }

    fn create_directory(&self, path: &str) -> Result<(), ws::StorageError> {
        self.call("create-directory", path, |session| {
            session.create_directory(path)
        })
    }

    fn remove(&self, path: &str) -> Result<(), ws::StorageError> {
        self.call("remove", path, |session| session.remove(path))
    }

    fn usage(&self) -> ws::PoolUsage {
        let usage = self
            .call("usage", "", |session| Ok(session.pool().usage()))
            .unwrap();
        ws::PoolUsage {
            used_bytes: usage.used_bytes,
            max_bytes: usage.max_bytes,
            files: usage.files,
            max_files: usage.max_files,
            max_file_bytes: usage.max_file_bytes,
            broker_headroom_bytes: usage.broker_headroom_bytes,
            headroom_bytes: usage.headroom_bytes,
            limiting: limit(usage.limiting),
            max_call_bytes: usage.max_call_bytes,
        }
    }
}

const fn stat(entry: host::EntryStat) -> ws::EntryStat {
    ws::EntryStat {
        kind: match entry.kind {
            host::EntryKind::File => ws::EntryKind::File,
            host::EntryKind::Directory => ws::EntryKind::Directory,
        },
        size: entry.size,
        modified_ms: entry.modified_ms,
    }
}

const fn limit(limit: host::QuotaLimit) -> ws::QuotaLimit {
    match limit {
        host::QuotaLimit::FileBytes => ws::QuotaLimit::FileBytes,
        host::QuotaLimit::PoolBytes => ws::QuotaLimit::PoolBytes,
        host::QuotaLimit::PoolFiles => ws::QuotaLimit::PoolFiles,
        host::QuotaLimit::TotalBytes => ws::QuotaLimit::TotalBytes,
        host::QuotaLimit::FreeDisk => ws::QuotaLimit::FreeDisk,
    }
}

fn failed(error: host::WorkspaceError) -> ws::StorageError {
    ws::StorageError {
        path: error.path,
        failure: match error.failure {
            host::Failure::NotFound => ws::Failure::NotFound,
            host::Failure::AlreadyExists => ws::Failure::AlreadyExists,
            host::Failure::InvalidPath => ws::Failure::InvalidPath,
            host::Failure::NameTooLong => ws::Failure::NameTooLong,
            host::Failure::NotADirectory => ws::Failure::NotADirectory,
            host::Failure::IsADirectory => ws::Failure::IsADirectory,
            host::Failure::NotEmpty => ws::Failure::NotEmpty,
            host::Failure::PermissionDenied => ws::Failure::PermissionDenied,
            host::Failure::QuotaExceeded(refusal) => ws::Failure::QuotaExceeded(ws::QuotaRefusal {
                limit: limit(refusal.limit),
                used: refusal.used,
                cap: refusal.cap,
                requested: refusal.requested,
            }),
            host::Failure::Closed => ws::Failure::Closed,
            host::Failure::Io => ws::Failure::Io,
            host::Failure::Changed => ws::Failure::Changed,
        },
    }
}
