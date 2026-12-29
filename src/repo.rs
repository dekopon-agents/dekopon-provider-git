use std::collections::BTreeSet;

use gix_hash::ObjectId;

use crate::error::GitError;
use crate::odb::refname_ok;
use crate::pool::{Io, Pool};

pub(crate) struct BlobLimit {
    pub(crate) spec: String,
    pub(crate) bytes: u64,
    pub(crate) label: String,
}

impl BlobLimit {
    pub(crate) fn notice(&self, out: &mut String, path: &[u8]) -> Result<(), GitError> {
        let quoted = crate::diff::quote(path);
        let name = String::from_utf8_lossy(&quoted);
        out.push_str(&format!("{name} is not here (--filter={}).\n", self.spec));
        if out.len() > crate::OUTPUT_CAP {
            return Err(GitError::limit(
                "the omitted file names exceed the output limit. Name fewer paths",
            ));
        }
        Ok(())
    }

    pub(crate) fn parse(spec: &str) -> Result<Self, GitError> {
        let invalid = || {
            GitError::unsupported(format!(
                "error: unsupported filter '{spec}'. Use --filter=blob:limit=N with bytes, k or m, as in --filter=blob:limit=100k"
            ))
        };
        let value = spec.strip_prefix("blob:limit=").ok_or_else(invalid)?;
        let (digits, scale, unit) = if let Some(n) = value.strip_suffix(['k', 'K']) {
            (n, 1024, "KiB")
        } else if let Some(n) = value.strip_suffix(['m', 'M']) {
            (n, 1024 * 1024, "MiB")
        } else {
            (value, 1, "bytes")
        };
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        let count = digits
            .parse::<u64>()
            .map_err(|error| invalid().context(error))?;
        Ok(Self {
            spec: spec.to_owned(),
            bytes: count.checked_mul(scale).ok_or_else(invalid)?,
            label: format!("{count} {unit}"),
        })
    }
}

/// Writes a fresh repository's skeleton. `bare` decides `core.bare`; `url` is the origin, built
/// from the owner's base URL and never from an argument. The worktree holds no mode bits and no
/// symlinks, so `core.filemode` and `core.symlinks` are false.
pub(crate) fn init<P: Pool>(
    io: &Io<'_, P>,
    bare: bool,
    url: &str,
    filter: Option<&BlobLimit>,
) -> Result<(), GitError> {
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
    if let Some(filter) = filter {
        config.push_str(&format!("\tpartialclonefilter = {}\n", filter.spec));
    }
    if !bare {
        config.push_str("\tfetch = +refs/heads/*:refs/remotes/origin/*\n");
    }
    io.write_file("config", config.as_bytes())
}

fn section<'a>(config: &'a str, header: &str) -> impl Iterator<Item = (&'a str, &'a str)> {
    let mut active = false;
    config.lines().filter_map(move |line| {
        let line = line.trim();
        if line.starts_with('[') {
            active = line == header;
        } else if active && let Some((key, value)) = line.split_once('=') {
            return Some((key.trim(), value.trim()));
        }
        None
    })
}

/// When opened directly, a checkout's .git directory is outside the work tree but isn't bare.
pub(crate) fn is_bare<P: Pool>(io: &Io<'_, P>) -> Result<bool, GitError> {
    let Some(config) = io.read_file("config")? else {
        return Ok(true);
    };
    let config = String::from_utf8_lossy(&config);
    let value = section(&config, "[core]")
        .filter_map(|(key, value)| key.eq_ignore_ascii_case("bare").then_some(value))
        .last();
    Ok(value.is_none_or(|value| {
        !matches!(
            value.to_ascii_lowercase().as_str(),
            "false" | "no" | "off" | "0" | ""
        )
    }))
}

#[derive(Default)]
pub(crate) struct Origin {
    pub(crate) url: Option<String>,
    pub(crate) filter: Option<BlobLimit>,
}

pub(crate) fn origin<P: Pool>(io: &Io<'_, P>) -> Result<Origin, GitError> {
    let mut origin = Origin::default();
    let Some(config) = io.read_file("config")? else {
        return Ok(origin);
    };
    for (key, value) in section(&String::from_utf8_lossy(&config), "[remote \"origin\"]") {
        match key {
            "url" if origin.url.is_none() => origin.url = Some(value.to_owned()),
            "partialclonefilter" => origin.filter = Some(BlobLimit::parse(value)?),
            _ => {}
        }
    }
    Ok(origin)
}

pub(crate) fn has_origin<P: Pool>(io: &Io<'_, P>) -> Result<bool, GitError> {
    Ok(origin(io)?.url.is_some_and(|url| !url.is_empty()))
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
