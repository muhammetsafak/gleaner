//! IMAP implementation of [`MailSource`].
//!
//! Connection security is `tls` (implicit TLS), `starttls` or `plain`; `plain` is only ever
//! used for loopback test servers (checked again here, not just when the account is stored).
//! Certificates are verified against the operating system's trust store. There is no IDLE:
//! the scheduler polls.
//!
//! Reading never changes the mailbox: folders are opened with `EXAMINE` and bodies are
//! fetched with `BODY.PEEK`. The writes are [`MailSource::append_draft`], which `APPEND`s a
//! message flagged `\Draft` to the account's Drafts folder, and the label write-back of
//! phase 11: `STORE` of a Gmail label (`X-GM-LABELS`, when the server advertises `X-GM-EXT-1`)
//! or of a keyword (when the folder's `PERMANENTFLAGS` allow it). Writing needs `SELECT`
//! instead of `EXAMINE`. Nothing is ever sent.

use std::collections::HashMap;
use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_imap::imap_proto::{Response, Status};
use async_imap::types::{Capability, Fetch, Flag, NameAttribute};
use async_imap::{Authenticator, Client, Session};
use async_trait::async_trait;
use futures::TryStreamExt;
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf,
};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::account::{AccountConfig, Credentials, Security};
use crate::parse::{parse_headers_only, parse_message};
use crate::source::{
    Capabilities, Checkpoint, FetchBatch, FetchLimits, FetchedMessage, FolderInfo, MailSource,
    WritableFolder,
};
use crate::triage::Category;
use crate::writeback::{flags_query, gmail_labels_query, keyword_for};
use crate::{Error, Result};

/// Time allowed for TCP connect, TLS handshake and login together.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Time allowed for one list or fetch operation.
const OPERATION_TIMEOUT: Duration = Duration::from_secs(180);
/// Time allowed for the polite logout.
const LOGOUT_TIMEOUT: Duration = Duration::from_secs(5);
/// Raw message bytes requested in one `FETCH` command.
const FETCH_CHUNK_BYTES: u64 = 8 * 1024 * 1024;
/// Messages requested in one `FETCH` command, whatever their size.
const FETCH_CHUNK_MESSAGES: usize = 50;
/// Longest server line accepted during the STARTTLS exchange.
const MAX_STARTTLS_LINE: usize = 8 * 1024;
/// Flags of a stored draft: a draft, and already seen by its author.
const DRAFT_FLAGS: &str = "(\\Seen \\Draft)";
/// Folder names (ASCII, lowercase) that mean "drafts" when the server has no SPECIAL-USE
/// attribute; checked against the last path component.
const DRAFTS_FOLDER_NAMES: [&str; 9] = [
    "drafts",
    "draft",
    "taslaklar",
    "brouillons",
    "borradores",
    "bozze",
    "rascunhos",
    "utkast",
    "kladder",
];
/// Metadata requested for the messages that are about to be fetched.
const META_QUERY: &str = "(UID FLAGS RFC822.SIZE INTERNALDATE)";

/// A connected, authenticated IMAP session.
pub struct ImapSource {
    session: Session<MailStream>,
    /// The server advertised `X-GM-EXT-1`: Gmail labels are available.
    gmail: bool,
    /// The folder the session currently has open, and how.
    selected: Option<Selected>,
}

/// A folder the session has open.
struct Selected {
    folder: String,
    /// Opened with `SELECT` (read-write) rather than `EXAMINE`.
    writable: bool,
    /// The server lets clients create keywords (`\*` in `PERMANENTFLAGS`).
    may_create_keywords: bool,
    /// Keywords the server lists in `PERMANENTFLAGS`, lowercase.
    permanent_keywords: Vec<String>,
}

impl Selected {
    fn from_mailbox(folder: &str, writable: bool, mailbox: &async_imap::types::Mailbox) -> Self {
        Self {
            folder: folder.to_owned(),
            writable,
            may_create_keywords: mailbox
                .permanent_flags
                .iter()
                .any(|flag| matches!(flag, Flag::MayCreate)),
            permanent_keywords: mailbox
                .permanent_flags
                .iter()
                .filter_map(|flag| match flag {
                    Flag::Custom(name) => Some(name.to_ascii_lowercase()),
                    _ => None,
                })
                .collect(),
        }
    }

