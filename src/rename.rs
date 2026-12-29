//! Renames as native git finds them by default: identical files first, then a file whose name is
//! unique on both sides, then the most alike of what is left, at 50% alike or more.

use std::cmp::Ordering;
use std::collections::HashMap;

use gix_hash::ObjectId;

use crate::diff::{Change, MODE_REGULAR, MODE_TYPE, Renamed, Side, is_binary};
use crate::error::GitError;
use crate::odb::{CACHE_OBJECT_BYTES, Odb};
use crate::pool::Pool;

const MAX_SCORE: u32 = 60_000;
const MIN_SCORE: u32 = MAX_SCORE / 2;
/// Two files that alone share a name pair up at 75% alike, before any other file is compared.
const MIN_NAME_SCORE: u32 = MIN_SCORE + (MAX_SCORE - MIN_SCORE) / 2;
/// git's `diff.renameLimit`: past this many squared pairs only the two passes above run.
const LIMIT: usize = 1_000;
/// The identical sources git weighs for one target.
const IDENTICAL: usize = 100;
/// The best sources git keeps for one target.
const KEPT: usize = 4;
const SPAN_BYTES: u32 = 64;
const SPAN_HASHES: u32 = 107_927;

/// How many bytes of a file fall in lines, or 64-byte runs of long ones, of each hash.
type Spans = HashMap<u32, u32>;

struct File {
    change: usize,
    side: Side,
    size: Option<u64>,
    spans: Option<Spans>,
}

impl File {
    const fn new(change: usize, side: Side) -> Self {
        Self {
            change,
            side,
            size: None,
            spans: None,
        }
    }

    const fn regular(&self) -> bool {
        self.side.mode & MODE_TYPE == MODE_REGULAR
    }

    /// Reads a small file whole, as its patch reads it from the cache next. A large one gives
    /// its size alone, which often settles that no other file is like it.
    fn size<P: Pool>(&mut self, odb: &mut Odb<'_, P>) -> Result<u64, GitError> {
        if let Some(size) = self.size {
            return Ok(size);
        }
        let id = self.side.id;
        let size = odb
            .header(&id)?
            .ok_or_else(|| GitError::fatal(format!("bad object {id}")))?;
        self.size = Some(size);
        if size <= CACHE_OBJECT_BYTES as u64 {
            self.spans(odb)?;
        }
        Ok(size)
    }

    fn spans<P: Pool>(&mut self, odb: &mut Odb<'_, P>) -> Result<&Spans, GitError> {
        if self.spans.is_none() {
            self.spans = Some(spans(&odb.blob(&self.side.id)?));
        }
        Ok(self.spans.get_or_insert_default())
    }
}

fn spans(data: &[u8]) -> Spans {
    let text = !is_binary(data);
    let mut counts = Spans::new();
    let (mut one, mut two, mut len) = (0_u32, 0_u32, 0_u32);
    let mut end = |one: &mut u32, two: &mut u32, len: &mut u32| {
        let hash = one.wrapping_add(two.wrapping_mul(0x61)) % SPAN_HASHES;
        *counts.entry(hash).or_default() += *len;
        (*one, *two, *len) = (0, 0, 0);
    };
    for (at, &byte) in data.iter().enumerate() {
        if text && byte == b'\r' && data.get(at + 1) == Some(&b'\n') {
            continue;
        }
        let before = one;
        one = ((one << 7) ^ (two >> 25)).wrapping_add(u32::from(byte));
        two = (two << 7) ^ (before >> 25);
        len += 1;
        if len == SPAN_BYTES || byte == b'\n' {
            end(&mut one, &mut two, &mut len);
        }
    }
    if len > 0 {
        end(&mut one, &mut two, &mut len);
    }
    counts
}

/// Whether two sizes leave room for the files to be `least` alike.
fn sizes_allow(old: u64, new: u64, least: u32) -> bool {
    let max = u64::from(MAX_SCORE);
    new > 0 && old.max(new) * (max - u64::from(least)) >= old.abs_diff(new) * max
}

/// How alike two files are, out of [`MAX_SCORE`], by the bytes of `old` still in `new`.
fn score(copied: u64, old: u64, new: u64) -> u32 {
    u32::try_from(copied * u64::from(MAX_SCORE) / old.max(new)).unwrap_or(MAX_SCORE)
}

fn base_name(path: &[u8]) -> &[u8] {
    path.rsplit(|&byte| byte == b'/').next().unwrap_or(path)
}

