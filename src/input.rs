use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The read-only git commands `git.read` runs.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum ReadCommand {
    RevParse,
    Log,
    Show,
    Diff,
}

impl ReadCommand {
    pub(crate) fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "rev-parse" => Self::RevParse,
            "log" => Self::Log,
            "show" => Self::Show,
            "diff" => Self::Diff,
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
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
#[schemars(
    description = "Run one read-only git command (rev-parse, log, show or diff) on a bare repository in the conversation's workspace. Nothing is written."
)]
pub struct ReadInput {
    /// The bare repository's directory in the workspace, relative to its root, as `git -C` takes it; the workspace root when absent. No leading `/` and no `..`.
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

pub(crate) enum Outside {
    Absolute,
    Parent,
}

pub(crate) fn repository_dir(path: &str) -> Result<String, Outside> {
    if path.starts_with('/') {
        return Err(Outside::Absolute);
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(Outside::Parent),
            part => parts.push(part),
        }
    }
    Ok(parts.join("/"))
}
