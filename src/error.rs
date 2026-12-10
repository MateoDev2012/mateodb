//! Error types returned by MateoDB.

use std::fmt;
use std::io;
use std::path::PathBuf;

/// Convenient result alias used across the crate.
pub type Result<T> = std::result::Result<T, MateoDBError>;

/// Errors that can happen while using MateoDB.
#[derive(Debug)]
pub enum MateoDBError {
    /// An underlying I/O operation failed.
    Io(io::Error),
    /// A JSON value could not be serialized or deserialized.
    Json(serde_json::Error),
    /// The write-ahead log contains a line that is not valid JSON.
    Corrupt {
        /// Path of the corrupted WAL file.
        path: PathBuf,
        /// One-based line number of the corrupted record.
        line: usize,
        /// Human readable explanation.
        message: String,
    },
    /// A transaction is already open.
    TransactionAlreadyActive,
    /// No transaction is open.
    NoActiveTransaction,
    /// The operation cannot run while a transaction is open.
    TransactionOpen,
}

impl fmt::Display for MateoDBError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Json(err) => write!(f, "JSON error: {err}"),
            Self::Corrupt {
                path,
                line,
                message,
            } => write!(
                f,
                "corrupt WAL at {} line {line}: {message}",
                path.display()
            ),
            Self::TransactionAlreadyActive => write!(f, "a transaction is already active"),
            Self::NoActiveTransaction => write!(f, "no active transaction"),
            Self::TransactionOpen => {
                write!(
                    f,
                    "cannot perform this operation while a transaction is open"
                )
            }
        }
    }
}

impl std::error::Error for MateoDBError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Corrupt { .. }
            | Self::TransactionAlreadyActive
            | Self::NoActiveTransaction
            | Self::TransactionOpen => None,
        }
    }
}

impl From<io::Error> for MateoDBError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for MateoDBError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}
