//! Errors of the storage engine.

use std::fmt;
use std::io;

/// Result with the engine's [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

/// What went wrong.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// An I/O error, with what the engine was doing.
    Io {
        /// What the engine was doing.
        context: String,
        /// The underlying error.
        source: io::Error,
    },
    /// A file does not check out (bad magic, CRC mismatch, cut short).
    Corrupt(String),
    /// The write-ahead log failed.
    Wal(qulight_wal::WalError),
    /// Bad settings or arguments.
    Invalid(String),
    /// A list without a heavy read permit needs another unsealed day.
    RowLimit,
    /// The engine stopped after an earlier error or was closed.
    Closed(String),
    /// An injected fault (tests only): the step named did not happen.
    Fault(&'static str),
    /// The remote object store failed or is not set up.
    Remote(String),
}

impl Error {
    pub(crate) fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { context, source } => write!(f, "{context}: {source}"),
            Self::Corrupt(what) => write!(f, "damaged storage file: {what}"),
            Self::Wal(e) => write!(f, "{e}"),
            Self::Invalid(what) => f.write_str(what),
            Self::RowLimit => f.write_str("multiple unsealed days require a heavy read permit"),
            Self::Closed(why) => write!(f, "storage engine stopped: {why}"),
            Self::Fault(step) => write!(f, "injected fault at {step}"),
            Self::Remote(what) => write!(f, "remote storage: {what}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Wal(e) => Some(e),
            _ => None,
        }
    }
}

impl From<qulight_wal::WalError> for Error {
    fn from(e: qulight_wal::WalError) -> Self {
        Self::Wal(e)
    }
}
