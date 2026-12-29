use crate::error::GitError;
use crate::pool::{Io, Pool, is_dir, join};

/// Joins `rel` to `base` lexically. `..` may climb inside the workspace but never above its
/// root, and an absolute path is refused: the workspace has no symlinks, so the lexical path is
/// the path.
pub(crate) fn resolve(base: &str, rel: &str) -> Option<String> {
    if rel.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// The path from directory `from` to `to`, both workspace paths, as `../` steps and names.
pub(crate) fn relative(from: &str, to: &str) -> String {
    let from: Vec<&str> = from.split('/').filter(|part| !part.is_empty()).collect();
    let to: Vec<&str> = to.split('/').filter(|part| !part.is_empty()).collect();
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut out: Vec<&str> = vec![".."; from.len() - shared];
    out.extend(&to[shared..]);
    if out.is_empty() {
        ".".to_owned()
    } else {
        out.join("/")
    }
}

/// Where a repository's pieces are: `common` holds objects, refs, `shallow` and `config`;
/// `gitdir` holds this checkout's `HEAD` and `index`; `worktree` is the checked-out tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Location {
    pub(crate) common: String,
    pub(crate) gitdir: String,
    pub(crate) worktree: Option<String>,
}

/// Finds the repository at `dir` as git does: `dir/.git` as a directory or a `gitdir:` file,
/// else `dir` itself as a bare repository. `None` when neither is there.
pub(crate) fn discover<P: Pool>(io: &Io<'_, P>, dir: &str) -> Result<Option<Location>, GitError> {
    let root = io.at("");
    let dotgit = join(dir, ".git");
    match root.stat(&dotgit)? {
        Some(stat) if is_dir(&stat) => {
            return Ok(Some(Location {
                common: dotgit.clone(),
                gitdir: dotgit,
                worktree: Some(dir.to_owned()),
            }));
        }
        Some(_) => {
            let text = root.read_file(&dotgit)?.unwrap_or_default();
            let text = String::from_utf8_lossy(&text);
            let target = text
                .trim_end()
                .strip_prefix("gitdir: ")
                .and_then(|target| resolve(dir, target))
                .ok_or_else(|| GitError::fatal(format!("invalid gitfile format: {dotgit}")))?;
            let common = match root.read_file(&join(&target, "commondir"))? {
                Some(text) => resolve(&target, String::from_utf8_lossy(&text).trim_end())
                    .ok_or_else(|| {
                        GitError::fatal(format!("'{target}/commondir' leaves the workspace"))
                    })?,
                None => target.clone(),
            };
            return Ok(Some(Location {
                common,
                gitdir: target,
                worktree: Some(dir.to_owned()),
            }));
        }
        None => {}
    }
    Ok(root.stat(&join(dir, "HEAD"))?.map(|_| Location {
        common: dir.to_owned(),
        gitdir: dir.to_owned(),
        worktree: None,
    }))
}

/// Look for a parent only to suggest an explicit -C. Never run there implicitly.
pub(crate) fn not_repository<P: Pool>(io: &Io<'_, P>, shown: &str) -> GitError {
    let mut dir = io.path("");
    let shown = if dir.is_empty() {
        "the workspace root"
    } else {
        shown
    };
    let mut message = format!("not a git repository: {shown}. Parent directories aren't searched");
    while !dir.is_empty() {
        dir.truncate(dir.rfind('/').unwrap_or(0));
        match discover(io, &dir) {
            Ok(Some(_)) => {
                let parent = if dir.is_empty() { "." } else { &dir };
                message.push_str(&format!("; use {}", crate::run::git_command(Some(parent))));
                break;
            }
            Ok(None) => {}
            Err(error) => return GitError::fatal(message).context(error),
        }
    }
    GitError::fatal(message)
}

#[cfg(test)]
mod tests {
    use super::{relative, resolve};

    #[test]
    fn paths_stay_inside_the_workspace() {
        assert_eq!(
            resolve("repos/app.git", "../base").as_deref(),
            Some("repos/base")
        );
        assert_eq!(resolve("", "a/./b/").as_deref(), Some("a/b"));
        assert_eq!(resolve("repos", "../..").as_deref(), None);
        assert_eq!(resolve("repos", "/etc").as_deref(), None);
        assert_eq!(
            relative("repos/base", "repos/app.git/worktrees/base"),
            "../app.git/worktrees/base"
        );
        assert_eq!(
            relative("repos/app.git/worktrees/base", "repos/base/.git"),
            "../../../base/.git"
        );
        assert_eq!(relative("a", "a"), ".");
    }
}
