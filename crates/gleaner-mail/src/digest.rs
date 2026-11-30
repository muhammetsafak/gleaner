//! The daily mail digest.
//!
//! The digest covers the messages that were **triaged** on a UTC day (`triaged_at`): a message
//! that was never triaged (blocked by the policy, not processed yet, failed) is not in it.
//! `noise` mails are left out; they are only counted.
//!
//! The digest text is produced with the `digest` AI task, and it obeys the provider policy
//! like every other mail call (ADR-008): the policy is evaluated again at digest time, a
//! message that is blocked now is dropped, and each message goes only to a provider its policy
//! permits. Because different mails may allow different providers, a day's digest can have
//! several sections, one per provider; each section's items are exactly the mails that were sent
//! to that provider. The overview text is AI output: it is stored and displayed, never acted on.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use gleaner_ai::{Registry, Request, Task};
use gleaner_core::config::MailConfig;
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;

use crate::policy::PolicyStore;
use crate::prompts::{self, DigestLine, MAX_OVERVIEW_CHARS};
use crate::triage::{
    Category, TriageStore, TriagedMessage, is_answer_problem, pick_provider, timestamp,
};
use crate::{Error, Result, run_db};

/// Most mails listed (and sent to a provider) per section.
pub const MAX_ITEMS_PER_SECTION: usize = 60;

/// Most triaged mails of one day considered.
const MAX_ITEMS_PER_DAY: usize = 500;

const DIGEST_TOKENS: u32 = 700;

/// One mail in a digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestItem {
    pub message_id: i64,
    pub subject: String,
    /// Sender name, or the address when there is no name.
    pub from: String,
    pub category: Category,
    pub summary: String,
    pub expected_action: Option<String>,
    pub deadline: Option<String>,
}

/// The part of a digest written by one provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestSection {
    pub provider: String,
    /// AI output, untrusted.
    pub overview: String,
    pub items: Vec<DigestItem>,
    /// UTC, RFC 3339.
    pub created_at: String,
}

/// A day's digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Digest {
    pub day: NaiveDate,
    pub sections: Vec<DigestSection>,
}

impl Digest {
    /// Every mail in the digest, most urgent first within each section.
    pub fn items(&self) -> impl Iterator<Item = &DigestItem> {
        self.sections
            .iter()
            .flat_map(|section| section.items.iter())
    }
}

/// What one digest run did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DigestReport {
    pub day: Option<NaiveDate>,
    /// Triaged mails of the day (all categories).
    pub triaged: usize,
    /// Mails left out because they are `noise`.
    pub noise: usize,
    /// Mails left out because the policy does not allow any usable provider now.
    pub blocked: usize,
    /// Sections written.
    pub sections: usize,
    /// AI calls made.
    pub calls: usize,
    /// The run stopped because the daily call limit was reached.
    pub limit_reached: bool,
    /// Provider problems seen, one line each; never contains mail content.
    pub errors: Vec<String>,
}

/// Database access for `mail_digests`.
#[derive(Clone)]
pub struct DigestStore {
    triage: TriageStore,
}

impl DigestStore {
    pub fn new(triage: TriageStore) -> Self {
        Self { triage }
    }

