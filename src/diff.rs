use std::cmp::Ordering;
use std::collections::HashSet;
use std::rc::Rc;

use gix_hash::ObjectId;
use gix_imara_diff::{Algorithm, Diff, Hunk, InternedInput, sources::byte_lines};
use gix_object::Kind;

use crate::check;
use crate::error::GitError;
use crate::format::is_space;
use crate::index::Entries;
use crate::odb::Odb;
use crate::pool::Pool;
use crate::rename;
use crate::revs::shorthand_base;
use crate::run::{Out, SHORTHAND};
use crate::stat::{self, Row, Size};

pub(crate) const MODE_TYPE: u32 = 0o170_000;
const MODE_TREE: u32 = 0o040_000;
pub(crate) const MODE_REGULAR: u32 = 0o100_000;
const MODE_GITLINK: u32 = 0o160_000;
const FUNCNAME_CAP: usize = 80;
const BINARY_PROBE: usize = 8_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Side {
    pub(crate) mode: u32,
    pub(crate) id: ObjectId,
}

pub(crate) struct Change {
    pub(crate) path: Vec<u8>,
    pub(crate) old: Option<Side>,
    pub(crate) new: Option<Side>,
    pub(crate) renamed: Option<Renamed>,
    pub(crate) omitted: bool,
}

/// Where a renamed file was, and how alike the two are.
pub(crate) struct Renamed {
    pub(crate) from: Vec<u8>,
    pub(crate) percent: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Renames {
    Find,
    Skip,
}

#[derive(Clone, Copy)]
pub(crate) struct Options {
    pub(crate) renames: Renames,
    name_only: bool,
    name_status: bool,
    numstat: bool,
    pub(crate) stat: bool,
    /// Asked for by name. Without it the patch still prints when nothing else was asked for.
    pub(crate) patch: bool,
    /// Look for whitespace errors and conflict markers, and print only those.
    check: bool,
    context: u32,
    full_index: bool,
}

impl Options {
    /// What a bare `git diff` or `git show` prints: the patch.
    pub(crate) const fn new(renames: Renames) -> Self {
        Self {
            renames,
            name_only: false,
            name_status: false,
            numstat: false,
            stat: false,
            patch: false,
            check: false,
            context: 3,
            full_index: false,
        }
    }

    /// File lists shared by `diff` and `log`.
    pub(crate) fn take_summary(&mut self, arg: &str) -> bool {
        match arg {
            "--name-only" => self.name_only = true,
            "--name-status" => self.name_status = true,
            "--numstat" => self.numstat = true,
            "--stat" => self.stat = true,
            "--no-renames" => self.renames = Renames::Skip,
            _ => return false,
        }
        true
    }

    pub(crate) fn has_summary(&self) -> bool {
        self.name_only || self.name_status || self.numstat || self.stat
    }

    pub(crate) fn validate(&self) -> Result<(), GitError> {
        let alone = [self.name_only, self.name_status, self.check];
        if alone.into_iter().filter(|&asked| asked).count() > 1 {
            return Err(GitError::fatal(
                "options '--name-only', '--name-status', '--check', and '-s' cannot be used together",
            ));
        }
        Ok(())
    }
}

fn unbracketed(part: &str) -> Option<&str> {
    part.strip_prefix('[')?.strip_suffix(']')
}

/// Whether a path part reads as a glob. One wholly in brackets is a name, as web frameworks call
/// their route folders: `[id]`, `[...slug]`, `[[...slug]]`.
fn is_pattern(part: &str) -> bool {
    let name = unbracketed(part).map_or(part, |inner| unbracketed(inner).unwrap_or(inner));
    name.contains(['*', '?', '[', '\\'])
}

#[derive(Default)]
pub(crate) struct Pathspec {
    items: Vec<(Vec<u8>, bool)>,
}

impl Pathspec {
    pub(crate) fn parse(command: &str, args: &[String]) -> Result<Self, GitError> {
        Self::parse_paths(command, args, None)
    }

    pub(crate) fn checkout(args: &[String], target: &Entries) -> Result<Self, GitError> {
        Self::parse_paths("checkout", args, Some(target))
    }

