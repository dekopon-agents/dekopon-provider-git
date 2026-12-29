use std::collections::BTreeMap;

use gix_hash::ObjectId;
use gix_object::Kind;

use crate::error::GitError;
use crate::odb::Odb;
use crate::pack::{be_u32, object_id};
use crate::pool::{Io, Opened, Pool};

/// An entry's mode for a submodule's commit.
pub(crate) const GITLINK: u32 = 0o160_000;

const EXTENDED: u16 = 0x4000;
const SKIP_WORKTREE: [u8; 2] = 0x4000_u16.to_be_bytes();

/// One indexed path, including those omitted by a size filter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Tracked {
    pub(crate) mode: u32,
    pub(crate) id: ObjectId,
    pub(crate) size: u32,
    pub(crate) skip_worktree: bool,
}

impl Tracked {
    /// Whether a file of `size` bytes can hold this entry's blob.
    pub(crate) fn fits<P: Pool>(&self, odb: &mut Odb<'_, P>, size: u64) -> Result<bool, GitError> {
        // Native git can record another size than the blob's, zero for one, so a size that
        // differs is checked against the object.
        Ok(u64::from(self.size) == size || odb.header(&self.id)? == Some(size))
    }

    /// Whether the file found at `rel` has the bytes of this entry's blob. They are read only
    /// when the size is right.
    pub(crate) fn is_in<P: Pool>(
        &self,
        odb: &mut Odb<'_, P>,
        io: &Io<'_, P>,
        rel: &str,
        found: &Opened<P::File>,
    ) -> Result<bool, GitError> {
        if !self.fits(odb, found.size)? {
            return Ok(false);
        }
        let mut hasher = gix_hash::hasher(gix_hash::Kind::Sha1);
        hasher.update(&gix_object::encode::loose_header(Kind::Blob, found.size));
        io.read_each(&found.file, rel, 0, found.size, &mut |chunk| {
            hasher.update(chunk);
        })?;
        Ok(hasher.try_finalize().is_ok_and(|id| id == self.id))
    }
}

pub(crate) type Entries = BTreeMap<Vec<u8>, Tracked>;

/// A version-2 git index, or version 3 for skip-worktree entries. The workspace keeps
/// no inode data, so every stat field but the size is zero. Native git treats such
/// entries as racily clean and re-reads the file.
pub(crate) fn write(entries: &Entries) -> Result<Vec<u8>, GitError> {
    let mut out = Vec::with_capacity(12 + entries.len() * 80 + 20);
    out.extend_from_slice(b"DIRC");
    let version = if entries.values().any(|entry| entry.skip_worktree) {
        3u32
    } else {
        2
    };
    out.extend_from_slice(&version.to_be_bytes());
    out.extend_from_slice(
        &u32::try_from(entries.len())
            .unwrap_or(u32::MAX)
            .to_be_bytes(),
    );
    for (path, tracked) in entries {
        let start = out.len();
        out.extend_from_slice(&[0; 24]);
        out.extend_from_slice(&tracked.mode.to_be_bytes());
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&tracked.size.to_be_bytes());
        out.extend_from_slice(tracked.id.as_bytes());
        let flags = u16::try_from(path.len().min(0xfff)).unwrap_or(0xfff);
        if tracked.skip_worktree {
            out.extend_from_slice(&(flags | EXTENDED).to_be_bytes());
            out.extend_from_slice(&SKIP_WORKTREE);
        } else {
            out.extend_from_slice(&flags.to_be_bytes());
        }
        out.extend_from_slice(path);
        let len = out.len() - start;
        out.extend(std::iter::repeat_n(0, 8 - len % 8));
    }
    let sum = crate::pack::sha1(&out)?;
    out.extend_from_slice(sum.as_bytes());
    Ok(out)
}

fn corrupt() -> GitError {
    GitError::fatal("index file corrupt")
}

