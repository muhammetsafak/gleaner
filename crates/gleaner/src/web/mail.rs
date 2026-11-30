//! The mail side of the interface: the "Bugün" page, the mail summary on the brief and the
//! mail preview.
//!
//! Mail is stored as plain text (`StoredMessage::body_text`, flattened from HTML when the mail
//! was fetched), so nothing here ever renders mail markup: every mail field and every piece of
//! AI output (summary, reason, action, digest) is untrusted text that the templates escape.
//! Nothing on these pages triggers an action. Mail the provider policy keeps from AI
//! (`ai_blocked`) is listed without any triage content and has no preview.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use askama::Template;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, NaiveDate, Utc};
use gleaner_mail::{
    Category, Digest, DigestStore, MailStore, Pipeline, PolicyStore, SourceConnector,
    StoredMessage, TriageStatus, TriageStore, TriagedMessage,
};

use super::drafts::{self, DraftLink};
use super::{AppError, AppState, datetime_part, render};

/// How far back "Bugün" looks.
pub(super) const WINDOW_HOURS: i64 = 24;
/// Most triaged mails read for one page.
const MAX_TRIAGED_ROWS: usize = 300;
/// Newest stored mails per account that are checked for blocked or waiting ones.
const SCAN_PER_ACCOUNT: usize = 200;
/// Blocked mails listed per account; the rest is only counted.
const MAX_BLOCKED_SHOWN: usize = 15;
/// Mails the brief's mail section lists under the summary.
const BRIEF_TOP_ITEMS: usize = 5;

/// The mail pipeline and stores the pages read, plus what the accounts page needs. Cheap to
/// clone.
#[derive(Clone)]
pub struct MailWeb {
    inner: Arc<MailInner>,
}

struct MailInner {
    pipeline: Arc<Pipeline>,
    policy: PolicyStore,
    connector: Arc<dyn SourceConnector>,
    providers: Vec<String>,
}

impl MailWeb {
    /// `connector` opens the connection of the accounts page's connection test; `providers`
    /// are the `[ai.providers]` names a policy rule may allow.
    pub fn new(
        pipeline: Arc<Pipeline>,
        connector: Arc<dyn SourceConnector>,
        providers: Vec<String>,
    ) -> Self {
        let policy = PolicyStore::new(pipeline.store().database().clone());
        Self {
            inner: Arc::new(MailInner {
                pipeline,
                policy,
                connector,
                providers,
            }),
        }
    }

    /// The pipeline itself, for the pages that run its async operations (reply drafts).
    pub(super) fn pipeline(&self) -> &Arc<Pipeline> {
        &self.inner.pipeline
    }

    pub(super) fn mail_store(&self) -> &MailStore {
        self.inner.pipeline.store()
    }

    pub(super) fn triage_store(&self) -> &TriageStore {
        self.inner.pipeline.triage_store()
    }

    pub(super) fn digest_store(&self) -> &DigestStore {
        self.inner.pipeline.digest_store()
    }

    pub(super) fn policy(&self) -> &PolicyStore {
        &self.inner.policy
    }

    pub(super) fn connector(&self) -> &Arc<dyn SourceConnector> {
        &self.inner.connector
    }

    /// Provider names a rule may allow, as configured.
    pub(super) fn providers(&self) -> &[String] {
        &self.inner.providers
    }

    /// Runs `work` on the blocking thread pool (the stores are synchronous) and hands back the
    /// mail crate's own result, for callers that act on specific errors.
    pub(super) async fn try_blocking<T, F>(
        &self,
        work: F,
    ) -> Result<gleaner_mail::Result<T>, AppError>
    where
        T: Send + 'static,
        F: FnOnce(&MailWeb) -> gleaner_mail::Result<T> + Send + 'static,
    {
        let mail = self.clone();
        tokio::task::spawn_blocking(move || work(&mail))
            .await
            .map_err(AppError::internal)
    }

    /// Like [`try_blocking`](Self::try_blocking), with mail errors turned into [`AppError`].
    pub(super) async fn blocking<T, F>(&self, work: F) -> Result<T, AppError>
    where
        T: Send + 'static,
        F: FnOnce(&MailWeb) -> gleaner_mail::Result<T> + Send + 'static,
    {
        self.try_blocking(work).await?.map_err(AppError::from)
    }
}

