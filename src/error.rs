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
    /// The remote server returned an error response.
    Remote {
        /// HTTP status code.
        status: u16,
        /// Error message returned by the server.
        message: String,
    },
    /// Encryption or decryption failed.
    Crypto(String),
    /// The on-disk format is not supported by this build.
    Format(String),
    /// The requested savepoint does not exist.
    SavepointNotFound(String),
    /// A key changed between the transaction snapshot and its commit.
    Conflict {
        /// Collection of the conflicting key.
        collection: String,
        /// Conflicting key.
        key: String,
    },
    /// A Serializable transaction read a collection that changed before it
    /// committed.
    SerializationConflict(String),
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
            Self::Conflict { collection, key } => {
                write!(f, "write conflict on {collection}/{key}")
            }
            Self::SerializationConflict(collection) => write!(
                f,
                "serialization conflict on {collection}: it changed since the transaction started"
            ),
            Self::Remote { status, message } => {
                write!(f, "remote error {status}: {message}")
            }
            Self::Crypto(message) => write!(f, "crypto error: {message}"),
            Self::Format(message) => write!(f, "unsupported storage format: {message}"),
            Self::SavepointNotFound(name) => write!(f, "savepoint not found: {name}"),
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
            | Self::TransactionOpen
            | Self::Conflict { .. }
            | Self::SerializationConflict(_)
            | Self::Remote { .. }
            | Self::Crypto(_)
            | Self::Format(_)
            | Self::SavepointNotFound(_) => None,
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