pub(crate) fn read(bytes: &[u8]) -> Result<Entries, GitError> {
    if bytes.len() < 32 || &bytes[..4] != b"DIRC" {
        return Err(corrupt());
    }
    let version = be_u32(bytes, 4);
    if !matches!(version, 2 | 3) {
        return Err(GitError::fatal(format!(
            "index file version {version} is not read by this provider"
        )));
    }
    let count = be_u32(bytes, 8);
    let mut at = 12;
    let mut entries = Entries::new();
    for _ in 0..count {
        let fixed = bytes.get(at..at + 62).ok_or_else(corrupt)?;
        let mode = be_u32(fixed, 24);
        let size = be_u32(fixed, 36);
        let id = object_id(&fixed[40..60])?;
        let flags = u16::from_be_bytes([fixed[60], fixed[61]]);
        let skip_worktree = flags & EXTENDED != 0;
        if skip_worktree && (version != 3 || bytes.get(at + 62..at + 64) != Some(&SKIP_WORKTREE)) {
            return Err(corrupt());
        }
        // An entry at a merge stage: the rewritten index would keep one stage of the path.
        if flags & 0x3000 != 0 {
            return Err(GitError::exit1(
                "error: you need to resolve your current index first",
            ));
        }
        let name_at = at + if skip_worktree { 64 } else { 62 };
        let end = bytes[name_at..]
            .iter()
            .position(|&byte| byte == 0)
            .map(|nul| name_at + nul)
            .ok_or_else(corrupt)?;
        let path = bytes[name_at..end].to_vec();
        let len = end - at;
        at += len + (8 - len % 8);
        entries.insert(
            path,
            Tracked {
                mode,
                id,
                size,
                skip_worktree,
            },
        );
    }
    // Extensions sit between the last entry and the checksum. One whose signature does not
    // start with `A`-`Z` changes what the entries mean (`link`, a split index's shared entries),
    // so git requires its readers to understand it; the optional ones are ignored.
    let end = bytes.len() - 20;
    if at > end {
        return Err(corrupt());
    }
    while at < end {
        let header = bytes
            .get(at..at + 8)
            .filter(|_| at + 8 <= end)
            .ok_or_else(corrupt)?;
        let signature = &header[..4];
        if !signature[0].is_ascii_uppercase() {
            return Err(GitError::fatal(format!(
                "index uses the {} extension, which this provider does not read",
                String::from_utf8_lossy(signature)
            )));
        }
        at = usize::try_from(be_u32(header, 4))
            .ok()
            .and_then(|size| at.checked_add(8)?.checked_add(size))
            .filter(|next| *next <= end)
            .ok_or_else(corrupt)?;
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
        for (path, mode) in [
            ("a", 0o100_644),
            ("dir/run.sh", 0o100_755),
            ("seven77", 0o120_000),
        ] {
            entries.insert(
                path.as_bytes().to_vec(),
                Tracked {
                    mode,
                    id,
                    size: 7,
                    skip_worktree: false,
                },
            );
        }
        let bytes = write(&entries).unwrap();
        assert_eq!((bytes.len() - 12 - 20) % 8, 0);
        assert_eq!(read(&bytes).unwrap(), entries);
    }

    /// Optional extensions are skipped; one git requires its readers to understand is refused
    /// by name, and one that runs into the checksum is corrupt.
    #[test]
    fn extensions_are_skipped_or_refused() {
        let mut entries = Entries::new();
        let id = ObjectId::from_hex(b"e69de29bb2d1d6434b8b29ae775ad8c2e48c5391").unwrap();
        entries.insert(
            b"a".to_vec(),
            Tracked {
                mode: 0o100_644,
                id,
                size: 0,
                skip_worktree: false,
            },
        );
        let plain = write(&entries).unwrap();
        let with = |signature: &[u8], size: u32, data: &[u8]| {
            let mut bytes = plain[..plain.len() - 20].to_vec();
            bytes.extend_from_slice(signature);
            bytes.extend_from_slice(&size.to_be_bytes());
            bytes.extend_from_slice(data);
            bytes.extend_from_slice(&[0; 20]);
            bytes
        };
        assert_eq!(read(&with(b"TREE", 3, b"abc")).unwrap(), entries);
        let error = read(&with(b"link", 3, b"abc")).unwrap_err();
        assert_eq!(error.status(), 128);
        assert!(error.to_string().contains("link"), "{error}");
        let error = read(&with(b"TREE", 4, b"abc")).unwrap_err();
        assert!(error.to_string().contains("index file corrupt"), "{error}");
    }
}
