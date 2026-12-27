use gix_hash::ObjectId;
use gix_object::Kind;

use crate::error::GitError;
use crate::odb::Odb;
use crate::pool::Pool;

pub(crate) enum Miss {
    Unknown,
    InvalidName(String),
    NoPath {
        rev: String,
        path: String,
    },
    Relative,
    /// The revision leads past `commit`, where a shallow clone was cut, and is at least `missing`
    /// commits behind it.
    Cut {
        commit: ObjectId,
        missing: u32,
    },
}

impl Miss {
    pub(crate) fn error(self, arg: &str, repository: Option<&str>) -> GitError {
        match self {
            Self::Unknown => GitError::ambiguous(arg),
            Self::InvalidName(rev) => GitError::fatal(format!("invalid object name '{rev}'.")),
            Self::NoPath { rev, path } => {
                GitError::fatal(format!("path '{path}' does not exist in '{rev}'"))
            }
            Self::Relative => {
                GitError::fatal("relative path syntax can't be used outside working tree")
            }
            Self::Cut { commit, missing } => GitError::fatal(format!(
                "This clone is shallow and does not hold the parent of commit {commit}. Run {}, then try again.",
                crate::run::deepen(repository, missing, commit)
            )),
        }
    }
}

pub(crate) type Resolution = Result<ObjectId, Miss>;

pub(crate) fn shorthand_base(arg: &str) -> Option<&str> {
    if path_colon(arg).is_some() || arg.contains("..") {
        return None;
    }
    if let Some(base) = arg.strip_suffix("^@").or_else(|| arg.strip_suffix("^!")) {
        return Some(base);
    }
    let (base, count) = arg.split_once("^-")?;
    (count.is_empty() || count.parse::<u32>().is_ok_and(|count| count >= 1)).then_some(base)
}

pub(crate) struct Range {
    pub(crate) from: ObjectId,
    pub(crate) to: ObjectId,
    pub(crate) symmetric: bool,
}

const MIN_HEX: usize = 4;

impl<P: Pool> Odb<'_, P> {
    pub(crate) fn range(&mut self, arg: &str, dashdash: bool) -> Result<Option<Range>, GitError> {
        if arg == ".." && !dashdash {
            return Ok(None);
        }
        let Some((from, to)) = arg.split_once("..") else {
            return Ok(None);
        };
        let (symmetric, to) = to.strip_prefix('.').map_or((false, to), |to| (true, to));
        Ok(
            match (self.resolve(or_head(from))?, self.resolve(or_head(to))?) {
                (Ok(from), Ok(to)) => Some(Range {
                    from,
                    to,
                    symmetric,
                }),
                _ => None,
            },
        )
    }

    pub(crate) fn resolve(&mut self, spec: &str) -> Result<Resolution, GitError> {
        if spec.starts_with(':') {
            return Ok(Err(Miss::Unknown));
        }
        if let Some(colon) = path_colon(spec) {
            let (rev, path) = (&spec[..colon], &spec[colon + 1..]);
            let id = match self.revision(rev)? {
                Ok(id) => id,
                Err(miss @ Miss::Cut { .. }) => return Ok(Err(miss)),
                Err(_) => return Ok(Err(Miss::InvalidName(rev.to_owned()))),
            };
            if path.starts_with("./") || path.starts_with("../") {
                return Ok(Err(Miss::Relative));
            }
            let miss = || Miss::NoPath {
                rev: rev.to_owned(),
                path: path.to_owned(),
            };
            let Some(tree) = self.peel(id, Kind::Tree)? else {
                return Ok(Err(miss()));
            };
            if path.is_empty() {
                return Ok(Ok(tree));
            }
            return Ok(self
                .tree_entry(tree, path.as_bytes())?
                .map(|(_, id)| id)
                .ok_or_else(miss));
        }
        self.revision(spec)
    }

    pub(crate) fn revision(&mut self, spec: &str) -> Result<Resolution, GitError> {
        let split = spec.find(['^', '~']).unwrap_or(spec.len());
        let (base, mut rest) = spec.split_at(split);
        let Some(mut id) = self.base(base)? else {
            return Ok(Err(Miss::Unknown));
        };
        while !rest.is_empty() {
            let Some((suffix, tail)) = suffix(rest) else {
                return Ok(Err(Miss::Unknown));
            };
            rest = tail;
            let (first, count) = match suffix {
                Suffix::Peel(kind) => {
                    let peeled = match kind {
                        "" => self.peel_tags(id)?.map(|(id, _)| id),
                        "commit" => self.peel(id, Kind::Commit)?,
                        "tree" => self.peel(id, Kind::Tree)?,
                        "blob" => self.peel(id, Kind::Blob)?,
                        "tag" => self
                            .find(&id)?
                            .filter(|object| object.kind == Kind::Tag)
                            .map(|_| id),
                        "object" => self.find(&id)?.map(|_| id),
                        _ => None,
                    };
                    let Some(peeled) = peeled else {
                        return Ok(Err(Miss::Unknown));
                    };
                    id = peeled;
                    continue;
                }
                Suffix::Parent(0) => (0, 0),
                Suffix::Parent(nth) => (nth - 1, 1),
                Suffix::Ancestor(count) => (0, count),
            };
            let Some(commit) = self.peel(id, Kind::Commit)? else {
                return Ok(Err(Miss::Unknown));
            };
            id = commit;
            for left in (1..=count).rev() {
                let Some(commit) = self.commit(&id)? else {
                    return Ok(Err(Miss::Unknown));
                };
                if commit.cut {
                    return Ok(Err(past_the_edge(id, left, rest)));
                }
                match commit.parents.get(first) {
                    Some(parent) => id = *parent,
                    None => return Ok(Err(Miss::Unknown)),
                }
            }
        }
        Ok(Ok(id))
    }

    fn base(&mut self, base: &str) -> Result<Option<ObjectId>, GitError> {
        if base.is_empty() || base.contains("@{") {
            return Ok(None);
        }
        let all_hex = base.bytes().all(|byte| byte.is_ascii_hexdigit());
        if base.len() == 40 && all_hex {
            return Ok(ObjectId::from_hex(base.as_bytes()).ok());
        }
        if let Some(id) = self.dwim_ref(base)? {
            return Ok(Some(id));
        }
        if all_hex && base.len() >= MIN_HEX && base.len() < 40 {
            return self.by_prefix(&base.to_ascii_lowercase());
        }
        Ok(None)
    }

    pub(crate) fn peel(&mut self, id: ObjectId, kind: Kind) -> Result<Option<ObjectId>, GitError> {
        let Some((id, object)) = self.peel_tags(id)? else {
            return Ok(None);
        };
        if object.kind == kind {
            return Ok(Some(id));
        }
        if object.kind == Kind::Commit && kind == Kind::Tree {
            let Some(tree) = self.commit(&id)?.map(|commit| commit.tree) else {
                return Ok(None);
            };
            return Ok(self.find(&tree)?.map(|_| tree));
        }
        Ok(None)
    }

    pub(crate) fn tree_entry(
        &mut self,
        tree: ObjectId,
        name: &[u8],
    ) -> Result<Option<(u32, ObjectId)>, GitError> {
        let mut tree = tree;
        let mut name = name;
        'level: loop {
            for (entry, mode, id) in self.tree(&tree)? {
                let len = entry.len();
                if len > name.len() {
                    continue;
                }
                match name[..len].cmp(&entry) {
                    std::cmp::Ordering::Greater => continue,
                    std::cmp::Ordering::Less => break,
                    std::cmp::Ordering::Equal => {}
                }
                if len == name.len() {
                    return Ok(Some((mode, id)));
                }
                if name[len] != b'/' {
                    continue;
                }
                if mode & 0o170_000 != 0o040_000 {
                    break;
                }
                if len + 1 == name.len() {
                    return Ok(Some((mode, id)));
                }
                tree = id;
                name = &name[len + 1..];
                continue 'level;
            }
            return Ok(None);
        }
    }
}

