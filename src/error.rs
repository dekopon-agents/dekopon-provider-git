use std::fmt;

use dekopon_provider_sdk::provider::{Code, Failure};

const FATAL: Code = Code::new("fatal").exiting(128);
const TEMPORARY: Code = Code::new("temporary").exiting(75);
const UNSUPPORTED: Code = Code::new("unsupported").exiting(129);
const READ_LIMIT: Code = Code::new("read-limit").exiting(128);
const QUOTA: Code = Code::new("quota-exceeded").exiting(128);
const ERROR: Code = Code::new("error");
const CHECK: Code = Code::new("check-failed").exiting(2);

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

    pub(crate) fn temporary(message: impl Into<String>) -> Self {
        Self {
            code: TEMPORARY,
            ..Self::fatal(message)
        }
    }

    pub(crate) fn unsupported(message: impl Into<String>) -> Self {
        Self {
            code: UNSUPPORTED,
            message: message.into(),
            keep_output: false,
        }
    }

    pub(crate) fn limit(message: impl Into<String>) -> Self {
        Self {
            code: READ_LIMIT,
            message: format!("fatal: {}", message.into()),
            keep_output: false,
        }
    }

    pub(crate) fn quota(message: impl Into<String>) -> Self {
        Self {
            code: QUOTA,
            message: format!("fatal: {}", message.into()),
            keep_output: true,
        }
    }

    pub(crate) fn usage(message: impl Into<String>) -> Self {
        Self {
            code: Code::USAGE,
            message: message.into(),
            keep_output: false,
        }
    }

    /// Native git's `error:` failures that exit 1; the message carries its own prefix.
    pub(crate) fn exit1(message: impl Into<String>) -> Self {
        Self {
            code: ERROR,
            message: message.into(),
            keep_output: true,
        }
    }

    /// `diff --check` found something. Its findings are on stdout; native git says nothing here.
    pub(crate) fn check() -> Self {
        Self {
            code: CHECK,
            message: "git diff --check: the added lines have whitespace errors or conflict markers"
                .to_owned(),
            keep_output: true,
        }
    }

    #[must_use]
    pub(crate) fn context(mut self, note: impl std::fmt::Display) -> Self {
        self.message = format!("{}\n{note}", self.message);
        self
    }

    /// Adds `note` to a refusal at a read or object limit, and to no other error.
    #[must_use]
    pub(crate) fn at_limit(self, note: &str) -> Self {
        if self.code == READ_LIMIT {
            self.context(note)
        } else {
            self
        }
    }

    pub(crate) fn ambiguous(arg: &str) -> Self {
        Self::fatal(format!(
            "ambiguous argument '{arg}': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'"
        ))
    }

    #[must_use]
    pub fn status(&self) -> u8 {
        self.code.status().get()
    }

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
