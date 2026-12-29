use std::collections::BTreeSet;

use gix_hash::ObjectId;

use crate::error::GitError;
use crate::odb::refname_ok;
use crate::pool::{Io, Pool};

/// Writes a fresh repository's skeleton. `bare` decides `core.bare`; `url` is the origin, built
/// from the owner's base URL and never from an argument. The worktree holds no mode bits and no
/// symlinks, so `core.filemode` and `core.symlinks` are false.
pub(crate) fn init<P: Pool>(io: &Io<'_, P>, bare: bool, url: &str) -> Result<(), GitError> {
    for dir in [
        "",
        "objects",
        "objects/pack",
        "objects/info",
        "refs",
        "refs/heads",
        "refs/tags",
    ] {
        io.create_dirs(dir)?;
    }
    let mut config = format!(
        "[core]\n\trepositoryformatversion = 0\n\tfilemode = false\n\tbare = {bare}\n\tsymlinks = false\n"
    );
    config.push_str(&format!("[remote \"origin\"]\n\turl = {url}\n"));
    if !bare {
        config.push_str("\tfetch = +refs/heads/*:refs/remotes/origin/*\n");
    }
    io.write_file("config", config.as_bytes())
}

/// The origin URL from `config`, `[remote "origin"] url`.
pub(crate) fn origin_url<P: Pool>(io: &Io<'_, P>) -> Result<Option<String>, GitError> {
    let Some(config) = io.read_file("config")? else {
        return Ok(None);
    };
    let mut in_origin = false;
    for line in String::from_utf8_lossy(&config).lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_origin = line == "[remote \"origin\"]";
        } else if in_origin
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "url"
        {
            return Ok(Some(value.trim().to_owned()));
        }
    }
    Ok(None)
}

pub(crate) fn has_origin<P: Pool>(io: &Io<'_, P>) -> Result<bool, GitError> {
    Ok(origin_url(io)?.is_some_and(|url| !url.is_empty()))
}

pub(crate) fn write_ref<P: Pool>(
    io: &Io<'_, P>,
    name: &str,
    id: &ObjectId,
) -> Result<(), GitError> {
    if !refname_ok(name) || !name.starts_with("refs/") {
        return Err(GitError::fatal(format!("'{name}' is not a valid ref name")));
    }
    if let Some((dir, _)) = name.rsplit_once('/') {
        io.create_dirs(dir)?;
    }
    io.write_file(name, format!("{id}\n").as_bytes())
}

pub(crate) fn write_symref<P: Pool>(
    io: &Io<'_, P>,
    name: &str,
    target: &str,
) -> Result<(), GitError> {
    if !refname_ok(target) || !target.starts_with("refs/") {
        return Err(GitError::fatal(format!(
            "'{target}' is not a valid ref name"
        )));
    }
    if let Some((dir, _)) = name.rsplit_once('/') {
        io.create_dirs(dir)?;
    }
    io.write_file(name, format!("ref: {target}\n").as_bytes())
}

/// Applies a fetch's shallow-info to `shallow`, sorted as git writes it; an empty set removes
/// the file.
pub(crate) fn update_shallow<P: Pool>(
    io: &Io<'_, P>,
    current: &[ObjectId],
    shallow: &[ObjectId],
    unshallow: &[ObjectId],
) -> Result<(), GitError> {
    let mut set: BTreeSet<ObjectId> = current.iter().copied().collect();
    set.extend(shallow.iter().copied());
    for id in unshallow {
        set.remove(id);
    }
    if set.is_empty() {
        return io.remove("shallow");
    }
    if set.iter().eq(current.iter()) {
        return Ok(());
    }
    let text: String = set.iter().map(|id| format!("{id}\n")).collect();
    io.write_file("shallow", text.as_bytes())
}
