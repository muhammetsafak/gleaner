//! Mail triage: classify, summarize and extract the expected action of every new mail.
//!
//! Rules of the pipeline:
//!
//! * **The policy gate comes first (ADR-008).** Before any AI call on a message,
//!   [`PolicyStore::evaluate`] decides which providers may see it. A message without an allowed
//!   provider is skipped and no provider is ever called for it. The call goes to the provider
//!   the task is routed to when the policy permits it, otherwise to the first permitted one;
//!   never to a provider the policy does not list. Thread context obeys the same gate: an earlier
//!   message of the thread is only quoted when the chosen provider may see that message too.
//! * **AI output is data.** The answer is validated against a JSON Schema, cleaned, length-limited
//!   and stored. It is displayed; it never triggers an action and never sends mail.
//! * **Bounded cost.** Every provider call is counted per UTC day (`mail_ai_usage`). When
//!   `mail.daily_call_limit` is reached the cycle stops and resumes the next day.
//! * **Failures are recorded, not hidden.** A usable-but-wrong answer marks the message `failed`
//!   and it is retried in a later cycle, up to [`MAX_ATTEMPTS`] times. A provider that cannot be
//!   reached leaves the messages untouched (they are tried again next cycle) and is skipped for
//!   the rest of this one.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, NaiveDate, Utc};
use gleaner_ai::{AiError, AiProvider, Registry, Request, Task};
use gleaner_core::Database;
use gleaner_core::config::MailConfig;
use rusqlite::{OptionalExtension, params, params_from_iter};
use serde::Deserialize;
use serde_json::Value;

use crate::policy::{PolicyDecision, PolicyStore};
use crate::prompts::{self, MAX_ACTION_CHARS, MAX_REASON_CHARS, MAX_SUMMARY_CHARS};
use crate::store::{MailStore, StoredMessage};
use crate::{Error, Result, run_db};

/// A message whose answers were unusable is attempted this many times in total.
pub const MAX_ATTEMPTS: u32 = 3;

/// Most messages that get a result (or a recorded failure) in one cycle; the rest follow in
/// later cycles, newest first. Messages that cannot be processed right now (blocked, or no
/// usable provider) do not count, so they never starve older mail behind them.
pub const MAX_MESSAGES_PER_CYCLE: usize = 100;

/// Most pending messages looked at in one cycle, processable or not.
pub const MAX_SCAN_PER_CYCLE: usize = 2000;

/// A provider that rejects this many requests in a row within one cycle (HTTP 400, 413 or 422,
/// with no success in between) is treated as misconfigured: it is skipped for the rest of the
/// cycle and the rejected messages are not charged an attempt. A rejection that is followed by
/// a success is about that message, and is recorded against it.
pub const REJECTIONS_BEFORE_PROVIDER_IS_SUSPECT: usize = 3;

/// How long a provider that tripped the rejection circuit is left alone, across cycles, before
/// it is probed again. Without it a misconfigured provider would cost
/// [`REJECTIONS_BEFORE_PROVIDER_IS_SUSPECT`] calls every cycle.
pub const REJECTION_COOLDOWN_MINUTES: i64 = 60;

/// A message that used up its [`MAX_ATTEMPTS`] is tried once more after this many hours, so
/// mail abandoned because of a provider or configuration problem comes back once that is fixed.
pub const EXHAUSTED_RETRY_HOURS: i64 = 24;

/// Most `References` ids considered when looking for the thread.
const MAX_THREAD_REFERENCES: usize = 50;

const TRIAGE_TOKENS: u32 = 700;
const CLASSIFY_TOKENS: u32 = 256;
const SUMMARIZE_TOKENS: u32 = 600;

/// How urgent a mail is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Category {
    Urgent,
    Today,
    Info,
    Noise,
}

impl Category {
    /// Every category, most urgent first.
    pub const ALL: [Category; 4] = [
        Category::Urgent,
        Category::Today,
        Category::Info,
        Category::Noise,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Category::Urgent => "urgent",
            Category::Today => "today",
            Category::Info => "info",
            Category::Noise => "noise",
        }
    }
}

impl fmt::Display for Category {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Category {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        Category::ALL
            .into_iter()
            .find(|category| category.as_str() == value)
            .ok_or_else(|| Error::Triage("unknown triage category".to_owned()))
    }
}

