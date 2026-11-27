//! Gleaner mail pipeline: the `MailSource` trait, IMAP adapter, AI routing policy (ADR-008),
//! triage, digest and drafts.
//!
//! Phase 06 provides the account model ([`account`]), the IMAP source ([`imap`]), message
//! parsing ([`parse`]), local storage ([`store`]), the sync loop ([`sync`]) and the provider
//! policy gate ([`policy`]). Phase 07 adds triage ([`triage`]), the daily digest ([`digest`])
//! and [`Pipeline::run_cycle`], the one call the scheduler makes. Phase 09 adds reply drafts
//! ([`drafts`]): the AI writes a first draft, the owner edits it, and it can be stored in the
//! account's Drafts folder. Phase 11 adds label write-back ([`writeback`]): the triage category
//! can appear in the owner's mail client as a Gmail label or an IMAP keyword, per account and
//! off by default. Nothing in this crate sends mail.
//!
//! The `it-greenmail` feature enables integration tests that need a running GreenMail server.

pub mod account;
pub mod digest;
pub mod drafts;
pub mod imap;
pub mod parse;
pub mod policy;
mod prompts;
pub mod source;
pub mod store;
pub mod sync;
pub mod triage;
pub mod writeback;

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use gleaner_ai::Registry;
use gleaner_core::config::MailConfig;
use gleaner_core::{Database, Secrets};

pub use account::{Account, AccountConfig, AuthMethod, Credentials, Security};
pub use digest::{
    Digest, DigestItem, DigestReport, DigestSection, DigestStore, Digester, MAX_ITEMS_PER_SECTION,
};
pub use drafts::{Draft, DraftStatus, DraftStore, Drafter};
pub use imap::ImapSource;
pub use policy::{NewRule, PolicyDecision, PolicyRule, PolicyStore};
pub use source::{
    Capabilities, Checkpoint, FetchBatch, FetchLimits, FetchedMessage, FolderInfo, MailSource,
    WritableFolder,
};
pub use store::{MailStore, StoredMessage};
pub use sync::{SyncReport, sync_account, sync_imap_account};
pub use triage::{
    Category, MAX_ATTEMPTS, Triage, TriageReport, TriageStatus, TriageStore, TriagedMessage,
    Triager,
};
pub use writeback::{AccountWriteback, PendingMark, WritebackStore};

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

    /// Stored triage or digest data cannot be read back.
    #[error("triage data error: {0}")]
    Triage(String),

    /// The account does not exist.
    #[error("account {0} not found")]
    AccountNotFound(i64),

    /// The message does not exist.
    #[error("message {0} not found")]
    MessageNotFound(i64),

    /// The draft does not exist.
    #[error("draft {0} not found")]
    DraftNotFound(i64),

    /// The provider policy (ADR-008) allows no AI provider for this message.
    #[error("message {0} may not be processed by AI: the provider policy blocks it")]
    AiBlocked(i64),

    /// A draft is not acceptable or is in the wrong state for the operation.
    #[error("draft error: {0}")]
    Draft(String),

    /// The AI layer failed or answered with something unusable. Never carries mail content.
    #[error("AI error: {0}")]
    Ai(String),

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

/// Opens a [`MailSource`] for an account. The pipeline asks it once per account and cycle;
/// tests plug in an in-memory source.
#[async_trait]
pub trait SourceConnector: Send + Sync {
    async fn connect(&self, account: &Account) -> Result<Box<dyn MailSource>>;
}

/// Connects to the account's IMAP server with the password from the secret store.
pub struct ImapConnector {
    secrets: Secrets,
}

impl ImapConnector {
    pub fn new(secrets: Secrets) -> Self {
        Self { secrets }
    }
}

#[async_trait]
impl SourceConnector for ImapConnector {
    async fn connect(&self, account: &Account) -> Result<Box<dyn MailSource>> {
        let credentials = account::load_credentials(account, &self.secrets)?;
        let source = ImapSource::connect(&account.config, &credentials).await?;
        Ok(Box::new(source))
    }
}

/// What a cycle did for one account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountCycle {
    pub account_id: i64,
    /// New messages stored.
    pub inserted: u32,
    /// Of those, how many the policy blocks from AI.
    pub blocked: u32,
    /// The sync failure, when it failed; the account's `last_error` carries it too.
    pub error: Option<String>,
}

/// What [`Pipeline::run_cycle`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CycleReport {
    pub accounts: Vec<AccountCycle>,
    pub triage: TriageReport,
    /// Label write-back, one entry per account that had something to do or failed.
    pub writeback: Vec<AccountWriteback>,
}

type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// The mail pipeline the scheduler drives: sync every enabled account, then triage what is new.
pub struct Pipeline {
    store: MailStore,
    triager: Triager,
    digester: Digester,
    drafter: Drafter,
    writeback: WritebackStore,
    connector: Arc<dyn SourceConnector>,
    config: MailConfig,
    /// Serializes cycles within this process, so two callers never triage the same mail twice
    /// or overspend the daily call limit.
    cycle_lock: tokio::sync::Mutex<()>,
    clock: Clock,
}

