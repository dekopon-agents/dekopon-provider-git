use std::collections::HashMap;

use gix_hash::{Kind as HashKind, ObjectId};
use gix_object::Kind;

use crate::error::GitError;

/// The largest object a fetch indexes or a checkout writes: the workspace's default
/// `perPool.maxFileBytes`.
pub const FETCH_OBJECT_CAP: u64 = 100 * 1024 * 1024;
const MAX_DELTA_DEPTH: usize = 10_000;

pub(crate) struct Indexed {
    pub(crate) idx: Vec<u8>,
    pub(crate) checksum: ObjectId,
    pub(crate) objects: Vec<ObjectId>,
    /// Objects the server sent, before any thin-pack base was appended.
    pub(crate) received: u32,
}

enum Base {
    None(Kind),
    Offset(u64),
    Id(ObjectId),
}

struct Entry {
    offset: u64,
    data_at: usize,
    size: u64,
    base: Base,
    crc32: u32,
    /// A whole object's id is known once it is parsed, a delta's once its base is resolved.
    id: Option<ObjectId>,
}

fn corrupt(what: impl std::fmt::Display) -> GitError {
    GitError::fatal(format!("index-pack: {what}"))
}

/// SHA-1 of `bytes`. gix's hasher detects collision attacks and refuses the input.
pub(crate) fn sha1(bytes: &[u8]) -> Result<ObjectId, GitError> {
    let mut hasher = gix_hash::hasher(HashKind::Sha1);
    hasher.update(bytes);
    hasher
        .try_finalize()
        .map_err(|error| corrupt(error.to_string()))
}

fn object_hash(kind: Kind, data: &[u8]) -> Result<ObjectId, GitError> {
    gix_object::compute_hash(HashKind::Sha1, kind, data).map_err(|error| corrupt(error.to_string()))
}

/// The big-endian `u32` at `at`; callers have checked the length.
pub(crate) fn be_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// The object id in `bytes`, which must be exactly 20 bytes.
pub(crate) fn object_id(bytes: &[u8]) -> Result<ObjectId, GitError> {
    ObjectId::try_from(bytes).map_err(|error| corrupt(error.to_string()))
}

/// A delta base the pack names but does not carry, from the repository the pack goes into.
pub(crate) type External<'a> =
    dyn FnMut(&ObjectId) -> Result<Option<(Kind, Vec<u8>)>, GitError> + 'a;