    fn parse_paths(
        command: &str,
        args: &[String],
        target: Option<&Entries>,
    ) -> Result<Self, GitError> {
        let mut items = Vec::with_capacity(args.len());
        let mut missed = Vec::new();
        for arg in args {
            if arg.is_empty() {
                return Err(GitError::fatal(
                    "empty string is not a valid pathspec. please use . instead if you meant to match all paths",
                ));
            }
            if arg.starts_with(':') {
                return Err(GitError::unsupported(format!(
                    "error: git {command}: pathspec magic '{arg}' is not supported by this provider; name files and directories relative to the repository root"
                )));
            }
            let pattern = arg.split('/').any(is_pattern);
            let invalid = || {
                if pattern {
                    GitError::unsupported(format!(
                        "error: git {command}: glob pathspec '{arg}' is not supported by this provider; name files and directories relative to the repository root"
                    ))
                } else {
                    GitError::fatal(format!("{arg}: '{arg}' is outside repository"))
                }
            };
            if arg.starts_with('/') || (pattern && target.is_none()) {
                return Err(invalid());
            }
            let mut parts: Vec<&str> = Vec::new();
            for part in arg.split('/') {
                match part {
                    "" | "." => {}
                    ".." => {
                        // Never let an unverified pattern like `*/..` turn into a restore of `.`.
                        if parts.pop().is_none_or(is_pattern) {
                            return Err(invalid());
                        }
                    }
                    part => parts.push(part),
                }
            }
            let dir_only = !parts.is_empty()
                && (arg.ends_with('/') || arg.ends_with("/.") || arg.ends_with("/.."));
            let item = parts.join("/").into_bytes();
            if let Some(target) = target
                && !target
                    .keys()
                    .any(|path| Self::matches_file(path, &item, dir_only))
            {
                if pattern {
                    return Err(invalid());
                }
                missed.push(format!(
                    "error: pathspec '{arg}' did not match any file(s) known to git"
                ));
            }
            items.push((item, dir_only));
        }
        if !missed.is_empty() {
            return Err(GitError::exit1(missed.join("\n")));
        }
        Ok(Self { items })
    }

    /// No path arguments. An explicit `.` selects every path but still filters history.
    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn everything(&self) -> bool {
        self.items.is_empty() || self.items.iter().any(|(item, _)| item.is_empty())
    }

    fn under(path: &[u8], dir: &[u8]) -> bool {
        path.len() > dir.len() && path.starts_with(dir) && path[dir.len()] == b'/'
    }

    fn matches_file(path: &[u8], item: &[u8], dir_only: bool) -> bool {
        item.is_empty() || (!dir_only && path == item) || Self::under(path, item)
    }

    pub(crate) fn file(&self, path: &[u8]) -> bool {
        self.items.is_empty()
            || self
                .items
                .iter()
                .any(|(item, dir_only)| Self::matches_file(path, item, *dir_only))
    }

    /// Whether everything under the directory `path` is selected.
    pub(crate) fn whole(&self, path: &[u8]) -> bool {
        self.everything()
            || self
                .items
                .iter()
                .any(|(item, _)| path == item.as_slice() || Self::under(path, item))
    }

