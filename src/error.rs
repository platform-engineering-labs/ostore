/// Everything this crate reports.
///
/// Each error has a code, [`Error::code`], which does not change. What is
/// written of an error is for a person, and may.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Where a store is said to be is not somewhere one can be: a URL of
    /// another kind, one with a user, a query or a fragment in it, a bucket
    /// that does not exist, or a kind of store this build was made without.
    #[error("invalid store: {0}")]
    InvalidStore(String),
    /// Text is not the key of an object, or not what keys begin with. Holds
    /// the text, and which of the two it was to be.
    #[error("{0:?} is not a valid {1}")]
    InvalidKey(String, &'static str),
    /// A store refused what was asked of it: whoever asks may not, or has
    /// credentials that cannot be used.
    #[error("access denied: {0}")]
    AccessDenied(String),
    /// Something was asked of a store that needs credentials, and the
    /// machine has none: a store that is read as anybody may read it is not
    /// written.
    #[error("access denied: {0}")]
    NoCredentials(String),
    /// What is said of an object when it is written has a name or a value
    /// that no store keeps as it is given. Holds what is wrong with it.
    #[error("invalid metadata: {0}")]
    InvalidMetadata(String),
    /// A store cannot do what was asked of it, whoever asks: a directory
    /// cannot hold an object that is named as a folder.
    #[error("{0}")]
    Unsupported(String),
    /// Reading or writing failed. The message names what it was at: a file,
    /// a directory, or the address of an object.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    /// The error's code: lowercase words joined by hyphens. It is the same
    /// in every implementation, and does not change.
    pub fn code(&self) -> &'static str {
        match self {
            Error::InvalidStore(_) => "invalid-store",
            Error::InvalidKey(..) => "invalid-key",
            Error::AccessDenied(_) => "access-denied",
            Error::NoCredentials(_) => "no-credentials",
            Error::InvalidMetadata(_) => "invalid-metadata",
            Error::Unsupported(_) => "unsupported",
            Error::Io(_) => "io",
        }
    }
}

/// The error of a read or a write of `path` that failed: `error`, saying
/// which path it was.
pub(crate) fn io_at(path: &std::path::Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
    move |error| {
        Error::Io(std::io::Error::new(
            error.kind(),
            format!("{}: {error}", path.display()),
        ))
    }
}

/// The error of a read of the object at `at` that failed part of the way:
/// what it was reading, how many bytes of it had been written to whoever
/// reads, and why it stopped.
#[cfg(any(feature = "https", feature = "s3", feature = "gcs", feature = "azure"))]
pub(crate) fn read_failed(at: &str, written: u64, why: &dyn std::fmt::Display) -> Error {
    Error::Io(std::io::Error::other(format!(
        "{at}: the read failed after {written} bytes were written: {why}"
    )))
}

/// The error of what was read of the object at `at` not being taken by
/// whoever reads it, after `written` bytes were: `error`, saying what was
/// being read.
#[cfg(any(feature = "https", feature = "s3", feature = "gcs", feature = "azure"))]
pub(crate) fn not_taken(at: &str, written: u64, error: std::io::Error) -> Error {
    Error::Io(std::io::Error::new(
        error.kind(),
        format!("{at}: what was read could not be written, after {written} bytes were: {error}"),
    ))
}
