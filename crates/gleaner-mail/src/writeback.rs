//! Label write-back (ADR-005): Gleaner's triage category shows up in the owner's own mail
//! client as a Gmail label (`Gleaner/Urgent`, `Gleaner/Today`, `Gleaner/Info`,
//! `Gleaner/Noise`) or, on other IMAP servers, as a keyword (`Gleaner-Urgent`, ...).
//!
//! Rules:
//!
//! * **Off by default, per account.** [`WritebackStore::set_enabled`] turns it on. A disabled
//!   account is never connected to for this purpose and never written to.
//! * **A bonus, not a requirement.** A server that cannot take the mark (no Gmail extension,
//!   a folder whose `PERMANENTFLAGS` forbid new keywords, a changed `UIDVALIDITY`) is skipped;
//!   the Gleaner page is the primary view either way.
//! * **Only categories are written**, never AI text: the label name comes from a fixed table
//!   keyed by [`Category`], so nothing a model produced reaches the server.
//! * **Reclassification replaces the mark.** What was written last is remembered per message
//!   (`mail_writeback`), so a changed category removes exactly the old mark and unchanged mail
//!   is not written twice.
//! * **Blocked mail carries no mark (ADR-008).** Before a mark is written the *current*
//!   [`PolicyStore::evaluate`] decision is consulted. A mail that no provider may process any
//!   more (a sender rule was added after triage, say) gets no new mark, and a Gleaner label or
//!   keyword written earlier is removed again, because the mark is derived from an AI result.
//!   The record of the mark is dropped once the server accepted the removal or said the mark
//!   is not there (an `IMAP` error, as when the owner removed it by hand); a lost connection
//!   keeps the record, so that removal is retried next cycle.
//! * Nothing here reads, moves, deletes or sends mail; the only commands are `STORE`s of the
//!   marks above.

use std::collections::HashMap;

use rusqlite::{OptionalExtension, params};

use gleaner_core::Database;

use crate::policy::{PolicyStore, evaluate_rules};
use crate::source::MailSource;
use crate::store::MailStore;
use crate::triage::Category;
use crate::{Account, Error, Result, run_db};

/// Prefix of every Gmail label Gleaner writes (a nested label in Gmail's label tree).
pub const LABEL_PREFIX: &str = "Gleaner/";

/// Most messages written per account in one cycle; the rest follows in the next cycle.
pub const MAX_WRITES_PER_CYCLE: u32 = 200;

/// The Gmail label for `category`.
pub fn label_for(category: Category) -> &'static str {
    match category {
        Category::Urgent => "Gleaner/Urgent",
        Category::Today => "Gleaner/Today",
        Category::Info => "Gleaner/Info",
        Category::Noise => "Gleaner/Noise",
    }
}

/// The IMAP keyword for `category`. A keyword is an atom: it cannot hold `/`-like separators
/// in every client, so the hierarchy is a dash here.
pub fn keyword_for(category: Category) -> &'static str {
    match category {
        Category::Urgent => "Gleaner-Urgent",
        Category::Today => "Gleaner-Today",
        Category::Info => "Gleaner-Info",
        Category::Noise => "Gleaner-Noise",
    }
}

/// The `UID STORE` data item that adds or removes a Gmail label, for example
/// `+X-GM-LABELS ("Gleaner/Urgent")`.
pub fn gmail_labels_query(add: bool, label: &str) -> Result<String> {
    if label.is_empty() || label.len() > 200 || label.chars().any(char::is_control) {
        return Err(Error::Imap(
            "a label must be 1-200 characters without control characters".to_owned(),
        ));
    }
    let quoted = label.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!(
        "{}X-GM-LABELS (\"{quoted}\")",
        if add { '+' } else { '-' }
    ))
}

