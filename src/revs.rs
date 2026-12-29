use gix_hash::ObjectId;
use gix_object::Kind;

use crate::error::GitError;
use crate::odb::Odb;
use crate::pool::Pool;
use crate::run::{git_command, shell_word};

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
    pub(crate) fn error<P: Pool>(
        self,
        odb: &mut Odb<'_, P>,
        arg: &str,
        repository: Option<&str>,
    ) -> GitError {
        let error = match &self {
            Self::Unknown => GitError::ambiguous(arg),
            Self::InvalidName(rev) => GitError::fatal(format!("invalid object name '{rev}'.")),
            Self::NoPath { rev, path } => {
                GitError::fatal(format!("path '{path}' does not exist in '{rev}'"))
            }
            Self::Relative => {
                return GitError::fatal("relative path syntax can't be used outside working tree");
            }
            Self::Cut { commit, missing } => {
                return match shallow(odb, repository, *commit, *missing) {
                    Ok(note) => GitError::fatal(note),
                    Err(error) => error,
                };
            }
        };
        self.advise(odb, arg.strip_prefix('^').unwrap_or(arg), repository, error)
    }

    /// The spelling in the diagnostic can differ from the revision we need to fetch.
    pub(crate) fn advise<P: Pool>(
        self,
        odb: &mut Odb<'_, P>,
        spec: &str,
        repository: Option<&str>,
        error: GitError,
    ) -> GitError {
        match self {
            Self::Unknown => odb.missing(spec, repository, error),
            Self::InvalidName(rev) | Self::NoPath { rev, .. } => {
                odb.missing(&rev, repository, error)
            }
            Self::Relative => error,
            Self::Cut { commit, missing } => match shallow(odb, repository, commit, missing) {
                Ok(note) => error.context(note),
                Err(cause) => error.context(cause),
            },
        }
    }
}

fn shallow<P: Pool>(
    odb: &Odb<'_, P>,
    repository: Option<&str>,
    commit: ObjectId,
    missing: u32,
) -> Result<String, GitError> {
    let mut note =
        format!("This clone is shallow and does not hold the parent of commit {commit}.");
    if let Some(fetch) = crate::run::deepen(odb, repository, missing, commit)? {
        note.push_str(&format!(" Run {fetch}, then try again."));
    }
    Ok(note)
}

pub(crate) type Resolution<T = ObjectId> = Result<T, Miss>;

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

pub(crate) enum Revisions<'a> {
    Range(Range, &'a str, &'a str),
    Missing(&'a str, Miss),
    Other,
}

const MIN_HEX: usize = 4;

