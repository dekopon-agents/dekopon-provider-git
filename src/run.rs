use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gix_hash::ObjectId;
use gix_object::Kind;

use crate::diff::{self, Options, Pathspec, Renames};
use crate::error::GitError;
use crate::format::{self, DateStyle, Field, Pretty};
use crate::odb::{Commit, Odb};
use crate::pool::Pool;
use crate::revs::{Miss, Revisions, shorthand_base};

pub const OUTPUT_CAP: usize = 8 * 1024 * 1024;

// Held until the command finishes so a refusal writes nothing.
pub(crate) struct Out<'a> {
    pub(crate) repository: Option<&'a str>,
    pub(crate) bytes: Vec<u8>,
    pub(crate) notice: String,
    hint: &'static str,
}

impl<'a> Out<'a> {
    pub(crate) const fn new(hint: &'static str, repository: Option<&'a str>) -> Self {
        Self {
            repository,
            bytes: Vec::new(),
            notice: String::new(),
            hint,
        }
    }

    pub(crate) fn put(&mut self, bytes: &[u8]) -> Result<(), GitError> {
        if self.bytes.len() + bytes.len() > OUTPUT_CAP {
            return Err(GitError::limit(format!(
                "the output would pass the {OUTPUT_CAP}-byte ({} MiB) output limit; nothing was written{}",
                OUTPUT_CAP / 1024 / 1024,
                self.hint
            )));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }
}

const NEEDED_ONE: &str = "Needed a single revision";

pub(crate) const SHORTHAND: &str =
    "; REV^@, REV^! and REV^-N are not expanded. Name the revisions, as BASE HEAD or BASE..HEAD";

pub(crate) fn refuse(command: &str, arg: &str, hint: &str) -> GitError {
    GitError::unsupported(format!(
        "error: git {command}: '{arg}' is not supported by this provider{hint}"
    ))
}

fn count_option(arg: &str, next: Option<&String>) -> Option<(Option<String>, usize)> {
    if let Some(value) = arg.strip_prefix("--max-count=") {
        return Some((Some(value.to_owned()), 0));
    }
    if arg == "--max-count" || arg == "-n" {
        return Some((next.cloned(), 1));
    }
    if let Some(value) = arg.strip_prefix("-n") {
        return Some((Some(value.to_owned()), 0));
    }
    if arg.len() > 1 && arg[1..].bytes().all(|byte| byte.is_ascii_digit()) {
        return Some((Some(arg[1..].to_owned()), 0));
    }
    None
}

#[derive(Default)]
struct RevFormat {
    short: Option<usize>,
    abbrev_ref: bool,
}

impl RevFormat {
    fn print<P: Pool>(
        &self,
        odb: &mut Odb<'_, P>,
        id: ObjectId,
        spec: &str,
        negated: bool,
        out: &mut Out,
    ) -> Result<(), GitError> {
        let text = if self.abbrev_ref {
            // An object expression such as HEAD~1 resolves, but has no ref name.
            let Some(name) = odb.abbrev_ref(spec, &mut out.notice)? else {
                return Ok(());
            };
            name
        } else {
            shortened(odb, id, self.short)?
        };
        let caret = if negated { "^" } else { "" };
        out.put(format!("{caret}{text}\n").as_bytes())
    }
}

pub(crate) fn rev_parse<P: Pool>(
    odb: &mut Odb<'_, P>,
    worktree: Option<&str>,
    args: &[String],
    out: &mut Out,
) -> Result<(), GitError> {
    let mut verify = false;
    let mut format = RevFormat::default();
    // Only --verify (also implied by --short) defers a revision until the end.
    let mut singles = Vec::new();
    for arg in args {
        let arg = arg.as_str();
        if arg.starts_with('-') && arg.len() > 1 {
            match arg {
                "--is-shallow-repository" => {
                    let shallow = odb.io.stat("shallow")?.is_some();
                    out.put(format!("{shallow}\n").as_bytes())?;
                }
                "--is-bare-repository" => {
                    let bare = worktree.is_none() && crate::repo::is_bare(&odb.io)?;
                    out.put(format!("{bare}\n").as_bytes())?;
                }
                "--is-inside-work-tree" => {
                    out.put(format!("{}\n", worktree.is_some()).as_bytes())?;
                }
                "--show-toplevel" => {
                    let dir = worktree.ok_or_else(|| {
                        GitError::fatal("this operation must be run in a work tree")
                    })?;
                    out.put(format!("/{dir}\n").as_bytes())?;
                }
                "--abbrev-ref" => format.abbrev_ref = true,
                "--verify" => verify = true,
                "--short" => {
                    format.short = Some(0);
                    verify = true;
                }
                _ if arg.starts_with("--short=") => {
                    verify = true;
                    let value = &arg["--short=".len()..];
                    let len: usize = value.parse().map_err(|_| {
                        GitError::fatal(format!("--short expects a numerical value, not '{value}'"))
                    })?;
                    format.short = Some(len.clamp(4, 40));
                }
                _ => {
                    return Err(refuse(
                        "rev-parse",
                        arg,
                        "; use --show-toplevel for the checkout, --is-shallow-repository, --is-bare-repository or --is-inside-work-tree, or give revisions with --abbrev-ref, --verify or --short[=N]",
                    ));
                }
            }
            continue;
        }
        match odb.range(arg, false)? {
            Revisions::Other => {}
            Revisions::Missing(word, miss) => {
                let error = if verify {
                    GitError::fatal(NEEDED_ONE)
                } else {
                    out.put(format!("{arg}\n").as_bytes())?;
                    GitError::ambiguous(arg)
                };
                return Err(miss.advise(odb, word, out.repository, error));
            }
            Revisions::Range(range, from, to) => {
                if range.symmetric {
                    return Err(refuse(
                        "rev-parse",
                        arg,
                        "; A...B (merge base) is not resolved",
                    ));
                }
                format.print(odb, range.to, to, false, out)?;
                format.print(odb, range.from, from, true, out)?;
                continue;
            }
        }
        if let Some(base) = shorthand_base(arg) {
            let commit = match odb.revision(base)? {
                Ok(id) => odb.peel(id, Kind::Commit)?,
                Err(_) => None,
            };
            if let Some(commit) = commit {
                let parents = odb.commit(&commit)?.map(|c| c.parents);
                let excluded = match &arg[base.len()..] {
                    "^@" => None,
                    "^!" => Some(0),
                    without => Some(without[2..].parse().unwrap_or(1)),
                };
                match (excluded, parents) {
                    (None, Some(parents)) => {
                        for parent in parents {
                            let text = shortened(odb, parent, format.short)?;
                            out.put(format!("{text}\n").as_bytes())?;
                        }
                        continue;
                    }
                    (Some(excluded), Some(parents)) if excluded <= parents.len() => {
                        return Err(refuse(
                            "rev-parse",
                            arg,
                            "; REV^! and REV^-N are not expanded. Name the revisions",
                        ));
                    }
                    _ => {}
                }
            }
        }
        let (negated, spec) = arg
            .strip_prefix('^')
            .map_or((false, arg), |rest| (true, rest));
        match odb.resolve(spec)? {
            Ok(id) if verify => singles.push((id, spec, negated)),
            Ok(id) => format.print(odb, id, spec, negated, out)?,
            Err(miss @ Miss::Relative) => return Err(miss.error(odb, arg, out.repository)),
            Err(miss @ Miss::Cut { .. }) if verify => {
                return Err(miss.error(odb, arg, out.repository));
            }
            Err(miss) if verify => {
                return Err(miss.advise(odb, spec, out.repository, GitError::fatal(NEEDED_ONE)));
            }
            Err(miss) => {
                out.put(format!("{arg}\n").as_bytes())?;
                return Err(miss.error(odb, arg, out.repository));
            }
        }
    }
    if verify {
        let &[(id, spec, negated)] = singles.as_slice() else {
            return Err(GitError::fatal(NEEDED_ONE));
        };
        format.print(odb, id, spec, negated, out)?;
    }
    Ok(())
}

fn shortened<P: Pool>(
    odb: &mut Odb<'_, P>,
    id: ObjectId,
    short: Option<usize>,
) -> Result<String, GitError> {
    match short {
        None => Ok(id.to_hex().to_string()),
        Some(0) => {
            let len = odb.default_abbrev()?;
            odb.abbrev(&id, len)
        }
        Some(len) => odb.abbrev(&id, len),
    }
}

const SHOW_TAKES: &str = "; git show COMMIT [-- PATH...] prints the message and the patch, and takes --stat, -p, -s, --oneline, --format=, --date= and --no-renames";
const SHOW_STAT: &str = "; use --stat for native git's summary at 80 columns, or git log -1 --numstat COMMIT for exact per-file counts";
const LOG_TAKES: &str = "; it takes -n N, --skip=, --oneline, --format=, --date=, --decorate, --all, --first-parent, --merges, --no-merges, --reverse, --abbrev-commit, --name-only, --name-status, --numstat, --stat and --no-renames. For a patch use git show COMMIT [-- PATH...]";

/// How `log` and `show` print a commit's header and message.
struct Look {
    pretty: Pretty,
    abbrev_commit: bool,
    date: DateStyle,
    names: HashMap<ObjectId, Vec<String>>,
}

impl Look {
    fn new() -> Self {
        Self {
            pretty: Pretty::Medium,
            abbrev_commit: false,
            date: DateStyle::Normal,
            names: HashMap::new(),
        }
    }

