use std::collections::BTreeMap;

use gix_hash::{Kind as HashKind, ObjectId};

use crate::error::GitError;

/// One checked-out path: its tree mode, blob id and size.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Tracked {
    pub(crate) mode: u32,
    pub(crate) id: ObjectId,
    pub(crate) size: u32,
}

pub(crate) type Entries = BTreeMap<Vec<u8>, Tracked>;

/// A version-2 git index. The workspace keeps no inode data, so every stat field but the size
/// is zero; native git treats such entries as racily clean and re-reads the file.
pub(crate) fn write(entries: &Entries) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + entries.len() * 80 + 20);
    out.extend_from_slice(b"DIRC");
    out.extend_from_slice(&2_u32.to_be_bytes());
    out.extend_from_slice(&u32::try_from(entries.len()).unwrap_or(u32::MAX).to_be_bytes());
    for (path, tracked) in entries {
        let start = out.len();
        out.extend_from_slice(&[0; 24]);
        out.extend_from_slice(&tracked.mode.to_be_bytes());
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&tracked.size.to_be_bytes());
        out.extend_from_slice(tracked.id.as_bytes());
        let flags = u16::try_from(path.len().min(0xfff)).unwrap_or(0xfff);
        out.extend_from_slice(&flags.to_be_bytes());
        out.extend_from_slice(path);
        let len = out.len() - start;
        out.extend(std::iter::repeat_n(0, 8 - len % 8));
    }
    let mut hasher = gix_hash::hasher(HashKind::Sha1);
    hasher.update(&out);
    let sum = hasher.try_finalize().expect("sha1");
    out.extend_from_slice(sum.as_bytes());
    out
}

fn corrupt() -> GitError {
    GitError::fatal("index file corrupt")
}

pub(crate) fn read(bytes: &[u8]) -> Result<Entries, GitError> {
    if bytes.len() < 32 || &bytes[..4] != b"DIRC" {
        return Err(corrupt());
    }
    let version = u32::from_be_bytes(bytes[4..8].try_into().expect("4"));
    if version != 2 {
        return Err(GitError::fatal(format!(
            "index file version {version} is not read by this provider"
        )));
    }
    let count = u32::from_be_bytes(bytes[8..12].try_into().expect("4"));
    let mut at = 12;
    let mut entries = Entries::new();
    for _ in 0..count {
        let fixed = bytes.get(at..at + 62).ok_or_else(corrupt)?;
        let mode = u32::from_be_bytes(fixed[24..28].try_into().expect("4"));
        let size = u32::from_be_bytes(fixed[36..40].try_into().expect("4"));
        let id = ObjectId::from_bytes_or_panic(&fixed[40..60]);
        let flags = u16::from_be_bytes(fixed[60..62].try_into().expect("2"));
        if flags & 0x4000 != 0 {
            return Err(corrupt());
        }
        let name_at = at + 62;
        let end = bytes[name_at..]
            .iter()
            .position(|&byte| byte == 0)
            .map(|nul| name_at + nul)
            .ok_or_else(corrupt)?;
        let path = bytes[name_at..end].to_vec();
        let len = end - at;
        at += len + (8 - len % 8);
        entries.insert(path, Tracked { mode, id, size });
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::{Entries, Tracked, read, write};
    use gix_hash::ObjectId;

    #[test]
    fn an_index_round_trips() {
        let mut entries = Entries::new();
        let id = ObjectId::from_hex(b"e69de29bb2d1d6434b8b29ae775ad8c2e48c5391").unwrap();
        for (path, mode) in [("a", 0o100_644), ("dir/run.sh", 0o100_755), ("seven77", 0o120_000)] {
            entries.insert(path.as_bytes().to_vec(), Tracked { mode, id, size: 7 });
        }
        let bytes = write(&entries);
        assert_eq!((bytes.len() - 12 - 20) % 8, 0);
        assert_eq!(read(&bytes).unwrap(), entries);
    }
}