    /// Whether `keyword` can be stored permanently in this folder.
    fn allows_keyword(&self, keyword: &str) -> bool {
        self.may_create_keywords
            || self
                .permanent_keywords
                .iter()
                .any(|known| known.eq_ignore_ascii_case(keyword))
    }
}

impl fmt::Debug for ImapSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImapSource").finish_non_exhaustive()
    }
}

impl ImapSource {
    /// Connects, secures the connection and authenticates.
    ///
    /// Fails before any network traffic when the account settings are invalid, in particular
    /// when `plain` is requested for a host other than `localhost` / `127.0.0.1`.
    pub async fn connect(config: &AccountConfig, credentials: &Credentials) -> Result<Self> {
        config.validate()?;
        tokio::time::timeout(CONNECT_TIMEOUT, Self::connect_inner(config, credentials))
            .await
            .map_err(|_| {
                Error::Connection(format!(
                    "timed out connecting to {}:{}",
                    config.host, config.port
                ))
            })?
    }

    async fn connect_inner(config: &AccountConfig, credentials: &Credentials) -> Result<Self> {
        let tcp = TcpStream::connect((config.host.as_str(), config.port))
            .await
            .map_err(|e| {
                Error::Connection(format!("cannot reach {}:{}: {e}", config.host, config.port))
            })?;
        // Interactive protocol with small commands; latency matters more than packing.
        let _ = tcp.set_nodelay(true);

        let (stream, expect_greeting) = match config.security {
            Security::Tls => (tls_wrap(&config.host, tcp).await?, true),
            Security::StartTls => {
                let tcp = starttls_upgrade(tcp).await?;
                (tls_wrap(&config.host, tcp).await?, false)
            }
            Security::Plain => (MailStream::Plain(tcp), true),
        };

        let mut client = Client::new(stream);
        if expect_greeting {
            let greeting = client
                .read_response()
                .await
                .map_err(|e| Error::Connection(format!("cannot read server greeting: {e}")))?
                .ok_or_else(|| Error::Connection("server closed the connection".to_owned()))?;
            if !is_ok_greeting(greeting.parsed()) {
                return Err(Error::Imap(
                    "server did not accept the connection".to_owned(),
                ));
            }
        }

        let session = match credentials {
            Credentials::Password(password) => client
                .login(&config.username, password)
                .await
                .map_err(|(err, _)| Error::Auth(err.to_string()))?,
            Credentials::OAuthToken(token) => client
                .authenticate(
                    "XOAUTH2",
                    Xoauth2 {
                        payload: xoauth2_payload(&config.username, token),
                        answered: false,
                    },
                )
                .await
                .map_err(|(err, _)| Error::Auth(err.to_string()))?,
        };
        let mut source = Self {
            session,
            gmail: false,
            selected: None,
        };
        // Which write-back style applies is decided once, from what the server advertises
        // after login. A failing CAPABILITY only costs the Gmail labels.
        source.gmail = match source.session.capabilities().await {
            Ok(capabilities) => capabilities.iter().any(|capability| {
                matches!(capability, Capability::Atom(name) if name.eq_ignore_ascii_case("X-GM-EXT-1"))
            }),
            Err(_) => false,
        };
        Ok(source)
    }

    async fn list_folders_inner(&mut self) -> Result<Vec<FolderInfo>> {
        Ok(self
            .list_entries()
            .await?
            .into_iter()
            .map(|entry| entry.info)
            .collect())
    }

    /// Every folder with the SPECIAL-USE marker the server attached to it.
    async fn list_entries(&mut self) -> Result<Vec<FolderEntry>> {
        let names: Vec<_> = self
            .session
            .list(Some(""), Some("*"))
            .await
            .map_err(imap_error)?
            .try_collect()
            .await
            .map_err(imap_error)?;
        Ok(names
            .iter()
            .map(|name| FolderEntry {
                info: FolderInfo {
                    name: name.name().to_owned(),
                    delimiter: name.delimiter().map(str::to_owned),
                    selectable: !name
                        .attributes()
                        .iter()
                        .any(|attr| matches!(attr, NameAttribute::NoSelect)),
                },
                is_drafts: name
                    .attributes()
                    .iter()
                    .any(|attr| matches!(attr, NameAttribute::Drafts)),
            })
            .collect())
    }

