use std::collections::{BTreeMap, BTreeSet};

use gix_object::Kind;

use crate::diff::{self, MODE_TYPE, Pathspec, Side};
use crate::error::GitError;
use crate::index::{self, Entries, GITLINK};
use crate::layout::Location;
use crate::odb::Odb;
use crate::pool::{Io, Pool, is_dir, join};
use crate::run::{Out, refuse};

const TAKES: &str =
    "; it takes --short, -s or --porcelain, and paths, as in git status --short -- src/";

/// What happened to a path between two of HEAD, the index and the working tree.
#[derive(Clone, Copy)]
enum Change {
    Added,
    Modified,
    Deleted,
    TypeChanged,
}

impl Change {
    const fn letter(self) -> u8 {
        match self {
            Self::Added => b'A',
            Self::Modified => b'M',
            Self::Deleted => b'D',
            Self::TypeChanged => b'T',
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Added => "new file:   ",
            Self::Modified => "modified:   ",
            Self::Deleted => "deleted:    ",
            Self::TypeChanged => "typechange: ",
        }
    }
}

/// Paths in the byte order native git prints them in.
type Changes = BTreeMap<Vec<u8>, Change>;

#[derive(Default)]
struct Found {
    /// The index against HEAD.
    staged: Changes,
    /// The working tree against the index.
    unstaged: Changes,
    /// A directory with no tracked file stands for what is in it, with a `/` after its name.
    untracked: BTreeSet<Vec<u8>>,
}

#[derive(Clone, Copy)]
enum Form {
    Long,
    Short,
}

pub(crate) fn status<P: Pool>(
    odb: &mut Odb<'_, P>,
    root: &Io<'_, P>,
    location: Option<&Location>,
    args: &[String],
    out: &mut Out,
) -> Result<(), GitError> {
    let Some(Location {
        gitdir,
        worktree: Some(worktree),
        ..
    }) = location
    else {
        return Err(GitError::fatal("this operation must be run in a work tree"));
    };
    let mut form = Form::Long;
    let mut paths: Vec<String> = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => paths.extend(args.by_ref().cloned()),
            "-s" | "--short" | "--porcelain" | "--porcelain=v1" => form = Form::Short,
            option if option.starts_with('-') && option.len() > 1 => {
                return Err(refuse("status", arg, TAKES));
            }
            _ => paths.push(arg.clone()),
        }
    }
    let pathspec = Pathspec::parse("status", &paths)?;
    let tracked = root
        .read_file(&join(gitdir, "index"))?
        .map_or_else(|| Ok(Entries::new()), |bytes| index::read(&bytes))?;
    let head = match odb.revision("HEAD")? {
        Ok(id) => Some(
            odb.peel(id, Kind::Tree)?
                .ok_or_else(|| GitError::fatal("bad object HEAD"))?,
        ),
        // A branch with no commit yet.
        Err(_) => None,
    };
    let mut found = Found {
        staged: staged(
            diff::changes(odb, None, head, &pathspec)?,
            &tracked,
            &pathspec,
        ),
        ..Found::default()
    };
    Tree {
        io: root.at(worktree),
        tracked: &tracked,
        pathspec: &pathspec,
    }
    .compare(odb, &mut found)?;
    match form {
        Form::Short => short(&found, out),
        Form::Long => long(&found, odb.head_branch().as_deref(), head.is_none(), out),
    }
}

/// How the index differs from HEAD, whose files are `head`.
fn staged(head: Vec<diff::Change>, tracked: &Entries, pathspec: &Pathspec) -> Changes {
    let mut head: BTreeMap<Vec<u8>, Side> = head
        .into_iter()
        .filter_map(|file| Some((file.path, file.new?)))
        .collect();
    let mut changes = Changes::new();
    for (path, now) in tracked.iter().filter(|(path, _)| pathspec.file(path)) {
        let change = match head.remove(path) {
            None => Change::Added,
            Some(was) if (was.mode ^ now.mode) & MODE_TYPE != 0 => Change::TypeChanged,
            Some(was) if was.id != now.id || was.mode != now.mode => Change::Modified,
            Some(_) => continue,
        };
        changes.insert(path.clone(), change);
    }
    changes.extend(head.into_keys().map(|path| (path, Change::Deleted)));
    changes
}