impl<P: Pool> Odb<'_, P> {
    /// Keep the command's own refusal and exit status, even if looking up advice fails.
    pub(crate) fn missing(
        &mut self,
        word: &str,
        repository: Option<&str>,
        error: GitError,
    ) -> GitError {
        match self.advice(word, repository) {
            Ok(Some(note)) => error.context(note),
            Ok(None) => error,
            Err(cause) => error.context(cause),
        }
    }

    fn advice(&mut self, word: &str, repository: Option<&str>) -> Result<Option<String>, GitError> {
        let Some((word, name)) = fetch_names(word) else {
            return Ok(None);
        };
        let git = git_command(repository);
        if word.len() == 40
            && let Ok(id) = ObjectId::from_hex(word.as_bytes())
        {
            return Ok(
                (self.find(&id)?.is_none() && crate::repo::has_origin(&self.io)?)
                    .then(|| format!("This clone doesn't hold {word}: {git} fetch origin {word}")),
            );
        }
        // A checkout can also reject a name it knows if it doesn't stand for a commit.
        if self.base(word)?.is_some() {
            return Ok(None);
        }
        let tracking = crate::fetch::local_name(word);
        if let Some(short) = tracking.strip_prefix("refs/remotes/")
            && self.read_ref(&tracking, 0)?.is_some()
        {
            return Ok(Some(format!("It is here as {}.", shell_word(short))));
        }
        if !crate::repo::has_origin(&self.io)? {
            return Ok(None);
        }
        let refs = self.refs()?;
        let mut branches = refs.iter().filter_map(|(name, id)| {
            if let Some(local) = name.strip_prefix("refs/heads/") {
                return Some(local);
            }
            let remote = name.strip_prefix("refs/remotes/origin/")?;
            if remote == "HEAD" || refs.get(&format!("refs/heads/{remote}")) == Some(id) {
                return None;
            }
            name.strip_prefix("refs/remotes/")
        });
        let mut held = branches.by_ref().take(5).collect::<Vec<_>>().join(", ");
        let more = branches.count();
        if more > 0 {
            held.push_str(&format!(", and {more} more"));
        }
        let list = if held.is_empty() {
            String::new()
        } else {
            format!("This clone holds only: {held}. ")
        };
        let name = shell_word(name);
        Ok(Some(format!(
            "{list}If {name} is a branch or tag on the remote: {git} fetch origin {name}"
        )))
    }

    pub(crate) fn comparison(
        &mut self,
        arg: &str,
        dashdash: bool,
        repository: Option<&str>,
    ) -> Result<Option<Range>, GitError> {
        match self.range(arg, dashdash)? {
            Revisions::Range(range, ..) => Ok(Some(range)),
            Revisions::Missing(word, miss) => {
                Err(miss.advise(self, word, repository, GitError::ambiguous(arg)))
            }
            Revisions::Other => Ok(None),
        }
    }

    pub(crate) fn range<'s>(
        &mut self,
        arg: &'s str,
        dashdash: bool,
    ) -> Result<Revisions<'s>, GitError> {
        if arg == ".." && !dashdash {
            return Ok(Revisions::Other);
        }
        let Some((from, to)) = arg.split_once("..") else {
            return Ok(Revisions::Other);
        };
        let (symmetric, to) = to.strip_prefix('.').map_or((false, to), |to| (true, to));
        let (from_name, to_name) = (or_head(from), or_head(to));
        Ok(match (self.resolve(from_name)?, self.resolve(to_name)?) {
            (Ok(from), Ok(to)) => Revisions::Range(
                Range {
                    from,
                    to,
                    symmetric,
                },
                from_name,
                to_name,
            ),
            // REV:PATH can contain literal dots. Let resolve try the whole argument.
            _ if arg.contains(':') => Revisions::Other,
            // Either end can be missing, even when the other is also unknown or cut.
            (Err(Miss::Unknown), _) if fetch_names(from).is_some() => {
                Revisions::Missing(from, Miss::Unknown)
            }
            (_, Err(Miss::Unknown)) if fetch_names(to).is_some() => {
                Revisions::Missing(to, Miss::Unknown)
            }
            (Err(miss), _) => Revisions::Missing(from, miss),
            (_, Err(miss)) => Revisions::Missing(to, miss),
        })
    }

    pub(crate) fn resolve(&mut self, spec: &str) -> Result<Resolution, GitError> {
        Ok(self.resolve_with_mode(spec)?.map(|(id, _)| id))
    }

    /// Keep a path's mode so show can distinguish a missing blob from a gitlink.
    pub(crate) fn resolve_with_mode(
        &mut self,
        spec: &str,
    ) -> Result<Resolution<(ObjectId, Option<u32>)>, GitError> {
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
                return Ok(Ok((tree, None)));
            }
            return Ok(self
                .tree_entry(tree, path.as_bytes())?
                .map(|(mode, id)| (id, Some(mode)))
                .ok_or_else(miss));
        }
        Ok(self.revision(spec)?.map(|id| (id, None)))
    }

    pub(crate) fn revision(&mut self, spec: &str) -> Result<Resolution, GitError> {
        let (base, mut rest) = revision_parts(spec);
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

/// The local base and the name fetch takes. A malformed suffix names no fetch.
fn fetch_names(word: &str) -> Option<(&str, &str)> {
    let (word, mut rest) = revision_parts(word);
    while !rest.is_empty() {
        let (_, tail) = suffix(rest)?;
        rest = tail;
    }
    let name = word
        .strip_prefix("refs/remotes/origin/")
        .or_else(|| word.strip_prefix("origin/"))
        .unwrap_or(word);
    if name == "@" || !crate::fetch::fetchable(name) {
        return None;
    }
    Some((word, name))
}

fn revision_parts(spec: &str) -> (&str, &str) {
    spec.split_at(spec.find(['^', '~']).unwrap_or(spec.len()))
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
        return matches!(kind, "" | "commit" | "tree" | "blob" | "tag" | "object")
            .then_some((Suffix::Peel(kind), tail));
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