// -- views -------------------------------------------------------------------------------

/// One triaged mail, ready to render.
#[derive(Debug, Clone)]
pub struct MailItemView {
    pub id: i64,
    pub subject: String,
    pub from: String,
    pub received: String,
    pub summary: String,
    pub reason: String,
    pub action: Option<String>,
    pub deadline: Option<String>,
    pub providers: String,
    pub category_key: &'static str,
    pub category_label: &'static str,
    /// Reply drafts written for this mail, newest first. Filled in for "Bugün" only.
    pub drafts: Vec<DraftLink>,
}

/// The mails of one priority within one account.
#[derive(Debug, Clone)]
pub struct PriorityGroup {
    pub key: &'static str,
    pub label: &'static str,
    pub items: Vec<MailItemView>,
}

/// A mail the policy keeps from AI. Only header data; never any body or triage content.
#[derive(Debug, Clone)]
pub struct BlockedView {
    pub from: String,
    pub subject: String,
    pub received: String,
}

/// Everything "Bugün" shows for one account.
#[derive(Debug, Clone)]
pub struct AccountGroup {
    pub id: i64,
    pub name: String,
    pub email: String,
    pub groups: Vec<PriorityGroup>,
    /// Mails triaged as noise; counted, not listed.
    pub noise: usize,
    pub blocked: Vec<BlockedView>,
    pub blocked_more: usize,
    /// Mails stored but not triaged yet (waiting, or retried after a bad answer).
    pub waiting: usize,
    pub sync_error: bool,
}

/// One provider's part of the daily digest.
#[derive(Debug, Clone)]
pub struct DigestSectionView {
    pub provider: String,
    pub overview: String,
}

#[derive(Debug, Clone)]
pub struct DigestView {
    /// `2026-11-27`.
    pub day: String,
    /// `false` when no digest exists for today (UTC) and an older one is shown.
    pub is_today: bool,
    pub sections: Vec<DigestSectionView>,
}

/// Which state the mail pages are in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailStatus {
    /// No account exists (or the mail side is not wired in).
    NoAccounts,
    /// Accounts exist but nothing to show in the window yet.
    Quiet,
    Ready,
}

/// Counts over the window, for the headline of both pages.
#[derive(Debug, Clone, Copy, Default)]
pub struct Totals {
    pub urgent: usize,
    pub today: usize,
    pub info: usize,
    pub noise: usize,
    pub blocked: usize,
    pub waiting: usize,
}

/// The data of "Bugün" and of the brief's mail section.
#[derive(Debug, Clone)]
pub struct TodayData {
    pub status: MailStatus,
    pub accounts: Vec<AccountGroup>,
    pub totals: Totals,
    pub digest: Option<DigestView>,
    /// Enabled accounts whose last sync failed.
    pub failing_accounts: usize,
    /// More mails were triaged in the window than one page reads; the list is cut.
    pub truncated: bool,
    /// How many triaged mails one page reads.
    pub max_rows: usize,
}

impl TodayData {
    fn empty() -> Self {
        Self {
            status: MailStatus::NoAccounts,
            accounts: Vec::new(),
            totals: Totals::default(),
            digest: None,
            failing_accounts: 0,
            truncated: false,
            max_rows: MAX_TRIAGED_ROWS,
        }
    }
}

fn category_label(category: Category) -> &'static str {
    match category {
        Category::Urgent => "Acil",
        Category::Today => "Bugün yapılacak",
        Category::Info => "Bilgi için",
        Category::Noise => "Önemsiz",
    }
}

fn item_view(entry: &TriagedMessage) -> MailItemView {
    let message = &entry.message;
    let triage = &entry.triage;
    MailItemView {
        id: message.id,
        subject: subject_or_placeholder(&message.subject),
        from: sender_of(message),
        received: received_label(message),
        summary: triage.summary.clone(),
        reason: triage.reason.clone(),
        action: triage
            .expected_action
            .clone()
            .filter(|a| !a.trim().is_empty()),
        deadline: triage.deadline.clone().filter(|d| !d.trim().is_empty()),
        providers: triage.providers().collect::<Vec<_>>().join(", "),
        category_key: triage.category.as_str(),
        category_label: category_label(triage.category),
        drafts: Vec::new(),
    }
}