/// The stored triage result of one message. Every text field is AI output: untrusted,
/// escape it when it is rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Triage {
    pub message_id: i64,
    pub category: Category,
    pub reason: String,
    pub summary: String,
    /// What the mailbox owner is expected to do; `None` when nothing.
    pub expected_action: Option<String>,
    /// `YYYY-MM-DD` when the mail names a due date.
    pub deadline: Option<String>,
    /// Every provider entry that saw the mail for this result, joined with `+` in call order
    /// (`local+cloud` when classify and summarize are routed to different providers).
    pub provider: String,
    /// The models behind `provider`, joined the same way; `None` when none was reported.
    pub model: Option<String>,
    /// UTC, RFC 3339.
    pub triaged_at: String,
}

impl Triage {
    /// The providers behind [`Triage::provider`], one per entry.
    pub fn providers(&self) -> impl Iterator<Item = &str> {
        self.provider.split('+').filter(|name| !name.is_empty())
    }
}

/// Where a message stands in triage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriageStatus {
    Done(Box<Triage>),
    /// The model's answers were unusable; the message is retried while `attempts` is below
    /// [`MAX_ATTEMPTS`].
    Failed {
        attempts: u32,
        last_error: String,
    },
}

/// A triaged message together with its result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriagedMessage {
    pub message: StoredMessage,
    pub triage: Triage,
}

/// Database access for the V4 tables: triage rows, the daily call counter and thread lookups.
#[derive(Clone)]
pub struct TriageStore {
    mail: MailStore,
}

const TRIAGE_COLUMNS: &str = "message_id, status, category, reason, summary, expected_action, \
    deadline, provider, model, attempts, last_error, triaged_at";

/// The same columns with the `t.` alias, for queries that join `mail_messages` (which has its
/// own `message_id`).
const TRIAGE_COLUMNS_QUALIFIED: &str = "t.message_id, t.status, t.category, t.reason, t.summary, \
    t.expected_action, t.deadline, t.provider, t.model, t.attempts, t.last_error, t.triaged_at";

impl TriageStore {
    pub fn new(mail: MailStore) -> Self {
        Self { mail }
    }

    pub fn mail(&self) -> &MailStore {
        &self.mail
    }

    fn db(&self) -> &Database {
        self.mail.database()
    }

    /// The triage state of `message_id`; `None` when it was never attempted.
    pub fn status(&self, message_id: i64) -> Result<Option<TriageStatus>> {
        run_db(self.db(), |conn| {
            let row = conn
                .query_row(
                    &format!("SELECT {TRIAGE_COLUMNS} FROM mail_triage WHERE message_id = ?1"),
                    [message_id],
                    raw_row,
                )
                .optional()?;
            row.map(status_from_raw).transpose()
        })
    }

