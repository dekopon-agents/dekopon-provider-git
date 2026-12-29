use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use gix_hash::{Kind as HashKind, ObjectId, oid};
use gix_object::Kind;
use gix_pack::data::entry::Header;

use crate::error::GitError;
use crate::pool::{Io, Pool};

pub const OBJECT_CAP: u64 = 8 * 1024 * 1024;
// Read-ahead grows only on sequential reads to avoid extra work on scattered blobs.
const AHEAD_MIN: u64 = 4 * 1024;
const AHEAD_MAX: u64 = 64 * 1024;
const CACHE_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const CACHE_OBJECT_BYTES: usize = 1024 * 1024;
const MAX_CHAIN: usize = 10_000;
const MAX_REF_DEPTH: u32 = 5;
const MAX_BASE_DEPTH: u32 = 64;

#[derive(Clone)]
pub(crate) struct Object {
    pub(crate) kind: Kind,
    pub(crate) data: Rc<Vec<u8>>,
}

struct Pack<F> {
    rel: String,
    index: gix_pack::index::File<Vec<u8>>,
    file: F,
    data_end: u64,
    offsets: Vec<u64>,
    windows: Vec<(u64, Vec<u8>)>,
    last: (u64, u64),
    ahead: u64,
}

const WINDOWS: usize = 4;

#[derive(Clone)]
pub(crate) struct Commit {
    pub(crate) tree: ObjectId,
    pub(crate) parents: Vec<ObjectId>,
    /// The commit has parents, but the repository is shallow here and does not hold them.
    pub(crate) cut: bool,
    pub(crate) time: i64,
    pub(crate) raw: Rc<Vec<u8>>,
}

pub(crate) struct Odb<'a, P: Pool> {
    pub(crate) io: Io<'a, P>,
    head: Vec<u8>,
    packs: Option<Vec<Pack<P::File>>>,
    packed_refs: Option<BTreeMap<String, ObjectId>>,
    shallow: Option<HashSet<ObjectId>>,
    loose_dirs: Option<BTreeMap<String, Option<Vec<String>>>>,
    cache: HashMap<(usize, u64), Object>,
    cache_bytes: usize,
}

fn corrupt(what: impl std::fmt::Display) -> GitError {
    GitError::fatal(format!("corrupt repository: {what}"))
}

impl<'a, P: Pool> Odb<'a, P> {
    pub(crate) fn open_at(
        io: &Io<'a, P>,
        location: &crate::layout::Location,
        shown: &str,
    ) -> Result<Self, GitError> {
        let common = io.at(&location.common);
        if location.gitdir == location.common {
            return Self::open(common, shown);
        }
        let head = io.at(&location.gitdir).read_file("HEAD")?;
        Ok(Self::with_head(common, head.unwrap_or_default()))
    }

    pub(crate) fn open(io: Io<'a, P>, shown: &str) -> Result<Self, GitError> {
        let Some(head) = io.read_file("HEAD")? else {
            return Err(match io.stat("")? {
                None => GitError::fatal(format!(
                    "cannot change to '{shown}': No such file or directory"
                )),
                Some(stat) if !crate::pool::is_dir(&stat) => {
                    GitError::fatal(format!("cannot change to '{shown}': Not a directory"))
                }
                Some(_) => crate::layout::not_repository(&io, shown),
            });
        };
        Ok(Self {
            io,
            head,
            packs: None,
            packed_refs: None,
            shallow: None,
            loose_dirs: None,
            cache: HashMap::new(),
            cache_bytes: 0,
        })
    }

    /// A linked worktree's HEAD lives in its own git directory; everything else is common.
    pub(crate) fn with_head(io: Io<'a, P>, head: Vec<u8>) -> Self {
        Self {
            io,
            head,
            packs: None,
            packed_refs: None,
            shallow: None,
            loose_dirs: None,
            cache: HashMap::new(),
            cache_bytes: 0,
        }
    }