fn subject_or_placeholder(subject: &str) -> String {
    if subject.trim().is_empty() {
        "(konu yok)".to_owned()
    } else {
        subject.to_owned()
    }
}

fn sender_of(message: &StoredMessage) -> String {
    match message.from_name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => format!("{name} <{}>", message.from_addr),
        _ => message.from_addr.clone(),
    }
}

fn received_label(message: &StoredMessage) -> String {
    message
        .received_at
        .as_deref()
        .or(message.sent_at.as_deref())
        .map(datetime_part)
        .unwrap_or_default()
}

/// `true` when the message falls inside the window (messages without a usable date count).
fn is_recent(message: &StoredMessage, since: DateTime<Utc>) -> bool {
    message
        .received_at
        .as_deref()
        .or(message.sent_at.as_deref())
        .and_then(|stamp| DateTime::parse_from_rfc3339(stamp).ok())
        .is_none_or(|at| at.with_timezone(&Utc) >= since)
}

/// Which of `ids` are blocked from AI right now, in one query. (The ids are integers from our
/// own tables, so they are written into the statement directly.)
fn blocked_among(mail: &MailStore, ids: &[i64]) -> gleaner_mail::Result<HashSet<i64>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    let sql = format!("SELECT id FROM mail_messages WHERE ai_blocked = 1 AND id IN ({list})");
    let blocked = mail.database().with_conn(|conn| {
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map([], |row| row.get::<_, i64>(0))?;
        Ok(rows.collect::<Result<HashSet<i64>, _>>()?)
    })?;
    Ok(blocked)
}

/// Sections stay visible only while none of their mails is blocked from AI. The policy can
/// change after a digest was written; a section's text then describes mail that must no
/// longer be surfaced, so it is hidden until the digest is regenerated.
fn digest_view(
    mail: &MailStore,
    digest: Digest,
    is_today: bool,
) -> gleaner_mail::Result<DigestView> {
    let ids: Vec<i64> = digest
        .sections
        .iter()
        .flat_map(|section| section.items.iter().map(|item| item.message_id))
        .collect();
    let blocked = blocked_among(mail, &ids)?;
    let sections = digest
        .sections
        .into_iter()
        .filter(|section| {
            !section.overview.trim().is_empty()
                && !section
                    .items
                    .iter()
                    .any(|item| blocked.contains(&item.message_id))
        })
        .map(|section| DigestSectionView {
            provider: section.provider,
            overview: section.overview,
        })
        .collect();
    Ok(DigestView {
        day: digest.day.to_string(),
        is_today,
        sections,
    })
}

/// The digest of `today` (UTC); when there is none, the newest one there is. `None` when no
/// section is left to show.
fn load_digest(mail: &MailWeb, today: NaiveDate) -> gleaner_mail::Result<Option<DigestView>> {
    let store = mail.digest_store();
    let (digest, is_today) = match store.get(today)? {
        Some(digest) => (digest, true),
        None => {
            let Some(latest) = store.latest_day()? else {
                return Ok(None);
            };
            match store.get(latest)? {
                Some(digest) => (digest, latest == today),
                None => return Ok(None),
            }
        }
    };
    let view = digest_view(mail.mail_store(), digest, is_today)?;
    Ok(Some(view).filter(|view| !view.sections.is_empty()))
}