/// Indexes a pack as `git index-pack --fix-thin` does: delta bases the pack names but does not
/// carry are taken from the repository and appended whole, the header count and trailer are
/// rewritten, and the version-2 `.idx` is returned, byte for byte what `git index-pack` writes
/// for the completed pack.
pub(crate) fn index(
    mut pack: Vec<u8>,
    external: &mut External<'_>,
) -> Result<(Vec<u8>, Indexed), GitError> {
    if pack.len() < 32 || &pack[..4] != b"PACK" {
        return Err(corrupt("the response is not a pack"));
    }
    let version = be_u32(&pack, 4);
    if version != 2 && version != 3 {
        return Err(corrupt(format!("pack version {version} is not supported")));
    }
    let count = be_u32(&pack, 8);
    let data_end = pack.len() - 20;
    // Keep the sender's trailer unless completing a thin pack changes the bytes.
    let mut checksum = object_id(&pack[data_end..])?;
    let mut entries: Vec<Entry> = Vec::with_capacity(count as usize);
    let mut at = 12_usize;
    for _ in 0..count {
        let (entry, end) = parse_entry(&pack[..data_end], at)?;
        entries.push(entry);
        at = end;
    }
    if at != data_end {
        return Err(corrupt("pack has junk at the end"));
    }
    pack.truncate(data_end);
    let mut graph = Graph::new(&entries)?;
    let roots: Vec<usize> = (0..entries.len())
        .filter(|&index| matches!(entries[index].base, Base::None(_)))
        .collect();
    let mut resolved = graph.resolve(&pack, &mut entries, roots)?;
    let mut missing: Vec<ObjectId> = graph.by_id.keys().copied().collect();
    missing.sort();
    let mut appended = false;
    for id in missing {
        let Some((kind, data)) = external(&id)? else {
            continue;
        };
        if !graph.by_id.contains_key(&id) {
            continue;
        }
        let offset = pack.len();
        let mut bytes = entry_header(kind, data.len() as u64);
        let mut deflate =
            gix_zlib::stream::deflate::Write::new(Vec::new(), gix_zlib::Compression::BEST_SPEED);
        std::io::Write::write_all(&mut deflate, &data)
            .map_err(|error| corrupt(error.to_string()))?;
        std::io::Write::flush(&mut deflate).map_err(|error| corrupt(error.to_string()))?;
        bytes.extend_from_slice(&deflate.into_inner());
        pack.extend_from_slice(&bytes);
        entries.push(Entry {
            offset: offset as u64,
            data_at: offset + entry_header(kind, data.len() as u64).len(),
            size: data.len() as u64,
            base: Base::None(kind),
            crc32: crc32fast::hash(&bytes),
            id: None,
        });
        let root = entries.len() - 1;
        resolved += graph.resolve(&pack, &mut entries, vec![root])?;
        appended = true;
    }
    if resolved != entries.len() {
        return Err(corrupt(format!(
            "pack has {} unresolved deltas",
            entries.len() - resolved
        )));
    }
    if appended {
        let count = u32::try_from(entries.len()).map_err(|_| corrupt("too many objects"))?;
        pack[8..12].copy_from_slice(&count.to_be_bytes());
        checksum = sha1(&pack)?;
    }
    pack.extend_from_slice(checksum.as_bytes());
    let mut sorted = Vec::with_capacity(entries.len());
    for entry in &entries {
        let id = entry
            .id
            .ok_or_else(|| corrupt("pack has an unresolved delta"))?;
        sorted.push((id, entry.crc32, entry.offset));
    }
    sorted.sort_by_key(|entry| entry.0);
    if sorted.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(corrupt("pack has a duplicate object"));
    }
    let mut idx = Vec::with_capacity(8 + 1024 + sorted.len() * 28 + 40);
    idx.extend_from_slice(b"\xfftOc");
    idx.extend_from_slice(&2_u32.to_be_bytes());
    let mut fan = [0_u32; 256];
    for (id, _, _) in &sorted {
        fan[usize::from(id.as_bytes()[0])] += 1;
    }
    let mut total = 0_u32;
    for slot in fan {
        total += slot;
        idx.extend_from_slice(&total.to_be_bytes());
    }
    for (id, _, _) in &sorted {
        idx.extend_from_slice(id.as_bytes());
    }
    for (_, crc, _) in &sorted {
        idx.extend_from_slice(&crc.to_be_bytes());
    }
    let mut large = Vec::new();
    for (_, _, offset) in &sorted {
        if let Ok(small) = u32::try_from(*offset)
            && small < 0x8000_0000
        {
            idx.extend_from_slice(&small.to_be_bytes());
        } else {
            let slot = u32::try_from(large.len())
                .ok()
                .filter(|slot| *slot < 0x8000_0000)
                .ok_or_else(|| corrupt("too many large offsets"))?
                | 0x8000_0000;
            idx.extend_from_slice(&slot.to_be_bytes());
            large.push(*offset);
        }
    }
    for offset in large {
        idx.extend_from_slice(&offset.to_be_bytes());
    }
    idx.extend_from_slice(checksum.as_bytes());
    let own = sha1(&idx)?;
    idx.extend_from_slice(own.as_bytes());
    Ok((
        pack,
        Indexed {
            idx,
            checksum,
            objects: sorted.into_iter().map(|(id, _, _)| id).collect(),
            received: count,
        },
    ))
}

fn entry_header(kind: Kind, size: u64) -> Vec<u8> {
    let code: u8 = match kind {
        Kind::Commit => 1,
        Kind::Tree => 2,
        Kind::Blob => 3,
        Kind::Tag => 4,
    };
    let mut out = Vec::new();
    let mut byte = (code << 4) | (size & 0x0f) as u8;
    let mut rest = size >> 4;
    while rest != 0 {
        out.push(byte | 0x80);
        byte = (rest & 0x7f) as u8;
        rest >>= 7;
    }
    out.push(byte);
    out
}

