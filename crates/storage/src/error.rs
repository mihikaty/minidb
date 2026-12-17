//! The engine's error type.
//!
//! Written by hand instead of with a crate like `thiserror`, so every piece
//! is visible: the enum, `Display`, `std::error::Error`, and the `From`
//! conversion that lets `?` turn an `io::Error` into our `Error`.

use std::fmt;
use std::io;
use std::path::PathBuf;

/// Shorthand used across the crate: `Result<T>` means `Result<T, Error>`.
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// The operating system failed a read or write. May be temporary
    /// (disk full, permissions), so callers can choose to retry.
    Io(io::Error),

    /// Bytes on disk are not what we wrote: a bad checksum, an impossible
    /// length, an unknown record type. Never retry; stop and report.
    Corruption(String),

    /// The caller passed a key or value over the size limit. Nothing was
    /// written.
    TooLarge {
        what: &'static str,
        len: usize,
        max: usize,
    },

    /// Another `Db` (in this process or another) already has this
    /// directory open. Two writers appending to one log would corrupt it.
    Locked(PathBuf),

    /// An earlier write failed, so what's on disk is uncertain. Every write
    /// is refused until the database is reopened, which re-reads the log.
    Poisoned,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Corruption(msg) => write!(f, "corruption: {msg}"),
            Error::TooLarge { what, len, max } => {
                write!(f, "{what} is {len} bytes, over the {max}-byte limit")
            }
            Error::Locked(dir) => {
                write!(f, "database at {} is already open", dir.display())
            }
            Error::Poisoned => {
                write!(f, "an earlier write failed; reopen the database")
            }
        }
    }
}

impl std::error::Error for Error {
    // Exposes the underlying OS error so callers (and error-reporting
    // libraries) can walk the chain of causes.
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
