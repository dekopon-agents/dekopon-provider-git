use std::fmt;

use dekopon_provider_sdk::provider::{Code, Failure};

const FATAL: Code = Code::new("fatal").exiting(128);
const UNSUPPORTED: Code = Code::new("unsupported").exiting(129);
const READ_LIMIT: Code = Code::new("read-limit").exiting(128);

/// A git failure: native git's exit status and stderr text, or a refusal of a form this provider
/// does not run.
#[derive(Debug)]
pub struct GitError {
    code: Code,
    message: String,
    keep_output: bool,
}

impl GitError {
    pub(crate) fn fatal(message: impl Into<String>) -> Self {
        Self {
            code: FATAL,
            message: format!("fatal: {}", message.into()),
            keep_output: true,
        }
    }

    /// Native git's exit 129: an option or form this provider refuses by name.
    pub(crate) fn unsupported(message: impl Into<String>) -> Self {
        Self {
            code: UNSUPPORTED,
            message: message.into(),
            keep_output: false,
        }
    }

    /// A per-invocation workspace limit this call would cross; nothing is written.
    pub(crate) fn limit(message: impl Into<String>) -> Self {
        Self {
            code: READ_LIMIT,
            message: format!("fatal: {}", message.into()),
            keep_output: false,
        }
    }

    pub(crate) fn ambiguous(arg: &str) -> Self {
        Self::fatal(format!(
            "ambiguous argument '{arg}': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'"
        ))
    }

    /// The exit status native git would give.
    #[must_use]
    pub fn status(&self) -> u8 {
        self.code.status().get()
    }

    /// Whether stdout written before the failure stands, as it does when native git dies.
    #[must_use]
    pub const fn keeps_output(&self) -> bool {
        self.keep_output
    }
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Failure for GitError {
    fn code(&self) -> Code {
        self.code
    }
}