    /// Stores `rfc822` in the Drafts folder, flagged `\Draft` (and `\Seen`, so the owner's own
    /// draft does not show up as unread mail). The folder is never created: a server without a
    /// recognizable Drafts folder is an error, not a reason to change the folder tree.
    async fn append_draft_inner(&mut self, rfc822: &[u8]) -> Result<()> {
        let entries = self.list_entries().await?;
        let folder = choose_drafts_folder(&entries).ok_or_else(|| {
            Error::Imap(
                "the account has no Drafts folder (no \\Drafts attribute and no folder named Drafts)"
                    .to_owned(),
            )
        })?;
        self.session
            .append(folder, Some(DRAFT_FLAGS), None, rfc822)
            .await
            .map_err(imap_error)
    }

    /// Opens `folder` with `SELECT` unless it is already open read-write.
    async fn ensure_writable(&mut self, folder: &str) -> Result<()> {
        if self
            .selected
            .as_ref()
            .is_some_and(|selected| selected.writable && selected.folder == folder)
        {
            return Ok(());
        }
        self.open_for_write_inner(folder).await.map(|_| ())
    }

    async fn open_for_write_inner(&mut self, folder: &str) -> Result<WritableFolder> {
        self.selected = None;
        let mailbox = self.session.select(folder).await.map_err(imap_error)?;
        let uid_validity = mailbox
            .uid_validity
            .ok_or_else(|| Error::Imap("server did not report UIDVALIDITY".to_owned()))?;
        let selected = Selected::from_mailbox(folder, true, &mailbox);
        let keywords = Category::ALL
            .iter()
            .all(|category| selected.allows_keyword(keyword_for(*category)));
        self.selected = Some(selected);
        Ok(WritableFolder {
            uid_validity,
            keywords,
        })
    }

    /// `UID STORE` of one data item on one message. The responses are drained so the session
    /// stays in sync; they carry nothing Gleaner needs.
    async fn store_inner(&mut self, folder: &str, uid: u32, query: &str) -> Result<()> {
        self.ensure_writable(folder).await?;
        let _: Vec<Fetch> = self
            .session
            .uid_store(uid.to_string(), query)
            .await
            .map_err(imap_error)?
            .try_collect()
            .await
            .map_err(imap_error)?;
        Ok(())
    }

    async fn label_inner(&mut self, folder: &str, uid: u32, label: &str, add: bool) -> Result<()> {
        if !self.gmail {
            return Err(Error::Unsupported("labels need a Gmail server"));
        }
        let query = gmail_labels_query(add, label)?;
        self.store_inner(folder, uid, &query).await
    }

    async fn flag_inner(&mut self, folder: &str, uid: u32, flag: &str, on: bool) -> Result<()> {
        let query = flags_query(on, flag)?;
        self.ensure_writable(folder).await?;
        let is_keyword = !flag.starts_with('\\');
        if is_keyword
            && !self
                .selected
                .as_ref()
                .is_some_and(|selected| selected.allows_keyword(flag))
        {
            return Err(Error::Unsupported(
                "this folder does not allow keywords (PERMANENTFLAGS)",
            ));
        }
        self.store_inner(folder, uid, &query).await
    }

    async fn fetch_new_inner(
        &mut self,
        folder: &str,
        checkpoint: Option<Checkpoint>,
        limits: &FetchLimits,
    ) -> Result<FetchBatch> {
        // Whatever happens next, the session no longer has the previous folder open for writing.
        self.selected = None;
        let mailbox = self.session.examine(folder).await.map_err(imap_error)?;
        self.selected = Some(Selected::from_mailbox(folder, false, &mailbox));
        let uid_validity = mailbox
            .uid_validity
            .ok_or_else(|| Error::Imap("server did not report UIDVALIDITY".to_owned()))?;
        let reset = checkpoint.is_some_and(|c| c.uid_validity != uid_validity);
        // Only a checkpoint of the same UIDVALIDITY says where to continue.
        let after = checkpoint
            .filter(|c| c.uid_validity == uid_validity)
            .map(|c| c.last_uid);

        let (mut metas, take) = match after {
            Some(last_uid) => {
                let nothing_new = mailbox.exists == 0
                    || mailbox
                        .uid_next
                        .is_some_and(|next| next <= last_uid.saturating_add(1));
                let metas = if nothing_new {
                    Vec::new()
                } else {
                    self.metadata(true, &format!("{}:*", last_uid.saturating_add(1)))
                        .await?
                        .into_iter()
                        // `n:*` always includes the last message, even if it is older than n.
                        .filter(|meta| meta.uid > last_uid)
                        .collect()
                };
                (metas, limits.batch_size as usize)
            }
            None => {
                // First sync (or after a reset): only the newest messages, no history backfill.
                // Sequence numbers run in UID order, so the tail of the mailbox is the newest.
                let metas = if mailbox.exists == 0 {
                    Vec::new()
                } else {
                    let wanted = limits.initial_messages.max(1);
                    let first = mailbox.exists.saturating_sub(wanted - 1).max(1);
                    self.metadata(false, &format!("{first}:*")).await?
                };
                (metas, usize::MAX)
            }
        };
        metas.sort_by_key(|meta| meta.uid);
        metas.dedup_by_key(|meta| meta.uid);

        let has_more = metas.len() > take;
        metas.truncate(take);
        let last_uid = metas.last().map(|meta| meta.uid).or(after).unwrap_or(0);

        let messages = self.fetch_messages(&metas, limits).await?;
        Ok(FetchBatch {
            uid_validity,
            reset,
            messages,
            checkpoint: Checkpoint {
                uid_validity,
                last_uid,
            },
            has_more,
        })
    }

