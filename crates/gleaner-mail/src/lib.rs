//! Gleaner mail pipeline: the `MailSource` trait, IMAP adapter, AI routing policy (ADR-008),
//! triage, digest and drafts.
//!
//! Phase 06 provides the account model ([`account`]), the IMAP source ([`imap`]), message
//! parsing ([`parse`]), local storage ([`store`]), the sync loop ([`sync`]) and the provider
//! policy gate ([`policy`]). Triage, drafts and write-back arrive in later phases.
//!
//! The `it-greenmail` feature enables integration tests that need a running GreenMail server.

pub mod account;
pub mod imap;
pub mod parse;
pub mod policy;
pub mod source;
pub mod store;
pub mod sync;

pub use account::{Account, AccountConfig, AuthMethod, Credentials, Security};
pub use imap::ImapSource;
pub use policy::{NewRule, PolicyDecision, PolicyRule, PolicyStore};
pub use source::{
    Capabilities, Checkpoint, FetchBatch, FetchLimits, FetchedMessage, FolderInfo, MailSource,
};
pub use store::{MailStore, StoredMessage};
pub use sync::{SyncReport, sync_account, sync_imap_account};

/// Result alias for the mail crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors raised by `gleaner-mail`.
///
/// Messages never contain passwords, tokens or message content.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// An account definition is not acceptable.
    #[error("invalid account: {0}")]
    InvalidAccount(String),

    /// A policy rule is not acceptable.
    #[error("invalid policy rule: {0}")]
    InvalidRule(String),

    /// The account does not exist.
    #[error("account {0} not found")]
    AccountNotFound(i64),

    /// The TCP connection could not be established or broke.
    #[error("connection error: {0}")]
    Connection(String),

    /// The TLS handshake or its configuration failed.
    #[error("TLS error: {0}")]
    Tls(String),

    /// The server rejected the credentials, or none are available.
    #[error("authentication failed: {0}")]
    Auth(String),

    /// The IMAP server answered with an error or an unexpected response.
    #[error("IMAP error: {0}")]
    Imap(String),

    /// The operation is not available for this source yet.
    #[error("not supported: {0}")]
    Unsupported(&'static str),

    /// A core-crate failure (database, secret store).
    #[error(transparent)]
    Core(#[from] gleaner_core::Error),

    /// A SQLite call failed.
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
}

/// Runs `f` with the shared connection, keeping this crate's error type intact.
pub(crate) fn run_db<T>(
    db: &gleaner_core::Database,
    f: impl FnOnce(&mut rusqlite::Connection) -> Result<T>,
) -> Result<T> {
    db.with_conn(|conn| Ok(f(conn)))?
}