/// What follows a revision's name, one step at a time.
enum Suffix<'s> {
    /// `^{KIND}`
    Peel(&'s str),
    /// `^N`, the Nth parent; `^0` is the commit itself.
    Parent(usize),
    /// `~N`, N first parents back.
    Ancestor(usize),
}

/// The first suffix in `rest` and what comes after it; `None` where there is none to read.
fn suffix(rest: &str) -> Option<(Suffix<'_>, &str)> {
    if let Some(peel) = rest.strip_prefix("^{") {
        let (kind, tail) = peel.split_once('}')?;
        return Some((Suffix::Peel(kind), tail));
    }
    let tail = rest.strip_prefix(['^', '~'])?;
    let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
    let (number, after) = tail.split_at(digits);
    let count = if number.is_empty() {
        1
    } else {
        number.parse().ok()?
    };
    let suffix = if rest.starts_with('^') {
        Suffix::Parent(count)
    } else {
        Suffix::Ancestor(count)
    };
    Some((suffix, after))
}

/// The miss for a revision with `left` commits to go behind `commit`, where the clone was cut,
/// and then `rest`. `rest` is read to its end first: `HEAD~1x` and `HEAD~1..HEAD` are no
/// revision, no commit has a `^{blob}`, and a count past what `--deepen` takes names no fetch.
fn past_the_edge(commit: ObjectId, left: usize, mut rest: &str) -> Miss {
    let mut missing = u32::try_from(left).ok();
    while !rest.is_empty() {
        let Some((suffix, tail)) = suffix(rest) else {
            return Miss::Unknown;
        };
        let more = match suffix {
            Suffix::Peel("" | "commit" | "tree" | "object") | Suffix::Parent(0) => 0,
            Suffix::Peel(_) => return Miss::Unknown,
            Suffix::Parent(_) => 1,
            Suffix::Ancestor(count) => count,
        };
        missing = missing.and_then(|missing| missing.checked_add(u32::try_from(more).ok()?));
        rest = tail;
    }
    missing.map_or(Miss::Unknown, |missing| Miss::Cut { commit, missing })
}

const fn or_head(side: &str) -> &str {
    if side.is_empty() { "HEAD" } else { side }
}

fn path_colon(spec: &str) -> Option<usize> {
    let mut depth = 0_usize;
    for (at, byte) in spec.bytes().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' if depth > 0 => depth -= 1,
            b':' if depth == 0 => return Some(at),
            _ => {}
        }
    }
    None
}