    /// `UID FETCH` (or `FETCH` for sequence sets) of the cheap per-message metadata.
    async fn metadata(&mut self, by_uid: bool, set: &str) -> Result<Vec<Meta>> {
        let fetches: Vec<Fetch> = if by_uid {
            self.session
                .uid_fetch(set, META_QUERY)
                .await
                .map_err(imap_error)?
                .try_collect()
                .await
                .map_err(imap_error)?
        } else {
            self.session
                .fetch(set, META_QUERY)
                .await
                .map_err(imap_error)?
                .try_collect()
                .await
                .map_err(imap_error)?
        };
        Ok(fetches
            .iter()
            .filter_map(|fetch| {
                Some(Meta {
                    uid: fetch.uid?,
                    size: fetch.size.unwrap_or(0),
                    seen: fetch.flags().any(|flag| matches!(flag, Flag::Seen)),
                    received_at: fetch.internal_date().map(|date| {
                        date.with_timezone(&chrono::Utc)
                            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                    }),
                })
            })
            .collect())
    }

    /// Downloads and parses the bodies of `metas`. Messages that vanished meanwhile or cannot
    /// be parsed are left out.
    async fn fetch_messages(
        &mut self,
        metas: &[Meta],
        limits: &FetchLimits,
    ) -> Result<Vec<FetchedMessage>> {
        let (small, large): (Vec<&Meta>, Vec<&Meta>) = metas
            .iter()
            .partition(|meta| meta.size <= limits.max_message_bytes);

        let mut parsed: HashMap<u32, crate::parse::ParsedMessage> = HashMap::new();

        for chunk in chunk_by_size(&small) {
            let set = uid_set(chunk.iter().map(|meta| meta.uid));
            let fetches: Vec<Fetch> = self
                .session
                .uid_fetch(&set, "(UID BODY.PEEK[])")
                .await
                .map_err(imap_error)?
                .try_collect()
                .await
                .map_err(imap_error)?;
            for fetch in &fetches {
                let (Some(uid), Some(body)) = (fetch.uid, fetch.body()) else {
                    continue;
                };
                if let Some(message) = parse_message(body, limits.max_body_bytes) {
                    parsed.insert(uid, message);
                } else {
                    tracing::debug!(uid, "skipping a message that could not be parsed");
                }
            }
        }

        for meta in &large {
            let fetches: Vec<Fetch> = self
                .session
                .uid_fetch(meta.uid.to_string(), "(UID BODY.PEEK[HEADER])")
                .await
                .map_err(imap_error)?
                .try_collect()
                .await
                .map_err(imap_error)?;
            for fetch in &fetches {
                let Some(header) = fetch.header() else {
                    continue;
                };
                if let Some(message) = parse_headers_only(header, limits.max_body_bytes) {
                    parsed.insert(meta.uid, message);
                }
            }
        }

        Ok(metas
            .iter()
            .filter_map(|meta| {
                Some(FetchedMessage {
                    uid: meta.uid,
                    size: meta.size,
                    seen: meta.seen,
                    received_at: meta.received_at.clone(),
                    message: parsed.remove(&meta.uid)?,
                })
            })
            .collect())
    }
}