/// A working tree, read through `io`, and what the index and the command line say of it.
struct Tree<'a, 'p, P: Pool> {
    io: Io<'p, P>,
    tracked: &'a Entries,
    pathspec: &'a Pathspec,
}

impl<P: Pool> Tree<'_, '_, P> {
    fn compare(&self, odb: &mut Odb<'_, P>, found: &mut Found) -> Result<(), GitError> {
        // Every tracked file is gone until the walk meets it.
        found.unstaged = self
            .tracked
            .iter()
            .filter(|(path, entry)| !entry.skip_worktree && self.pathspec.file(path))
            .map(|(path, _)| (path.clone(), Change::Deleted))
            .collect();
        let mut dirs = vec![String::new()];
        while let Some(dir) = dirs.pop() {
            for entry in self.io.list(&dir)?.unwrap_or_default() {
                if entry.name == ".git" {
                    continue;
                }
                let path = join(&dir, &entry.name);
                let was = self.tracked.get(path.as_bytes());
                if !is_dir(&entry.stat) {
                    match was {
                        None if self.pathspec.file(path.as_bytes()) => {
                            found.untracked.insert(path.into_bytes());
                        }
                        Some(_) if self.pathspec.file(path.as_bytes()) => {
                            match self.file(odb, &path, entry.stat.size)? {
                                Some(change) => found.unstaged.insert(path.into_bytes(), change),
                                None => found.unstaged.remove(path.as_bytes()),
                            };
                        }
                        _ => {}
                    }
                } else if was.is_some_and(|was| was.mode == GITLINK) {
                    // Whatever is in a submodule is its own repository's.
                    found.unstaged.remove(path.as_bytes());
                } else if self.holds_tracked(&path) {
                    if self.pathspec.dir(path.as_bytes()) {
                        dirs.push(path);
                    }
                } else if self.pathspec.whole(path.as_bytes()) {
                    // Native git doesn't list a directory in a tracked file's place: the file is
                    // deleted, and that is all it says.
                    if was.is_none() && self.holds_files(&path)? {
                        found.untracked.insert(format!("{path}/").into_bytes());
                    }
                } else if self.pathspec.dir(path.as_bytes()) && !self.is_repository(&path)? {
                    dirs.push(path);
                }
            }
        }
        Ok(())
    }

    /// How the tracked file at `path`, `size` bytes long when it was listed, differs from its
    /// index entry.
    fn file(
        &self,
        odb: &mut Odb<'_, P>,
        path: &str,
        size: u64,
    ) -> Result<Option<Change>, GitError> {
        let Some(was) = self.tracked.get(path.as_bytes()) else {
            return Ok(None);
        };
        if was.mode == GITLINK {
            return Ok(Some(Change::TypeChanged));
        }
        // Its size settles most edits without opening it.
        if !was.fits(odb, size)? {
            return Ok(Some(Change::Modified));
        }
        Ok(match self.io.open(path)? {
            None => Some(Change::Deleted),
            Some(now) if was.is_in(odb, &self.io, path, &now)? => None,
            Some(_) => Some(Change::Modified),
        })
    }

    fn holds_tracked(&self, dir: &str) -> bool {
        let under = format!("{dir}/").into_bytes();
        self.tracked
            .range(under.clone()..)
            .next()
            .is_some_and(|(path, _)| path.starts_with(&under))
    }