    /// Triaged messages (status `done`), optionally limited to `triaged_at` in
    /// `[since, until)`, most urgent first and newest first within a category.
    pub fn list_triaged(
        &self,
        since: Option<&str>,
        until: Option<&str>,
        limit: usize,
    ) -> Result<Vec<TriagedMessage>> {
        let rows = run_db(self.db(), |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {TRIAGE_COLUMNS_QUALIFIED} FROM mail_triage t
                 JOIN mail_messages m ON m.id = t.message_id
                 WHERE t.status = 'done'
                   AND (?1 IS NULL OR t.triaged_at >= ?1)
                   AND (?2 IS NULL OR t.triaged_at < ?2)
                 ORDER BY CASE t.category
                              WHEN 'urgent' THEN 0 WHEN 'today' THEN 1 WHEN 'info' THEN 2
                              ELSE 3 END,
                          COALESCE(m.received_at, m.sent_at, m.fetched_at) DESC, m.id DESC
                 LIMIT ?3"
            ))?;
            let mapped = stmt.query_map(params![since, until, limit as i64], raw_row)?;
            let mut rows = Vec::new();
            for row in mapped {
                rows.push(status_from_raw(row?)?);
            }
            Ok(rows)
        })?;

        let mut triaged = Vec::new();
        for status in rows {
            let TriageStatus::Done(triage) = status else {
                continue;
            };
            // A message deleted in between has no row any more; it simply drops out.
            if let Some(message) = self.mail.get_message(triage.message_id)? {
                triaged.push(TriagedMessage {
                    message,
                    triage: *triage,
                });
            }
        }
        Ok(triaged)
    }

    /// Ids of the messages triage should look at, newest first: not blocked (as far as the
    /// stored flag knows; the policy gate decides for real), account enabled, and never
    /// attempted or failed with attempts to spare (or failed long enough ago to try again).
    fn candidate_ids(&self, limit: usize, retry_exhausted_before: &str) -> Result<Vec<i64>> {
        run_db(self.db(), |conn| {
            let mut stmt = conn.prepare(
                "SELECT m.id FROM mail_messages m
                 JOIN mail_accounts a ON a.id = m.account_id
                 LEFT JOIN mail_triage t ON t.message_id = m.id
                 WHERE a.enabled = 1 AND m.ai_blocked = 0
                   AND (t.message_id IS NULL
                        OR (t.status = 'failed'
                            AND (t.attempts < ?1 OR t.updated_at < ?3)))
                 ORDER BY COALESCE(m.received_at, m.sent_at, m.fetched_at) DESC, m.id DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(
                params![MAX_ATTEMPTS, limit as i64, retry_exhausted_before],
                |row| row.get(0),
            )?;
            Ok(rows.collect::<rusqlite::Result<Vec<i64>>>()?)
        })
    }

    /// Earlier messages of `message`'s thread: the messages of the same account whose
    /// `Message-ID` appears in its `References` / `In-Reply-To`. Oldest first, at most `limit`
    /// (the most recent ones), one per `Message-ID`.
    ///
    /// This is a plain lookup. It does **not** apply the provider policy; the caller must
    /// filter what it quotes.
    pub fn thread_context(
        &self,
        message: &StoredMessage,
        limit: usize,
    ) -> Result<Vec<StoredMessage>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut ids: Vec<&str> = Vec::new();
        for id in message
            .references
            .iter()
            .map(String::as_str)
            .chain(message.in_reply_to.as_deref())
        {
            if !id.is_empty() && Some(id) != message.message_id.as_deref() && !ids.contains(&id) {
                ids.push(id);
            }
        }
        if ids.len() > MAX_THREAD_REFERENCES {
            // The newest references are the closest ancestors.
            ids.drain(..ids.len() - MAX_THREAD_REFERENCES);
        }
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let found = run_db(self.db(), |conn| {
            let placeholders = vec!["?"; ids.len()].join(", ");
            let mut stmt = conn.prepare(&format!(
                "SELECT id FROM mail_messages
                 WHERE account_id = ? AND id <> ? AND message_id IN ({placeholders})
                 ORDER BY COALESCE(sent_at, received_at, fetched_at) DESC, id DESC"
            ))?;
            let mut values: Vec<rusqlite::types::Value> =
                vec![message.account_id.into(), message.id.into()];
            values.extend(
                ids.iter()
                    .map(|id| rusqlite::types::Value::from((*id).to_owned())),
            );
            let rows = stmt.query_map(params_from_iter(values), |row| row.get::<_, i64>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<i64>>>()?)
        })?;

        let mut seen = HashSet::new();
        let mut context = Vec::new();
        for id in found {
            let Some(earlier) = self.mail.get_message(id)? else {
                continue;
            };
            let key = earlier.message_id.clone().unwrap_or_default();
            if !seen.insert(key) {
                continue;
            }
            context.push(earlier);
            if context.len() == limit {
                break;
            }
        }
        context.reverse();
        Ok(context)
    }

    /// AI calls counted for `day` (`YYYY-MM-DD`, UTC).
    pub fn calls_on(&self, day: &str) -> Result<u32> {
        run_db(self.db(), |conn| {
            Ok(conn
                .query_row(
                    "SELECT calls FROM mail_ai_usage WHERE day = ?1",
                    [day],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(0))
        })
    }

    /// Counts one AI call on `day` unless that would exceed `limit`. Returns whether the call
    /// may be made. Call it before every provider call.
    pub fn reserve_call(&self, day: &str, limit: u32) -> Result<bool> {
        run_db(self.db(), |conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT INTO mail_ai_usage (day, calls) VALUES (?1, 0) ON CONFLICT(day) DO NOTHING",
                [day],
            )?;
            let changed = tx.execute(
                "UPDATE mail_ai_usage SET calls = calls + 1 WHERE day = ?1 AND calls < ?2",
                params![day, limit],
            )?;
            tx.commit()?;
            Ok(changed == 1)
        })
    }

    fn record_done(&self, triage: &Triage) -> Result<()> {
        run_db(self.db(), |conn| {
            conn.execute(
                "INSERT INTO mail_triage
                     (message_id, status, category, reason, summary, expected_action, deadline,
                      provider, model, attempts, last_error, triaged_at, updated_at)
                 VALUES (?1, 'done', ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, NULL, ?9, ?9)
                 ON CONFLICT(message_id) DO UPDATE SET
                     status = 'done', category = excluded.category, reason = excluded.reason,
                     summary = excluded.summary, expected_action = excluded.expected_action,
                     deadline = excluded.deadline, provider = excluded.provider,
                     model = excluded.model, attempts = mail_triage.attempts + 1,
                     last_error = NULL, triaged_at = excluded.triaged_at,
                     updated_at = excluded.updated_at",
                params![
                    triage.message_id,
                    triage.category.as_str(),
                    triage.reason,
                    triage.summary,
                    triage.expected_action,
                    triage.deadline,
                    triage.provider,
                    triage.model,
                    triage.triaged_at,
                ],
            )?;
            Ok(())
        })
    }

    fn record_failure(&self, message_id: i64, error: &str, now: &str) -> Result<()> {
        run_db(self.db(), |conn| {
            conn.execute(
                "INSERT INTO mail_triage (message_id, status, attempts, last_error, updated_at)
                 VALUES (?1, 'failed', 1, ?2, ?3)
                 ON CONFLICT(message_id) DO UPDATE SET
                     attempts = mail_triage.attempts + 1, last_error = excluded.last_error,
                     updated_at = excluded.updated_at
                 WHERE mail_triage.status = 'failed'",
                params![message_id, error, now],
            )?;
            Ok(())
        })
    }
}