    /// The stored digest of `day`; `None` when nothing was generated for it.
    pub fn get(&self, day: NaiveDate) -> Result<Option<Digest>> {
        let day_key = day.to_string();
        let rows = run_db(self.triage.mail().database(), |conn| {
            let mut stmt = conn.prepare(
                "SELECT provider, overview, message_ids, created_at FROM mail_digests
                 WHERE day = ?1 ORDER BY provider",
            )?;
            let mapped = stmt.query_map([&day_key], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?;
            Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        if rows.is_empty() {
            return Ok(None);
        }

        let mut sections = Vec::new();
        for (provider, overview, ids, created_at) in rows {
            let ids: Vec<i64> = serde_json::from_str(&ids)
                .map_err(|_| Error::Triage("stored digest is not valid".to_owned()))?;
            let mut items = Vec::new();
            for id in ids {
                // A message deleted since, or one whose triage was redone, simply drops out.
                let Some(message) = self.triage.mail().get_message(id)? else {
                    continue;
                };
                if let Some(crate::triage::TriageStatus::Done(triage)) = self.triage.status(id)? {
                    items.push(item_of(&TriagedMessage {
                        message,
                        triage: *triage,
                    }));
                }
            }
            sections.push(DigestSection {
                provider,
                overview,
                items,
                created_at,
            });
        }
        Ok(Some(Digest { day, sections }))
    }

    fn save_section(
        &self,
        day: &str,
        provider: &str,
        model: Option<&str>,
        overview: &str,
        message_ids: &[i64],
        now: &str,
    ) -> Result<()> {
        let ids = serde_json::to_string(message_ids)
            .map_err(|_| Error::Triage("cannot encode digest ids".to_owned()))?;
        run_db(self.triage.mail().database(), |conn| {
            conn.execute(
                "INSERT INTO mail_digests (day, provider, model, overview, message_ids, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(day, provider) DO UPDATE SET
                     model = excluded.model, overview = excluded.overview,
                     message_ids = excluded.message_ids, created_at = excluded.created_at",
                params![day, provider, model, overview, ids, now],
            )?;
            Ok(())
        })
    }

    /// Removes the day's sections of providers that no longer have any mail to digest.
    fn delete_except(&self, day: &str, keep: &HashSet<String>) -> Result<()> {
        run_db(self.triage.mail().database(), |conn| {
            let existing: Vec<String> = {
                let mut stmt = conn.prepare("SELECT provider FROM mail_digests WHERE day = ?1")?;
                stmt.query_map([day], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?
            };
            for provider in existing.into_iter().filter(|name| !keep.contains(name)) {
                conn.execute(
                    "DELETE FROM mail_digests WHERE day = ?1 AND provider = ?2",
                    params![day, provider],
                )?;
            }
            Ok(())
        })
    }

    /// Day of the newest stored digest, if any.
    pub fn latest_day(&self) -> Result<Option<NaiveDate>> {
        let day: Option<String> = run_db(self.triage.mail().database(), |conn| {
            Ok(conn
                .query_row("SELECT MAX(day) FROM mail_digests", [], |row| row.get(0))
                .optional()?
                .flatten())
        })?;
        Ok(day.and_then(|day| NaiveDate::parse_from_str(&day, "%Y-%m-%d").ok()))
    }
}

fn item_of(entry: &TriagedMessage) -> DigestItem {
    let message = &entry.message;
    let from = message
        .from_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(&message.from_addr)
        .to_owned();
    DigestItem {
        message_id: message.id,
        subject: message.subject.clone(),
        from,
        category: entry.triage.category,
        summary: entry.triage.summary.clone(),
        expected_action: entry.triage.expected_action.clone(),
        deadline: entry.triage.deadline.clone(),
    }
}

#[derive(Deserialize)]
struct OverviewAnswer {
    overview: String,
}

/// Generates the digests.
pub struct Digester {
    triage: TriageStore,
    store: DigestStore,
    policy: PolicyStore,
    registry: Arc<Registry>,
    config: MailConfig,
}

impl Digester {
    pub fn new(
        triage: TriageStore,
        policy: PolicyStore,
        registry: Arc<Registry>,
        config: MailConfig,
    ) -> Self {
        Self {
            store: DigestStore::new(triage.clone()),
            triage,
            policy,
            registry,
            config,
        }
    }

    pub fn store(&self) -> &DigestStore {
        &self.store
    }

    /// Writes (or rewrites) the digest of `day` from the mails triaged on that day.
    ///
    /// A provider that fails keeps the section it had before; a section whose provider no longer
    /// has any mail to digest is removed.
    pub async fn generate(&self, day: NaiveDate, now: DateTime<Utc>) -> Result<DigestReport> {
        let day_key = day.to_string();
        let since = format!("{day_key}T00:00:00Z");
        let until = format!(
            "{}T00:00:00Z",
            day.succ_opt().unwrap_or(day) // chrono's last date has no successor
        );
        let stamp = timestamp(now);
        let usage_day = now.date_naive().to_string();
        let limit = self.config.daily_call_limit;

        let triaged = self
            .triage
            .list_triaged(Some(&since), Some(&until), MAX_ITEMS_PER_DAY)?;
        let mut report = DigestReport {
            day: Some(day),
            triaged: triaged.len(),
            ..DigestReport::default()
        };

        // Group the mails by the provider each may go to. The policy is evaluated now, not
        // when the mail was triaged: a rule changed in between applies.
        let mut unusable: HashSet<String> = HashSet::new();
        let mut groups: BTreeMap<String, Vec<TriagedMessage>> = BTreeMap::new();
        for entry in triaged {
            if entry.triage.category == Category::Noise {
                report.noise += 1;
                continue;
            }
            let decision = self.policy.evaluate(
                entry.message.account_id,
                &entry.message.from_addr,
                &entry.message.folder,
            )?;
            if !decision.is_allowed() {
                report.blocked += 1;
                continue;
            }
            match pick_provider(&self.registry, Task::Digest, &decision, &mut unusable) {
                Some(provider) => groups
                    .entry(provider.name().to_owned())
                    .or_default()
                    .push(entry),
                None => report.blocked += 1,
            }
        }

        let providers: HashSet<String> = groups.keys().cloned().collect();
        for (provider_name, mut entries) in groups {
            // `list_triaged` already put the most urgent first.
            entries.truncate(MAX_ITEMS_PER_SECTION);
            let lines: Vec<DigestLine<'_>> = entries
                .iter()
                .map(|entry| DigestLine {
                    category: entry.triage.category.as_str(),
                    from: entry
                        .message
                        .from_name
                        .as_deref()
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or(&entry.message.from_addr),
                    subject: &entry.message.subject,
                    summary: &entry.triage.summary,
                    expected_action: entry.triage.expected_action.as_deref(),
                    deadline: entry.triage.deadline.as_deref(),
                })
                .collect();

            let provider = match self.registry.provider(&provider_name) {
                Ok(provider) => provider,
                Err(error) => {
                    report.errors.push(format!("{provider_name}: {error}"));
                    continue;
                }
            };
            if !self.triage.reserve_call(&usage_day, limit)? {
                report.limit_reached = true;
                break;
            }
            report.calls += 1;

            let request = Request::new(Task::Digest, prompts::build_digest_prompt(day, &lines))
                .with_system(prompts::system_digest())
                .with_schema(prompts::digest_schema())
                .with_max_tokens(DIGEST_TOKENS);
            let response = match provider.complete(&request).await {
                Ok(response) => response,
                Err(error) => {
                    let kind = if is_answer_problem(&error) {
                        "unusable answer"
                    } else {
                        "failed"
                    };
                    tracing::warn!(provider = %provider_name, "digest {kind}: {error}");
                    report.errors.push(format!("{provider_name}: {error}"));
                    continue;
                }
            };
            let overview = response
                .json
                .and_then(|json| serde_json::from_value::<OverviewAnswer>(json).ok())
                .map(|answer| prompts::clean_answer(&answer.overview, MAX_OVERVIEW_CHARS))
                .filter(|overview| !overview.is_empty());
            let Some(overview) = overview else {
                report
                    .errors
                    .push(format!("{provider_name}: the digest answer is unusable"));
                continue;
            };

            let ids: Vec<i64> = entries.iter().map(|entry| entry.message.id).collect();
            self.store.save_section(
                &day_key,
                &provider_name,
                response.model.as_deref(),
                &overview,
                &ids,
                &stamp,
            )?;
            report.sections += 1;
        }

        // Only prune when the run was not cut short: a failed or limited provider keeps its
        // previous section.
        if report.errors.is_empty() && !report.limit_reached {
            self.store.delete_except(&day_key, &providers)?;
        }
        tracing::info!(
            day = %day_key,
            triaged = report.triaged,
            sections = report.sections,
            calls = report.calls,
            "mail digest finished"
        );
        Ok(report)
    }
}