    /// Takes `arg` if it is one of the options `log` and `show` share.
    fn takes(&mut self, command: &str, arg: &str) -> Result<bool, GitError> {
        match arg {
            "--oneline" => {
                self.pretty = Pretty::Oneline;
                self.abbrev_commit = true;
            }
            "--abbrev-commit" => self.abbrev_commit = true,
            "--no-abbrev-commit" => self.abbrev_commit = false,
            "--pretty" => self.pretty = Pretty::Medium,
            "--no-color"
            | "--no-show-signature"
            | "--no-mailmap"
            | "--no-use-mailmap"
            | "--no-notes" => {}
            _ => {
                if let Some(value) = arg
                    .strip_prefix("--pretty=")
                    .or_else(|| arg.strip_prefix("--format="))
                {
                    self.pretty = Pretty::parse(value)?;
                } else if arg == "--date" || arg.starts_with("--date=") {
                    self.date = arg
                        .strip_prefix("--date=")
                        .and_then(format::date_style)
                        .ok_or_else(|| {
                            refuse(
                                command,
                                arg,
                                "; it takes --date=short, --date=iso and --date=iso-strict",
                            )
                        })?;
                } else {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Check the final format, after any earlier --format or --pretty has been replaced.
    fn load_decorations<P: Pool>(
        &mut self,
        odb: &mut Odb<'_, P>,
        decorate: bool,
    ) -> Result<(), GitError> {
        if decorate || matches!(self.pretty, Pretty::User { decorate: true, .. }) {
            self.names = decorations(odb).map_err(|error| {
                error.at_limit(
                    "Decorations read every ref. Omit --decorate, %D and %d to skip that scan.",
                )
            })?;
        }
        Ok(())
    }

    /// The end of a message's last line, where the format leaves it to the command.
    const fn end(&self) -> &'static [u8] {
        if self.pretty.terminates() && !self.pretty.is_empty() {
            b"\n"
        } else {
            b""
        }
    }

    /// What native git puts between a message and the changes under it.
    const fn before_changes(&self, options: &Options) -> &'static [u8] {
        match self.pretty {
            Pretty::Oneline => b"",
            _ if self.pretty.is_empty() => b"",
            _ if options.stat && options.patch => b"---\n",
            _ => b"\n",
        }
    }
}

enum Shown<'s> {
    Blob(Rc<Vec<u8>>),
    Tree(&'s str, ObjectId),
    Commit(ObjectId, Commit),
}

/// What a commit's patch is taken against.
enum Against {
    Tree(Option<ObjectId>),
    /// A merge, with its first parent, which `--stat` compares it with. Native git's patch here
    /// is a combined diff; this provider prints none.
    Merge(ObjectId),
    /// The parent is past the end of a shallow clone. Native git takes the commit for a root and
    /// prints its whole tree as added.
    NotFetched,
}

impl Against {
    fn of<P: Pool>(odb: &mut Odb<'_, P>, commit: &Commit) -> Result<Self, GitError> {
        Ok(match commit.parents.as_slice() {
            [] if commit.cut => Self::NotFetched,
            [] => Self::Tree(None),
            [parent] => Self::Tree(Some(tree_of(odb, parent)?)),
            [first, ..] => Self::Merge(*first),
        })
    }
}

fn tree_of<P: Pool>(odb: &mut Odb<'_, P>, commit: &ObjectId) -> Result<ObjectId, GitError> {
    odb.commit(commit)?
        .map(|commit| commit.tree)
        .ok_or_else(|| GitError::fatal(format!("bad object {commit}")))
}

/// Like `log -- PATH`, show skips a commit that took all the selected paths unchanged
/// from any one parent. This also applies to `-s`, before printing even a separator.
fn touches<P: Pool>(
    odb: &mut Odb<'_, P>,
    commit: &Commit,
    paths: &Pathspec,
) -> Result<bool, GitError> {
    if commit.parents.is_empty() {
        return diff::differs(odb, None, commit.tree, paths);
    }
    for parent in &commit.parents {
        let old = tree_of(odb, parent)?;
        if !diff::differs(odb, Some(old), commit.tree, paths)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn show<P: Pool>(
    odb: &mut Odb<'_, P>,
    args: &[String],
    out: &mut Out,
) -> Result<(), GitError> {
    let mut specs = Vec::new();
    let mut paths = Pathspec::default();
    let mut look = Look::new();
    let mut renames = Renames::Find;
    // `None` after `-s`: the message alone, until a later option asks for more.
    let mut changes = Some(Options::new(renames));
    for (at, arg) in args.iter().enumerate() {
        match arg.as_str() {
            "--no-ext-diff" | "--no-textconv" | "--no-decorate" => {}
            "--no-renames" => renames = Renames::Skip,
            "-s" | "--no-patch" => changes = None,
            "--stat" => changes.get_or_insert(Options::new(renames)).stat = true,
            "-p" | "-u" | "--patch" => changes.get_or_insert(Options::new(renames)).patch = true,
            "--" => {
                paths = Pathspec::parse("show", &args[at + 1..])?;
                break;
            }
            "--name-only" | "--name-status" | "--numstat" => {
                return Err(refuse(
                    "show",
                    arg,
                    &format!("; use git log -1 {arg} COMMIT"),
                ));
            }
            _ if look.takes("show", arg)? => {}
            _ if diff::is_stat_form(arg) => return Err(refuse("show", arg, SHOW_STAT)),
            _ if arg.starts_with('-') => return Err(refuse("show", arg, SHOW_TAKES)),
            _ => specs.push(arg.as_str()),
        }
    }
    if let Some(options) = &mut changes {
        options.renames = renames;
    }
    if specs.is_empty() {
        specs.push("HEAD");
    }
    let mut objects = Vec::with_capacity(specs.len());
    let mut missing = None;
    for spec in specs {
        if shorthand_base(spec).is_some() {
            return Err(refuse(
                "show",
                spec,
                "; REV^@, REV^! and REV^-N are not expanded. Name the commit, as git show REV",
            ));
        }
        let (id, mode) = match odb.resolve_with_mode(spec)? {
            Ok(entry) => entry,
            Err(Miss::Unknown) if odb.comparison(spec, false, out.repository)?.is_some() => {
                return Err(refuse(
                    "show",
                    spec,
                    "; show takes commits, not a range. List them with git log A..B, then show each",
                ));
            }
            Err(miss) => return Err(miss.error(odb, spec, out.repository)),
        };
        let Some(object) = odb.find(&id)? else {
            if mode.is_some_and(|mode| mode != crate::index::GITLINK)
                && let Some(filter) = crate::repo::origin(&odb.io)?.filter
            {
                // Report failure for the requested file after printing the others.
                if missing.is_none() {
                    missing = Some(GitError::fatal(format!(
                        "{spec} is not here because this clone used --filter={}. Clone without --filter to read it.",
                        filter.spec
                    )));
                } else {
                    filter.notice(&mut out.notice, spec.as_bytes())?;
                }
                continue;
            }
            return Err(odb.missing(
                &id.to_string(),
                out.repository,
                GitError::fatal(format!("bad object {id}")),
            ));
        };
        objects.push(match object.kind {
            Kind::Blob => Shown::Blob(object.data),
            Kind::Tree => Shown::Tree(spec, id),
            Kind::Commit => {
                let commit = odb
                    .commit(&id)?
                    .ok_or_else(|| GitError::fatal(format!("bad object {id}")))?;
                Shown::Commit(id, commit)
            }
            Kind::Tag => {
                return Err(refuse(
                    "show",
                    spec,
                    &format!(
                        ": showing an annotated tag is not supported. Use git show '{spec}^{{commit}}' for the commit it names"
                    ),
                ));
            }
        });
    }
    let mut shown_one = false;
    let mut commits = HashSet::new();
    for object in objects {
        match object {
            Shown::Blob(data) => {
                out.put(&data)?;
                continue;
            }
            Shown::Tree(spec, id) => {
                if shown_one {
                    out.put(b"\n")?;
                }
                out.put(format!("tree {spec}\n\n").as_bytes())?;
                for (name, mode, _) in odb.tree(&id)? {
                    out.put(&name)?;
                    out.put(if mode & 0o170_000 == 0o040_000 {
                        b"/\n"
                    } else {
                        b"\n"
                    })?;
                }
            }
            Shown::Commit(id, commit) => {
                if !paths.is_empty() && !touches(odb, &commit, &paths)? {
                    continue;
                }
                if !commits.insert(id) {
                    continue;
                }
                if shown_one && !look.pretty.terminates() {
                    out.put(b"\n")?;
                }
                if commits.len() == 1 {
                    look.load_decorations(odb, false)?;
                }
                show_commit(odb, id, &commit, &look, changes.as_ref(), &paths, out)?;
            }
        }
        shown_one = true;
    }
    missing.map_or(Ok(()), Err)
}

fn show_commit<P: Pool>(
    odb: &mut Odb<'_, P>,
    id: ObjectId,
    commit: &Commit,
    look: &Look,
    options: Option<&Options>,
    paths: &Pathspec,
    out: &mut Out,
) -> Result<(), GitError> {
    let mut text = Vec::new();
    render(odb, id, commit, look, &mut text)?;
    text.extend_from_slice(look.end());
    out.put(&text)?;
    let Some(options) = options else {
        return Ok(());
    };
    let (parent, options) = match Against::of(odb, commit)? {
        Against::Tree(parent) => (parent, *options),
        Against::Merge(first) => {
            // Native git ends a merge's message with this blank line, changes or none.
            if !look.pretty.is_empty() {
                out.put(b"\n")?;
            }
            if options.patch || !options.stat {
                let git = git_command(out.repository);
                out.notice.push_str(&format!(
                    "git show: a merge prints no patch. For what it brought in: {git} diff {id}^1 {id}\n"
                ));
            }
            if !options.stat {
                return Ok(());
            }
            let mut stat = *options;
            stat.patch = false;
            (Some(tree_of(odb, &first)?), stat)
        }
        Against::NotFetched => {
            out.put(look.before_changes(&Options::new(options.renames)))?;
            out.put(b"This clone is shallow and does not hold this commit's parent, so there is no patch to show.")?;
            if let Some(fetch) = deepen(odb, out.repository, 1, id)? {
                out.put(format!(" Run {fetch}, then show it again.").as_bytes())?;
            }
            return out.put(b"\n");
        }
    };
    let changes = diff::review(odb, parent, Some(commit.tree), paths, &options, out)?;
    if changes.is_empty() {
        return Ok(());
    }
    if commit.parents.len() < 2 {
        out.put(look.before_changes(&options))?;
    }
    diff::print(odb, &changes, &options, out).map_err(|error| {
        let git = git_command(out.repository);
        let hint = if parent.is_some() {
            let renames = match options.renames {
                Renames::Find => "",
                Renames::Skip => " --no-renames",
            };
            format!("{git} diff{renames} --name-only {id}^1 {id} lists what changed; for a patch, omit --name-only and name the other files after --.")
        } else {
            format!("{git} show {id}: lists the root tree; use {git} show {id}:PATH for another file.")
        };
        error.at_limit(&hint)
    })
}

/// The names `--decorate` prints beside each commit, as native git orders them: the end of a
/// shallow clone, `HEAD` and its branch, then tags, `refs/stash`, remote branches and branches,
/// each from the last name to the first.
fn decorations<P: Pool>(odb: &mut Odb<'_, P>) -> Result<HashMap<ObjectId, Vec<String>>, GitError> {
    let mut names: HashMap<ObjectId, Vec<String>> = HashMap::new();
    for id in odb.shallow_ids()? {
        names.entry(id).or_default().push("grafted".to_owned());
    }
    let refs = odb.refs()?;
    let branch = odb.head_branch();
    if let Ok(id) = odb.revision("HEAD")? {
        let on = branch
            .as_deref()
            .and_then(|name| name.strip_prefix("refs/heads/"));
        names
            .entry(id)
            .or_default()
            .push(on.map_or_else(|| "HEAD".to_owned(), |on| format!("HEAD -> {on}")));
    }
    for (name, id) in refs.into_iter().rev() {
        let (id, shown) = if let Some(tag) = name.strip_prefix("refs/tags/") {
            let Some(commit) = odb.peel(id, Kind::Commit)? else {
                continue;
            };
            (commit, format!("tag: {tag}"))
        } else if branch.as_deref() == Some(&name) {
            continue;
        } else if let Some(short) = name
            .strip_prefix("refs/heads/")
            .or_else(|| name.strip_prefix("refs/remotes/"))
        {
            (id, short.to_owned())
        } else if name == "refs/stash" {
            (id, name)
        } else {
            continue;
        };
        names.entry(id).or_default().push(shown);
    }
    Ok(names)
}

const SEEN: u8 = 1;
const UNINTERESTING: u8 = 2;
const ADDED: u8 = 4;
/// Named on the command line as where to stop, as BASE in `BASE..HEAD`.
const BOTTOM: u8 = 8;
/// Nothing the paths name changed here, so `log -- PATH` leaves the commit out.
const SAME: u8 = 16;
const SLOP: u32 = 5;

struct Walk<'o, 'a, P: Pool> {
    odb: &'o mut Odb<'a, P>,
    flags: HashMap<ObjectId, u8>,
    commits: HashMap<ObjectId, Commit>,
    first_parent: bool,
    paths: Pathspec,
}

impl<P: Pool> Walk<'_, '_, P> {
    fn flag(&self, id: &ObjectId) -> u8 {
        self.flags.get(id).copied().unwrap_or(0)
    }

    fn set(&mut self, id: ObjectId, flag: u8) {
        *self.flags.entry(id).or_default() |= flag;
    }

    fn parse(&mut self, id: ObjectId) -> Result<Option<&Commit>, GitError> {
        if !self.commits.contains_key(&id) {
            let Some(commit) = self.odb.commit(&id)? else {
                return Ok(None);
            };
            self.commits.insert(id, commit);
        }
        Ok(self.commits.get(&id))
    }

    fn date(&self, id: &ObjectId) -> i64 {
        self.commits.get(id).map_or(0, |commit| commit.time)
    }

    fn insert_by_date(&self, list: &mut Vec<ObjectId>, id: ObjectId) {
        let date = self.date(&id);
        let at = list
            .iter()
            .position(|other| self.date(other) < date)
            .unwrap_or(list.len());
        list.insert(at, id);
    }

    fn mark_parents_uninteresting(&mut self, id: ObjectId) {
        let mut pending: Vec<ObjectId> = self
            .commits
            .get(&id)
            .map(|commit| commit.parents.clone())
            .unwrap_or_default();
        while let Some(next) = pending.pop() {
            if self.flag(&next) & UNINTERESTING != 0 {
                continue;
            }
            self.set(next, UNINTERESTING);
            if let Some(commit) = self.commits.get(&next) {
                pending.extend(commit.parents.iter().copied());
            }
        }
    }

    /// Native git's default history simplification for `-- PATH`: marks a commit that changed
    /// none of the paths, and follows a merge only to the first parent it takes them all from.
    fn simplify(&mut self, id: ObjectId) -> Result<(), GitError> {
        let Some(commit) = self.commits.get(&id) else {
            return Ok(());
        };
        let (tree, parents) = (commit.tree, commit.parents.clone());
        if parents.is_empty() {
            if !diff::differs(self.odb, None, tree, &self.paths)? {
                self.set(id, SAME);
            }
            return Ok(());
        }
        // Whether a parent is in the walk or bounds it, as opposed to lying past its end.
        let (mut any_relevant, mut relevant_change, mut other_change) = (false, false, false);
        for (nth, parent) in parents.into_iter().enumerate() {
            let relevant = self.flag(&parent) & (UNINTERESTING | BOTTOM) != UNINTERESTING;
            any_relevant |= relevant;
            if nth == 1 && self.first_parent {
                break;
            }
            let Some(old) = self.parse(parent)?.map(|commit| commit.tree) else {
                return Err(GitError::fatal(format!(
                    "cannot simplify commit {id} (because of {parent})"
                )));
            };
            if diff::differs(self.odb, Some(old), tree, &self.paths)? {
                if relevant {
                    relevant_change = true;
                } else {
                    other_change = true;
                }
            } else if relevant {
                if let Some(commit) = self.commits.get_mut(&id) {
                    commit.parents = vec![parent];
                }
                self.set(id, SAME);
                return Ok(());
            }
        }
        if !(if any_relevant {
            relevant_change
        } else {
            other_change
        }) {
            self.set(id, SAME);
        }
        Ok(())
    }

    fn process_parents(&mut self, id: ObjectId, list: &mut Vec<ObjectId>) -> Result<(), GitError> {
        if self.flag(&id) & ADDED != 0 {
            return Ok(());
        }
        self.set(id, ADDED);
        if !self.paths.is_empty() && self.flag(&id) & UNINTERESTING == 0 {
            self.simplify(id)?;
        }
        let parents = self
            .commits
            .get(&id)
            .map(|commit| commit.parents.clone())
            .unwrap_or_default();
        if self.flag(&id) & UNINTERESTING != 0 {
            for parent in parents {
                self.set(parent, UNINTERESTING);
                if self.parse(parent)?.is_none() {
                    continue;
                }
                self.mark_parents_uninteresting(parent);
                if self.flag(&parent) & SEEN != 0 {
                    continue;
                }
                self.set(parent, SEEN);
                self.insert_by_date(list, parent);
            }
            return Ok(());
        }
        for parent in parents {
            if self.parse(parent)?.is_none() {
                return Err(GitError::fatal(format!(
                    "Failed to traverse parents of commit {id}"
                )));
            }
            if self.flag(&parent) & SEEN == 0 {
                self.set(parent, SEEN);
                self.insert_by_date(list, parent);
            }
            if self.first_parent {
                break;
            }
        }
        Ok(())
    }

    fn everybody_uninteresting(&self, list: &[ObjectId]) -> bool {
        list.iter().all(|id| self.flag(id) & UNINTERESTING != 0)
    }

    fn limit(&mut self, mut list: Vec<ObjectId>) -> Result<Vec<ObjectId>, GitError> {
        let mut slop = SLOP;
        let mut date = i64::MAX;
        let mut kept = Vec::new();
        while !list.is_empty() {
            let id = list.remove(0);
            self.process_parents(id, &mut list)?;
            if self.flag(&id) & UNINTERESTING != 0 {
                self.mark_parents_uninteresting(id);
                slop = match list.first() {
                    None => 0,
                    Some(next) if date <= self.date(next) => SLOP,
                    Some(_) if !self.everybody_uninteresting(&list) => SLOP,
                    Some(_) => slop - 1,
                };
                if slop > 0 {
                    continue;
                }
                break;
            }
            date = self.date(&id);
            kept.push(id);
        }
        Ok(kept)
    }
}

pub(crate) fn deepen<P: Pool>(
    odb: &Odb<'_, P>,
    repository: Option<&str>,
    missing: u32,
    commit: ObjectId,
) -> Result<Option<String>, GitError> {
    Ok(crate::repo::has_origin(&odb.io)?.then(|| {
        format!(
            "{} fetch --deepen {missing} origin {commit}",
            git_command(repository)
        )
    }))
}

pub(crate) fn git_command(repository: Option<&str>) -> String {
    match repository {
        Some(at) if at.starts_with('-') => format!("git -C {}", shell_word(&format!("./{at}"))),
        Some(at) if !at.is_empty() => format!("git -C {}", shell_word(at)),
        _ => "git".to_owned(),
    }
}

/// `word` as a shell reads it back, quoted when it holds more than plain characters.
pub(crate) fn shell_word(word: &str) -> String {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte);
    if !word.is_empty() && word.bytes().all(plain) {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

struct LogOptions {
    max_count: Option<usize>,
    skip: usize,
    first_parent: bool,
    merges: Option<bool>,
    reverse: bool,
    decorate: bool,
    look: Look,
}

pub(crate) fn log<P: Pool>(
    odb: &mut Odb<'_, P>,
    args: &[String],
    out: &mut Out,
) -> Result<(), GitError> {
    let mut options = LogOptions {
        max_count: None,
        skip: 0,
        first_parent: false,
        merges: None,
        reverse: false,
        decorate: false,
        look: Look::new(),
    };
    let mut summary = Options::new(Renames::Find);
    let mut revs: Vec<&str> = Vec::new();
    let mut paths = Pathspec::default();
    let mut at = 0;
    while at < args.len() {
        let arg = args[at].as_str();
        at += 1;
        if arg == "--" {
            paths = Pathspec::parse("log", &args[at..])?;
            break;
        }
        if !arg.starts_with('-') || arg == "-" || arg == "--all" {
            revs.push(arg);
            continue;
        }
        if let Some((value, used)) = count_option(arg, args.get(at)) {
            at += used;
            let value = value.unwrap_or_default();
            let count: i64 = value
                .parse()
                .map_err(|_| GitError::fatal(format!("'{value}': not an integer")))?;
            options.max_count = usize::try_from(count).ok();
            continue;
        }
        match arg {
            "--first-parent" => options.first_parent = true,
            "--no-merges" => options.merges = Some(false),
            "--merges" => options.merges = Some(true),
            "--reverse" => options.reverse = true,
            "--decorate" => options.decorate = true,
            "--no-decorate" => options.decorate = false,
            _ if summary.take_summary(arg) => {}
            _ if options.look.takes("log", arg)? => {}
            _ => {
                if let Some(value) = arg.strip_prefix("--skip=") {
                    options.skip = value
                        .parse()
                        .map_err(|_| GitError::fatal(format!("'{value}': not an integer")))?;
                } else {
                    let hint = if diff::is_stat_form(arg) {
                        diff::STAT_HINT
                    } else if arg.starts_with("--decorate=") {
                        "; use --decorate or --no-decorate"
                    } else {
                        LOG_TAKES
                    };
                    return Err(refuse("log", arg, hint));
                }
            }
        }
    }
    summary.validate()?;
    let mut walk = Walk {
        odb,
        flags: HashMap::new(),
        commits: HashMap::new(),
        first_parent: options.first_parent,
        paths,
    };
    let mut start: Vec<(ObjectId, bool)> = Vec::new();
    if revs.is_empty() {
        revs.push("HEAD");
    }
    let dashdash = args.iter().any(|arg| arg == "--");
    for arg in &revs {
        if *arg == "--all" {
            let tips = every_tip(walk.odb).map_err(|error| {
                error.at_limit("--all reads every ref; name the branches you want instead.")
            })?;
            start.extend(tips.into_iter().map(|id| (id, true)));
            continue;
        }
        if let Some(range) = walk.odb.comparison(arg, dashdash, out.repository)? {
            if range.symmetric {
                return Err(refuse(
                    "log",
                    arg,
                    "; A...B (symmetric difference) is not walked. Use A..B",
                ));
            }
            let from = walk.odb.peel(range.from, Kind::Commit)?;
            let to = walk.odb.peel(range.to, Kind::Commit)?;
            let (Some(from), Some(to)) = (from, to) else {
                let id = if from.is_none() { range.from } else { range.to };
                return Err(walk.odb.missing(
                    &id.to_string(),
                    out.repository,
                    GitError::fatal(format!("Invalid revision range {arg}")),
                ));
            };
            start.push((from, false));
            start.push((to, true));
            continue;
        }
        if shorthand_base(arg).is_some() {
            return Err(refuse("log", arg, SHORTHAND));
        }
        let (positive, spec) = arg
            .strip_prefix('^')
            .map_or((true, *arg), |rest| (false, rest));
        let id = match walk.odb.revision(spec)? {
            Ok(id) => id,
            Err(Miss::Unknown) if *arg == "HEAD" && revs.len() == 1 => {
                return Err(GitError::fatal(
                    "your current branch does not have any commits yet",
                ));
            }
            Err(miss) => return Err(miss.error(odb, arg, out.repository)),
        };
        let Some(commit) = walk.odb.peel(id, Kind::Commit)? else {
            return Err(match walk.odb.find(&id)? {
                None => walk.odb.missing(
                    &id.to_string(),
                    out.repository,
                    GitError::fatal(format!("bad object {spec}")),
                ),
                Some(object) => {
                    GitError::fatal(format!("object {id} is a {}, not a commit", object.kind))
                }
            });
        };
        start.push((commit, positive));
    }
    let mut list = Vec::new();
    let mut limited = false;
    for (id, positive) in start {
        if walk.parse(id)?.is_none() {
            return Err(GitError::fatal(format!("bad object {id}")));
        }
        if !positive {
            walk.set(id, UNINTERESTING | BOTTOM);
            walk.mark_parents_uninteresting(id);
            limited = true;
        }
        if walk.flag(&id) & SEEN == 0 {
            walk.set(id, SEEN);
            list.push(id);
        }
    }
    list.sort_by_key(|id| std::cmp::Reverse(walk.date(id)));
    let wanted = |walk: &Walk<'_, '_, P>, id: &ObjectId| {
        if walk.flag(id) & (UNINTERESTING | SAME) != 0 {
            return false;
        }
        let parents = walk
            .commits
            .get(id)
            .map_or(0, |commit| commit.parents.len());
        match options.merges {
            Some(true) => parents > 1,
            Some(false) => parents <= 1,
            None => true,
        }
    };
    let mut shown = Vec::new();
    let mut skipped = 0;
    let mut walked = 0;
    let mut cut = None;
    let mut visit = |walk: &Walk<'_, '_, P>, id: &ObjectId| {
        if walk.flag(id) & UNINTERESTING != 0 {
            return;
        }
        walked += 1;
        if walk.commits.get(id).is_some_and(|commit| commit.cut) {
            cut.get_or_insert(*id);
        }
    };
    let full = |shown: &Vec<ObjectId>| options.max_count.is_some_and(|max| shown.len() >= max);
    if limited {
        for id in walk.limit(list)? {
            if full(&shown) {
                break;
            }
            visit(&walk, &id);
            if wanted(&walk, &id) {
                if skipped < options.skip {
                    skipped += 1;
                } else {
                    shown.push(id);
                }
            }
        }
    } else {
        while !full(&shown) && !list.is_empty() {
            let id = list.remove(0);
            walk.process_parents(id, &mut list)?;
            visit(&walk, &id);
            if wanted(&walk, &id) {
                if skipped < options.skip {
                    skipped += 1;
                } else {
                    shown.push(id);
                }
            }
        }
    }
    if options.reverse {
        shown.reverse();
    }
    let look = &mut options.look;
    look.load_decorations(walk.odb, options.decorate)?;
    let walked_commit = |id: &ObjectId| {
        walk.commits
            .get(id)
            .ok_or_else(|| GitError::fatal(format!("bad object {id}")))
    };
    let mut omitted_list = false;
    let mut text = Vec::new();
    for (index, id) in shown.iter().enumerate() {
        if index > 0 && !look.pretty.terminates() {
            text.push(b'\n');
        }
        let commit = walked_commit(id)?;
        render(walk.odb, *id, commit, look, &mut text)?;
        text.extend_from_slice(look.end());
        out.put(&text)?;
        text.clear();
        if !summary.has_summary() {
            continue;
        }
        let parent = match commit.parents.as_slice() {
            [] if commit.cut => {
                omitted_list = true;
                continue;
            }
            [] => None,
            [_, _, ..] if !options.first_parent => continue,
            [first, ..] => Some(walked_commit(first)?.tree),
        };
        let changes = diff::review(
            walk.odb,
            parent,
            Some(commit.tree),
            &walk.paths,
            &summary,
            out,
        )?;
        if !changes.is_empty() {
            out.put(look.before_changes(&summary))?;
            diff::print(walk.odb, &changes, &summary, out)?;
        }
    }
    if let Some(commit) = cut {
        let commits = if walked == 1 { "commit" } else { "commits" };
        out.notice.push_str(&format!(
            "git log: this clone stops here ({walked} {commits})."
        ));
        if omitted_list {
            out.notice.push_str(
                " No changes are listed at the shallow boundary because the parent is missing.",
            );
        }
        if let Some(fetch) = deepen(odb, out.repository, 200, commit)? {
            out.notice.push_str(&format!(" For older history: {fetch}"));
        }
        out.notice.push('\n');
    }
    Ok(())
}

/// The commit each ref points at, by name, then `HEAD`'s. A ref to a tree or blob has none.
fn every_tip<P: Pool>(odb: &mut Odb<'_, P>) -> Result<Vec<ObjectId>, GitError> {
    let mut tips = Vec::new();
    for (name, id) in odb.refs()? {
        if odb.find(&id)?.is_none() {
            return Err(GitError::fatal(format!("bad object {name}")));
        }
        tips.extend(odb.peel(id, Kind::Commit)?);
    }
    if let Ok(id) = odb.revision("HEAD")? {
        tips.push(id);
    }
    Ok(tips)
}

fn render<P: Pool>(
    odb: &mut Odb<'_, P>,
    id: ObjectId,
    commit: &Commit,
    look: &Look,
    text: &mut Vec<u8>,
) -> Result<(), GitError> {
    let decoration = look
        .names
        .get(&id)
        .map_or_else(String::new, |names| names.join(", "));
    let fields = format::fields(&commit.raw);
    let abbrev = |odb: &mut Odb<'_, P>, id: &ObjectId| -> Result<String, GitError> {
        let len = odb.default_abbrev()?;
        odb.abbrev(id, len)
    };
    let Look {
        pretty,
        abbrev_commit,
        date,
        ..
    } = look;
    let id_text = if *abbrev_commit {
        abbrev(odb, &id)?
    } else {
        id.to_hex().to_string()
    };
    let (indent_expand, stop_at_blank) = match pretty {
        Pretty::User { format, .. } => {
            return user_format(odb, id, commit, &fields, (format, *date), &decoration, text);
        }
        Pretty::Oneline => {
            text.extend_from_slice(id_text.as_bytes());
            parenthesized(&decoration, text);
            text.push(b' ');
            let start = text.len();
            format::subject(format::skip_blank_lines(fields.message), b" ", text);
            format::rtrim(text, start);
            return Ok(());
        }
        Pretty::Short => (false, true),
        Pretty::Medium | Pretty::Full | Pretty::Fuller => (true, false),
    };
    text.extend_from_slice(format!("commit {id_text}").as_bytes());
    parenthesized(&decoration, text);
    text.push(b'\n');
    let start = text.len();
    if commit.parents.len() > 1 {
        text.extend_from_slice(b"Merge:");
        for parent in &commit.parents {
            let short = abbrev(odb, parent)?;
            text.extend_from_slice(format!(" {short}").as_bytes());
        }
        text.push(b'\n');
    }
    let fuller = matches!(pretty, Pretty::Fuller);
    let user = |what: &str, line: &[u8], dated: bool, text: &mut Vec<u8>| {
        let ident = format::ident(line);
        text.extend_from_slice(what.as_bytes());
        text.extend_from_slice(b": ");
        if fuller {
            text.extend_from_slice(b"    ");
        }
        text.extend_from_slice(ident.name);
        text.extend_from_slice(b" <");
        text.extend_from_slice(ident.email);
        text.extend_from_slice(b">\n");
        if dated && fuller {
            text.extend_from_slice(
                format!("{what}Date: {}\n", format::date(&ident, *date)).as_bytes(),
            );
        } else if dated {
            text.extend_from_slice(format!("Date:   {}\n", format::date(&ident, *date)).as_bytes());
        }
    };
    let medium = matches!(pretty, Pretty::Medium);
    user("Author", fields.author, medium || fuller, text);
    if matches!(pretty, Pretty::Full | Pretty::Fuller) {
        user("Commit", fields.committer, fuller, text);
    }
    text.push(b'\n');
    format::remainder(
        format::skip_blank_lines(fields.message),
        stop_at_blank,
        indent_expand,
        text,
    );
    format::rtrim(text, start);
    text.push(b'\n');
    Ok(())
}

fn parenthesized(decoration: &str, text: &mut Vec<u8>) {
    if !decoration.is_empty() {
        text.extend_from_slice(b" (");
        text.extend_from_slice(decoration.as_bytes());
        text.push(b')');
    }
}

fn user_format<P: Pool>(
    odb: &mut Odb<'_, P>,
    id: ObjectId,
    commit: &Commit,
    fields: &format::Fields<'_>,
    (format, date): (&[u8], DateStyle),
    decoration: &str,
    text: &mut Vec<u8>,
) -> Result<(), GitError> {
    let mut at = 0;
    while at < format.len() {
        if format[at] != b'%' {
            let next = format[at..]
                .iter()
                .position(|&byte| byte == b'%')
                .map_or(format.len(), |offset| at + offset);
            text.extend_from_slice(&format[at..next]);
            at = next;
            continue;
        }
        let (len, field) = format::placeholder(&format[at + 1..])?;
        let abbrev = |odb: &mut Odb<'_, P>, id: &ObjectId| -> Result<String, GitError> {
            let len = odb.default_abbrev()?;
            odb.abbrev(id, len)
        };
        match field {
            Field::Verbatim => text.push(b'%'),
            Field::Literal(byte) | Field::Hex(byte) => text.push(byte),
            Field::Decorations => parenthesized(decoration, text),
            Field::DecorationsBare => text.extend_from_slice(decoration.as_bytes()),
            Field::Newline => text.push(b'\n'),
            Field::Hash => text.extend_from_slice(id.to_hex().to_string().as_bytes()),
            Field::HashAbbrev => text.extend_from_slice(abbrev(odb, &id)?.as_bytes()),
            Field::Tree => text.extend_from_slice(commit.tree.to_hex().to_string().as_bytes()),
            Field::TreeAbbrev => text.extend_from_slice(abbrev(odb, &commit.tree)?.as_bytes()),
            Field::Parents | Field::ParentsAbbrev => {
                for (index, parent) in commit.parents.iter().enumerate() {
                    if index > 0 {
                        text.push(b' ');
                    }
                    let shown = if matches!(field, Field::Parents) {
                        parent.to_hex().to_string()
                    } else {
                        abbrev(odb, parent)?
                    };
                    text.extend_from_slice(shown.as_bytes());
                }
            }
            Field::Name(author) | Field::Email(author) | Field::Date(author, _) => {
                let line = if author {
                    fields.author
                } else {
                    fields.committer
                };
                let ident = format::ident(line);
                match field {
                    Field::Name(_) => text.extend_from_slice(ident.name),
                    Field::Email(_) => text.extend_from_slice(ident.email),
                    Field::Date(_, style) => {
                        text.extend_from_slice(
                            format::date(&ident, style.unwrap_or(date)).as_bytes(),
                        );
                    }
                    _ => unreachable!("matched above"),
                }
            }
            Field::Subject => {
                format::subject(format::skip_blank_lines(fields.message), b" ", text);
            }
            Field::Body => {
                let message = format::skip_blank_lines(fields.message);
                let mut ignored = Vec::new();
                let body = format::skip_blank_lines(format::subject(message, b" ", &mut ignored));
                text.extend_from_slice(body);
            }
            Field::Raw => text.extend_from_slice(fields.message),
        }
        at += 1 + len;
    }
    Ok(())
}