    /// Whether anything under the directory `path` can be selected.
    pub(crate) fn dir(&self, path: &[u8]) -> bool {
        self.everything()
            || self.items.iter().any(|(item, _)| {
                path == item.as_slice() || Self::under(path, item) || Self::under(item, path)
            })
    }
}

fn refuse(arg: &str, hint: &str) -> GitError {
    GitError::unsupported(format!(
        "error: git diff: '{arg}' is not supported by this provider{hint}"
    ))
}

pub(crate) const STAT_HINT: &str =
    "; use --stat for native git's summary at 80 columns, or --numstat for exact per-file counts";

/// Whether `arg` asks for `--stat` in a width or shape this provider doesn't print.
pub(crate) fn is_stat_form(arg: &str) -> bool {
    arg.starts_with("--stat")
        || arg.starts_with("--dirstat")
        || matches!(arg, "--shortstat" | "--compact-summary" | "--summary")
}

enum Bases {
    None,
    Missing(ObjectId),
    Shallow(ObjectId, ObjectId),
    One(ObjectId),
    Many,
}

/// `A...B`'s merge base, as git finds it: the common ancestors of A and B that are not
/// ancestors of another common one. A shallow boundary has no parents, so a shallow repository
/// can have none.
fn merge_base<P: Pool>(odb: &mut Odb<'_, P>, a: ObjectId, b: ObjectId) -> Result<Bases, GitError> {
    let mut cut = false;
    let ancestors = |odb: &mut Odb<'_, P>,
                     from: ObjectId,
                     cut: &mut bool|
     -> Result<HashSet<ObjectId>, GitError> {
        let mut seen = HashSet::from([from]);
        let mut pending = vec![from];
        while let Some(id) = pending.pop() {
            let Some(commit) = odb.commit(&id)? else {
                continue;
            };
            *cut |= commit.cut;
            for parent in commit.parents {
                if seen.insert(parent) {
                    pending.push(parent);
                }
            }
        }
        Ok(seen)
    };
    let Some(a) = odb.peel(a, Kind::Commit)? else {
        return Ok(Bases::Missing(a));
    };
    let Some(b) = odb.peel(b, Kind::Commit)? else {
        return Ok(Bases::Missing(b));
    };
    let of_a = ancestors(odb, a, &mut cut)?;
    let mut common = Vec::new();
    let mut seen = HashSet::from([b]);
    let mut pending = vec![b];
    while let Some(id) = pending.pop() {
        if of_a.contains(&id) {
            common.push(id);
            continue;
        }
        let Some(commit) = odb.commit(&id)? else {
            continue;
        };
        cut |= commit.cut;
        for parent in commit.parents {
            if seen.insert(parent) {
                pending.push(parent);
            }
        }
    }
    let mut best = Vec::new();
    for &candidate in &common {
        let mut redundant = false;
        for &other in &common {
            if other != candidate && ancestors(odb, other, &mut cut)?.contains(&candidate) {
                redundant = true;
                break;
            }
        }
        if !redundant {
            best.push(candidate);
        }
    }
    Ok(match best.as_slice() {
        [] if cut => Bases::Shallow(a, b),
        [] => Bases::None,
        [one] => Bases::One(*one),
        _ => Bases::Many,
    })
}

pub(crate) fn diff<P: Pool>(
    odb: &mut Odb<'_, P>,
    args: &[String],
    out: &mut Out,
) -> Result<(), GitError> {
    let mut options = Options::new(Renames::Find);
    let mut revs: Vec<&str> = Vec::new();
    let mut paths: &[String] = &[];
    let mut refused: Option<GitError> = None;
    let mut refuse_once = |error: GitError| {
        refused.get_or_insert(error);
    };
    for (at, arg) in args.iter().enumerate() {
        if arg == "--" {
            paths = &args[at + 1..];
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            revs.push(arg);
            continue;
        }
        let unified = arg
            .strip_prefix("--unified=")
            .or_else(|| arg.strip_prefix("-U"));
        if let Some(value) = unified {
            if value.is_empty() {
                refuse_once(refuse(
                    arg,
                    "; give the context lines, as -U<n> or --unified=<n>",
                ));
                continue;
            }
            options.patch = true;
            match value.parse::<i64>() {
                Ok(lines) if lines >= 0 => {
                    options.context = u32::try_from(lines).unwrap_or(u32::MAX);
                }
                Ok(_) => refuse_once(GitError::unsupported(
                    "error: --unified expects a non-negative integer",
                )),
                Err(_) => refuse_once(GitError::unsupported(
                    "error: --unified expects a numerical value",
                )),
            }
            continue;
        }
        match arg.as_str() {
            _ if options.take_summary(arg) => {}
            "--check" => options.check = true,
            "-p" | "-u" | "--patch" => options.patch = true,
            "--full-index" => options.full_index = true,
            "--no-ext-diff" | "--no-textconv" | "--no-color" => {}
            _ if arg.starts_with("-M") || arg.starts_with("--find-renames") => refuse_once(refuse(
                arg,
                "; renames are already found, at 50% alike or more. --no-renames turns that off",
            )),
            _ if is_stat_form(arg) => refuse_once(refuse(arg, STAT_HINT)),
            _ => refuse_once(refuse(
                arg,
                "; it takes --stat, --numstat, --name-only, --name-status, --check, -p, -U<n>, --full-index, --no-renames and the no-op --no-ext-diff, --no-textconv and --no-color",
            )),
        }
    }
    let mut positive: Vec<ObjectId> = Vec::new();
    let mut negative: Vec<ObjectId> = Vec::new();
    let dashdash = args.iter().any(|arg| arg == "--");
    for arg in &revs {
        if let Some(range) = odb.comparison(arg, dashdash, out.repository)? {
            if range.symmetric {
                match merge_base(odb, range.from, range.to)? {
                    Bases::One(base) => {
                        negative.push(base);
                        positive.push(range.to);
                    }
                    Bases::Missing(id) => {
                        return Err(odb.missing(
                            &id.to_string(),
                            out.repository,
                            GitError::fatal(format!("{arg}: no merge base")),
                        ));
                    }
                    Bases::Shallow(a, b)
                        if let Some(fetch) = crate::run::deepen(odb, out.repository, 200, a)? =>
                    {
                        return Err(GitError::fatal(format!(
                            "{arg}: no merge base in this clone, which is shallow. Run {fetch} {b}, then try again. If it says this again, deepen further."
                        )));
                    }
                    Bases::None | Bases::Shallow(..) => {
                        return Err(GitError::fatal(format!("{arg}: no merge base")));
                    }
                    Bases::Many => refuse_once(refuse(
                        arg,
                        "; it has several merge bases. Name the base, as BASE HEAD",
                    )),
                }
            } else {
                negative.push(range.from);
                positive.push(range.to);
            }
            continue;
        }
        if shorthand_base(arg).is_some() {
            refuse_once(refuse(arg, SHORTHAND));
            continue;
        }
        let (list, spec) = match arg.strip_prefix('^') {
            Some(rest) => (&mut negative, rest),
            None => (&mut positive, *arg),
        };
        match odb.resolve(spec)? {
            Ok(id) => list.push(id),
            Err(miss) => return Err(miss.error(odb, arg, out.repository)),
        }
    }
    if let Some(error) = refused {
        return Err(error);
    }
    options.validate()?;
    let (old, new) = match (negative.as_slice(), positive.as_slice()) {
        ([old], [new]) | ([], [old, new]) => (*old, *new),
        ([], [] | [_]) => {
            return Err(GitError::fatal(
                "this operation must be run in a work tree; this provider's diff compares two revisions, BASE HEAD. For the files changed in a checkout, use git status",
            ));
        }
        _ => {
            return Err(refuse(
                &revs.join(" "),
                "; diff compares exactly two revisions, BASE HEAD or BASE..HEAD",
            ));
        }
    };
    let pathspec = Pathspec::parse("diff", paths)?;
    let old_tree = tree_of(odb, old, out.repository)?;
    let new_tree = tree_of(odb, new, out.repository)?;
    let changes = review(
        odb,
        Some(old_tree),
        Some(new_tree),
        &pathspec,
        &options,
        out,
    )?;
    if changes.is_empty() {
        return Ok(());
    }
    let result = if options.check {
        check::check(odb, &changes, out)
    } else {
        print(odb, &changes, &options, out)
    };
    if options.name_only || options.name_status {
        return result;
    }
    result.map_err(|error| {
        error.at_limit("--name-only lists what changed; name the other files after --.")
    })
}

/// The files that differ between two trees, in tree order; `None` is the empty tree.
pub(crate) fn changes<P: Pool>(
    odb: &mut Odb<'_, P>,
    old: Option<ObjectId>,
    new: Option<ObjectId>,
    pathspec: &Pathspec,
) -> Result<Vec<Change>, GitError> {
    let mut changes = Vec::new();
    let mut base = Vec::new();
    walk(odb, old, new, &mut base, pathspec, usize::MAX, &mut changes)?;
    Ok(changes)
}

/// Keep omitted paths for name listings, but never compare their contents.
pub(crate) fn review<P: Pool>(
    odb: &mut Odb<'_, P>,
    old: Option<ObjectId>,
    new: Option<ObjectId>,
    pathspec: &Pathspec,
    options: &Options,
    out: &mut Out,
) -> Result<Vec<Change>, GitError> {
    let mut changes = changes(odb, old, new, pathspec)?;
    if let Some(filter) = crate::repo::origin(&odb.io)?.filter {
        for change in &mut changes {
            for side in change.old.into_iter().chain(change.new) {
                if side.mode != MODE_GITLINK && !odb.contains(&side.id)? {
                    change.omitted = true;
                    filter.notice(&mut out.notice, &change.path)?;
                    break;
                }
            }
        }
        if !options.name_only && !options.name_status {
            changes.retain(|change| !change.omitted);
        }
    }
    match options.renames {
        Renames::Skip => Ok(changes),
        Renames::Find => rename::find(odb, changes).map_err(|error| {
            error.at_limit(
                "Finding renames reads every added and deleted file; --no-renames skips that.",
            )
        }),
    }
}

/// Whether two trees differ in what `pathspec` names; reading stops at the first difference.
pub(crate) fn differs<P: Pool>(
    odb: &mut Odb<'_, P>,
    old: Option<ObjectId>,
    new: ObjectId,
    pathspec: &Pathspec,
) -> Result<bool, GitError> {
    let mut changes = Vec::new();
    if old != Some(new) {
        let mut base = Vec::new();
        walk(odb, old, Some(new), &mut base, pathspec, 1, &mut changes)?;
    }
    Ok(!changes.is_empty())
}

pub(crate) fn print<P: Pool>(
    odb: &mut Odb<'_, P>,
    changes: &[Change],
    options: &Options,
    out: &mut Out,
) -> Result<(), GitError> {
    if options.name_only || options.name_status {
        for change in changes {
            if options.name_status {
                if let Some(Renamed { from, percent }) = &change.renamed {
                    out.put(format!("R{percent:03}\t").as_bytes())?;
                    out.put(&quote(from))?;
                    out.put(b"\t")?;
                } else {
                    let status = match (change.old, change.new) {
                        (None, _) => "A",
                        (_, None) => "D",
                        (Some(old), Some(new)) if (old.mode ^ new.mode) & MODE_TYPE != 0 => "T",
                        _ => "M",
                    };
                    out.put(format!("{status}\t").as_bytes())?;
                }
            }
            out.put(&quote(&change.path))?;
            out.put(b"\n")?;
        }
        return Ok(());
    }
    let counted = options.numstat || options.stat;
    if counted {
        let mut rows = Vec::with_capacity(changes.len());
        for change in changes {
            rows.push(row(odb, change, options)?);
        }
        if options.numstat {
            for Row { name, size } in &rows {
                out.put(&match size {
                    Size::Lines { added, deleted } => format!("{added}\t{deleted}\t").into_bytes(),
                    Size::Binary { .. } | Size::SameBinary => b"-\t-\t".to_vec(),
                })?;
                out.put(name)?;
                out.put(b"\n")?;
            }
        }
        if options.stat {
            stat::print(&rows, out)?;
        }
        if options.patch {
            out.put(b"\n")?;
        }
    }
    if options.patch || !counted {
        let abbrev = if options.full_index {
            40
        } else {
            odb.default_abbrev()?
        };
        for change in changes {
            match (change.old, change.new) {
                (Some(old), Some(new)) if (old.mode ^ new.mode) & MODE_TYPE != 0 => {
                    for (old, new) in [(Some(old), None), (None, Some(new))] {
                        let half = Change {
                            path: change.path.clone(),
                            old,
                            new,
                            renamed: None,
                            omitted: false,
                        };
                        file_patch(odb, &half, abbrev, options, out)?;
                    }
                }
                _ => file_patch(odb, change, abbrev, options, out)?,
            }
        }
    }
    Ok(())
}

fn row<P: Pool>(odb: &mut Odb<'_, P>, change: &Change, options: &Options) -> Result<Row, GitError> {
    let old = change.content(odb, change.old)?;
    let new = change.content(odb, change.new)?;
    let size = if !is_binary(&old) && !is_binary(&new) {
        let (added, deleted) = counts(&old, &new, options.context);
        Size::Lines { added, deleted }
    } else if change.old.map(|side| side.id) == change.new.map(|side| side.id) {
        Size::SameBinary
    } else {
        Size::Binary {
            old: old.len(),
            new: new.len(),
        }
    };
    let name = match &change.renamed {
        Some(Renamed { from, .. }) => both_names(from, &change.path),
        None => quote(&change.path),
    };
    Ok(Row { name, size })
}

fn tree_of<P: Pool>(
    odb: &mut Odb<'_, P>,
    id: ObjectId,
    repository: Option<&str>,
) -> Result<ObjectId, GitError> {
    let Some((id, object)) = odb.peel_tags(id)? else {
        return Err(odb.missing(
            &id.to_string(),
            repository,
            GitError::fatal(format!("bad object {id}")),
        ));
    };
    match object.kind {
        Kind::Tree => Ok(id),
        Kind::Commit => odb
            .commit(&id)?
            .map(|commit| commit.tree)
            .ok_or_else(|| GitError::fatal(format!("bad object {id}"))),
        _ => Err(refuse(
            &id.to_hex().to_string(),
            "; diff compares two commits or trees, not blobs",
        )),
    }
}

fn tree_order(a: &(Vec<u8>, u32, ObjectId), b: &(Vec<u8>, u32, ObjectId)) -> Ordering {
    let len = a.0.len().min(b.0.len());
    match a.0[..len].cmp(&b.0[..len]) {
        Ordering::Equal => {}
        other => return other,
    }
    let next = |entry: &(Vec<u8>, u32, ObjectId)| match entry.0.get(len) {
        Some(&byte) => byte,
        None if entry.1 & MODE_TYPE == MODE_TREE => b'/',
        None => 0,
    };
    next(a).cmp(&next(b))
}

fn walk<P: Pool>(
    odb: &mut Odb<'_, P>,
    old: Option<ObjectId>,
    new: Option<ObjectId>,
    base: &mut Vec<u8>,
    pathspec: &Pathspec,
    limit: usize,
    changes: &mut Vec<Change>,
) -> Result<(), GitError> {
    let old_entries = match old {
        Some(id) => odb.tree(&id)?,
        None => Vec::new(),
    };
    let new_entries = match new {
        Some(id) => odb.tree(&id)?,
        None => Vec::new(),
    };
    let (mut i, mut j) = (0, 0);
    while changes.len() < limit {
        let (entry, a, b) = match (old_entries.get(i), new_entries.get(j)) {
            (Some(a), Some(b)) => match tree_order(a, b) {
                Ordering::Less => (a, Some(a), None),
                Ordering::Greater => (b, None, Some(b)),
                Ordering::Equal => (a, Some(a), Some(b)),
            },
            (Some(a), None) => (a, Some(a), None),
            (None, Some(b)) => (b, None, Some(b)),
            (None, None) => break,
        };
        i += usize::from(a.is_some());
        j += usize::from(b.is_some());
        let len = base.len();
        base.extend_from_slice(&entry.0);
        let is_tree = entry.1 & MODE_TYPE == MODE_TREE;
        if is_tree {
            let same = matches!((a, b), (Some(a), Some(b)) if a.2 == b.2);
            if !same && pathspec.dir(base) {
                base.push(b'/');
                walk(
                    odb,
                    a.map(|e| e.2),
                    b.map(|e| e.2),
                    base,
                    pathspec,
                    limit,
                    changes,
                )?;
            }
        } else {
            let side = |entry: Option<&(Vec<u8>, u32, ObjectId)>| {
                entry.map(|entry| Side {
                    mode: entry.1,
                    id: entry.2,
                })
            };
            let (old, new) = (side(a), side(b));
            if old != new && pathspec.file(base) {
                changes.push(Change {
                    path: base.clone(),
                    old,
                    new,
                    renamed: None,
                    omitted: false,
                });
            }
        }
        base.truncate(len);
    }
    Ok(())
}

impl Change {
    pub(crate) fn content<P: Pool>(
        &self,
        odb: &mut Odb<'_, P>,
        side: Option<Side>,
    ) -> Result<Rc<Vec<u8>>, GitError> {
        match side {
            None => Ok(Rc::new(Vec::new())),
            Some(side) if side.mode & MODE_TYPE == MODE_GITLINK => Ok(Rc::new(
                format!("Subproject commit {}\n", side.id).into_bytes(),
            )),
            Some(side) => odb.blob(&side.id).map_err(|error| {
                let path = self
                    .renamed
                    .as_ref()
                    .filter(|_| self.old == Some(side))
                    .map_or(&self.path, |rename| &rename.from);
                error.at_limit(&String::from_utf8_lossy(&quote(path)))
            }),
        }
    }
}

pub(crate) fn is_binary(data: &[u8]) -> bool {
    data[..data.len().min(BINARY_PROBE)].contains(&0)
}

fn line_diff<'a>(old: &'a [u8], new: &'a [u8]) -> (InternedInput<&'a [u8]>, Vec<Hunk>) {
    let input = InternedInput::new(byte_lines(old), byte_lines(new));
    let mut diff = Diff::compute(Algorithm::Myers, &input);
    diff.postprocess_lines(&input);
    let hunks = diff.hunks().collect();
    (input, hunks)
}