/// Reads the window's mail. Synchronous: call it from the blocking pool.
fn load_today(mail: &MailWeb, now: DateTime<Utc>) -> gleaner_mail::Result<TodayData> {
    let accounts = mail.mail_store().list_accounts()?;
    if accounts.is_empty() {
        return Ok(TodayData::empty());
    }

    let since = now - chrono::Duration::hours(WINDOW_HOURS);
    let since_stamp = since.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let triaged = mail
        .triage_store()
        .list_triaged(Some(&since_stamp), None, MAX_TRIAGED_ROWS)?;
    let triaged_ids: HashSet<i64> = triaged.iter().map(|entry| entry.message.id).collect();

    let mut totals = Totals::default();
    let mut groups = Vec::new();
    let mut failing_accounts = 0;
    for account in &accounts {
        let mut by_priority: Vec<PriorityGroup> =
            [Category::Urgent, Category::Today, Category::Info]
                .into_iter()
                .map(|category| PriorityGroup {
                    key: category.as_str(),
                    label: category_label(category),
                    items: Vec::new(),
                })
                .collect();
        let mut noise = 0;
        // A mail that was triaged while a rule allowed it and is blocked now is listed with
        // the blocked mails below, without its earlier triage content.
        for entry in triaged
            .iter()
            .filter(|entry| entry.message.account_id == account.id && !entry.message.ai_blocked)
        {
            match entry.triage.category {
                Category::Noise => noise += 1,
                category => {
                    if let Some(group) = by_priority.iter_mut().find(|g| g.key == category.as_str())
                    {
                        group.items.push(item_view(entry));
                    }
                }
            }
        }

        let recent: Vec<StoredMessage> = mail
            .mail_store()
            .list_messages(account.id, SCAN_PER_ACCOUNT)?
            .into_iter()
            .filter(|message| is_recent(message, since))
            .collect();
        let blocked_all: Vec<&StoredMessage> =
            recent.iter().filter(|message| message.ai_blocked).collect();
        let blocked_more = blocked_all.len().saturating_sub(MAX_BLOCKED_SHOWN);
        let blocked: Vec<BlockedView> = blocked_all
            .iter()
            .take(MAX_BLOCKED_SHOWN)
            .map(|message| BlockedView {
                from: sender_of(message),
                subject: subject_or_placeholder(&message.subject),
                received: received_label(message),
            })
            .collect();
        // Not in the (capped) triaged list does not mean not triaged: ask the store for the
        // few that are left over.
        let mut waiting = 0;
        if account.enabled {
            for message in recent
                .iter()
                .filter(|message| !message.ai_blocked && !triaged_ids.contains(&message.id))
            {
                if !matches!(
                    mail.triage_store().status(message.id)?,
                    Some(TriageStatus::Done(_))
                ) {
                    waiting += 1;
                }
            }
        }
        let sync_error = account.enabled && account.last_error.is_some();
        failing_accounts += usize::from(sync_error);

        by_priority.retain(|group| !group.items.is_empty());
        for group in &by_priority {
            match group.key {
                "urgent" => totals.urgent += group.items.len(),
                "today" => totals.today += group.items.len(),
                _ => totals.info += group.items.len(),
            }
        }
        totals.noise += noise;
        totals.blocked += blocked.len() + blocked_more;
        totals.waiting += waiting;

        if by_priority.is_empty() && noise == 0 && blocked.is_empty() && waiting == 0 {
            continue;
        }
        groups.push(AccountGroup {
            id: account.id,
            name: account.config.name.clone(),
            email: account.config.email.clone(),
            groups: by_priority,
            noise,
            blocked,
            blocked_more,
            waiting,
            sync_error,
        });
    }

    let digest = load_digest(mail, now.date_naive())?;
    let status = if groups.is_empty() && digest.is_none() {
        MailStatus::Quiet
    } else {
        MailStatus::Ready
    };
    Ok(TodayData {
        status,
        accounts: groups,
        totals,
        digest,
        failing_accounts,
        truncated: triaged.len() >= MAX_TRIAGED_ROWS,
        max_rows: MAX_TRIAGED_ROWS,
    })
}

async fn today_data(state: &AppState) -> Result<TodayData, AppError> {
    match state.mail() {
        Some(mail) => mail.blocking(|mail| load_today(mail, Utc::now())).await,
        None => Ok(TodayData::empty()),
    }
}

// -- the brief's mail section ------------------------------------------------------------

/// What the brief page shows under "Mail".
#[derive(Debug, Clone)]
pub struct MailSection {
    /// `false` when the mail data could not be read; the section then says so.
    pub available: bool,
    pub data: TodayData,
    /// The most urgent mails, for the case that there is no digest yet.
    pub top: Vec<MailItemView>,
}