type RawRow = (
    i64,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    u32,
    Option<String>,
    Option<String>,
);

fn raw_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
    ))
}

fn status_from_raw(raw: RawRow) -> Result<TriageStatus> {
    let (
        message_id,
        status,
        category,
        reason,
        summary,
        expected_action,
        deadline,
        provider,
        model,
        attempts,
        last_error,
        triaged_at,
    ) = raw;
    if status == "failed" {
        return Ok(TriageStatus::Failed {
            attempts,
            last_error: last_error.unwrap_or_default(),
        });
    }
    let invalid = || Error::Triage("stored triage row is incomplete".to_owned());
    Ok(TriageStatus::Done(Box::new(Triage {
        message_id,
        category: category.ok_or_else(invalid)?.parse()?,
        reason,
        summary,
        expected_action,
        deadline,
        provider: provider.unwrap_or_default(),
        model,
        triaged_at: triaged_at.ok_or_else(invalid)?,
    })))
}

/// What one triage pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TriageReport {
    /// Messages up for triage.
    pub candidates: usize,
    /// Messages that now have a result.
    pub triaged: usize,
    /// Messages the policy gate blocked: no provider was called for them.
    pub blocked: usize,
    /// Messages whose answers were unusable (retried later).
    pub failed: usize,
    /// Messages left for the next cycle because no usable provider was available.
    pub deferred: usize,
    /// AI calls made (counted against the daily limit).
    pub calls: usize,
    /// The pass stopped because the daily call limit was reached.
    pub limit_reached: bool,
    /// Provider problems seen, one line each; never contains mail content.
    pub errors: Vec<String>,
}

/// Why one call did not produce a usable answer.
enum CallFailure {
    /// The provider answered, but not with something usable. The message is marked failed.
    Answer(String),
    /// The provider refused this request as malformed or too large (HTTP 400, 413, 422). That
    /// is either about this message or about the provider's configuration, which only the
    /// following calls can tell apart.
    Rejected { name: String, error: String },
    /// The provider could not be reached or refused. The message stays pending.
    Provider { name: String, error: String },
}

/// What a message's calls came to.
enum Outcome {
    Done(Triage),
    Failed(String),
    /// See [`CallFailure::Rejected`]; the message waits for the verdict.
    Rejected {
        provider: String,
        error: String,
    },
    Deferred,
    LimitReached,
}

/// Most half-finished messages remembered (separate mode only).
const MAX_PARTIALS: usize = 500;

/// The classification of a message whose summary call has not succeeded yet. Kept in memory so
/// the call that was already paid for is not repeated on the next cycle.
#[derive(Clone)]
struct Partial {
    classification: Classification,
    provider: String,
    model: Option<String>,
}

/// Runs the triage pass.
pub struct Triager {
    store: TriageStore,
    policy: PolicyStore,
    registry: Arc<Registry>,
    config: MailConfig,
    partials: Mutex<HashMap<i64, Partial>>,
    /// Providers whose rejection circuit is open, with the time it opened. In memory only.
    tripped: Mutex<HashMap<String, DateTime<Utc>>>,
}

impl Triager {
    pub fn new(
        store: TriageStore,
        policy: PolicyStore,
        registry: Arc<Registry>,
        config: MailConfig,
    ) -> Self {
        Self {
            store,
            policy,
            registry,
            config,
            partials: Mutex::new(HashMap::new()),
            tripped: Mutex::new(HashMap::new()),
        }
    }

    pub fn store(&self) -> &TriageStore {
        &self.store
    }

