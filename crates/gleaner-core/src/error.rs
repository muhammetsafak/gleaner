//! Error type shared by the core modules.

use std::path::PathBuf;

/// Result alias for the core crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors raised by `gleaner-core`.
///
/// Messages never contain secret values.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A filesystem operation failed.
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// The config file is not valid TOML or has unknown/mistyped fields.
    ///
    /// `detail` names unknown/missing keys and the line number, but never echoes values or
    /// source text, which may contain a secret.
    #[error("cannot parse config {path}: {detail}")]
    ConfigParse { path: String, detail: String },

    /// The config parsed but a value is not acceptable.
    #[error("invalid config: {0}")]
    ConfigInvalid(String),

    /// The platform directories could not be determined.
    #[error("cannot determine application directories: {0}")]
    Paths(String),

    /// A SQLite call failed.
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    /// A schema migration failed.
    #[error("migration error: {0}")]
    Migration(#[from] refinery::Error),

    /// The shared database connection mutex was poisoned by a panic.
    #[error("database connection lock poisoned")]
    LockPoisoned,

    /// The secret store (OS keyring) failed.
    #[error("secret store error: {0}")]
    Secrets(String),
}

impl Error {
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}
