use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::GitError;
use crate::pool::{FETCH_LIMITS, Limits, READ_LIMITS};

/// The read-only git commands `git.read` runs.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum ReadCommand {
    RevParse,
    Log,
    Show,
    Diff,
    Status,
}

impl ReadCommand {
    pub(crate) fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "rev-parse" => Self::RevParse,
            "log" => Self::Log,
            "show" => Self::Show,
            "diff" => Self::Diff,
            "status" => Self::Status,
            _ => return None,
        })
    }

    /// The way on from a refusal at a limit.
    pub(crate) const fn narrower(self) -> &'static str {
        match self {
            Self::RevParse => "",
            Self::Log => "; walk fewer commits, with -n N or a range as BASE..HEAD",
            Self::Show => "; for part of a commit, use git diff COMMIT~1 COMMIT -- PATH",
            Self::Diff => "; narrow it, for example with -- PATH",
            Self::Status => "; for part of a checkout, use git status -- PATH",
        }
    }

    /// What one call may spend. `status` reads every tracked file, as many as a checkout wrote.
    pub(crate) const fn limits(self) -> Limits {
        let hint = self.narrower();
        match self {
            Self::RevParse | Self::Log | Self::Show | Self::Diff => Limits {
                hint,
                ..READ_LIMITS
            },
            Self::Status => Limits {
                read_bytes: FETCH_LIMITS.read_bytes,
                calls: FETCH_LIMITS.calls,
                hint,
                ..READ_LIMITS
            },
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
#[schemars(
    description = "Run one read-only git command (rev-parse, log, show, diff or status) on a repository in the conversation's workspace. Nothing is written."
)]
pub struct ReadInput {
    /// The repository's or working tree's directory, as `git -C` takes it; the workspace root when absent. A leading `/` is the workspace root, so `/repo` is `repo`. No `..`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub repository: Option<String>,
    pub command: ReadCommand,
    /// The command's arguments as git takes them, for example `["BASE", "HEAD", "--", "src/"]`.
    #[serde(default)]
    #[schemars(length(max = 256))]
    pub args: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
#[schemars(
    description = "Hash piped stdin as a git blob id, as git hash-object --stdin does. No repository is read and nothing is written."
)]
pub struct HashInput {}

/// `path` from the workspace's root, which a leading `/` also names; `None` when it has a `..`.
pub(crate) fn repository_dir(path: &str) -> Option<String> {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// The directory a typed `repository` names; the workspace's root when it is absent.
pub(crate) fn directory(repository: Option<&str>) -> Result<String, GitError> {
    let path = repository.unwrap_or_default();
    repository_dir(path).ok_or_else(|| {
        GitError::fatal(format!(
            "cannot change to '{path}': '..' is not allowed in a repository path"
        ))
    })
}