    fn partials(&self) -> MutexGuard<'_, HashMap<i64, Partial>> {
        self.partials
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn forget_partial(&self, message_id: i64) {
        self.partials().remove(&message_id);
    }

    fn remember_partial(&self, message_id: i64, partial: Partial) {
        let mut partials = self.partials();
        if partials.len() >= MAX_PARTIALS {
            partials.clear();
        }
        partials.insert(message_id, partial);
    }

    /// Triages the pending messages, newest first, until none are left, the per-cycle cap is
    /// reached or the daily call limit stops the pass.
    pub async fn run(&self, now: DateTime<Utc>) -> Result<TriageReport> {
        let day = now.date_naive();
        let day_key = day.to_string();
        let stamp = timestamp(now);
        let combine = self.config.combine_classify_and_summarize;
        let limit = self.config.daily_call_limit;

        let retry_before = timestamp(now - chrono::Duration::hours(EXHAUSTED_RETRY_HOURS));
        let ids = self
            .store
            .candidate_ids(MAX_SCAN_PER_CYCLE, &retry_before)?;
        let mut report = TriageReport {
            candidates: ids.len(),
            ..TriageReport::default()
        };
        // Providers whose circuit is still open from an earlier cycle start out unusable.
        let mut unusable: HashSet<String> = {
            let mut tripped = self
                .tripped
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let cooldown = chrono::Duration::minutes(REJECTION_COOLDOWN_MINUTES);
            tripped.retain(|_, since| now - *since < cooldown);
            tripped.keys().cloned().collect()
        };
        let mut handled = 0usize;
        // Rejections not yet explained, per provider: (message id, error text).
        let mut suspects: HashMap<String, Vec<(i64, String)>> = HashMap::new();

        for id in ids {
            let Some(message) = self.store.mail().get_message(id)? else {
                continue;
            };
            // The one gate: no provider is called before this says yes.
            let decision =
                self.policy
                    .evaluate(message.account_id, &message.from_addr, &message.folder)?;
            if !decision.is_allowed() {
                report.blocked += 1;
                continue;
            }
            let Some(account) = self.store.mail().get_account(message.account_id)? else {
                continue;
            };

            let outcome = self
                .triage_one(
                    &message,
                    &account.config.email,
                    &decision,
                    combine,
                    day,
                    &day_key,
                    &stamp,
                    limit,
                    &mut unusable,
                    &mut report,
                )
                .await?;
            match outcome {
                Outcome::Done(triage) => {
                    self.store.record_done(&triage)?;
                    self.forget_partial(message.id);
                    report.triaged += 1;
                    handled += 1;
                    // A success shows the provider works: its earlier rejections were about
                    // those messages after all.
                    for provider in triage.providers() {
                        for (rejected, error) in suspects.remove(provider).unwrap_or_default() {
                            self.store.record_failure(rejected, &error, &stamp)?;
                            report.failed += 1;
                            handled += 1;
                        }
                    }
                }
                Outcome::Rejected { provider, error } => {
                    let waiting = suspects.entry(provider.clone()).or_default();
                    waiting.push((message.id, error.clone()));
                    if waiting.len() >= REJECTIONS_BEFORE_PROVIDER_IS_SUSPECT {
                        // Every request is refused: the provider or its configuration is the
                        // problem. Nobody is charged an attempt.
                        tracing::warn!(%provider, "provider keeps rejecting requests: {error}");
                        report.deferred += waiting.len();
                        report.errors.push(format!(
                            "{provider}: rejected {} requests in a row: {error}",
                            waiting.len()
                        ));
                        suspects.remove(&provider);
                        self.tripped
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .insert(provider.clone(), now);
                        unusable.insert(provider);
                    }
                }
                Outcome::Failed(error) => {
                    self.store.record_failure(message.id, &error, &stamp)?;
                    report.failed += 1;
                    handled += 1;
                }
                Outcome::Deferred => report.deferred += 1,
                Outcome::LimitReached => {
                    report.limit_reached = true;
                    break;
                }
            }
            if handled >= MAX_MESSAGES_PER_CYCLE {
                break;
            }
        }

        // Rejections that were neither followed by a success nor numerous enough to condemn
        // the provider (a nearly empty mailbox): charge them, bounded by MAX_ATTEMPTS.
        for (rejected, error) in suspects.into_values().flatten() {
            self.store.record_failure(rejected, &error, &stamp)?;
            report.failed += 1;
        }

        tracing::info!(
            candidates = report.candidates,
            triaged = report.triaged,
            blocked = report.blocked,
            failed = report.failed,
            deferred = report.deferred,
            calls = report.calls,
            limit_reached = report.limit_reached,
            "mail triage finished"
        );
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    async fn triage_one(
        &self,
        message: &StoredMessage,
        owner_email: &str,
        decision: &PolicyDecision,
        combine: bool,
        day: NaiveDate,
        day_key: &str,
        stamp: &str,
        limit: u32,
        unusable: &mut HashSet<String>,
        report: &mut TriageReport,
    ) -> Result<Outcome> {
        let tasks: &[Task] = if combine {
            &[Task::MailClassify]
        } else {
            &[Task::MailClassify, Task::MailSummarize]
        };

        // A classification paid for earlier (the summary call failed afterwards) is reused.
        let partial = if combine {
            None
        } else {
            self.partials().get(&message.id).cloned()
        };

        // Pick every provider first, so a message that cannot be fully served costs no call.
        let mut plan: Vec<(Task, Arc<dyn AiProvider>)> = Vec::new();
        for task in tasks {
            if partial.is_some() && *task == Task::MailClassify {
                continue;
            }
            match pick_provider(&self.registry, *task, decision, unusable) {
                Some(provider) => plan.push((*task, provider)),
                None => return Ok(Outcome::Deferred),
            }
        }
        // Not enough budget left for the whole message: stop instead of paying for half.
        if self.store.calls_on(day_key)? as usize + plan.len() > limit as usize {
            return Ok(Outcome::LimitReached);
        }

        let mut classification: Option<Classification> = None;
        let mut summary: Option<SummaryPart> = None;
        // Who answered, in call order: every provider that saw the mail is recorded.
        let mut answered_by: Vec<(String, Option<String>)> = Vec::new();
        if let Some(partial) = partial {
            classification = Some(partial.classification);
            answered_by.push((partial.provider, partial.model));
        }

        for (task, provider) in plan {
            if !self.store.reserve_call(day_key, limit)? {
                return Ok(Outcome::LimitReached);
            }
            report.calls += 1;

            let context = self.allowed_context(message, provider.name())?;
            let prompt = prompts::build_mail_prompt(owner_email, day, message, &context);
            let request = if combine {
                Request::new(task, prompt)
                    .with_system(prompts::system_combined())
                    .with_schema(prompts::combined_schema())
                    .with_max_tokens(TRIAGE_TOKENS)
            } else if task == Task::MailClassify {
                Request::new(task, prompt)
                    .with_system(prompts::system_classify())
                    .with_schema(prompts::classify_schema())
                    .with_max_tokens(CLASSIFY_TOKENS)
            } else {
                Request::new(task, prompt)
                    .with_system(prompts::system_summarize())
                    .with_schema(prompts::summarize_schema())
                    .with_max_tokens(SUMMARIZE_TOKENS)
            };

            let answered = match provider.complete(&request).await {
                Ok(response) => {
                    answered_by.push((response.provider.clone(), response.model.clone()));
                    response
                        .json
                        .ok_or_else(|| {
                            CallFailure::Answer("the answer carried no JSON document".to_owned())
                        })
                        .and_then(|json| parse_answer(combine, task, &json))
                }
                Err(error) if is_answer_problem(&error) => {
                    Err(CallFailure::Answer(error.to_string()))
                }
                Err(error) if is_rejection(&error) => Err(CallFailure::Rejected {
                    name: provider.name().to_owned(),
                    error: error.to_string(),
                }),
                Err(error) => Err(CallFailure::Provider {
                    name: provider.name().to_owned(),
                    error: error.to_string(),
                }),
            };

            match answered {
                Ok(Parsed::Combined(c, s)) => {
                    classification = Some(c);
                    summary = Some(s);
                }
                Ok(Parsed::Classification(c)) => {
                    let (provider, model) = answered_by.last().cloned().unwrap_or_default();
                    self.remember_partial(
                        message.id,
                        Partial {
                            classification: c.clone(),
                            provider,
                            model,
                        },
                    );
                    classification = Some(c);
                }
                Ok(Parsed::Summary(s)) => summary = Some(s),
                Err(CallFailure::Answer(error)) => {
                    tracing::warn!(message = message.id, "triage answer unusable: {error}");
                    return Ok(Outcome::Failed(error));
                }
                Err(CallFailure::Rejected { name, error }) => {
                    tracing::warn!(message = message.id, provider = %name, "request rejected: {error}");
                    return Ok(Outcome::Rejected {
                        provider: name,
                        error,
                    });
                }
                Err(CallFailure::Provider { name, error }) => {
                    tracing::warn!(provider = %name, "triage provider failed: {error}");
                    report.errors.push(format!("{name}: {error}"));
                    unusable.insert(name);
                    return Ok(Outcome::Deferred);
                }
            }
        }

        let (Some(classification), Some(summary)) = (classification, summary) else {
            return Ok(Outcome::Failed("the answers were incomplete".to_owned()));
        };
        let (provider, model) = provenance(&answered_by);
        Ok(Outcome::Done(Triage {
            message_id: message.id,
            category: classification.category,
            reason: classification.reason,
            summary: summary.summary,
            expected_action: summary.expected_action,
            deadline: summary.deadline,
            provider,
            model,
            triaged_at: stamp.to_owned(),
        }))
    }

    /// The thread context `provider` may see: every earlier message must pass the policy gate
    /// for that provider on its own.
    fn allowed_context(
        &self,
        message: &StoredMessage,
        provider: &str,
    ) -> Result<Vec<StoredMessage>> {
        let wanted = self.config.thread_context_messages as usize;
        if wanted == 0 {
            return Ok(Vec::new());
        }
        // Look at more messages than needed: some may be filtered out by the policy.
        let candidates = self.store.thread_context(message, MAX_THREAD_REFERENCES)?;
        let mut allowed = Vec::new();
        for earlier in candidates.into_iter().rev() {
            let decision =
                self.policy
                    .evaluate(earlier.account_id, &earlier.from_addr, &earlier.folder)?;
            if decision.permits(provider) {
                allowed.push(earlier);
                if allowed.len() == wanted {
                    break;
                }
            }
        }
        allowed.reverse();
        Ok(allowed)
    }
}

/// Picks the provider for `task` among those the policy allows for a message: the task's routed
/// provider when permitted, otherwise the first permitted one (names are sorted). Providers
/// that cannot be built, or that failed earlier in this cycle, are skipped. `None` when no
/// permitted provider is usable.
pub(crate) fn pick_provider(
    registry: &Registry,
    task: Task,
    decision: &PolicyDecision,
    unusable: &mut HashSet<String>,
) -> Option<Arc<dyn AiProvider>> {
    let preferred = registry
        .route_of(task)
        .filter(|name| decision.permits(name));
    let order = preferred.into_iter().chain(
        decision
            .allowed_providers
            .iter()
            .map(String::as_str)
            .filter(|name| Some(*name) != preferred),
    );
    for name in order {
        if unusable.contains(name) {
            continue;
        }
        match registry.provider(name) {
            Ok(provider) => return Some(provider),
            Err(error) => {
                tracing::warn!(
                    provider = name,
                    "allowed AI provider is not usable: {error}"
                );
                unusable.insert(name.to_owned());
            }
        }
    }
    None
}

/// Whether the model's answer, not the plumbing, was the problem. Such a failure is recorded
/// against the message (and retried a few times); the provider stays usable. Everything else
/// is either a [rejection](is_rejection) or the provider's problem (network, credentials, rate
/// limits, server errors, a missing model, and request or schema errors, which are bugs or
/// configuration and repeat for every mail) and leaves the message pending.
pub(crate) fn is_answer_problem(error: &AiError) -> bool {
    matches!(
        error,
        AiError::OutputNotJson(_) | AiError::SchemaViolation(_) | AiError::BadResponse(_)
    )
}

/// The provider refused the request as malformed or too large. It may be this message
/// (oversized, odd content) or the provider's configuration (a model that does not support
/// structured output answers every request with 400); see
/// [`REJECTIONS_BEFORE_PROVIDER_IS_SUSPECT`].
pub(crate) fn is_rejection(error: &AiError) -> bool {
    matches!(error, AiError::Http { status, .. } if matches!(*status, 400 | 413 | 422))
}

/// `provider` and `model` of a record from the calls behind it. One call: its provider. Several
/// calls (separate classify and summarize routes): the distinct providers joined with `+` in
/// call order, so nobody who saw the mail is left out.
fn provenance(answered_by: &[(String, Option<String>)]) -> (String, Option<String>) {
    fn distinct<'a>(values: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
        let mut out: Vec<&str> = Vec::new();
        for value in values {
            if !out.contains(&value) {
                out.push(value);
            }
        }
        out
    }
    let providers = distinct(answered_by.iter().map(|(provider, _)| provider.as_str())).join("+");
    let models = distinct(answered_by.iter().filter_map(|(_, model)| model.as_deref())).join("+");
    (providers, (!models.is_empty()).then_some(models))
}