#[async_trait]
impl MailSource for ImapSource {
    fn capabilities(&self) -> Capabilities {
        // `APPEND` is part of IMAP4rev1, so storing drafts works on every server. Labels
        // exist on Gmail only; keywords are an IMAP4rev1 feature whose per-folder permission
        // `open_for_write` reports.
        Capabilities {
            labels: self.gmail,
            flags: true,
            drafts: true,
        }
    }

    async fn list_folders(&mut self) -> Result<Vec<FolderInfo>> {
        with_timeout(self.list_folders_inner()).await
    }

    async fn fetch_new(
        &mut self,
        folder: &str,
        checkpoint: Option<Checkpoint>,
        limits: &FetchLimits,
    ) -> Result<FetchBatch> {
        with_timeout(self.fetch_new_inner(folder, checkpoint, limits)).await
    }

    async fn open_for_write(&mut self, folder: &str) -> Result<WritableFolder> {
        with_timeout(self.open_for_write_inner(folder)).await
    }

    async fn set_label(&mut self, folder: &str, uid: u32, label: &str) -> Result<()> {
        with_timeout(self.label_inner(folder, uid, label, true)).await
    }

    async fn remove_label(&mut self, folder: &str, uid: u32, label: &str) -> Result<()> {
        with_timeout(self.label_inner(folder, uid, label, false)).await
    }

    async fn set_flag(&mut self, folder: &str, uid: u32, flag: &str, on: bool) -> Result<()> {
        with_timeout(self.flag_inner(folder, uid, flag, on)).await
    }

    async fn append_draft(&mut self, rfc822: &[u8]) -> Result<()> {
        with_timeout(self.append_draft_inner(rfc822)).await
    }

    async fn close(&mut self) {
        let _ = tokio::time::timeout(LOGOUT_TIMEOUT, self.session.logout()).await;
    }
}

async fn with_timeout<T>(operation: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(OPERATION_TIMEOUT, operation)
        .await
        .map_err(|_| Error::Connection("the server did not answer in time".to_owned()))?
}

/// A listed folder plus whether the server marked it `\Drafts` (RFC 6154).
#[derive(Debug, Clone)]
struct FolderEntry {
    info: FolderInfo,
    is_drafts: bool,
}

/// Picks the Drafts folder: the one the server marks `\Drafts`, else the shallowest selectable
/// folder whose last path component is a well-known drafts name. `None` when there is none.
fn choose_drafts_folder(entries: &[FolderEntry]) -> Option<&str> {
    if let Some(marked) = entries
        .iter()
        .find(|entry| entry.is_drafts && entry.info.selectable)
    {
        return Some(&marked.info.name);
    }
    entries
        .iter()
        .filter(|entry| entry.info.selectable)
        .filter_map(|entry| {
            let parts: Vec<&str> = match entry.info.delimiter.as_deref() {
                Some(delimiter) if !delimiter.is_empty() => {
                    entry.info.name.split(delimiter).collect()
                }
                _ => vec![entry.info.name.as_str()],
            };
            let leaf = parts.last().copied().unwrap_or("");
            DRAFTS_FOLDER_NAMES
                .iter()
                .any(|name| leaf.eq_ignore_ascii_case(name))
                .then_some((parts.len(), entry))
        })
        .min_by_key(|(depth, _)| *depth)
        .map(|(_, entry)| entry.info.name.as_str())
}

/// Per-message data from the first, cheap fetch.
#[derive(Debug, Clone)]
struct Meta {
    uid: u32,
    size: u32,
    seen: bool,
    received_at: Option<String>,
}