fn parse_entry(pack: &[u8], offset: usize) -> Result<(Entry, usize), GitError> {
    let mut at = offset;
    let mut byte = *pack.get(at).ok_or_else(|| corrupt("pack is truncated"))?;
    at += 1;
    let kind = (byte >> 4) & 7;
    let mut size = u64::from(byte & 0x0f);
    let mut shift = 4;
    while byte & 0x80 != 0 {
        byte = *pack.get(at).ok_or_else(|| corrupt("pack is truncated"))?;
        at += 1;
        if shift > 57 {
            return Err(corrupt("an entry size overflows"));
        }
        size |= u64::from(byte & 0x7f) << shift;
        shift += 7;
    }
    let base = match kind {
        1 => Base::None(Kind::Commit),
        2 => Base::None(Kind::Tree),
        3 => Base::None(Kind::Blob),
        4 => Base::None(Kind::Tag),
        6 => {
            let mut byte = *pack.get(at).ok_or_else(|| corrupt("pack is truncated"))?;
            at += 1;
            let mut distance = u64::from(byte & 0x7f);
            while byte & 0x80 != 0 {
                byte = *pack.get(at).ok_or_else(|| corrupt("pack is truncated"))?;
                at += 1;
                distance = distance
                    .checked_add(1)
                    .and_then(|d| d.checked_mul(128))
                    .ok_or_else(|| corrupt("a delta offset overflows"))?
                    | u64::from(byte & 0x7f);
            }
            let base = (offset as u64)
                .checked_sub(distance)
                .filter(|base| *base >= 12 && distance > 0)
                .ok_or_else(|| corrupt("delta base offset is out of bound"))?;
            Base::Offset(base)
        }
        7 => {
            let id = pack
                .get(at..at + 20)
                .ok_or_else(|| corrupt("pack is truncated"))?;
            at += 20;
            Base::Id(object_id(id)?)
        }
        other => return Err(corrupt(format!("unknown object type {other}"))),
    };
    if size > FETCH_OBJECT_CAP {
        return Err(GitError::limit(format!(
            "a pack entry of {size} bytes is over the {FETCH_OBJECT_CAP}-byte object limit"
        )));
    }
    let data_at = at;
    let (data, consumed) = inflate(&pack[at..], size)?;
    at += consumed;
    let id = match base {
        Base::None(kind) => Some(object_hash(kind, &data)?),
        Base::Offset(_) | Base::Id(_) => None,
    };
    Ok((
        Entry {
            offset: offset as u64,
            data_at,
            size,
            base,
            crc32: crc32fast::hash(&pack[offset..at]),
            id,
        },
        at,
    ))
}

/// Which entries are deltas against which, by offset and by object id.
struct Graph {
    by_offset: HashMap<usize, Vec<usize>>,
    by_id: HashMap<ObjectId, Vec<usize>>,
}

impl Graph {
    fn new(entries: &[Entry]) -> Result<Self, GitError> {
        let at_offset: HashMap<u64, usize> = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.offset, index))
            .collect();
        let mut graph = Self {
            by_offset: HashMap::new(),
            by_id: HashMap::new(),
        };
        for (index, entry) in entries.iter().enumerate() {
            match &entry.base {
                Base::None(_) => {}
                Base::Offset(base) => graph
                    .by_offset
                    .entry(
                        *at_offset
                            .get(base)
                            .ok_or_else(|| corrupt("delta base offset is not an entry"))?,
                    )
                    .or_default()
                    .push(index),
                Base::Id(id) => graph.by_id.entry(*id).or_default().push(index),
            }
        }
        Ok(graph)
    }

    /// Hashes every delta below the roots, applying each delta to its base, so a base is inflated
    /// once per subtree. A root that already has its id is inflated only when a delta is built on
    /// it. Returns how many entries it resolved.
    fn resolve(
        &mut self,
        pack: &[u8],
        entries: &mut [Entry],
        roots: Vec<usize>,
    ) -> Result<usize, GitError> {
        let mut resolved = 0;
        for root in roots {
            let Base::None(kind) = entries[root].base else {
                return Err(corrupt("a delta was taken for a whole object"));
            };
            if let Some(id) = entries[root].id
                && !self.by_offset.contains_key(&root)
                && !self.by_id.contains_key(&id)
            {
                resolved += 1;
                continue;
            }
            let data = inflate(&pack[entries[root].data_at..], entries[root].size)?.0;
            let mut stack = vec![(root, kind, data, 0_usize)];
            while let Some((index, kind, data, depth)) = stack.pop() {
                let id = match entries[index].id {
                    Some(id) => id,
                    None => object_hash(kind, &data)?,
                };
                entries[index].id = Some(id);
                resolved += 1;
                if depth > MAX_DELTA_DEPTH {
                    return Err(corrupt("delta chain too long"));
                }
                let children: Vec<usize> = self
                    .by_offset
                    .remove(&index)
                    .into_iter()
                    .flatten()
                    .chain(self.by_id.remove(&id).into_iter().flatten())
                    .collect();
                for child in children {
                    let delta = inflate(&pack[entries[child].data_at..], entries[child].size)?.0;
                    let result = apply_delta(&data, &delta)?;
                    stack.push((child, kind, result, depth + 1));
                }
            }
        }
        Ok(resolved)
    }
}