/// The `UID STORE` data item that sets or clears one flag or keyword, for example
/// `+FLAGS.SILENT (Gleaner-Urgent)`. System flags (`\Seen`) and keyword atoms are accepted;
/// anything else is refused so no caller can smuggle a second flag or command into the line.
pub fn flags_query(add: bool, flag: &str) -> Result<String> {
    let system = flag
        .strip_prefix('\\')
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphabetic()));
    let keyword = !flag.is_empty()
        && flag.len() <= 64
        && flag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '$'));
    if !system && !keyword {
        return Err(Error::Imap(
            "a flag must be a system flag or a keyword of letters, digits and - _ . $".to_owned(),
        ));
    }
    Ok(format!(
        "{}FLAGS.SILENT ({flag})",
        if add { '+' } else { '-' }
    ))
}

/// A message whose mark on the server is missing, out of date, or must go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMark {
    pub message_id: i64,
    pub folder: String,
    pub uid: u32,
    pub uid_validity: u32,
    /// The category the mark should show. For a [`blocked`](Self::blocked) message it is only
    /// the classification the stored row is about: nothing is written for it.
    pub category: Category,
    /// The category Gleaner wrote last, if it ever did.
    pub applied: Option<Category>,
    /// No AI provider may process the message any more (ADR-008): its mark is removed, not
    /// written.
    pub blocked: bool,
}

/// Persistence of the write-back switch and of what was written.
#[derive(Clone)]
pub struct WritebackStore {
    db: Database,
    policy: PolicyStore,
}

impl WritebackStore {
    pub fn new(store: &MailStore) -> Self {
        Self {
            db: store.database().clone(),
            policy: PolicyStore::new(store.database().clone()),
        }
    }