#[derive(Clone, Copy)]
struct Candidate {
    old: usize,
    new: usize,
    score: u32,
    same_name: bool,
}

/// Best first; an empty slot is last.
fn best_first(a: &Option<Candidate>, b: &Option<Candidate>) -> Ordering {
    let rank = |slot: &Option<Candidate>| slot.map(|found| (found.score, found.same_name));
    rank(b).cmp(&rank(a))
}

struct Finder<'c> {
    changes: &'c [Change],
    old: Vec<File>,
    new: Vec<File>,
    /// Each deleted file, by its place in `old`: whether a rename took it.
    used: Vec<bool>,
    /// Each added file, by its place in `new`: the deleted file it was, and how alike they are.
    pairs: Vec<Option<(usize, u32)>>,
}

impl<'c> Finder<'c> {
    fn old_name(&self, old: usize) -> &'c [u8] {
        base_name(&self.changes[self.old[old].change].path)
    }

    fn new_name(&self, new: usize) -> &'c [u8] {
        base_name(&self.changes[self.new[new].change].path)
    }

    fn pair(&mut self, old: usize, new: usize, score: u32) {
        self.used[old] = true;
        self.pairs[new] = Some((old, score));
    }

    fn unused_old(&self) -> Vec<usize> {
        (0..self.old.len()).filter(|&at| !self.used[at]).collect()
    }

    fn unpaired_new(&self) -> Vec<usize> {
        (0..self.new.len())
            .filter(|&at| self.pairs[at].is_none())
            .collect()
    }

    fn identical(&mut self) {
        let mut by_id: HashMap<ObjectId, Vec<usize>> = HashMap::new();
        for (at, file) in self.old.iter().enumerate() {
            by_id.entry(file.side.id).or_default().push(at);
        }
        for new in 0..self.new.len() {
            let target = &self.new[new];
            let alike = by_id
                .get(&target.side.id)
                .into_iter()
                .flatten()
                .copied()
                .filter(|&old| {
                    let source = &self.old[old];
                    !self.used[old]
                        && (source.regular() && target.regular()
                            || source.side.mode == target.side.mode)
                })
                .take(IDENTICAL);
            let mut best = None;
            for old in alike {
                if self.old_name(old) == self.new_name(new) {
                    best = Some(old);
                    break;
                }
                best = best.or(Some(old));
            }
            if let Some(old) = best {
                self.pair(old, new, MAX_SCORE);
            }
        }
    }

    fn unique_names<P: Pool>(&mut self, odb: &mut Odb<'_, P>) -> Result<(), GitError> {
        // A name two files share maps to nothing.
        let mut olds: HashMap<&[u8], Option<usize>> = HashMap::new();
        for old in self.unused_old() {
            olds.entry(self.old_name(old))
                .and_modify(|only| *only = None)
                .or_insert(Some(old));
        }
        let mut news: HashMap<&[u8], Option<usize>> = HashMap::new();
        for new in self.unpaired_new() {
            news.entry(self.new_name(new))
                .and_modify(|only| *only = None)
                .or_insert(Some(new));
        }
        let mut both: Vec<(usize, usize)> = olds
            .iter()
            .filter_map(|(name, old)| Some(((*old)?, (*news.get(name)?)?)))
            .collect();
        both.sort_unstable();
        for (at, new) in both {
            let (old, target) = (&mut self.old[at], &mut self.new[new]);
            if !old.regular() || !target.regular() {
                continue;
            }
            let (old_size, new_size) = (old.size(odb)?, target.size(odb)?);
            if !sizes_allow(old_size, new_size, MIN_NAME_SCORE) {
                continue;
            }
            let (old_spans, new_spans) = (old.spans(odb)?, target.spans(odb)?);
            let copied = old_spans
                .iter()
                .filter_map(|(hash, len)| {
                    new_spans.get(hash).map(|other| u64::from(*len.min(other)))
                })
                .sum();
            let score = score(copied, old_size, new_size);
            if score >= MIN_NAME_SCORE {
                self.pair(at, new, score);
            }
        }
        Ok(())
    }

    /// Weighs every file left on one side against every one on the other. The deleted files are
    /// indexed by span, so files with nothing in common cost no more than their sizes: comparing
    /// each pair's spans would run a large commit out of the call's fuel.
    fn most_alike<P: Pool>(&mut self, odb: &mut Odb<'_, P>) -> Result<(), GitError> {
        let (olds, news) = (self.unused_old(), self.unpaired_new());
        if olds.len() * news.len() > LIMIT * LIMIT {
            return Ok(());
        }
        // `None` for a link or submodule, which only an identical one matches.
        let mut old_sizes = Vec::with_capacity(olds.len());
        for &old in &olds {
            let file = &mut self.old[old];
            old_sizes.push(if file.regular() {
                Some(file.size(odb)?)
            } else {
                None
            });
        }
        let old_names: Vec<&[u8]> = olds.iter().map(|&old| self.old_name(old)).collect();
        let mut indexed = vec![false; olds.len()];
        let mut holders: HashMap<u32, Vec<(usize, u32)>> = HashMap::new();
        let mut slots: Vec<Option<Candidate>> = Vec::with_capacity(news.len() * KEPT);
        for new in news {
            if !self.new[new].regular() {
                continue;
            }
            let new_size = self.new[new].size(odb)?;
            let near: Vec<Option<u64>> = old_sizes
                .iter()
                .map(|size| size.filter(|&size| sizes_allow(size, new_size, MIN_SCORE)))
                .collect();
            if near.iter().all(Option::is_none) {
                continue;
            }
            for (at, _) in near.iter().enumerate().filter(|(_, size)| size.is_some()) {
                if !indexed[at] {
                    indexed[at] = true;
                    for (&hash, &len) in self.old[olds[at]].spans(odb)? {
                        holders.entry(hash).or_default().push((at, len));
                    }
                }
            }
            let mut copied = vec![0_u64; olds.len()];
            for (hash, len) in self.new[new].spans(odb)? {
                for &(at, held) in holders.get(hash).into_iter().flatten() {
                    copied[at] += u64::from(held.min(*len));
                }
            }
            let new_name = self.new_name(new);
            let mut kept: [Option<Candidate>; KEPT] = [None; KEPT];
            for (at, size) in near.into_iter().enumerate() {
                // A file too unlike to match still takes a slot, as in native git: the slot a
                // later file lands in settles which of two equals wins.
                let found = Some(Candidate {
                    old: olds[at],
                    new,
                    score: size.map_or(0, |size| score(copied[at], size, new_size)),
                    same_name: old_names[at] == new_name,
                });
                let mut worst = 0;
                for slot in 1..KEPT {
                    if best_first(&kept[slot], &kept[worst]) == Ordering::Greater {
                        worst = slot;
                    }
                }
                if best_first(&kept[worst], &found) == Ordering::Greater {
                    kept[worst] = found;
                }
            }
            slots.extend(kept);
        }
        slots.sort_by(best_first);
        for found in slots.into_iter().flatten() {
            if found.score < MIN_SCORE {
                break;
            }
            if self.pairs[found.new].is_none() && !self.used[found.old] {
                self.pair(found.old, found.new, found.score);
            }
        }
        Ok(())
    }
}

