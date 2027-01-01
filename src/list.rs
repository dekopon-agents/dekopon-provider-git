use gix_object::Kind;

use crate::diff::{MODE_TREE, MODE_TYPE, Pathspec, quote};
use crate::error::GitError;
use crate::index::{self, GITLINK};
use crate::odb::Odb;
use crate::pool::{Io, Pool};
use crate::run::{Out, refuse};

fn selected(paths: &Pathspec, path: &[u8], mode: u32) -> bool {
    if mode & MODE_TYPE == GITLINK {
        paths.whole(path)
    } else {
        paths.file(path)
    }
}

fn name(out: &mut Out, path: &[u8]) -> Result<(), GitError> {
    out.put(&quote(path))?;
    out.put(b"\n")
}

pub(crate) fn files<P: Pool>(
    gitdir: &Io<'_, P>,
    args: &[String],
    out: &mut Out,
) -> Result<(), GitError> {
    let paths = match args {
        [] => Pathspec::default(),
        [dash, rest @ ..] if dash == "--" => Pathspec::literal("ls-files", rest)?,
        [arg, ..] => return Err(refuse("ls-files", arg, "; use git ls-files [-- PATH...]")),
    };
    for (path, entry) in &index::load(gitdir)? {
        if selected(&paths, path, entry.mode) {
            name(out, path)?;
        }
    }
    Ok(())
}

pub(crate) fn tree<P: Pool>(
    odb: &mut Odb<'_, P>,
    args: &[String],
    out: &mut Out,
) -> Result<(), GitError> {
    const USAGE: &str = "git ls-tree [-r] [--name-only] REV [-- PATH...]";
    let mut recursive = false;
    let mut names_only = false;
    let mut revision = None;
    let mut paths = Pathspec::default();
    for (at, arg) in args.iter().enumerate() {
        match arg.as_str() {
            "-r" => recursive = true,
            "--name-only" => names_only = true,
            "--" => {
                paths = Pathspec::literal("ls-tree", &args[at + 1..])?;
                break;
            }
            rev if !rev.starts_with('-') && revision.is_none() => revision = Some(rev),
            _ => return Err(refuse("ls-tree", arg, &format!("; use {USAGE}"))),
        }
    }
    let rev = revision.ok_or_else(|| GitError::unsupported(format!("usage: {USAGE}")))?;
    let (id, mode) = odb.resolve_with_mode(rev)?.map_err(|miss| {
        miss.advise(
            odb,
            rev,
            out.repository,
            GitError::fatal(format!(
                "Not a valid object name {rev}. Try git ls-tree HEAD"
            )),
        )
    })?;
    let root = match mode {
        None | Some(GITLINK) => odb.peel(id, Kind::Tree)?,
        Some(mode) => (mode & MODE_TYPE == MODE_TREE).then_some(id),
    }
    .ok_or_else(|| {
        odb.missing(
            rev,
            out.repository,
            GitError::fatal(format!("not a tree object: {rev}. Try git ls-tree HEAD")),
        )
    })?;

    let descend = |dir: &[u8]| {
        if recursive {
            paths.dir(dir)
        } else {
            paths.selects_children(dir)
        }
    };
    let mut path = Vec::new();
    let mut stack = vec![(0, odb.tree(&root)?.into_iter())];
    while let Some((prefix, entries)) = stack.last_mut() {
        let Some((entry, mode, id)) = entries.next() else {
            stack.pop();
            continue;
        };
        path.truncate(*prefix);
        path.extend_from_slice(&entry);
        let kind = match mode & MODE_TYPE {
            MODE_TREE if descend(&path) => {
                path.push(b'/');
                stack.push((path.len(), odb.tree(&id)?.into_iter()));
                continue;
            }
            MODE_TREE => Kind::Tree,
            GITLINK => Kind::Commit,
            _ => Kind::Blob,
        };
        if selected(&paths, &path, mode) {
            if !names_only {
                out.put(format!("{mode:06o} {kind} {id}\t").as_bytes())?;
            }
            name(out, &path)?;
        }
    }
    Ok(())
}