// git's xdi_diff trims the common tail at zero context, which moves where equivalent hunks land.
fn trim_common_tail<'a>(old: &'a [u8], new: &'a [u8], context: u32) -> (&'a [u8], &'a [u8]) {
    const BLOCK: usize = 1024;
    if context > 0 {
        return (old, new);
    }
    let smaller = old.len().min(new.len());
    let mut trimmed = 0;
    while trimmed + BLOCK <= smaller
        && old[old.len() - trimmed - BLOCK..old.len() - trimmed]
            == new[new.len() - trimmed - BLOCK..new.len() - trimmed]
    {
        trimmed += BLOCK;
    }
    let recovered = old[old.len() - trimmed..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(trimmed, |at| at + 1);
    let cut = trimmed - recovered;
    (&old[..old.len() - cut], &new[..new.len() - cut])
}

fn counts(old: &[u8], new: &[u8], context: u32) -> (u32, u32) {
    let (old, new) = trim_common_tail(old, new, context);
    let (_, hunks) = line_diff(old, new);
    hunks.iter().fold((0, 0), |(added, deleted), hunk| {
        (
            added + hunk.after.len() as u32,
            deleted + hunk.before.len() as u32,
        )
    })
}

fn quote_into(name: &[u8], out: &mut Vec<u8>) {
    for &byte in name {
        match byte {
            0x07 => out.extend_from_slice(b"\\a"),
            0x08 => out.extend_from_slice(b"\\b"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\n' => out.extend_from_slice(b"\\n"),
            0x0b => out.extend_from_slice(b"\\v"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            byte if !(0x20..0x7f).contains(&byte) => {
                out.extend_from_slice(format!("\\{byte:03o}").as_bytes());
            }
            byte => out.push(byte),
        }
    }
}

fn needs_quote(name: &[u8]) -> bool {
    name.iter()
        .any(|&byte| !(0x20..0x7f).contains(&byte) || byte == b'"' || byte == b'\\')
}

/// `name` as git's C-style quoting writes it in diff headers and porcelain status.
pub(crate) fn quote(name: &[u8]) -> Vec<u8> {
    quote_two(b"", name)
}

/// As [`quote`], and in quotes too for a space, as `git status --short` writes it.
pub(crate) fn quote_spaced(name: &[u8]) -> Vec<u8> {
    if name.contains(&b' ') && !needs_quote(name) {
        [b"\"", name, b"\""].concat()
    } else {
        quote(name)
    }
}

fn quote_two(prefix: &[u8], name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + name.len() + 2);
    if needs_quote(name) {
        out.push(b'"');
        quote_into(prefix, &mut out);
        quote_into(name, &mut out);
        out.push(b'"');
    } else {
        out.extend_from_slice(prefix);
        out.extend_from_slice(name);
    }
    out
}

/// A rename as `--numstat` and `--stat` name it, `dir/{old => new}/file`: the directories the two paths
/// share at either end are written once.
fn both_names(from: &[u8], to: &[u8]) -> Vec<u8> {
    if needs_quote(from) || needs_quote(to) {
        return [&quote(from), &b" => "[..], &quote(to)].concat();
    }
    let alike = from.iter().zip(to).take_while(|(a, b)| a == b).count();
    let prefix = from[..alike]
        .iter()
        .rposition(|&byte| byte == b'/')
        .map_or(0, |at| at + 1);
    // The suffix may start at the slash the prefix ends with, as in `dir/{ => sub}/file`.
    let floor = prefix.saturating_sub(1);
    let alike = from[floor..]
        .iter()
        .rev()
        .zip(to[floor..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = from[from.len() - alike..]
        .iter()
        .position(|&byte| byte == b'/')
        .map_or(0, |at| alike - at);
    let middle = |path: &[u8]| path[prefix..(path.len() - suffix).max(prefix)].to_vec();
    let (old, new) = (middle(from), middle(to));
    if prefix + suffix == 0 {
        return [&old, &b" => "[..], &new].concat();
    }
    [
        &from[..prefix],
        b"{",
        &old,
        b" => ",
        &new,
        b"}",
        &from[from.len() - suffix..],
    ]
    .concat()
}

fn file_patch<P: Pool>(
    odb: &mut Odb<'_, P>,
    change: &Change,
    abbrev: usize,
    options: &Options,
    out: &mut Out,
) -> Result<(), GitError> {
    let Change {
        path,
        old,
        new,
        renamed,
        ..
    } = change;
    let (old, new) = (*old, *new);
    let from = renamed.as_ref().map_or(path, |renamed| &renamed.from);
    let a_one = quote_two(b"a/", from);
    let b_two = quote_two(b"b/", path);
    let mut header = Vec::new();
    header.extend_from_slice(b"diff --git ");
    header.extend_from_slice(&a_one);
    header.push(b' ');
    header.extend_from_slice(&b_two);
    header.push(b'\n');
    let null = ObjectId::null(gix_hash::Kind::Sha1);
    let old_id = old.map_or(null, |side| side.id);
    let new_id = new.map_or(null, |side| side.id);
    let mut must_show = false;
    match (old, new) {
        (None, Some(new)) => {
            header.extend_from_slice(format!("new file mode {:06o}\n", new.mode).as_bytes());
            must_show = true;
        }
        (Some(old), None) => {
            header.extend_from_slice(format!("deleted file mode {:06o}\n", old.mode).as_bytes());
            must_show = true;
        }
        (Some(old), Some(new)) if old.mode != new.mode => {
            header.extend_from_slice(
                format!("old mode {:06o}\nnew mode {:06o}\n", old.mode, new.mode).as_bytes(),
            );
            must_show = true;
        }
        _ => {}
    }
    if let Some(Renamed { from, percent }) = renamed {
        header.extend_from_slice(format!("similarity index {percent}%\nrename from ").as_bytes());
        header.extend_from_slice(&quote(from));
        header.extend_from_slice(b"\nrename to ");
        header.extend_from_slice(&quote(path));
        header.push(b'\n');
        must_show = true;
    }
    if old_id == new_id {
        // The same bytes: a mode change or a pure rename, with nothing to read.
        return if must_show { out.put(&header) } else { Ok(()) };
    }
    let old_short = odb.abbrev(&old_id, abbrev)?;
    let new_short = odb.abbrev(&new_id, abbrev)?;
    header.extend_from_slice(format!("index {old_short}..{new_short}").as_bytes());
    let old_mode = old.map_or(0, |side| side.mode);
    let new_mode = new.map_or(0, |side| side.mode);
    if old_mode == new_mode {
        header.extend_from_slice(format!(" {old_mode:06o}").as_bytes());
    }
    header.push(b'\n');
    let label = |side: Option<Side>, label: &[u8]| -> Vec<u8> {
        if side.is_some() {
            label.to_vec()
        } else {
            b"/dev/null".to_vec()
        }
    };
    let old_label = label(old, &a_one);
    let new_label = label(new, &b_two);
    let old_data = change.content(odb, old)?;
    let new_data = change.content(odb, new)?;
    if is_binary(&old_data) || is_binary(&new_data) {
        out.put(&header)?;
        out.put(b"Binary files ")?;
        out.put(&old_label)?;
        out.put(b" and ")?;
        out.put(&new_label)?;
        out.put(b" differ\n")?;
        return Ok(());
    }
    if must_show {
        out.put(&header)?;
        header.clear();
    }
    let mut labels = Vec::new();
    for (sign, label) in [(b"--- ", &old_label), (b"+++ ", &new_label)] {
        labels.extend_from_slice(sign);
        labels.extend_from_slice(label);
        if label.contains(&b' ') {
            labels.push(b'\t');
        }
        labels.push(b'\n');
    }
    unified(
        &old_data,
        &new_data,
        options.context,
        &mut |hunk_start: bool, bytes: &[u8]| {
            if hunk_start && (!header.is_empty() || !labels.is_empty()) {
                out.put(&header)?;
                out.put(&labels)?;
                header.clear();
                labels.clear();
            }
            out.put(bytes)
        },
    )
}

fn funcname(line: &[u8]) -> Option<&[u8]> {
    let first = *line.first()?;
    if !(first.is_ascii_alphabetic() || first == b'_' || first == b'$') {
        return None;
    }
    let mut name = &line[..line.len().min(FUNCNAME_CAP)];
    while name.last().is_some_and(|&byte| is_space(byte)) {
        name = &name[..name.len() - 1];
    }
    let tail = name
        .iter()
        .rev()
        .take(4)
        .take_while(|&&byte| byte & 0xC0 == 0x80)
        .count();
    if let Some(&lead) = name.len().checked_sub(tail + 1).map(|at| &name[at]) {
        let need = match lead {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => 1,
        };
        if lead >= 0xC0 && tail + 1 < need {
            name = &name[..name.len() - tail - 1];
        }
    }
    Some(name)
}

type Emit<'a> = dyn FnMut(bool, &[u8]) -> Result<(), GitError> + 'a;

fn unified(old: &[u8], new: &[u8], context: u32, emit: &mut Emit<'_>) -> Result<(), GitError> {
    let (old, new) = trim_common_tail(old, new, context);
    let (input, hunks) = line_diff(old, new);
    let line = |token: gix_imara_diff::Token| -> &[u8] { input.interner[token] };
    let range = |start: u32, len: u32| match len {
        0 => format!("{start},0"),
        1 => format!("{}", start + 1),
        n => format!("{},{n}", start + 1),
    };
    let total = input.before.len() as u32;
    let mut text = Vec::new();
    let put = |prefix: u8, body: &[u8], text: &mut Vec<u8>| {
        text.push(prefix);
        text.extend_from_slice(body);
        if !body.ends_with(b"\n") {
            text.extend_from_slice(b"\n\\ No newline at end of file\n");
        }
    };
    let mut i = 0;
    while i < hunks.len() {
        let mut j = i;
        while j + 1 < hunks.len()
            && hunks[j + 1].before.start - hunks[j].before.end <= context.saturating_mul(2)
        {
            j += 1;
        }
        let before_start = hunks[i].before.start.saturating_sub(context);
        let after_start = hunks[i].after.start - (hunks[i].before.start - before_start);
        let before_end = hunks[j].before.end.saturating_add(context).min(total);
        let after_end = hunks[j].after.end + (before_end - hunks[j].before.end);
        text.clear();
        text.extend_from_slice(
            format!(
                "@@ -{} +{} @@",
                range(before_start, before_end - before_start),
                range(after_start, after_end - after_start)
            )
            .as_bytes(),
        );
        if let Some(name) = input.before[..before_start as usize]
            .iter()
            .rev()
            .find_map(|&token| funcname(line(token)))
        {
            text.push(b' ');
            text.extend_from_slice(name);
        }
        text.push(b'\n');
        emit(true, &text)?;
        text.clear();
        let mut at = before_start;
        for hunk in &hunks[i..=j] {
            for &token in &input.before[at as usize..hunk.before.start as usize] {
                put(b' ', line(token), &mut text);
            }
            for &token in &input.before[hunk.before.start as usize..hunk.before.end as usize] {
                put(b'-', line(token), &mut text);
            }
            for &token in &input.after[hunk.after.start as usize..hunk.after.end as usize] {
                put(b'+', line(token), &mut text);
            }
            at = hunk.before.end;
            emit(false, &text)?;
            text.clear();
        }
        for &token in &input.before[at as usize..before_end as usize] {
            put(b' ', line(token), &mut text);
        }
        emit(false, &text)?;
        i = j + 1;
    }
    Ok(())
}