/// Joins each deleted file to the added file it became, at the added file's place.
pub(crate) fn find<P: Pool>(
    odb: &mut Odb<'_, P>,
    changes: Vec<Change>,
) -> Result<Vec<Change>, GitError> {
    let (mut old, mut new) = (Vec::new(), Vec::new());
    for (at, change) in changes.iter().enumerate() {
        if change.omitted {
            continue;
        }
        match (change.old, change.new) {
            (Some(side), None) => old.push(File::new(at, side)),
            (None, Some(side)) => new.push(File::new(at, side)),
            _ => {}
        }
    }
    if old.is_empty() || new.is_empty() {
        return Ok(changes);
    }
    let mut finder = Finder {
        changes: &changes,
        used: vec![false; old.len()],
        pairs: vec![None; new.len()],
        old,
        new,
    };
    finder.identical();
    finder.unique_names(odb)?;
    finder.most_alike(odb)?;
    let mut renamed: HashMap<usize, (Side, Renamed)> = HashMap::new();
    let mut gone = vec![false; changes.len()];
    for (new, pair) in finder.pairs.iter().enumerate() {
        if let Some((old, score)) = *pair {
            let source = &finder.old[old];
            gone[source.change] = true;
            renamed.insert(
                finder.new[new].change,
                (
                    source.side,
                    Renamed {
                        from: changes[source.change].path.clone(),
                        percent: score * 100 / MAX_SCORE,
                    },
                ),
            );
        }
    }
    Ok(changes
        .into_iter()
        .enumerate()
        .filter(|(at, _)| !gone[*at])
        .map(|(at, change)| match renamed.remove(&at) {
            Some((old, from)) => Change {
                old: Some(old),
                renamed: Some(from),
                ..change
            },
            None => change,
        })
        .collect())
}