/// Inflates exactly `size` bytes and returns them with the compressed length consumed.
fn inflate(input: &[u8], size: u64) -> Result<(Vec<u8>, usize), GitError> {
    let len = usize::try_from(size).map_err(|_| corrupt("an entry is too large"))?;
    let mut out = vec![0_u8; len + 1];
    let (status, consumed, written) = gix_zlib::Inflate::default()
        .once(input, &mut out)
        .map_err(|error| corrupt(format!("inflate returned {error}")))?;
    if written != len || !matches!(status, gix_zlib::Status::StreamEnd) {
        return Err(corrupt(
            "inflate returned a different size than the entry header",
        ));
    }
    out.truncate(len);
    Ok((out, consumed))
}

pub(crate) fn apply_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, GitError> {
    crate::odb::apply_delta_capped(base, delta, FETCH_OBJECT_CAP)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use gix_hash::ObjectId;
    use gix_object::Kind;

    use super::{Base, Entry, Graph, entry_header, index, object_hash, parse_entry, sha1};

    fn deflated(data: &[u8]) -> Vec<u8> {
        let mut deflate =
            gix_zlib::stream::deflate::Write::new(Vec::new(), gix_zlib::Compression::DEFAULT);
        deflate.write_all(data).unwrap();
        deflate.flush().unwrap();
        deflate.into_inner()
    }

    /// A delta that ignores what is in its base and inserts `result`; both under 128 bytes.
    fn delta(base: &[u8], result: &[u8]) -> Vec<u8> {
        let lengths =
            [base.len(), result.len(), result.len()].map(|len| u8::try_from(len).unwrap());
        assert!(lengths.iter().all(|len| *len < 128));
        [&lengths[..], result].concat()
    }

    /// The entry header of a delta: its type, its size, and what names its base.
    fn delta_header(code: u8, size: usize, base: &[u8]) -> Vec<u8> {
        assert!(size < 16);
        let mut out = vec![(code << 4) | u8::try_from(size).unwrap()];
        out.extend_from_slice(base);
        out
    }

    /// Six objects: a blob nothing is built on, a delta naming `named` by id ahead of it, `named`,
    /// `base`, a delta on `base` by offset, and a delta on that delta.
    fn pack() -> (Vec<u8>, Vec<(Kind, &'static [u8])>) {
        let objects: Vec<(Kind, &[u8])> = vec![
            (Kind::Blob, b"alone"),
            (Kind::Blob, b"by id"),
            (Kind::Blob, b"named"),
            (Kind::Blob, b"base"),
            (Kind::Blob, b"by offset"),
            (Kind::Blob, b"chained"),
        ];
        let whole = |at: usize| {
            let (kind, data) = objects[at];
            [entry_header(kind, data.len() as u64), deflated(data)].concat()
        };
        let named = object_hash(Kind::Blob, b"named").unwrap();
        let mut pack = [&b"PACK"[..], &2_u32.to_be_bytes(), &6_u32.to_be_bytes()].concat();
        pack.extend(whole(0));
        let by_id = delta(b"named", b"by id");
        pack.extend(delta_header(7, by_id.len(), named.as_bytes()));
        pack.extend(deflated(&by_id));
        pack.extend(whole(2));
        let mut base_at = pack.len();
        pack.extend(whole(3));
        for (base, result) in [
            (&b"base"[..], &b"by offset"[..]),
            (b"by offset", b"chained"),
        ] {
            let at = pack.len();
            let delta = delta(base, result);
            let distance = u8::try_from(at - base_at).unwrap();
            assert!(distance < 128);
            pack.extend(delta_header(6, delta.len(), &[distance]));
            pack.extend(deflated(&delta));
            base_at = at;
        }
        (pack, objects)
    }

    fn parsed(pack: &[u8]) -> Vec<Entry> {
        let mut entries = Vec::new();
        let mut at = 12;
        while at < pack.len() {
            let (entry, end) = parse_entry(pack, at).unwrap();
            entries.push(entry);
            at = end;
        }
        entries
    }

    fn resolved(pack: &[u8], entries: &mut [Entry]) -> Result<usize, crate::error::GitError> {
        let roots = (0..entries.len())
            .filter(|&at| matches!(entries[at].base, Base::None(_)))
            .collect();
        Graph::new(entries)?.resolve(pack, entries, roots)
    }

    /// Overwriting an object's compressed bytes once the pack is parsed shows who reads them again.
    #[test]
    fn a_whole_object_is_inflated_again_only_under_a_delta() {
        let (pack, objects) = pack();
        let ids: Vec<ObjectId> = objects
            .iter()
            .map(|(kind, data)| object_hash(*kind, data).unwrap())
            .collect();
        let whole = [0, 2, 3];
        for (at, entry) in parsed(&pack).iter().enumerate() {
            assert_eq!(entry.id, whole.contains(&at).then(|| ids[at]), "{at}");
        }
        for at in whole {
            let mut entries = parsed(&pack);
            let mut spoiled = pack.clone();
            let end = usize::try_from(entries[at + 1].offset).unwrap();
            spoiled[entries[at].data_at..end].fill(0xff);
            let count = resolved(&spoiled, &mut entries);
            if at == 0 {
                assert_eq!(count.unwrap(), objects.len());
                let found: Vec<_> = entries.iter().map(|entry| entry.id.unwrap()).collect();
                assert_eq!(found, ids);
            } else {
                assert!(count.is_err(), "{at} is the base of a delta");
            }
        }
    }

    #[test]
    fn an_oversized_pack_entry_is_refused_before_inflation() {
        let cap = super::FETCH_OBJECT_CAP;
        let header = entry_header(Kind::Blob, cap + 1);
        let Err(error) = parse_entry(&header, 0) else {
            panic!("accepted an oversized blob");
        };
        assert_eq!(error.status(), 128);
        assert_eq!(
            error.to_string(),
            format!(
                "fatal: a pack entry of {} bytes is over the {cap}-byte object limit",
                cap + 1
            )
        );
    }

    #[test]
    fn a_pack_that_needs_no_base_keeps_its_bytes_and_a_thin_one_gets_a_new_trailer() {
        let (body, objects) = pack();
        // An unchanged pack keeps even a trailer that differs from the hash of its bytes.
        let sent = [&body[..], &[42; 20]].concat();
        let (kept, indexed) = index(sent.clone(), &mut |_| Ok(None)).unwrap();
        assert_eq!(kept, sent);
        assert_eq!(indexed.checksum.as_bytes(), &[42; 20]);
        assert_eq!(indexed.objects.len(), objects.len());

        // The same delta by id, without the object it names.
        let thin_delta = delta(b"named", b"by id");
        let named = object_hash(Kind::Blob, b"named").unwrap();
        let mut thin = [&b"PACK"[..], &2_u32.to_be_bytes(), &1_u32.to_be_bytes()].concat();
        thin.extend(delta_header(7, thin_delta.len(), named.as_bytes()));
        thin.extend(deflated(&thin_delta));
        let base_at = thin.len();
        let trailer = sha1(&thin).unwrap();
        thin.extend_from_slice(trailer.as_bytes());
        let (completed, indexed) = index(thin, &mut |id| {
            Ok((*id == named).then(|| (Kind::Blob, b"named".to_vec())))
        })
        .unwrap();
        let data_end = completed.len() - 20;
        // After the one-byte blob header, zlib FLEVEL 0 signals fastest compression.
        assert_eq!(completed[base_at + 2] >> 6, 0);
        assert_eq!(indexed.received, 1);
        assert_eq!(indexed.objects.len(), 2);
        assert_eq!(indexed.checksum, sha1(&completed[..data_end]).unwrap());
        assert_eq!(completed[data_end..], *indexed.checksum.as_bytes());
        assert_ne!(indexed.checksum, trailer);
    }
}