    /// Whether a file, or a repository of its own, is anywhere under the untracked `dir`. Empty
    /// directories don't count, as in native git.
    fn holds_files(&self, dir: &str) -> Result<bool, GitError> {
        let mut dirs = vec![dir.to_owned()];
        while let Some(dir) = dirs.pop() {
            for entry in self.io.list(&dir)?.unwrap_or_default() {
                if entry.name == ".git" {
                    if self.is_repository(&dir)? {
                        return Ok(true);
                    }
                } else if is_dir(&entry.stat) {
                    dirs.push(join(&dir, &entry.name));
                } else {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Whether `dir` is another clone or working tree, which native git never looks into.
    fn is_repository(&self, dir: &str) -> Result<bool, GitError> {
        let dotgit = join(dir, ".git");
        Ok(match self.io.stat(&dotgit)? {
            None => false,
            Some(stat) if is_dir(&stat) => self.io.stat(&join(&dotgit, "HEAD"))?.is_some(),
            Some(_) => true,
        })
    }
}

fn short(found: &Found, out: &mut Out) -> Result<(), GitError> {
    let changed: BTreeSet<&Vec<u8>> = found.staged.keys().chain(found.unstaged.keys()).collect();
    let letter = |changes: &Changes, path| changes.get(path).map_or(b' ', |change| change.letter());
    for path in changed {
        let (x, y) = (letter(&found.staged, path), letter(&found.unstaged, path));
        out.put(&[&[x, y, b' '], &diff::quote_spaced(path)[..], b"\n"].concat())?;
    }
    for path in &found.untracked {
        out.put(&[b"?? ", &diff::quote_spaced(path)[..], b"\n"].concat())?;
    }
    Ok(())
}

/// Native git's long form. A checkout this provider made has no reflog and no upstream, so there
/// is no "HEAD detached at" and no line on how far the branch is ahead.
fn long(found: &Found, branch: Option<&str>, initial: bool, out: &mut Out) -> Result<(), GitError> {
    match branch {
        Some(branch) => {
            let name = branch.strip_prefix("refs/heads/").unwrap_or(branch);
            out.put(format!("On branch {name}\n").as_bytes())?;
        }
        None => out.put(b"Not currently on any branch.\n")?,
    }
    if initial {
        out.put(b"\nNo commits yet\n\n")?;
    }
    if !found.staged.is_empty() {
        out.put(b"Changes to be committed:\n")?;
        out.put(if initial {
            b"  (use \"git rm --cached <file>...\" to unstage)\n"
        } else {
            b"  (use \"git restore --staged <file>...\" to unstage)\n"
        })?;
        changes(&found.staged, out)?;
    }
    if !found.unstaged.is_empty() {
        let deleted = found
            .unstaged
            .values()
            .any(|change| matches!(change, Change::Deleted));
        let add = if deleted { "add/rm" } else { "add" };
        out.put(
            format!(
                "Changes not staged for commit:\n  (use \"git {add} <file>...\" to update what will be committed)\n  (use \"git restore <file>...\" to discard changes in working directory)\n"
            )
            .as_bytes(),
        )?;
        changes(&found.unstaged, out)?;
    }
    if !found.untracked.is_empty() {
        out.put(b"Untracked files:\n  (use \"git add <file>...\" to include in what will be committed)\n")?;
        for path in &found.untracked {
            out.put(&[b"\t", &diff::quote(path)[..], b"\n"].concat())?;
        }
        out.put(b"\n")?;
    }
    if !found.staged.is_empty() {
        return Ok(());
    }
    out.put(if !found.unstaged.is_empty() {
        b"no changes added to commit (use \"git add\" and/or \"git commit -a\")\n"
    } else if !found.untracked.is_empty() {
        b"nothing added to commit but untracked files present (use \"git add\" to track)\n"
    } else if initial {
        b"nothing to commit (create/copy files and use \"git add\" to track)\n"
    } else {
        b"nothing to commit, working tree clean\n"
    })
}

fn changes(changes: &Changes, out: &mut Out) -> Result<(), GitError> {
    for (path, change) in changes {
        out.put(
            &[
                b"\t",
                change.label().as_bytes(),
                &diff::quote(path)[..],
                b"\n",
            ]
            .concat(),
        )?;
    }
    out.put(b"\n")
}