    /// Whether write-back is on for the account. An account without a setting is off.
    pub fn is_enabled(&self, account_id: i64) -> Result<bool> {
        run_db(&self.db, |conn| {
            let enabled: Option<i64> = conn
                .query_row(
                    "SELECT enabled FROM mail_writeback_accounts WHERE account_id = ?1",
                    [account_id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(enabled == Some(1))
        })
    }

    /// Turns write-back on or off for the account. Turning it off writes nothing to the
    /// mailbox: marks already there stay, and nothing new is added. Turning it on forgets
    /// which messages were skipped as unsupported, so a server that changed gets another try.
    pub fn set_enabled(&self, account_id: i64, enabled: bool) -> Result<()> {
        run_db(&self.db, |conn| {
            let exists: i64 = conn.query_row(
                "SELECT COUNT(*) FROM mail_accounts WHERE id = ?1",
                [account_id],
                |row| row.get(0),
            )?;
            if exists == 0 {
                return Err(Error::AccountNotFound(account_id));
            }
            conn.execute(
                "INSERT INTO mail_writeback_accounts (account_id, enabled) VALUES (?1, ?2)
                 ON CONFLICT(account_id) DO UPDATE SET
                     enabled = excluded.enabled,
                     updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')",
                params![account_id, i64::from(enabled)],
            )?;
            if enabled {
                // Skipped messages become pending again. Those that still carry an older mark
                // keep it on record (the retry removes it); the others have no record to keep.
                conn.execute(
                    "UPDATE mail_writeback SET status = 'applied', category = written_category
                     WHERE status = 'skipped' AND written_category IS NOT NULL AND message_id IN
                         (SELECT id FROM mail_messages WHERE account_id = ?1)",
                    [account_id],
                )?;
                conn.execute(
                    "DELETE FROM mail_writeback
                     WHERE status = 'skipped' AND written_category IS NULL AND message_id IN
                         (SELECT id FROM mail_messages WHERE account_id = ?1)",
                    [account_id],
                )?;
            }
            Ok(())
        })
    }

    /// Messages of the account whose mark must be written or removed, folder by folder.
    ///
    /// A message the policy allows to no provider *now* ([`PolicyStore::evaluate`]) never
    /// yields a write; it is listed (with [`PendingMark::blocked`]) only while a mark of
    /// Gleaner's is still on the server. Every other triaged message is listed when its mark
    /// is missing or out of date.
    ///
    /// Only messages whose `uid_validity` equals the folder's current checkpoint count: after a
    /// `UIDVALIDITY` change, rows the handover could not match keep the old value and their
    /// UIDs point at nothing (or at another mail).
    pub fn pending(&self, account_id: i64) -> Result<Vec<PendingMark>> {
        let rows = run_db(&self.db, |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, folder, uid, uid_validity, from_addr, category, written_category,
                        stale
                 FROM (
                     SELECT m.id, m.folder, m.uid, m.uid_validity, m.from_addr,
                            t.category, w.written_category,
                            (t.category IS NOT NULL
                             AND (w.message_id IS NULL OR w.category <> t.category
                                  OR w.uid <> m.uid OR w.uid_validity <> m.uid_validity))
                                AS stale,
                            (w.written_category IS NOT NULL AND w.status = 'applied')
                                AS removable
                     FROM mail_messages m
                     JOIN mail_folder_state f
                       ON f.account_id = m.account_id AND f.folder = m.folder
                      AND f.uid_validity = m.uid_validity
                     LEFT JOIN mail_triage t
                       ON t.message_id = m.id AND t.status = 'done' AND t.category IS NOT NULL
                     LEFT JOIN mail_writeback w ON w.message_id = m.id
                     WHERE m.account_id = ?1
                 )
                 WHERE stale OR removable
                 ORDER BY folder, uid",
            )?;
            let rows = stmt
                .query_map([account_id], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, u32>(2)?,
                        row.get::<_, u32>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, bool>(7)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })?;

        // One read of the account's rules for the whole pass; each (folder, sender) pair is
        // evaluated once, because many messages share both.
        let rules = self.policy.list_rules(Some(account_id))?;
        let mut allowed: HashMap<(String, String), bool> = HashMap::new();
        let mut pending = Vec::new();
        for (message_id, folder, uid, uid_validity, sender, category, written, stale) in rows {
            let category: Option<Category> = category.map(|value| value.parse()).transpose()?;
            let applied: Option<Category> = written.map(|value| value.parse()).transpose()?;
            let key = (folder.clone(), sender.clone());
            let is_allowed = match allowed.get(&key) {
                Some(is_allowed) => *is_allowed,
                None => {
                    let is_allowed = evaluate_rules(&rules, &sender, &folder).is_allowed();
                    allowed.insert(key, is_allowed);
                    is_allowed
                }
            };
            if !is_allowed {
                // Nothing is written; a mark that is still on the server has to go.
                if let Some(old) = applied {
                    pending.push(PendingMark {
                        message_id,
                        folder,
                        uid,
                        uid_validity,
                        category: category.unwrap_or(old),
                        applied,
                        blocked: true,
                    });
                }
            } else if let (true, Some(category)) = (stale, category) {
                pending.push(PendingMark {
                    message_id,
                    folder,
                    uid,
                    uid_validity,
                    category,
                    applied,
                    blocked: false,
                });
            }
        }
        Ok(pending)
    }

    /// Whether no provider may process the message under the policy as it is right now, or
    /// `None` when the message no longer exists (its account was removed meanwhile).
    fn is_blocked(&self, message_id: i64) -> Result<Option<bool>> {
        let row: Option<(i64, String, String)> = run_db(&self.db, |conn| {
            Ok(conn
                .query_row(
                    "SELECT account_id, from_addr, folder FROM mail_messages WHERE id = ?1",
                    [message_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?)
        })?;
        match row {
            Some((account_id, sender, folder)) => Ok(Some(
                !self
                    .policy
                    .evaluate(account_id, &sender, &folder)?
                    .is_allowed(),
            )),
            None => Ok(None),
        }
    }

    /// Forgets the mark of a message once it was removed from the server. A message that is
    /// allowed again later therefore counts as unmarked and gets its mark written afresh.
    fn forget(&self, message_id: i64) -> Result<()> {
        run_db(&self.db, |conn| {
            conn.execute(
                "DELETE FROM mail_writeback WHERE message_id = ?1",
                [message_id],
            )?;
            Ok(())
        })
    }

    /// The category Gleaner last wrote onto the message and that is still there, if any. A
    /// message that was only ever skipped because the server cannot take marks has none.
    pub fn applied(&self, message_id: i64) -> Result<Option<Category>> {
        run_db(&self.db, |conn| {
            Ok(conn
                .query_row(
                    "SELECT written_category FROM mail_writeback
                     WHERE message_id = ?1 AND written_category IS NOT NULL",
                    [message_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?)
        })?
        .map(|value| value.parse())
        .transpose()
    }

    fn record_applied(&self, mark: &PendingMark, now: &str) -> Result<()> {
        self.record(mark, "applied", now)
    }

    /// Remembers that the server cannot take this mark, so the next cycle leaves the message
    /// alone (and does not even connect for it) until its category changes.
    fn record_skipped(&self, mark: &PendingMark, now: &str) -> Result<()> {
        self.record(mark, "skipped", now)
    }

    fn record(&self, mark: &PendingMark, status: &str, now: &str) -> Result<()> {
        run_db(&self.db, |conn| {
            conn.execute(
                // A skipped row has written nothing, so it keeps whatever was written before.
                "INSERT INTO mail_writeback
                     (message_id, status, category, written_category, uid, uid_validity,
                      applied_at)
                 VALUES (?1, ?2, ?3, CASE ?2 WHEN 'applied' THEN ?3 END, ?4, ?5, ?6)
                 ON CONFLICT(message_id) DO UPDATE SET
                     status = excluded.status, category = excluded.category,
                     written_category = CASE excluded.status
                         WHEN 'applied' THEN excluded.category
                         ELSE mail_writeback.written_category END,
                     uid = excluded.uid, uid_validity = excluded.uid_validity,
                     applied_at = excluded.applied_at",
                params![
                    mark.message_id,
                    status,
                    mark.category.as_str(),
                    mark.uid,
                    mark.uid_validity,
                    now
                ],
            )?;
            Ok(())
        })
    }
}

/// What write-back did for one account in one cycle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountWriteback {
    pub account_id: i64,
    /// Messages whose mark was written.
    pub written: u32,
    /// Messages whose mark was removed because no AI provider may process them any more.
    pub removed: u32,
    /// Messages left alone on purpose: the server cannot take the mark, or the folder's
    /// `UIDVALIDITY` changed since the last sync.
    pub skipped: u32,
    /// Messages that could not be written because of an error; they are retried next cycle.
    pub failed: u32,
    /// The first error, without any mail content.
    pub error: Option<String>,
}

impl AccountWriteback {
    /// Writes and removals share the per-cycle budget.
    fn at_cap(&self) -> bool {
        self.written + self.removed >= MAX_WRITES_PER_CYCLE
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    GmailLabels,
    Keywords,
}

/// Writes the marks of `pending` through `source`. Never fails as a whole: problems land in
/// the report so a broken mailbox cannot stop the cycle.
pub async fn apply_marks(
    source: &mut dyn MailSource,
    store: &WritebackStore,
    account_id: i64,
    pending: &[PendingMark],
    now: &str,
) -> AccountWriteback {
    let mut report = AccountWriteback {
        account_id,
        ..AccountWriteback::default()
    };
    let capabilities = source.capabilities();
    let style = if capabilities.labels {
        Style::GmailLabels
    } else if capabilities.flags {
        Style::Keywords
    } else {
        skip(store, pending, now, &mut report);
        return report;
    };

    for folder_marks in pending.chunk_by(|a, b| a.folder == b.folder) {
        if report.at_cap() {
            break;
        }
        let folder = folder_marks[0].folder.as_str();
        let count = folder_marks.len() as u32;

        let opened = match source.open_for_write(folder).await {
            Ok(opened) => opened,
            Err(Error::Unsupported(_)) => {
                skip(store, folder_marks, now, &mut report);
                continue;
            }
            Err(error) => {
                if fail_folder(&mut report, count, &error) {
                    break;
                }
                continue;
            }
        };
        if style == Style::Keywords && !opened.keywords {
            // The folder's PERMANENTFLAGS do not allow new keywords: nothing to write here.
            skip(store, folder_marks, now, &mut report);
            continue;
        }

        for (index, mark) in folder_marks.iter().enumerate() {
            if mark.uid_validity != opened.uid_validity {
                // The server renumbered the folder since the last sync; the next sync fixes
                // the stored UIDs, and only then is writing safe.
                report.skipped += 1;
                continue;
            }
            if report.at_cap() {
                break;
            }
            // The policy may have changed since `pending` was computed (the owner edits rules
            // while a cycle runs), so it is asked again right before anything is written.
            let blocked = match store.is_blocked(mark.message_id) {
                Ok(Some(blocked)) => mark.blocked || blocked,
                // Gone since `pending` was read (the account was removed): the server is not
                // touched for it, neither to write nor to remove.
                Ok(None) => continue,
                Err(error) => {
                    report.failed += (folder_marks.len() - index) as u32;
                    report.error.get_or_insert(error.to_string());
                    return report;
                }
            };
            if blocked {
                let Some(old) = mark.applied else {
                    continue; // nothing of ours on the server, nothing to remove
                };
                let removed = match remove_mark(source, style, mark, old).await {
                    // The mark is not there (the owner removed it by hand), which some servers
                    // answer with an error: the goal is reached. Giving up on the record here
                    // would block every later mail of the folder for good.
                    Err(Error::Imap(message)) => {
                        tracing::debug!(uid = mark.uid, "removing the mark failed: {message}");
                        Ok(())
                    }
                    other => other,
                };
                match removed {
                    Ok(()) => match store.forget(mark.message_id) {
                        Ok(()) => report.removed += 1,
                        Err(error) => {
                            report.failed += 1;
                            report.error.get_or_insert(error.to_string());
                            return report;
                        }
                    },
                    Err(Error::Unsupported(_)) => {
                        skip(store, &folder_marks[index..], now, &mut report);
                        break;
                    }
                    Err(error) => {
                        // The connection is the problem, not the mark: it stays on record
                        // and the removal is tried again next cycle.
                        let remaining = (folder_marks.len() - index) as u32;
                        if fail_folder(&mut report, remaining, &error) {
                            return report;
                        }
                        break;
                    }
                }
                continue;
            }
            match write_mark(source, style, mark).await {
                Ok(()) => match store.record_applied(mark, now) {
                    Ok(()) => report.written += 1,
                    Err(error) => {
                        report.failed += 1;
                        report.error.get_or_insert(error.to_string());
                        return report;
                    }
                },
                Err(Error::Unsupported(_)) => {
                    skip(store, &folder_marks[index..], now, &mut report);
                    break;
                }
                Err(error) => {
                    // The rest of the folder waits for the next cycle.
                    let remaining = (folder_marks.len() - index) as u32;
                    if fail_folder(&mut report, remaining, &error) {
                        return report;
                    }
                    break;
                }
            }
        }
    }
    report
}

/// Leaves `marks` alone because the server cannot take them, and remembers that so the next
/// cycle does not connect again for the same messages.
fn skip(store: &WritebackStore, marks: &[PendingMark], now: &str, report: &mut AccountWriteback) {
    for mark in marks {
        report.skipped += 1;
        if let Err(error) = store.record_skipped(mark, now) {
            report.error.get_or_insert(error.to_string());
            return;
        }
    }
}

/// Records a folder-level failure. Returns `true` when the connection itself is gone and the
/// remaining folders cannot be tried either.
fn fail_folder(report: &mut AccountWriteback, count: u32, error: &Error) -> bool {
    report.failed += count;
    report.error.get_or_insert(error.to_string());
    matches!(error, Error::Connection(_) | Error::Tls(_) | Error::Auth(_))
}

/// Removes the mark of `category` from the message on the server.
async fn remove_mark(
    source: &mut dyn MailSource,
    style: Style,
    mark: &PendingMark,
    category: Category,
) -> Result<()> {
    let folder = mark.folder.as_str();
    match style {
        Style::GmailLabels => {
            source
                .remove_label(folder, mark.uid, label_for(category))
                .await
        }
        Style::Keywords => {
            source
                .set_flag(folder, mark.uid, keyword_for(category), false)
                .await
        }
    }
}

/// Replaces the old mark (if the category changed) with the new one on the server.
async fn write_mark(source: &mut dyn MailSource, style: Style, mark: &PendingMark) -> Result<()> {
    let folder = mark.folder.as_str();
    if let Some(old) = mark.applied.filter(|old| *old != mark.category) {
        // Best effort: the old mark may be gone already (the owner removed it), which some
        // servers answer with an error. A lost connection still surfaces at the next command.
        let removed = remove_mark(source, style, mark, old).await;
        match removed {
            Err(Error::Imap(message)) => {
                tracing::debug!(uid = mark.uid, "removing the old mark failed: {message}");
            }
            other => other?,
        }
    }
    match style {
        Style::GmailLabels => {
            source
                .set_label(folder, mark.uid, label_for(mark.category))
                .await
        }
        Style::Keywords => {
            source
                .set_flag(folder, mark.uid, keyword_for(mark.category), true)
                .await
        }
    }
}

/// Runs write-back for one account: connects only when something is pending.
pub(crate) async fn run_account(
    connector: &dyn crate::SourceConnector,
    store: &WritebackStore,
    account: &Account,
    now: &str,
) -> Option<AccountWriteback> {
    let failure = |error: Error| AccountWriteback {
        account_id: account.id,
        error: Some(error.to_string()),
        ..AccountWriteback::default()
    };
    let enabled = match store.is_enabled(account.id) {
        Ok(enabled) => enabled,
        Err(error) => return Some(failure(error)),
    };
    if !enabled {
        return None;
    }
    let pending = match store.pending(account.id) {
        Ok(pending) => pending,
        Err(error) => return Some(failure(error)),
    };
    if pending.is_empty() {
        return None;
    }
    let mut source = match connector.connect(account).await {
        Ok(source) => source,
        Err(error) => {
            tracing::warn!(
                account = account.id,
                "label write-back could not connect: {error}"
            );
            let mut report = failure(error);
            report.failed = pending.len() as u32;
            return Some(report);
        }
    };
    let report = apply_marks(source.as_mut(), store, account.id, &pending, now).await;
    source.close().await;
    if let Some(error) = &report.error {
        tracing::warn!(account = account.id, "label write-back: {error}");
    }
    Some(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gmail_label_commands_quote_the_label() {
        assert_eq!(
            gmail_labels_query(true, label_for(Category::Urgent)).unwrap(),
            "+X-GM-LABELS (\"Gleaner/Urgent\")"
        );
        assert_eq!(
            gmail_labels_query(false, label_for(Category::Noise)).unwrap(),
            "-X-GM-LABELS (\"Gleaner/Noise\")"
        );
        assert_eq!(
            gmail_labels_query(true, "a\"b\\c").unwrap(),
            "+X-GM-LABELS (\"a\\\"b\\\\c\")"
        );
    }

    #[test]
    fn labels_with_control_characters_or_no_text_are_refused() {
        for label in ["", "a\r\nb", "a\u{0}b"] {
            assert!(gmail_labels_query(true, label).is_err(), "{label:?}");
        }
        assert!(gmail_labels_query(true, &"x".repeat(201)).is_err());
    }

    #[test]
    fn flag_commands_accept_keywords_and_system_flags_only() {
        assert_eq!(
            flags_query(true, keyword_for(Category::Today)).unwrap(),
            "+FLAGS.SILENT (Gleaner-Today)"
        );
        assert_eq!(
            flags_query(false, "\\Seen").unwrap(),
            "-FLAGS.SILENT (\\Seen)"
        );
        for flag in ["", "a b", "a)", "a\r\nb", "\\", "\\Se1", "x\"y", "a(b"] {
            assert!(flags_query(true, flag).is_err(), "{flag:?}");
        }
    }

    #[test]
    fn every_category_has_a_distinct_label_and_keyword() {
        let labels: std::collections::HashSet<_> =
            Category::ALL.iter().map(|c| label_for(*c)).collect();
        let keywords: std::collections::HashSet<_> =
            Category::ALL.iter().map(|c| keyword_for(*c)).collect();
        assert_eq!(labels.len(), 4);
        assert_eq!(keywords.len(), 4);
        assert!(labels.iter().all(|l| l.starts_with(LABEL_PREFIX)));
        assert!(
            Category::ALL
                .iter()
                .all(|c| flags_query(true, keyword_for(*c)).is_ok())
        );
    }
}