/// RFC 3339 UTC with second precision, the format every timestamp column uses.
pub(crate) fn timestamp(now: DateTime<Utc>) -> String {
    now.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[derive(Clone)]
struct Classification {
    category: Category,
    reason: String,
}

struct SummaryPart {
    summary: String,
    expected_action: Option<String>,
    deadline: Option<String>,
}

enum Parsed {
    Combined(Classification, SummaryPart),
    Classification(Classification),
    Summary(SummaryPart),
}

#[derive(Deserialize)]
struct ClassifyAnswer {
    category: String,
    reason: String,
}

#[derive(Deserialize)]
struct SummarizeAnswer {
    summary: String,
    #[serde(default)]
    expected_action: String,
    #[serde(default)]
    deadline: String,
}

#[derive(Deserialize)]
struct CombinedAnswer {
    category: String,
    reason: String,
    summary: String,
    #[serde(default)]
    expected_action: String,
    #[serde(default)]
    deadline: String,
}

fn bad(what: &str) -> CallFailure {
    CallFailure::Answer(format!("the answer is unusable: {what}"))
}

fn classification(
    category: &str,
    reason: &str,
) -> std::result::Result<Classification, CallFailure> {
    Ok(Classification {
        category: category.parse().map_err(|_| bad("unknown category"))?,
        reason: prompts::clean_answer(reason, MAX_REASON_CHARS),
    })
}

fn summary_part(
    summary: &str,
    expected_action: &str,
    deadline: &str,
) -> std::result::Result<SummaryPart, CallFailure> {
    let summary = prompts::clean_answer(summary, MAX_SUMMARY_CHARS);
    if summary.is_empty() {
        return Err(bad("empty summary"));
    }
    let action = prompts::clean_answer(expected_action, MAX_ACTION_CHARS);
    let no_action = action.is_empty()
        || ["none", "-", "n/a", "yok"]
            .iter()
            .any(|word| action.eq_ignore_ascii_case(word));
    Ok(SummaryPart {
        summary,
        expected_action: (!no_action).then_some(action),
        deadline: NaiveDate::parse_from_str(deadline.trim(), "%Y-%m-%d")
            .ok()
            .map(|date| date.to_string()),
    })
}

fn parse_answer(
    combine: bool,
    task: Task,
    json: &Value,
) -> std::result::Result<Parsed, CallFailure> {
    let shape = |_| bad("unexpected shape");
    if combine {
        let a: CombinedAnswer = serde_json::from_value(json.clone()).map_err(shape)?;
        Ok(Parsed::Combined(
            classification(&a.category, &a.reason)?,
            summary_part(&a.summary, &a.expected_action, &a.deadline)?,
        ))
    } else if task == Task::MailClassify {
        let a: ClassifyAnswer = serde_json::from_value(json.clone()).map_err(shape)?;
        Ok(Parsed::Classification(classification(
            &a.category,
            &a.reason,
        )?))
    } else {
        let a: SummarizeAnswer = serde_json::from_value(json.clone()).map_err(shape)?;
        Ok(Parsed::Summary(summary_part(
            &a.summary,
            &a.expected_action,
            &a.deadline,
        )?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn category_names_round_trip_and_order_by_urgency() {
        for category in Category::ALL {
            assert_eq!(category.as_str().parse::<Category>().unwrap(), category);
        }
        assert!("critical".parse::<Category>().is_err());
        assert!(Category::Urgent < Category::Today);
        assert!(Category::Info < Category::Noise);
    }

    #[test]
    fn combined_answer_is_cleaned() {
        let parsed = parse_answer(
            true,
            Task::MailClassify,
            &json!({
                "category": "today",
                "reason": "  asks\nfor a reply ",
                "summary": "Meeting moved.",
                "expected_action": "None",
                "deadline": "2026-12-01"
            }),
        )
        .ok()
        .unwrap();
        let Parsed::Combined(c, s) = parsed else {
            panic!("expected a combined answer");
        };
        assert_eq!(c.category, Category::Today);
        assert_eq!(c.reason, "asks for a reply");
        assert_eq!(s.expected_action, None);
        assert_eq!(s.deadline.as_deref(), Some("2026-12-01"));
    }

    #[test]
    fn unparsable_deadline_is_dropped_and_empty_summary_is_rejected() {
        let part = summary_part("ok", "reply", "next friday").ok().unwrap();
        assert_eq!(part.deadline, None);
        assert_eq!(part.expected_action.as_deref(), Some("reply"));
        assert!(summary_part("  ", "", "").is_err());
    }

    #[test]
    fn unknown_category_is_an_answer_problem() {
        let result = parse_answer(
            false,
            Task::MailClassify,
            &json!({"category": "critical", "reason": "x"}),
        );
        assert!(matches!(result, Err(CallFailure::Answer(_))));
    }
}