/// Loads the brief's mail section. A failure never takes the brief down: it is logged and the
/// section reports itself unavailable.
pub(super) async fn section(state: &AppState) -> MailSection {
    match today_data(state).await {
        Ok(data) => {
            let top = data
                .accounts
                .iter()
                .flat_map(|account| account.groups.iter())
                .filter(|group| group.key != "info")
                .flat_map(|group| group.items.iter().cloned())
                .take(BRIEF_TOP_ITEMS)
                .collect();
            MailSection {
                available: true,
                data,
                top,
            }
        }
        Err(error) => {
            if let AppError::Internal(detail) = &error {
                tracing::warn!("mail summary unavailable: {detail}");
            }
            MailSection {
                available: false,
                data: TodayData::empty(),
                top: Vec::new(),
            }
        }
    }
}

// -- "Bugün" ------------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "today.html")]
struct TodayPage {
    active: &'static str,
    csrf: String,
    data: TodayData,
    window_hours: i64,
}

pub async fn today(State(state): State<AppState>) -> Result<Response, AppError> {
    let mut data = today_data(&state).await?;
    // Mails listed here are never blocked from AI, so each row may offer a reply draft; the
    // drafts written earlier are linked from the row.
    if let Some(mail) = state.mail() {
        data = mail
            .blocking(move |mail| {
                drafts::attach_links(mail, &mut data)?;
                Ok(data)
            })
            .await?;
    }
    let page = TodayPage {
        active: "today",
        csrf: state.csrf_token().to_owned(),
        data,
        window_hours: WINDOW_HOURS,
    };
    Ok(render(&page)?.into_response())
}

// -- preview -----------------------------------------------------------------------------

/// The AI result shown under a previewed mail.
#[derive(Debug, Clone)]
struct TriageView {
    category_key: &'static str,
    category_label: &'static str,
    summary: String,
    reason: String,
    action: Option<String>,
    deadline: Option<String>,
    providers: String,
}

#[derive(Template)]
#[template(path = "mail_preview.html")]
struct PreviewPage {
    active: &'static str,
    subject: String,
    from: String,
    to: String,
    cc: String,
    date: String,
    folder: String,
    account: String,
    body: String,
    truncated: bool,
    triage: Option<TriageView>,
}

pub async fn preview(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    let mail = state.mail().ok_or(AppError::NotFound)?;
    let loaded = mail
        .blocking(move |mail| {
            let Some(message) = mail.mail_store().get_message(id)? else {
                return Ok(None);
            };
            let account = mail
                .mail_store()
                .get_account(message.account_id)?
                .map(|account| account.config.name)
                .unwrap_or_default();
            let status = mail.triage_store().status(id)?;
            Ok(Some((message, account, status)))
        })
        .await?;
    // A mail the policy keeps from AI is not shown by Gleaner at all.
    let Some((message, account, status)) = loaded.filter(|(message, _, _)| !message.ai_blocked)
    else {
        return Err(AppError::NotFound);
    };

    let triage = match status {
        Some(TriageStatus::Done(triage)) => Some(TriageView {
            category_key: triage.category.as_str(),
            category_label: category_label(triage.category),
            providers: triage.providers().collect::<Vec<_>>().join(", "),
            summary: triage.summary,
            reason: triage.reason,
            action: triage.expected_action.filter(|a| !a.trim().is_empty()),
            deadline: triage.deadline.filter(|d| !d.trim().is_empty()),
        }),
        _ => None,
    };
    let page = PreviewPage {
        active: "today",
        subject: subject_or_placeholder(&message.subject),
        from: sender_of(&message),
        to: message.to_addrs.join(", "),
        cc: message.cc_addrs.join(", "),
        date: received_label(&message),
        folder: message.folder.clone(),
        account,
        body: message.body_text.clone(),
        truncated: message.body_truncated,
        triage,
    };
    Ok(render(&page)?.into_response())
}

/// How long the accounts page waits for a connection test.
pub(super) const CONNECTION_TEST_TIMEOUT: Duration = Duration::from_secs(25);