impl Pipeline {
    /// Builds the pipeline with the IMAP connector.
    pub fn new(
        db: Database,
        registry: Arc<Registry>,
        config: MailConfig,
        secrets: Secrets,
    ) -> Self {
        Self::with_connector(db, registry, config, Arc::new(ImapConnector::new(secrets)))
    }

    /// Builds the pipeline with a custom source connector (tests).
    pub fn with_connector(
        db: Database,
        registry: Arc<Registry>,
        config: MailConfig,
        connector: Arc<dyn SourceConnector>,
    ) -> Self {
        let store = MailStore::new(db.clone());
        let triage_store = TriageStore::new(store.clone());
        let policy = PolicyStore::new(db);
        let drafter = Drafter::new(
            DraftStore::new(store.clone()),
            policy.clone(),
            Arc::clone(&registry),
            Arc::clone(&connector),
            config.clone(),
        );
        Self {
            triager: Triager::new(
                triage_store.clone(),
                policy.clone(),
                Arc::clone(&registry),
                config.clone(),
            ),
            digester: Digester::new(triage_store, policy, registry, config.clone()),
            drafter,
            writeback: WritebackStore::new(&store),
            store,
            connector,
            config,
            cycle_lock: tokio::sync::Mutex::new(()),
            clock: Arc::new(Utc::now),
        }
    }

    /// Replaces the clock (tests pin it so the daily call limit and the digest day are stable).
    pub fn with_clock(mut self, clock: impl Fn() -> DateTime<Utc> + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }

    pub fn store(&self) -> &MailStore {
        &self.store
    }

    pub fn triage_store(&self) -> &TriageStore {
        self.triager.store()
    }

    pub fn digest_store(&self) -> &DigestStore {
        self.digester.store()
    }

    /// Stored reply drafts: read, list, edit, delete.
    pub fn draft_store(&self) -> &DraftStore {
        self.drafter.store()
    }

    /// The per-account label write-back switch (off by default) and what was written.
    pub fn writeback_store(&self) -> &WritebackStore {
        &self.writeback
    }

    /// The drafter itself, for callers that need to pass their own timestamp.
    pub fn drafter(&self) -> &Drafter {
        &self.drafter
    }

    /// Writes a reply draft for a message. The provider policy applies; a blocked message is
    /// refused with [`Error::AiBlocked`] before any provider is called. Drafts are only ever
    /// written on request, never by [`Pipeline::run_cycle`].
    pub async fn generate_draft(&self, message_id: i64) -> Result<Draft> {
        self.drafter.generate_draft(message_id, self.now()).await
    }

    /// Stores a draft in the account's Drafts folder. The message is not sent.
    pub async fn save_draft_to_mailbox(&self, draft_id: i64) -> Result<Draft> {
        self.drafter.save_to_mailbox(draft_id, self.now()).await
    }

    /// One scheduler tick: sync every enabled account, then run triage (which applies the
    /// provider policy to each new message before any AI call).
    ///
    /// A failing account does not stop the others, and mail that is already stored is triaged
    /// even when every sync failed. Last comes label write-back for the accounts that turned it
    /// on; its failures are reported in [`CycleReport::writeback`] and never fail the cycle.
    pub async fn run_cycle(&self) -> Result<CycleReport> {
        let _guard = self.cycle_lock.lock().await;
        let limits = FetchLimits::with_max_body_bytes(self.config.max_body_bytes);

        let mut accounts = Vec::new();
        for account in self
            .store
            .list_accounts()?
            .into_iter()
            .filter(|account| account.enabled)
        {
            let synced = async {
                let mut source = self.connector.connect(&account).await?;
                let report = sync_account(source.as_mut(), &self.store, &account, &limits).await;
                source.close().await;
                report
            }
            .await;
            accounts.push(match synced {
                Ok(report) => AccountCycle {
                    account_id: account.id,
                    inserted: report.inserted(),
                    blocked: report.blocked(),
                    error: report.errors().first().cloned(),
                },
                Err(error) => {
                    tracing::warn!(account = account.id, "mail sync failed: {error}");
                    let message = error.to_string();
                    self.store.record_sync_result(account.id, Some(&message))?;
                    AccountCycle {
                        account_id: account.id,
                        inserted: 0,
                        blocked: 0,
                        error: Some(message),
                    }
                }
            });
        }

        let triage = self.triager.run(self.now()).await?;

        // Label write-back follows triage, so the marks show this cycle's classification.
        let stamp = self
            .now()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let mut writeback = Vec::new();
        for account in self
            .store
            .list_accounts()?
            .into_iter()
            .filter(|account| account.enabled)
        {
            if let Some(report) =
                writeback::run_account(self.connector.as_ref(), &self.writeback, &account, &stamp)
                    .await
            {
                writeback.push(report);
            }
        }
        Ok(CycleReport {
            accounts,
            triage,
            writeback,
        })
    }

    /// Writes the digest of `day` (today, UTC, when `None`) from the mails triaged that day.
    pub async fn digest(&self, day: Option<NaiveDate>) -> Result<DigestReport> {
        let _guard = self.cycle_lock.lock().await;
        let now = self.now();
        self.digester
            .generate(day.unwrap_or_else(|| now.date_naive()), now)
            .await
    }
}
