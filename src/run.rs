use std::collections::HashMap;

use gix_hash::ObjectId;
use gix_object::Kind;

use crate::error::GitError;
use crate::format::{self, DateStyle, Field, Pretty};
use crate::odb::{Commit, Odb};
use crate::pool::Pool;
use crate::revs::Miss;

/// The most a command prints; native git has no such cap.
pub const OUTPUT_CAP: usize = 8 * 1024 * 1024;

/// Standard output, held until the command finishes so a refusal writes nothing.
pub(crate) struct Out {
    pub(crate) bytes: Vec<u8>,
}

impl Out {
    pub(crate) const fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    pub(crate) fn put(&mut self, bytes: &[u8]) -> Result<(), GitError> {
        if self.bytes.len() + bytes.len() > OUTPUT_CAP {
            return Err(GitError::limit(format!(
                "the output would pass the {OUTPUT_CAP}-byte ({} MiB) output limit; nothing was written. Narrow it, for example with -- PATH",
                OUTPUT_CAP / 1024 / 1024
            )));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }
}

fn refuse(command: &str, arg: &str, hint: &str) -> GitError {
    GitError::unsupported(format!(
        "error: git {command}: '{arg}' is not supported by this provider{hint}"
    ))
}

/// Parses `-n N`, `-nN`, `-N` and `--max-count[=]N`; `None` when `arg` is not one.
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

pub(crate) fn rev_parse<P: Pool>(
    odb: &mut Odb<'_, P>,
    args: &[String],
    out: &mut Out,
) -> Result<(), GitError> {
    let mut verify = false;
    let mut short: Option<usize> = None;
    let mut revs = Vec::new();
    for arg in args {
        match arg.as_str() {
            "--verify" => verify = true,
            "--short" => {
                short = Some(0);
                verify = true;
            }
            _ if arg.starts_with("--short=") => {
                verify = true;
                let value = &arg["--short=".len()..];
                let len: usize = value.parse().map_err(|_| {
                    GitError::fatal(format!("--short expects a numerical value, not '{value}'"))
                })?;
                short = Some(len.clamp(4, 40));
            }
            _ if arg.starts_with('-') && arg.len() > 1 => {
                return Err(refuse(
                    "rev-parse",
                    arg,
                    "; it takes revisions with --verify and --short[=N]",
                ));
            }
            _ => revs.push(arg.as_str()),
        }
    }
    if verify {
        let resolved = match revs.as_slice() {
            [one] if !one.starts_with('^') && !one.contains("..") => odb.resolve(one)?.ok(),
            _ => None,
        };
        let Some(id) = resolved else {
            return Err(GitError::fatal("Needed a single revision"));
        };
        let text = shortened(odb, id, short)?;
        return out.put(format!("{text}\n").as_bytes());
    }
    for arg in revs {
        if let Some((left, right)) = arg.split_once("..")
            && !right.starts_with('.')
        {
            let left_id = odb.resolve(if left.is_empty() { "HEAD" } else { left })?;
            let right_id = odb.resolve(if right.is_empty() { "HEAD" } else { right })?;
            if let (Ok(left_id), Ok(right_id)) = (left_id, right_id) {
                let right_text = shortened(odb, right_id, short)?;
                let left_text = shortened(odb, left_id, short)?;
                out.put(format!("{right_text}\n^{left_text}\n").as_bytes())?;
                continue;
            }
            out.put(format!("{arg}\n").as_bytes())?;
            return Err(GitError::ambiguous(arg));
        }
        if arg.contains("...") {
            return Err(refuse(
                "rev-parse",
                arg,
                "; A...B (merge base) is not resolved",
            ));
        }
        let (negated, spec) = arg
            .strip_prefix('^')
            .map_or((false, arg), |rest| (true, rest));
        if let Some(base) = spec.strip_suffix("^@") {
            let commit = match odb.revision(base)? {
                Ok(id) => odb.peel(id, Kind::Commit)?,
                Err(_) => None,
            };
            let parents = match commit {
                Some(commit) => odb.commit(&commit)?.map(|c| c.parents),
                None => None,
            };
            if let Some(parents) = parents {
                for parent in parents {
                    let text = shortened(odb, parent, short)?;
                    out.put(format!("{text}\n").as_bytes())?;
                }
                continue;
            }
            out.put(format!("{arg}\n").as_bytes())?;
            return Err(GitError::ambiguous(arg));
        }
        if spec.ends_with("^!") || spec.ends_with("^-") {
            return Err(refuse("rev-parse", arg, ""));
        }
        match odb.resolve(spec)? {
            Ok(id) => {
                let text = shortened(odb, id, short)?;
                let caret = if negated { "^" } else { "" };
                out.put(format!("{caret}{text}\n").as_bytes())?;
            }
            Err(Miss::Relative) => return Err(Miss::Relative.error(arg)),
            Err(miss) => {
                out.put(format!("{arg}\n").as_bytes())?;
                return Err(miss.error(arg));
            }
        }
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

pub(crate) fn show<P: Pool>(
    odb: &mut Odb<'_, P>,
    args: &[String],
    out: &mut Out,
) -> Result<(), GitError> {
    let mut specs = Vec::new();
    for arg in args {
        match arg.as_str() {
            "--no-color" | "--no-pager" | "--no-ext-diff" | "--no-textconv" => {}
            "--" => {
                return Err(refuse(
                    "show",
                    arg,
                    "; show takes no pathspec. Use git show REV:PATH, or git diff BASE HEAD -- PATH",
                ));
            }
            _ if arg.starts_with('-') => {
                return Err(refuse("show", arg, "; it prints REV:PATH objects only"));
            }
            _ => specs.push(arg.as_str()),
        }
    }
    if specs.is_empty() {
        return Err(refuse(
            "show",
            "show",
            " without REV:PATH: showing a commit is not supported. Use git show REV:PATH, or git diff BASE HEAD",
        ));
    }
    let mut objects = Vec::with_capacity(specs.len());
    for spec in &specs {
        let id = odb.resolve(spec)?.map_err(|miss| miss.error(spec))?;
        let object = odb.object(&id)?;
        match object.kind {
            Kind::Blob | Kind::Tree => objects.push((spec, id, object)),
            Kind::Commit | Kind::Tag => {
                return Err(refuse(
                    "show",
                    spec,
                    ": showing a commit or tag is not supported. Use git show REV:PATH, or git diff BASE HEAD",
                ));
            }
        }
    }
    let mut shown_one = false;
    for (spec, id, object) in objects {
        if object.kind == Kind::Blob {
            out.put(&object.data)?;
            continue;
        }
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
        shown_one = true;
    }
    Ok(())
}

const SEEN: u8 = 1;
const UNINTERESTING: u8 = 2;
const ADDED: u8 = 4;
/// git's `SLOP`: how many extra uninteresting commits the walk reads before it stops.
const SLOP: u32 = 5;

struct Walk<'o, 'a, P: Pool> {
    odb: &'o mut Odb<'a, P>,
    flags: HashMap<ObjectId, u8>,
    commits: HashMap<ObjectId, Commit>,
    first_parent: bool,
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

    /// git's `mark_parents_uninteresting`: only through commits already parsed.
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

    /// git's `process_parents`.
    fn process_parents(&mut self, id: ObjectId, list: &mut Vec<ObjectId>) -> Result<(), GitError> {
        if self.flag(&id) & ADDED != 0 {
            return Ok(());
        }
        self.set(id, ADDED);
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

    /// git's `limit_list`, which reads until five uninteresting commits past the last
    /// interesting one.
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

struct LogOptions {
    max_count: Option<usize>,
    skip: usize,
    first_parent: bool,
    merges: Option<bool>,
    reverse: bool,
    pretty: Pretty,
    abbrev_commit: bool,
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
        pretty: Pretty::Medium,
        abbrev_commit: false,
    };
    let mut revs: Vec<&str> = Vec::new();
    let mut at = 0;
    while at < args.len() {
        let arg = args[at].as_str();
        at += 1;
        if arg == "--" {
            if at < args.len() {
                return Err(refuse(
                    "log",
                    &args[at],
                    "; log takes no pathspec. Use git diff BASE HEAD -- PATH for one path's changes",
                ));
            }
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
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
            "--oneline" => {
                options.pretty = Pretty::Oneline;
                options.abbrev_commit = true;
            }
            "--abbrev-commit" => options.abbrev_commit = true,
            "--no-abbrev-commit" => options.abbrev_commit = false,
            "--pretty" => options.pretty = Pretty::Medium,
            "--no-color"
            | "--no-decorate"
            | "--no-pager"
            | "--no-show-signature"
            | "--no-mailmap"
            | "--no-use-mailmap"
            | "--no-notes" => {}
            _ => {
                if let Some(value) = arg
                    .strip_prefix("--pretty=")
                    .or_else(|| arg.strip_prefix("--format="))
                {
                    options.pretty = Pretty::parse(value)?;
                } else if let Some(value) = arg.strip_prefix("--skip=") {
                    options.skip = value
                        .parse()
                        .map_err(|_| GitError::fatal(format!("'{value}': not an integer")))?;
                } else {
                    return Err(refuse("log", arg, ""));
                }
            }
        }
    }
    options.pretty.check()?;
    let mut walk = Walk {
        odb,
        flags: HashMap::new(),
        commits: HashMap::new(),
        first_parent: options.first_parent,
    };
    let mut start: Vec<(ObjectId, bool)> = Vec::new();
    if revs.is_empty() {
        revs.push("HEAD");
    }
    for arg in &revs {
        if arg.contains("...") {
            return Err(refuse(
                "log",
                arg,
                "; A...B (symmetric difference) is not walked. Use A..B",
            ));
        }
        if let Some((left, right)) = arg.split_once("..") {
            let left = if left.is_empty() { "HEAD" } else { left };
            let right = if right.is_empty() { "HEAD" } else { right };
            let (Ok(left_id), Ok(right_id)) = (walk.odb.revision(left)?, walk.odb.revision(right)?)
            else {
                return Err(GitError::ambiguous(arg));
            };
            let left_commit = walk.odb.peel(left_id, Kind::Commit)?;
            let right_commit = walk.odb.peel(right_id, Kind::Commit)?;
            let (Some(left_commit), Some(right_commit)) = (left_commit, right_commit) else {
                return Err(GitError::fatal(format!("Invalid revision range {arg}")));
            };
            start.push((left_commit, false));
            start.push((right_commit, true));
            continue;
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
            Err(miss) => return Err(miss.error(arg)),
        };
        let Some(commit) = walk.odb.peel(id, Kind::Commit)? else {
            return Err(match walk.odb.find(&id)? {
                None => GitError::fatal(format!("bad object {spec}")),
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
            walk.set(id, UNINTERESTING);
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
        if walk.flag(id) & UNINTERESTING != 0 {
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
    let full = |shown: &Vec<ObjectId>| options.max_count.is_some_and(|max| shown.len() >= max);
    if limited {
        for id in walk.limit(list)? {
            if full(&shown) {
                break;
            }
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
    let mut text = Vec::new();
    for (index, id) in shown.iter().enumerate() {
        if index > 0 && !options.pretty.terminates() {
            text.push(b'\n');
        }
        let commit = walk
            .commits
            .get(id)
            .cloned()
            .expect("shown commits are parsed");
        render(walk.odb, *id, &commit, &options, &mut text)?;
        if options.pretty.terminates() {
            text.push(b'\n');
        }
        out.put(&text)?;
        text.clear();
    }
    Ok(())
}

fn render<P: Pool>(
    odb: &mut Odb<'_, P>,
    id: ObjectId,
    commit: &Commit,
    options: &LogOptions,
    text: &mut Vec<u8>,
) -> Result<(), GitError> {
    let fields = format::fields(&commit.raw);
    let abbrev = |odb: &mut Odb<'_, P>, id: &ObjectId| -> Result<String, GitError> {
        let len = odb.default_abbrev()?;
        odb.abbrev(id, len)
    };
    let id_text = if options.abbrev_commit {
        abbrev(odb, &id)?
    } else {
        id.to_hex().to_string()
    };
    let (indent_expand, stop_at_blank) = match &options.pretty {
        Pretty::User { format, .. } => {
            return user_format(odb, id, commit, &fields, format, text);
        }
        Pretty::Oneline => {
            text.extend_from_slice(id_text.as_bytes());
            text.push(b' ');
            let start = text.len();
            format::subject(format::skip_blank_lines(fields.message), b" ", text);
            format::rtrim(text, start);
            return Ok(());
        }
        Pretty::Short => (false, true),
        Pretty::Medium | Pretty::Full | Pretty::Fuller => (true, false),
    };
    text.extend_from_slice(format!("commit {id_text}\n").as_bytes());
    let start = text.len();
    if commit.parents.len() > 1 {
        text.extend_from_slice(b"Merge:");
        for parent in &commit.parents {
            let short = abbrev(odb, parent)?;
            text.extend_from_slice(format!(" {short}").as_bytes());
        }
        text.push(b'\n');
    }
    let fuller = matches!(options.pretty, Pretty::Fuller);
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
                format!("{what}Date: {}\n", format::date(&ident, DateStyle::Normal)).as_bytes(),
            );
        } else if dated {
            text.extend_from_slice(
                format!("Date:   {}\n", format::date(&ident, DateStyle::Normal)).as_bytes(),
            );
        }
    };
    let medium = matches!(options.pretty, Pretty::Medium);
    user("Author", fields.author, medium || fuller, text);
    if matches!(options.pretty, Pretty::Full | Pretty::Fuller) {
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

fn user_format<P: Pool>(
    odb: &mut Odb<'_, P>,
    id: ObjectId,
    commit: &Commit,
    fields: &format::Fields<'_>,
    format: &[u8],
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
                        text.extend_from_slice(format::date(&ident, style).as_bytes());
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
