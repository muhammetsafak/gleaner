//! The mail source abstraction (ADR-005).
//!
//! Everything that reads mail goes through [`MailSource`], so IMAP is one implementation and
//! further providers (for example a Graph API source) can follow. The write methods (labels,
//! flags and keywords, drafts) default to [`Error::Unsupported`](crate::Error::Unsupported);
//! a source overrides what its server can do and says so in [`Capabilities`].

use async_trait::async_trait;

use crate::Result;
use crate::parse::ParsedMessage;

/// What a source can do beyond reading. Write-back is a bonus that depends on the server
/// (ADR-005); the Gleaner page itself is always the primary triage view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Capabilities {
    /// Labels or categories can be attached to a message (Gmail `X-GM-LABELS`).
    pub labels: bool,
    /// Standard flags and keywords can be set on a message. Whether a folder takes new
    /// keywords is per folder; see [`MailSource::open_for_write`].
    pub flags: bool,
    /// Draft messages can be stored in the mailbox.
    pub drafts: bool,
}

/// A folder (mailbox) reported by the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderInfo {
    /// Name exactly as the server reports it (IMAP modified UTF-7 for non-ASCII names).
    pub name: String,
    /// Hierarchy delimiter, if the server has a hierarchy.
    pub delimiter: Option<String>,
    /// `false` for containers that cannot hold messages.
    pub selectable: bool,
}

/// A folder opened for writing: what the server says about it right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WritableFolder {
    /// Current `UIDVALIDITY`; UIDs stored earlier only mean something while it is unchanged.
    pub uid_validity: u32,
    /// New keywords can be stored in this folder (IMAP `PERMANENTFLAGS` allows them).
    pub keywords: bool,
}

/// Where the previous sync of one folder stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checkpoint {
    /// `UIDVALIDITY` the UIDs below belong to.
    pub uid_validity: u32,
    /// Highest UID that was already processed.
    pub last_uid: u32,
}

/// Bounds that keep a sync cheap and a message small.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchLimits {
    /// Maximum number of body bytes kept per message (`mail.max_body_bytes`).
    pub max_body_bytes: usize,
    /// Messages larger than this are stored with headers only.
    pub max_message_bytes: u32,
    /// First sync of a folder (or after a `UIDVALIDITY` reset) takes only this many of the
    /// newest messages; history is not backfilled.
    pub initial_messages: u32,
    /// Maximum number of messages returned by one [`MailSource::fetch_new`] call.
    pub batch_size: u32,
}

impl FetchLimits {
    /// Default limits with the configured body size.
    pub fn with_max_body_bytes(max_body_bytes: u32) -> Self {
        Self {
            max_body_bytes: max_body_bytes as usize,
            ..Self::default()
        }
    }
}

impl Default for FetchLimits {
    fn default() -> Self {
        Self {
            max_body_bytes: 64 * 1024,
            max_message_bytes: 5 * 1024 * 1024,
            initial_messages: 200,
            batch_size: 100,
        }
    }
}

/// One message as returned by a source, already parsed.
#[derive(Debug, Clone, PartialEq)]
pub struct FetchedMessage {
    pub uid: u32,
    /// RFC 822 size reported by the server, in bytes.
    pub size: u32,
    /// The `\Seen` flag at fetch time.
    pub seen: bool,
    /// Server receive time (`INTERNALDATE`), RFC 3339 in UTC.
    pub received_at: Option<String>,
    pub message: ParsedMessage,
}

/// Result of one [`MailSource::fetch_new`] call.
#[derive(Debug, Clone, PartialEq)]
pub struct FetchBatch {
    /// Current `UIDVALIDITY` of the folder.
    pub uid_validity: u32,
    /// The folder's `UIDVALIDITY` differs from the checkpoint: earlier UIDs are meaningless.
    pub reset: bool,
    /// New messages in ascending UID order.
    pub messages: Vec<FetchedMessage>,
    /// Checkpoint to persist once the batch is stored.
    pub checkpoint: Checkpoint,
    /// More messages are waiting; call again with the new checkpoint.
    pub has_more: bool,
}

/// A mail account's read (and, later, write) access.
#[async_trait]
pub trait MailSource: Send {
    /// What this source can write back.
    fn capabilities(&self) -> Capabilities;

    /// Lists the folders of the account.
    async fn list_folders(&mut self) -> Result<Vec<FolderInfo>>;

    /// Fetches messages of `folder` that are newer than `checkpoint`.
    ///
    /// Never marks messages as read or changes anything on the server.
    async fn fetch_new(
        &mut self,
        folder: &str,
        checkpoint: Option<Checkpoint>,
        limits: &FetchLimits,
    ) -> Result<FetchBatch>;

    /// Opens `folder` read-write and reports its `UIDVALIDITY` and keyword support. Call it
    /// before [`set_label`](Self::set_label), [`remove_label`](Self::remove_label) or
    /// [`set_flag`](Self::set_flag) on that folder.
    async fn open_for_write(&mut self, _folder: &str) -> Result<WritableFolder> {
        Err(crate::Error::Unsupported("writing to folders"))
    }

    /// Attaches a label or category to a message.
    async fn set_label(&mut self, _folder: &str, _uid: u32, _label: &str) -> Result<()> {
        Err(crate::Error::Unsupported("setting labels"))
    }

    /// Detaches a label or category from a message. Removing one that is not there is fine.
    async fn remove_label(&mut self, _folder: &str, _uid: u32, _label: &str) -> Result<()> {
        Err(crate::Error::Unsupported("removing labels"))
    }

    /// Sets or clears a flag or keyword on a message.
    async fn set_flag(&mut self, _folder: &str, _uid: u32, _flag: &str, _on: bool) -> Result<()> {
        Err(crate::Error::Unsupported("setting flags"))
    }

    /// Stores a draft message (RFC 5322 bytes) in the drafts folder.
    async fn append_draft(&mut self, _rfc822: &[u8]) -> Result<()> {
        Err(crate::Error::Unsupported("storing drafts"))
    }

    /// Ends the session politely. Errors are not interesting at this point.
    async fn close(&mut self);
}