    fn packed(&mut self, id: &oid) -> Result<Option<(usize, u64)>, GitError> {
        self.packs()?;
        let found = self.packs.as_ref().and_then(|packs| {
            packs.iter().enumerate().find_map(|(at, pack)| {
                pack.index
                    .lookup(id)
                    .map(|index| (at, pack.index.pack_offset_at_index(index)))
            })
        });
        Ok(found)
    }

    /// Check the indexes without reading each blob in a filtered tree.
    pub(crate) fn contains(&mut self, id: &oid) -> Result<bool, GitError> {
        Ok(self.packed(id)?.is_some() || self.loose(id)?.is_some())
    }

    /// An object's kind and size, read from its pack entry header (and a delta's own header)
    /// without inflating the object.
    pub(crate) fn header(&mut self, id: &oid) -> Result<Option<u64>, GitError> {
        let found = self.packed(id)?;
        let Some((pack, offset)) = found else {
            return Ok(self.loose(id)?.map(|object| object.data.len() as u64));
        };
        let (entry, data) = self.entry(pack, offset)?;
        match entry.header {
            Header::OfsDelta { .. } | Header::RefDelta { .. } => {
                let mut head = [0_u8; 32];
                let (_, _, written) = gix_zlib::Inflate::default()
                    .prefix(&data, &mut head)
                    .map_err(|error| corrupt(format_args!("zlib: {error}")))?;
                let mut at = 0;
                let head = &head[..written];
                delta_size(head, &mut at)?;
                delta_size(head, &mut at).map(Some)
            }
            _ => Ok(Some(entry.decompressed_size)),
        }
    }

    pub(crate) fn shallow_ids(&mut self) -> Result<Vec<ObjectId>, GitError> {
        let mut ids: Vec<ObjectId> = self.shallow()?.iter().copied().collect();
        ids.sort();
        Ok(ids)
    }

    /// The branch `HEAD` is on, by its full name; `None` when it is detached.
    pub(crate) fn head_branch(&self) -> Option<String> {
        let head = String::from_utf8_lossy(&self.head);
        let name = head.strip_prefix("ref:")?.trim();
        name.starts_with("refs/heads/").then(|| name.to_owned())
    }

    /// Every ref, loose over packed, by name.
    pub(crate) fn refs(&mut self) -> Result<BTreeMap<String, ObjectId>, GitError> {
        let mut refs = self.packed_refs()?.clone();
        let mut dirs = vec!["refs".to_owned()];
        while let Some(dir) = dirs.pop() {
            for entry in self.io.list(&dir)?.unwrap_or_default() {
                let name = format!("{dir}/{}", entry.name);
                if crate::pool::is_dir(&entry.stat) {
                    dirs.push(name);
                } else if refname_ok(&name)
                    && let Some(id) = self.read_ref(&name, 0)?
                {
                    refs.insert(name, id);
                }
            }
        }
        Ok(refs)
    }