/// Splits messages into `FETCH` groups bounded by total size and count.
fn chunk_by_size<'a>(metas: &'a [&'a Meta]) -> Vec<Vec<&'a Meta>> {
    let mut chunks: Vec<Vec<&Meta>> = Vec::new();
    let mut current: Vec<&Meta> = Vec::new();
    let mut bytes = 0u64;
    for meta in metas {
        if !current.is_empty()
            && (bytes + u64::from(meta.size) > FETCH_CHUNK_BYTES
                || current.len() >= FETCH_CHUNK_MESSAGES)
        {
            chunks.push(std::mem::take(&mut current));
            bytes = 0;
        }
        bytes += u64::from(meta.size);
        current.push(meta);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn uid_set(uids: impl Iterator<Item = u32>) -> String {
    uids.map(|uid| uid.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn imap_error(err: async_imap::error::Error) -> Error {
    match err {
        async_imap::error::Error::Io(_) | async_imap::error::Error::ConnectionLost => {
            Error::Connection(err.to_string())
        }
        other => Error::Imap(other.to_string()),
    }
}

fn is_ok_greeting(response: &Response<'_>) -> bool {
    matches!(
        response,
        Response::Data {
            status: Status::Ok | Status::PreAuth,
            ..
        }
    )
}

// --- transport ---------------------------------------------------------------------------

/// The byte stream under the IMAP session: plain TCP (loopback only) or TLS over TCP.
#[derive(Debug)]
enum MailStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for MailStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MailStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}

/// TLS client configuration that verifies server certificates with the OS trust store.
fn tls_connector() -> Result<TlsConnector> {
    // The provider is chosen explicitly: other dependencies enable a second rustls provider,
    // so there is no unambiguous process-wide default.
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Tls(e.to_string()))?
        .with_platform_verifier()
        .map_err(|e| Error::Tls(e.to_string()))?
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

async fn tls_wrap(host: &str, tcp: TcpStream) -> Result<MailStream> {
    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|_| Error::Tls(format!("'{host}' is not a valid server name")))?;
    let stream = tls_connector()?
        .connect(server_name, tcp)
        .await
        .map_err(|e| Error::Tls(format!("TLS handshake with {host} failed: {e}")))?;
    Ok(MailStream::Tls(Box::new(stream)))
}

/// Runs the plaintext part of `STARTTLS` (greeting, command, tagged OK) and hands the socket
/// back, ready for the TLS handshake. Never continues in plaintext if the server refuses.
async fn starttls_upgrade(tcp: TcpStream) -> Result<TcpStream> {
    // Nothing may be buffered past the server's tagged OK, so read one byte at a time
    // through a reader that is unwrapped again before the handshake.
    let mut reader = BufReader::with_capacity(1, tcp);

    let greeting = read_line(&mut reader).await?;
    let greeting = greeting.to_ascii_uppercase();
    if !(greeting.starts_with("* OK") || greeting.starts_with("* PREAUTH")) {
        return Err(Error::Imap(
            "server did not accept the connection".to_owned(),
        ));
    }

    reader
        .get_mut()
        .write_all(b"gleaner-tls STARTTLS\r\n")
        .await
        .map_err(|e| Error::Connection(format!("cannot send STARTTLS: {e}")))?;
    reader
        .get_mut()
        .flush()
        .await
        .map_err(|e| Error::Connection(format!("cannot send STARTTLS: {e}")))?;

    loop {
        let line = read_line(&mut reader).await?;
        let upper = line.to_ascii_uppercase();
        if let Some(rest) = upper.strip_prefix("GLEANER-TLS ") {
            if rest.starts_with("OK") {
                break;
            }
            return Err(Error::Tls(
                "the server does not support STARTTLS; refusing to continue unencrypted".to_owned(),
            ));
        }
        // Untagged lines (for example CAPABILITY) before the tagged answer are ignored.
    }
    Ok(reader.into_inner())
}

async fn read_line(reader: &mut BufReader<TcpStream>) -> Result<String> {
    let mut line = String::new();
    let read = reader
        .take(MAX_STARTTLS_LINE as u64)
        .read_line(&mut line)
        .await
        .map_err(|e| Error::Connection(format!("cannot read from server: {e}")))?;
    if read == 0 {
        return Err(Error::Connection("server closed the connection".to_owned()));
    }
    Ok(line)
}

// --- XOAUTH2 -----------------------------------------------------------------------------

/// The initial client response of SASL `XOAUTH2`.
pub(crate) fn xoauth2_payload(user: &str, token: &str) -> String {
    format!("user={user}\x01auth=Bearer {token}\x01\x01")
}

/// Answers the `XOAUTH2` exchange: the payload once, then an empty line if the server sends
/// its error challenge, so a rejected token ends instead of looping.
struct Xoauth2 {
    payload: String,
    answered: bool,
}

impl Authenticator for Xoauth2 {
    type Response = String;

    fn process(&mut self, _challenge: &[u8]) -> Self::Response {
        if self.answered {
            String::new()
        } else {
            self.answered = true;
            self.payload.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(uid: u32, size: u32) -> Meta {
        Meta {
            uid,
            size,
            seen: false,
            received_at: None,
        }
    }

    #[test]
    fn xoauth2_payload_has_the_sasl_layout() {
        assert_eq!(
            xoauth2_payload("me@example.com", "tok"),
            "user=me@example.com\x01auth=Bearer tok\x01\x01"
        );
    }

    #[test]
    fn xoauth2_authenticator_answers_once_then_goes_empty() {
        let mut auth = Xoauth2 {
            payload: "p".to_owned(),
            answered: false,
        };
        assert_eq!(auth.process(b""), "p");
        assert_eq!(auth.process(b"{\"status\":\"400\"}"), "");
    }

    #[test]
    fn keywords_are_allowed_by_the_wildcard_or_by_name() {
        let mailbox = |flags: Vec<Flag<'static>>| async_imap::types::Mailbox {
            permanent_flags: flags,
            ..Default::default()
        };
        let open =
            Selected::from_mailbox("INBOX", true, &mailbox(vec![Flag::Seen, Flag::MayCreate]));
        assert!(open.allows_keyword("Gleaner-Urgent"));

        let fixed = Selected::from_mailbox(
            "INBOX",
            true,
            &mailbox(vec![Flag::Seen, Flag::Custom("gleaner-urgent".into())]),
        );
        assert!(fixed.allows_keyword("Gleaner-Urgent"));
        assert!(!fixed.allows_keyword("Gleaner-Today"));

        let none = Selected::from_mailbox("INBOX", true, &mailbox(vec![Flag::Seen, Flag::Deleted]));
        assert!(!none.allows_keyword("Gleaner-Urgent"));
    }

    #[test]
    fn fetch_chunks_respect_the_size_and_count_bounds() {
        let big = meta(1, 6 * 1024 * 1024);
        let big2 = meta(2, 6 * 1024 * 1024);
        let small: Vec<Meta> = (10..10 + 120).map(|uid| meta(uid, 100)).collect();

        let refs: Vec<&Meta> = std::iter::once(&big)
            .chain(std::iter::once(&big2))
            .chain(small.iter())
            .collect();
        let chunks = chunk_by_size(&refs);

        assert_eq!(
            chunks[0].len(),
            1,
            "two 6 MiB messages do not share a chunk"
        );
        assert!(chunks.iter().all(|c| c.len() <= FETCH_CHUNK_MESSAGES));
        assert_eq!(chunks.iter().map(Vec::len).sum::<usize>(), 122);
        assert!(chunk_by_size(&[]).is_empty());
    }

    fn entry(name: &str, delimiter: Option<&str>, drafts: bool, selectable: bool) -> FolderEntry {
        FolderEntry {
            info: FolderInfo {
                name: name.to_owned(),
                delimiter: delimiter.map(str::to_owned),
                selectable,
            },
            is_drafts: drafts,
        }
    }

    #[test]
    fn the_special_use_attribute_beats_any_folder_name() {
        let entries = [
            entry("INBOX", Some("/"), false, true),
            entry("Drafts", Some("/"), false, true),
            entry("Entwuerfe", Some("/"), true, true),
        ];
        assert_eq!(choose_drafts_folder(&entries), Some("Entwuerfe"));
    }

    #[test]
    fn without_special_use_a_well_known_name_is_found_at_any_depth() {
        let entries = [
            entry("INBOX", Some("."), false, true),
            entry("INBOX.Sent", Some("."), false, true),
            entry("INBOX.Drafts", Some("."), false, true),
        ];
        assert_eq!(choose_drafts_folder(&entries), Some("INBOX.Drafts"));

        let gmail = [
            entry("[Gmail]", Some("/"), false, false),
            entry("[Gmail]/Drafts", Some("/"), false, true),
        ];
        assert_eq!(choose_drafts_folder(&gmail), Some("[Gmail]/Drafts"));
    }

    #[test]
    fn the_shallowest_match_wins_and_unselectable_folders_are_skipped() {
        let entries = [
            entry("Archive/Drafts", Some("/"), false, true),
            entry("drafts", Some("/"), false, true),
            entry("Taslaklar", Some("/"), false, false),
        ];
        assert_eq!(choose_drafts_folder(&entries), Some("drafts"));
        let only_container = [entry("Drafts", Some("/"), true, false)];
        assert_eq!(choose_drafts_folder(&only_container), None);
    }

    #[test]
    fn no_candidate_means_no_folder() {
        let entries = [
            entry("INBOX", Some("/"), false, true),
            entry("Draftsman", Some("/"), false, true),
        ];
        assert_eq!(choose_drafts_folder(&entries), None);
        assert_eq!(choose_drafts_folder(&[]), None);
    }

    #[test]
    fn uid_sets_are_comma_separated() {
        assert_eq!(uid_set([3, 5, 9].into_iter()), "3,5,9");
    }

    #[tokio::test]
    async fn plain_to_a_non_loopback_host_is_refused_before_any_connection() {
        let config = AccountConfig {
            name: "x".to_owned(),
            email: "me@example.com".to_owned(),
            host: "imap.example.com".to_owned(),
            port: 143,
            security: Security::Plain,
            auth: crate::AuthMethod::Password,
            username: "me".to_owned(),
            folders: vec!["INBOX".to_owned()],
        };
        let err = ImapSource::connect(&config, &Credentials::Password("pw".to_owned()))
            .await
            .expect_err("must be refused");
        assert!(matches!(err, Error::InvalidAccount(_)), "{err}");
    }

    #[test]
    fn the_tls_configuration_builds_with_an_explicit_provider() {
        tls_connector().expect("tls config");
    }

    /// Accepts one connection, plays `script` (server line to send, then optionally the client
    /// line it expects next) and returns what the client sent plus the still-open socket.
    async fn scripted_server(
        replies: Vec<&'static str>,
        tail: &'static [u8],
    ) -> (u16, tokio::task::JoinHandle<Vec<u8>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut received = Vec::new();
            let mut replies = replies.into_iter();
            if let Some(greeting) = replies.next() {
                socket
                    .write_all(greeting.as_bytes())
                    .await
                    .expect("greeting");
            }
            let mut buf = [0u8; 256];
            // Wait for the client's STARTTLS line, then answer.
            let n = socket.read(&mut buf).await.expect("read");
            received.extend_from_slice(&buf[..n]);
            for reply in replies {
                socket.write_all(reply.as_bytes()).await.expect("reply");
            }
            if !tail.is_empty() {
                socket.write_all(tail).await.expect("tail");
            }
            // Anything the client sends afterwards (it must not) is collected briefly.
            let _ = tokio::time::timeout(Duration::from_millis(300), async {
                loop {
                    match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => received.extend_from_slice(&buf[..n]),
                    }
                }
            })
            .await;
            received
        });
        (port, handle)
    }

    #[tokio::test]
    async fn starttls_hands_the_socket_over_without_swallowing_tls_bytes() {
        let (port, server) = scripted_server(
            vec![
                "* OK IMAP ready\r\n",
                "* CAPABILITY IMAP4rev1 STARTTLS\r\n",
                "gleaner-tls OK Begin TLS negotiation now\r\n",
            ],
            b"TLS-BYTES",
        )
        .await;

        let tcp = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        let mut tcp = starttls_upgrade(tcp).await.expect("upgrade");

        let mut next = [0u8; 9];
        tokio::time::timeout(Duration::from_secs(2), tcp.read_exact(&mut next))
            .await
            .expect("timely")
            .expect("read");
        assert_eq!(&next, b"TLS-BYTES");
        let received = server.await.expect("server");
        assert_eq!(received, b"gleaner-tls STARTTLS\r\n");
    }

    #[tokio::test]
    async fn starttls_refusal_never_falls_back_to_plaintext() {
        let (port, server) = scripted_server(
            vec![
                "* OK IMAP ready\r\n",
                "gleaner-tls NO STARTTLS not available\r\n",
            ],
            b"",
        )
        .await;

        let tcp = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        let err = starttls_upgrade(tcp).await.expect_err("must fail");

        assert!(matches!(err, Error::Tls(_)), "{err}");
        let received = server.await.expect("server");
        assert_eq!(
            received, b"gleaner-tls STARTTLS\r\n",
            "nothing else may be sent"
        );
    }

    #[tokio::test]
    async fn a_bye_greeting_is_not_accepted() {
        let (port, _server) = scripted_server(vec!["* BYE go away\r\n"], b"").await;
        let tcp = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        let err = starttls_upgrade(tcp).await.expect_err("must fail");
        assert!(matches!(err, Error::Imap(_)), "{err}");
    }

    #[test]
    fn invalid_server_names_are_rejected() {
        assert!(ServerName::try_from("bad host name".to_owned()).is_err());
    }
}