    fn packs(&mut self) -> Result<(), GitError> {
        if self.packs.is_some() {
            return Ok(());
        }
        if let Some(alternates) = self.io.read_file("objects/info/alternates")? {
            let text = String::from_utf8_lossy(&alternates);
            if let Some(line) = text
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with('#'))
            {
                let escapes = line.starts_with('/') || line.split('/').any(|part| part == "..");
                return Err(GitError::fatal(if escapes {
                    format!("alternate object store '{line}' is outside the repository; refusing")
                } else {
                    format!(
                        "alternate object store '{line}' is not read by this provider; refusing"
                    )
                }));
            }
        }
        let entries = self.io.list("objects/pack")?.unwrap_or_default();
        let files: HashSet<&str> = entries
            .iter()
            .filter(|entry| !crate::pool::is_dir(&entry.stat))
            .map(|entry| entry.name.as_str())
            .collect();
        let mut stems: Vec<&str> = files
            .iter()
            .filter_map(|name| name.strip_suffix(".idx"))
            .filter(|stem| files.contains(format!("{stem}.pack").as_str()))
            .collect();
        stems.sort_unstable();
        let mut packs = Vec::with_capacity(stems.len());
        for stem in stems {
            let idx_rel = format!("objects/pack/{stem}.idx");
            let Some(idx) = self.io.open(&idx_rel)? else {
                continue;
            };
            let bytes = self.io.read(&idx.file, &idx_rel, 0, idx.size)?;
            let index =
                gix_pack::index::File::from_data(bytes, idx_rel.clone().into(), HashKind::Sha1)
                    .map_err(|error| corrupt(format_args!("{idx_rel}: {error}")))?;
            let rel = format!("objects/pack/{stem}.pack");
            let Some(pack) = self.io.open(&rel)? else {
                continue;
            };
            if pack.size < 32 {
                return Err(corrupt(format_args!("{rel} is truncated")));
            }
            packs.push(Pack {
                offsets: index.sorted_offsets(),
                index,
                file: pack.file,
                data_end: pack.size - 20,
                rel,
                windows: Vec::new(),
                last: (0, 0),
                ahead: 0,
            });
        }
        self.packs = Some(packs);
        Ok(())
    }

    pub(crate) fn find(&mut self, id: &oid) -> Result<Option<Object>, GitError> {
        self.find_at(id, 0)
    }

    fn find_at(&mut self, id: &oid, depth: u32) -> Result<Option<Object>, GitError> {
        let found = self.packed(id)?;
        match found {
            Some((pack, offset)) => self.decode(pack, offset, depth).map(Some),
            None => self.loose(id),
        }
    }

    pub(crate) fn object(&mut self, id: &oid) -> Result<Object, GitError> {
        self.find(id)?
            .ok_or_else(|| GitError::fatal(format!("bad object {id}")))
    }

    fn entry(
        &mut self,
        pack: usize,
        at: u64,
    ) -> Result<(gix_pack::data::Entry, Vec<u8>), GitError> {
        let Odb { io, packs, .. } = self;
        let pack = packs
            .as_mut()
            .and_then(|packs| packs.get_mut(pack))
            .ok_or_else(|| corrupt(format_args!("missing pack {pack} for entry at {at}")))?;
        let next = pack.offsets.partition_point(|&offset| offset <= at);
        let end = pack.offsets.get(next).copied().unwrap_or(pack.data_end);
        if at < 12 || end <= at || end > pack.data_end {
            return Err(corrupt(format_args!("{}: no entry at {at}", pack.rel)));
        }
        let len = end - at;
        let hit = pack
            .windows
            .iter()
            .position(|(start, window)| at >= *start && at + len <= *start + window.len() as u64);
        let at_window = if let Some(hit) = hit {
            let window = pack.windows.remove(hit);
            pack.windows.push(window);
            pack.windows.len() - 1
        } else {
            let (last_start, last_end) = pack.last;
            pack.ahead = if at >= last_start && at <= last_end + AHEAD_MIN {
                (pack.ahead * 2).clamp(AHEAD_MIN, AHEAD_MAX)
            } else {
                0
            };
            let want = (len + pack.ahead).min(pack.data_end - at);
            let window = io.read(&pack.file, &pack.rel, at, want)?;
            pack.last = (at, at + want);
            if pack.windows.len() == WINDOWS {
                pack.windows.remove(0);
            }
            pack.windows.push((at, window));
            pack.windows.len() - 1
        };
        let (start, window) = &pack.windows[at_window];
        let from = usize::try_from(at - start).unwrap_or(usize::MAX);
        let bytes = &window[from..from + usize::try_from(len).unwrap_or(usize::MAX)];
        let entry = gix_pack::data::Entry::from_bytes(bytes, at, HashKind::Sha1)
            .map_err(|error| corrupt(format_args!("{} at {at}: {error}", pack.rel)))?;
        let data = bytes[entry.header_size()..].to_vec();
        Ok((entry, data))
    }

    fn decode(&mut self, pack: usize, offset: u64, depth: u32) -> Result<Object, GitError> {
        let mut chain: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut at = offset;
        let mut object = loop {
            if let Some(hit) = self.cache.get(&(pack, at)) {
                break hit.clone();
            }
            let (entry, data) = self.entry(pack, at)?;
            match entry.header {
                Header::OfsDelta { base_distance } => {
                    chain.push((
                        at,
                        inflate(&data, entry.decompressed_size, self.io.object_cap)?,
                    ));
                    at = entry
                        .checked_base_pack_offset(base_distance)
                        .ok_or_else(|| {
                            corrupt(format_args!("delta base before the pack at {at}"))
                        })?;
                }
                Header::RefDelta { base_id } => {
                    chain.push((
                        at,
                        inflate(&data, entry.decompressed_size, self.io.object_cap)?,
                    ));
                    if depth >= MAX_BASE_DEPTH {
                        return Err(corrupt("delta bases nest too deeply"));
                    }
                    break self.find_at(&base_id, depth + 1)?.ok_or_else(|| {
                        GitError::fatal(format!("delta base {base_id} is missing"))
                    })?;
                }
                header => {
                    let kind = header
                        .as_kind()
                        .ok_or_else(|| corrupt(format_args!("entry at {at}")))?;
                    let object = Object {
                        kind,
                        data: Rc::new(inflate(&data, entry.decompressed_size, self.io.object_cap)?),
                    };
                    self.remember(pack, at, &object);
                    break object;
                }
            }
            if chain.len() > MAX_CHAIN {
                return Err(corrupt("delta chain too long"));
            }
        };
        for (at, delta) in chain.into_iter().rev() {
            object = Object {
                kind: object.kind,
                data: Rc::new(apply_delta_capped(
                    &object.data,
                    &delta,
                    self.io.object_cap,
                )?),
            };
            self.remember(pack, at, &object);
        }
        Ok(object)
    }

    fn remember(&mut self, pack: usize, at: u64, object: &Object) {
        let size = object.data.len();
        if size > CACHE_OBJECT_BYTES {
            return;
        }
        if self.cache_bytes + size > CACHE_BYTES {
            self.cache.clear();
            self.cache_bytes = 0;
        }
        self.cache_bytes += size;
        self.cache.insert((pack, at), object.clone());
    }

    fn loose(&mut self, id: &oid) -> Result<Option<Object>, GitError> {
        let hex = id.to_hex().to_string();
        if !self
            .loose_names(&hex[..2])?
            .iter()
            .any(|name| name == &hex[2..])
        {
            return Ok(None);
        }
        let rel = format!("objects/{}/{}", &hex[..2], &hex[2..]);
        let Some(bytes) = self.io.read_file(&rel)? else {
            return Ok(None);
        };
        let mut head = [0_u8; 64];
        let (_, _, written) = gix_zlib::Inflate::default()
            .prefix(&bytes, &mut head)
            .map_err(|error| corrupt(format_args!("{rel}: {error}")))?;
        let (kind, size, header) = gix_object::decode::loose_header(&head[..written])
            .map_err(|error| corrupt(format_args!("{rel}: {error}")))?;
        let whole = inflate(
            &bytes,
            header as u64 + size,
            self.io.object_cap + header as u64,
        )?;
        Ok(Some(Object {
            kind,
            data: Rc::new(whole[header..].to_vec()),
        }))
    }

    fn loose_names(&mut self, fan: &str) -> Result<&[String], GitError> {
        let dirs = match &mut self.loose_dirs {
            Some(dirs) => dirs,
            slot @ None => {
                let dirs = self
                    .io
                    .list("objects")?
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|entry| crate::pool::is_dir(&entry.stat) && entry.name.len() == 2)
                    .map(|entry| (entry.name, None))
                    .collect();
                slot.insert(dirs)
            }
        };
        let Some(names) = dirs.get_mut(fan) else {
            return Ok(&[]);
        };
        if let Some(listed) = names {
            return Ok(listed);
        }
        let listed = self
            .io
            .list(&format!("objects/{fan}"))?
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| !crate::pool::is_dir(&entry.stat) && entry.name.len() == 38)
            .map(|entry| entry.name)
            .collect();
        Ok(names.insert(listed))
    }

    pub(crate) fn default_abbrev(&mut self) -> Result<usize, GitError> {
        self.packs()?;
        let count: u64 = self
            .packs
            .iter()
            .flatten()
            .map(|pack| u64::from(pack.index.num_objects()))
            .sum();
        let msb = if count == 0 {
            0
        } else {
            64 - count.leading_zeros() as usize - 1
        };
        Ok((msb + 1).div_ceil(2).max(7))
    }

    pub(crate) fn abbrev(&mut self, id: &oid, len: usize) -> Result<String, GitError> {
        let hex = id.to_hex().to_string();
        if len >= hex.len() || len == 0 {
            return Ok(hex);
        }
        self.packs()?;
        let bytes = hex.as_bytes();
        let shared = |other: &[u8], from: usize| {
            let mut at = from;
            while at < bytes.len() && bytes[at] == other[at] {
                at += 1;
            }
            at
        };
        let mut cur = len;
        let extend = |cur: &mut usize, at: usize| {
            if at < 32 && at >= *cur {
                *cur = at + 1;
            }
        };
        for pack in self.packs.iter().flatten() {
            let count = pack.index.num_objects();
            let (mut low, mut high) = (0_u32, count);
            let mut found = false;
            while low < high {
                let mid = low + (high - low) / 2;
                match pack.index.oid_at_index(mid).cmp(id) {
                    std::cmp::Ordering::Less => low = mid + 1,
                    std::cmp::Ordering::Greater => high = mid,
                    std::cmp::Ordering::Equal => {
                        low = mid;
                        found = true;
                        break;
                    }
                }
            }
            let first = low;
            let mut neighbours = Vec::with_capacity(2);
            if !found && first < count {
                neighbours.push(first);
            } else if found && first + 1 < count {
                neighbours.push(first + 1);
            }
            if first > 0 {
                neighbours.push(first - 1);
            }
            for index in neighbours {
                let other = pack.index.oid_at_index(index).to_hex().to_string();
                extend(&mut cur, shared(other.as_bytes(), 0));
            }
        }
        let init = cur;
        let names = self.loose_names(&hex[..2])?.to_vec();
        for name in names {
            let other = format!("{}{name}", &hex[..2]);
            if other.as_bytes()[..init] == bytes[..init] {
                extend(&mut cur, shared(other.as_bytes(), init));
            }
        }
        Ok(hex[..cur.min(hex.len())].to_owned())
    }

    pub(crate) fn by_prefix(&mut self, hex: &str) -> Result<Option<ObjectId>, GitError> {
        let Ok(prefix) = gix_hash::Prefix::from_hex(hex) else {
            return Ok(None);
        };
        self.packs()?;
        let mut found: Option<ObjectId> = None;
        let mut ambiguous = false;
        for pack in self.packs.as_ref().into_iter().flatten() {
            match pack.index.lookup_prefix(prefix, None) {
                Some(Ok(index)) => {
                    let id = pack.index.oid_at_index(index).to_owned();
                    ambiguous |= found.is_some_and(|other| other != id);
                    found = Some(id);
                }
                Some(Err(())) => ambiguous = true,
                None => {}
            }
        }
        for name in self.loose_names(&hex[..2])?.to_vec() {
            if name.starts_with(&hex[2..])
                && let Ok(id) = ObjectId::from_hex(format!("{}{name}", &hex[..2]).as_bytes())
            {
                ambiguous |= found.is_some_and(|other| other != id);
                found = Some(id);
            }
        }
        Ok(if ambiguous { None } else { found })
    }

    fn packed_refs(&mut self) -> Result<&BTreeMap<String, ObjectId>, GitError> {
        if self.packed_refs.is_none() {
            let mut refs = BTreeMap::new();
            if let Some(bytes) = self.io.read_file("packed-refs")? {
                for line in String::from_utf8_lossy(&bytes).lines() {
                    if line.starts_with('#') || line.starts_with('^') {
                        continue;
                    }
                    if let Some((hex, name)) = line.split_once(' ')
                        && let Ok(id) = ObjectId::from_hex(hex.as_bytes())
                    {
                        refs.insert(name.to_owned(), id);
                    }
                }
            }
            self.packed_refs = Some(refs);
        }
        Ok(self.packed_refs.get_or_insert_default())
    }

    // Only names that pass refname_ok are opened, so a symbolic ref cannot leave the repository.
    pub(crate) fn read_ref(
        &mut self,
        name: &str,
        depth: u32,
    ) -> Result<Option<ObjectId>, GitError> {
        Ok(self
            .resolve_ref(Cow::Borrowed(name), depth)?
            .map(|(_, id)| id))
    }

    /// Keep the final name as well as the id for symbolic refs such as HEAD and origin/HEAD.
    fn resolve_ref<'n>(
        &mut self,
        name: Cow<'n, str>,
        depth: u32,
    ) -> Result<Option<(Cow<'n, str>, ObjectId)>, GitError> {
        if depth > MAX_REF_DEPTH || !refname_ok(&name) {
            return Ok(None);
        }
        let loose = if name == "HEAD" {
            Some(self.head.clone())
        } else {
            self.io.read_file(&name)?
        };
        if let Some(bytes) = loose {
            let text = String::from_utf8_lossy(&bytes);
            let text = text.trim_end();
            if let Some(target) = text.strip_prefix("ref:") {
                let target = target.trim();
                if !target.starts_with("refs/") {
                    return Ok(None);
                }
                return self.resolve_ref(Cow::Owned(target.to_owned()), depth + 1);
            }
            let hex = text.split_ascii_whitespace().next().unwrap_or_default();
            return Ok(ObjectId::from_hex(hex.as_bytes()).ok().map(|id| (name, id)));
        }
        if name.starts_with("refs/") {
            return Ok(self.packed_refs()?.get(name.as_ref()).map(|&id| (name, id)));
        }
        Ok(None)
    }

    fn ref_candidates(name: &str) -> impl Iterator<Item = String> {
        let name = if name == "@" { "HEAD" } else { name };
        let top_level = name.starts_with("refs/")
            || name
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte == b'_');
        [
            top_level.then(|| name.to_owned()),
            Some(format!("refs/{name}")),
            Some(format!("refs/tags/{name}")),
            Some(format!("refs/heads/{name}")),
            Some(format!("refs/remotes/{name}")),
            Some(format!("refs/remotes/{name}/HEAD")),
        ]
        .into_iter()
        .flatten()
    }

    pub(crate) fn dwim_ref(&mut self, name: &str) -> Result<Option<ObjectId>, GitError> {
        for candidate in Self::ref_candidates(name) {
            if let Some(id) = self.read_ref(&candidate, 0)? {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// Shorten a ref only as far as the name still identifies it unambiguously.
    pub(crate) fn abbrev_ref(
        &mut self,
        spec: &str,
        notice: &mut String,
    ) -> Result<Option<String>, GitError> {
        let mut found = None;
        for candidate in Self::ref_candidates(spec) {
            if let Some((name, _)) = self.resolve_ref(Cow::Owned(candidate), 0)? {
                if found.is_some() {
                    notice.push_str(&format!("warning: refname '{spec}' is ambiguous.\nerror: refname '{spec}' is ambiguous\n"));
                    return Ok(None);
                }
                found = Some(name);
            }
        }
        let Some(name) = found else {
            return Ok(None);
        };
        let Some(relative) = name.strip_prefix("refs/") else {
            return Ok(Some(name.into_owned()));
        };
        let short = relative
            .strip_prefix("heads/")
            .or_else(|| relative.strip_prefix("tags/"))
            .or_else(|| relative.strip_prefix("remotes/"))
            .unwrap_or(relative);
        if short == spec {
            return Ok(Some(short.to_owned()));
        }
        for candidate in Self::ref_candidates(short) {
            if candidate != name && self.read_ref(&candidate, 0)?.is_some() {
                return Ok(Some(relative.to_owned()));
            }
        }
        Ok(Some(short.to_owned()))
    }

    fn shallow(&mut self) -> Result<&HashSet<ObjectId>, GitError> {
        if self.shallow.is_none() {
            let mut grafts = HashSet::new();
            if let Some(bytes) = self.io.read_file("shallow")? {
                for line in String::from_utf8_lossy(&bytes).lines() {
                    if let Ok(id) = ObjectId::from_hex(line.trim().as_bytes()) {
                        grafts.insert(id);
                    }
                }
            }
            self.shallow = Some(grafts);
        }
        Ok(self.shallow.get_or_insert_default())
    }

    pub(crate) fn commit(&mut self, id: &oid) -> Result<Option<Commit>, GitError> {
        let Some(object) = self.find(id)? else {
            return Ok(None);
        };
        if object.kind != Kind::Commit {
            return Err(GitError::fatal(format!(
                "object {id} is a {}, not a commit",
                object.kind
            )));
        }
        let parsed = gix_object::CommitRef::from_bytes(&object.data, HashKind::Sha1)
            .map_err(|error| corrupt(format_args!("commit {id}: {error}")))?;
        let tree = parsed.tree();
        let mut parents: Vec<ObjectId> = parsed.parents().collect();
        let time = signature_time(parsed.committer);
        let cut = !parents.is_empty() && self.shallow()?.contains(id);
        if cut {
            parents.clear();
        }
        Ok(Some(Commit {
            tree,
            parents,
            cut,
            time,
            raw: Rc::clone(&object.data),
        }))
    }

    pub(crate) fn peel_tags(
        &mut self,
        mut id: ObjectId,
    ) -> Result<Option<(ObjectId, Object)>, GitError> {
        for _ in 0..MAX_BASE_DEPTH {
            let Some(object) = self.find(&id)? else {
                return Ok(None);
            };
            if object.kind != Kind::Tag {
                return Ok(Some((id, object)));
            }
            let tag = gix_object::TagRef::from_bytes(&object.data, HashKind::Sha1)
                .map_err(|error| corrupt(format_args!("tag {id}: {error}")))?;
            id = ObjectId::from_hex(tag.target)
                .map_err(|error| corrupt(format_args!("tag {id}: {error}")))?;
        }
        Err(corrupt("tags nest too deeply"))
    }

    pub(crate) fn tree(&mut self, id: &oid) -> Result<Vec<(Vec<u8>, u32, ObjectId)>, GitError> {
        let object = self
            .find(id)?
            .ok_or_else(|| GitError::fatal(format!("unable to read tree ({id})")))?;
        if object.kind != Kind::Tree {
            return Err(GitError::fatal(format!(
                "object {id} is a {}, not a tree",
                object.kind
            )));
        }
        let tree = gix_object::TreeRef::from_bytes(&object.data, HashKind::Sha1)
            .map_err(|error| corrupt(format_args!("tree {id}: {error}")))?;
        Ok(tree
            .entries
            .iter()
            .map(|entry| {
                (
                    entry.filename.to_vec(),
                    u32::from(entry.mode.value()),
                    entry.oid.to_owned(),
                )
            })
            .collect())
    }

    pub(crate) fn blob(&mut self, id: &oid) -> Result<Rc<Vec<u8>>, GitError> {
        let object = self.object(id)?;
        if object.kind != Kind::Blob {
            return Err(GitError::fatal(format!(
                "object {id} is a {}, not a blob",
                object.kind
            )));
        }
        Ok(object.data)
    }
}

pub(crate) fn signature_time(signature: &[u8]) -> i64 {
    let after = signature
        .iter()
        .rposition(|&byte| byte == b'>')
        .map_or(&[][..], |end| &signature[end + 1..]);
    std::str::from_utf8(after)
        .ok()
        .and_then(|rest| rest.split_ascii_whitespace().next())
        .and_then(|seconds| seconds.parse().ok())
        .unwrap_or(0)
}

pub(crate) fn refname_ok(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with('/')
        || name.ends_with('.')
        || name.contains("@{")
        || name.contains("..")
    {
        return false;
    }
    if name == "@" {
        return false;
    }
    let bytes_ok = name.bytes().all(|byte| {
        byte > b' '
            && byte != 0x7f
            && !matches!(byte, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
    });
    bytes_ok
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
        && (name.starts_with("refs/") || !name.contains('/'))
}

fn inflate(input: &[u8], size: u64, cap: u64) -> Result<Vec<u8>, GitError> {
    if size > cap {
        return Err(GitError::limit(format!(
            "an object of {size} bytes is over the {cap}-byte object limit"
        )));
    }
    let len = usize::try_from(size).unwrap_or(usize::MAX);
    let mut out = vec![0_u8; len + 1];
    let (status, _, written) = gix_zlib::Inflate::default()
        .once(input, &mut out)
        .map_err(|error| corrupt(format_args!("zlib: {error}")))?;
    if written != len || !matches!(status, gix_zlib::Status::StreamEnd) {
        return Err(corrupt(
            "an object inflates to a different size than its header",
        ));
    }
    out.truncate(len);
    Ok(out)
}

fn delta_size(delta: &[u8], at: &mut usize) -> Result<u64, GitError> {
    let mut size = 0_u64;
    let mut shift = 0;
    loop {
        let byte = *delta
            .get(*at)
            .ok_or_else(|| corrupt("delta header truncated"))?;
        *at += 1;
        if shift >= 64 {
            return Err(corrupt("delta header too long"));
        }
        size |= u64::from(byte & 0x7f) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            return Ok(size);
        }
    }
}

pub(crate) fn apply_delta_capped(base: &[u8], delta: &[u8], cap: u64) -> Result<Vec<u8>, GitError> {
    let mut at = 0;
    let base_size = delta_size(delta, &mut at)?;
    let result_size = delta_size(delta, &mut at)?;
    if base_size != base.len() as u64 {
        return Err(corrupt("delta base size mismatch"));
    }
    if result_size > cap {
        return Err(GitError::limit(format!(
            "an object of {result_size} bytes is over the {cap}-byte object limit"
        )));
    }
    let mut out = Vec::with_capacity(usize::try_from(result_size).unwrap_or(0));
    let mut next = || -> Result<u8, GitError> {
        let byte = *delta.get(at).ok_or_else(|| corrupt("delta truncated"))?;
        at += 1;
        Ok(byte)
    };
    while let Ok(command) = next() {
        if command & 0x80 != 0 {
            let mut offset = 0_usize;
            let mut size = 0_usize;
            for (bit, shift) in [(0x01, 0), (0x02, 8), (0x04, 16), (0x08, 24)] {
                if command & bit != 0 {
                    offset |= usize::from(next()?) << shift;
                }
            }
            for (bit, shift) in [(0x10, 0), (0x20, 8), (0x40, 16)] {
                if command & bit != 0 {
                    size |= usize::from(next()?) << shift;
                }
            }
            if size == 0 {
                size = 0x10000;
            }
            let copy = offset
                .checked_add(size)
                .and_then(|end| base.get(offset..end))
                .ok_or_else(|| corrupt("delta copy outside its base"))?;
            out.extend_from_slice(copy);
        } else if command == 0 {
            return Err(corrupt("delta command 0"));
        } else {
            let len = usize::from(command);
            let mut insert = Vec::with_capacity(len);
            for _ in 0..len {
                insert.push(next()?);
            }
            out.extend_from_slice(&insert);
        }
        if out.len() as u64 > result_size {
            return Err(corrupt("delta overruns its result"));
        }
    }
    if out.len() as u64 != result_size {
        return Err(corrupt("delta result size mismatch"));
    }
    Ok(out)
}
