//! Local storage of accounts, sync checkpoints and fetched messages (`V3__mail.sql`).
//!
//! All calls are short and synchronous, like the rest of the database layer; async callers
//! wrap them in `tokio::task::spawn_blocking` (or call them between awaits, as the sync loop
//! does).

use rusqlite::{Connection, OptionalExtension, Row, params};

use gleaner_core::Database;

use crate::account::{Account, AccountConfig, AuthMethod, Security};
use crate::policy::{evaluate_rules, load_rules};
use crate::source::{Checkpoint, FetchBatch};
use crate::{Error, Result, run_db};

/// A message as stored locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMessage {
    pub id: i64,
    pub account_id: i64,
    pub folder: String,
    pub uid: u32,
    pub uid_validity: u32,
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub subject: String,
    pub from_name: Option<String>,
    pub from_addr: String,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub sent_at: Option<String>,
    pub received_at: Option<String>,
    /// Untrusted plain text. Escape it when it is rendered.
    pub body_text: String,
    pub body_truncated: bool,
    pub size_bytes: u32,
    pub is_seen: bool,
    /// No AI provider may process this message (ADR-008).
    pub ai_blocked: bool,
}

/// What [`MailStore::apply_batch`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StoreOutcome {
    /// New rows.
    pub inserted: u32,
    /// Of the new rows, how many are blocked from AI by the policy.
    pub blocked: u32,
    /// Messages that were already stored under the same UID.
    pub skipped: u32,
    /// Messages known from before a `UIDVALIDITY` reset that got their new UID.
    pub readopted: u32,
}

/// Handle to the mail tables. Cloning is cheap.
#[derive(Clone)]
pub struct MailStore {
    db: Database,
}

const MESSAGE_COLUMNS: &str = "id, account_id, folder, uid, uid_validity, message_id, \
    in_reply_to, refs, subject, from_name, from_addr, to_addrs, cc_addrs, sent_at, received_at, \
    body_text, body_truncated, size_bytes, is_seen, ai_blocked";

impl MailStore {
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    /// The underlying database handle.
    pub fn database(&self) -> &Database {
        &self.db
    }

    /// Validates `config` and stores it as a new account. The password is not handled here;
    /// see [`crate::account::add_account`].
    pub fn insert_account(&self, config: &AccountConfig) -> Result<Account> {
        config.validate()?;
        let folders = serde_json::to_string(&config.folders)
            .map_err(|e| Error::InvalidAccount(format!("cannot encode folders: {e}")))?;
        run_db(&self.db, |conn| {
            let inserted = conn.execute(
                "INSERT INTO mail_accounts
                     (name, email, host, port, security, auth_method, username, folders)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    config.name,
                    config.email,
                    config.host,
                    config.port,
                    config.security.as_str(),
                    config.auth.as_str(),
                    config.username,
                    folders
                ],
            );
            match inserted {
                Ok(_) => {}
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if err.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    return Err(Error::InvalidAccount(format!(
                        "an account named '{}' already exists",
                        config.name
                    )));
                }
                Err(err) => return Err(err.into()),
            }
            let id = conn.last_insert_rowid();
            get_account_row(conn, id)?.ok_or(Error::AccountNotFound(id))
        })
    }

    pub fn get_account(&self, id: i64) -> Result<Option<Account>> {
        run_db(&self.db, |conn| get_account_row(conn, id))
    }

    /// All accounts, ordered by id.
    pub fn list_accounts(&self) -> Result<Vec<Account>> {
        run_db(&self.db, |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {ACCOUNT_COLUMNS} FROM mail_accounts ORDER BY id"
            ))?;
            let rows = stmt.query_map([], account_from_row)?;
            let mut accounts = Vec::new();
            for row in rows {
                accounts.push(row??);
            }
            Ok(accounts)
        })
    }

    /// Deletes the account with its messages, checkpoints and rules, and every daily digest
    /// that was written from one of its messages (a digest is shared by all accounts of a day
    /// and provider, so another account's mail in that digest goes with it; a digest is only
    /// rebuilt when mail is triaged again). Returns how many digests went.
    pub fn delete_account(&self, id: i64) -> Result<usize> {
        run_db(&self.db, |conn| {
            let tx = conn.transaction()?;
            let exists: i64 = tx.query_row(
                "SELECT COUNT(*) FROM mail_accounts WHERE id = ?1",
                [id],
                |row| row.get(0),
            )?;
            if exists == 0 {
                return Err(Error::AccountNotFound(id));
            }
            // Before the cascade: the digests name messages by id.
            let digests = tx.execute(
                "DELETE FROM mail_digests WHERE EXISTS (
                     SELECT 1 FROM json_each(mail_digests.message_ids) AS ids
                     WHERE ids.value IN (SELECT id FROM mail_messages WHERE account_id = ?1))",
                [id],
            )?;
            tx.execute("DELETE FROM mail_accounts WHERE id = ?1", [id])?;
            tx.commit()?;
            Ok(digests)
        })
    }

    /// Records the outcome of a sync: `None` clears the error and stamps `last_sync_at`.
    pub fn record_sync_result(&self, id: i64, error: Option<&str>) -> Result<()> {
        run_db(&self.db, |conn| {
            match error {
                None => conn.execute(
                    "UPDATE mail_accounts
                     SET last_sync_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), last_error = NULL
                     WHERE id = ?1",
                    [id],
                )?,
                Some(message) => conn.execute(
                    "UPDATE mail_accounts SET last_error = ?2 WHERE id = ?1",
                    params![id, message],
                )?,
            };
            Ok(())
        })
    }

    /// Where the last sync of `folder` stopped, if it ever ran.
    pub fn checkpoint(&self, account_id: i64, folder: &str) -> Result<Option<Checkpoint>> {
        run_db(&self.db, |conn| {
            Ok(conn
                .query_row(
                    "SELECT uid_validity, last_uid FROM mail_folder_state
                     WHERE account_id = ?1 AND folder = ?2",
                    params![account_id, folder],
                    |row| {
                        Ok(Checkpoint {
                            uid_validity: row.get(0)?,
                            last_uid: row.get(1)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// Stores a fetched batch and moves the folder checkpoint, in one transaction.
    ///
    /// Every new message is evaluated against the account's policy rules and stored with
    /// `ai_blocked` accordingly. Messages already stored under the same `(uid_validity, uid)`
    /// are left alone, so re-applying a batch changes nothing. After a `UIDVALIDITY` reset a
    /// message that is already known by `Message-ID` keeps its row and gets the new UID.
    pub fn apply_batch(
        &self,
        account_id: i64,
        folder: &str,
        batch: &FetchBatch,
    ) -> Result<StoreOutcome> {
        run_db(&self.db, |conn| {
            let tx = conn.transaction()?;
            let rules = load_rules(&tx, Some(account_id))?;
            let mut outcome = StoreOutcome::default();

            for fetched in &batch.messages {
                let msg = &fetched.message;
                let blocked = !evaluate_rules(&rules, &msg.from_addr, folder).is_allowed();

                let same_uid: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM mail_messages
                         WHERE account_id = ?1 AND folder = ?2 AND uid_validity = ?3 AND uid = ?4",
                        params![account_id, folder, batch.uid_validity, fetched.uid],
                        |row| row.get(0),
                    )
                    .optional()?;
                if same_uid.is_some() {
                    outcome.skipped += 1;
                    continue;
                }

                if let Some(message_id) = &msg.message_id {
                    let known: Option<i64> = tx
                        .query_row(
                            "SELECT id FROM mail_messages
                             WHERE account_id = ?1 AND folder = ?2 AND message_id = ?3
                               AND uid_validity <> ?4 AND from_addr = ?5
                             ORDER BY id LIMIT 1",
                            params![
                                account_id,
                                folder,
                                message_id,
                                batch.uid_validity,
                                msg.from_addr
                            ],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if let Some(id) = known {
                        tx.execute(
                            "UPDATE mail_messages
                             SET uid = ?1, uid_validity = ?2, is_seen = ?3, ai_blocked = ?4
                             WHERE id = ?5",
                            params![fetched.uid, batch.uid_validity, fetched.seen, blocked, id],
                        )?;
                        outcome.readopted += 1;
                        continue;
                    }
                }

                tx.execute(
                    "INSERT INTO mail_messages
                         (account_id, folder, uid, uid_validity, message_id, in_reply_to, refs,
                          subject, from_name, from_addr, to_addrs, cc_addrs, sent_at,
                          received_at, body_text, body_truncated, size_bytes, is_seen,
                          ai_blocked)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                             ?16, ?17, ?18, ?19)",
                    params![
                        account_id,
                        folder,
                        fetched.uid,
                        batch.uid_validity,
                        msg.message_id,
                        msg.in_reply_to,
                        json(&msg.references),
                        msg.subject,
                        msg.from_name,
                        msg.from_addr,
                        json(&msg.to_addrs),
                        json(&msg.cc_addrs),
                        msg.sent_at,
                        fetched.received_at,
                        msg.body_text,
                        msg.body_truncated,
                        fetched.size,
                        fetched.seen,
                        blocked,
                    ],
                )?;
                outcome.inserted += 1;
                if blocked {
                    outcome.blocked += 1;
                }
            }

            tx.execute(
                "INSERT INTO mail_folder_state (account_id, folder, uid_validity, last_uid)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(account_id, folder) DO UPDATE SET
                     uid_validity = excluded.uid_validity,
                     last_uid = excluded.last_uid,
                     updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')",
                params![
                    account_id,
                    folder,
                    batch.checkpoint.uid_validity,
                    batch.checkpoint.last_uid
                ],
            )?;
            tx.commit()?;
            Ok(outcome)
        })
    }

    /// Newest messages of an account first (by receive time, then id).
    pub fn list_messages(&self, account_id: i64, limit: usize) -> Result<Vec<StoredMessage>> {
        run_db(&self.db, |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM mail_messages WHERE account_id = ?1
                 ORDER BY COALESCE(received_at, sent_at, fetched_at) DESC, id DESC LIMIT ?2"
            ))?;
            let rows = stmt.query_map(params![account_id, limit as i64], message_from_row)?;
            let mut messages = Vec::new();
            for row in rows {
                messages.push(row?);
            }
            Ok(messages)
        })
    }

    pub fn get_message(&self, id: i64) -> Result<Option<StoredMessage>> {
        run_db(&self.db, |conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {MESSAGE_COLUMNS} FROM mail_messages WHERE id = ?1"),
                    [id],
                    message_from_row,
                )
                .optional()?)
        })
    }

    pub fn count_messages(&self, account_id: i64) -> Result<u32> {
        run_db(&self.db, |conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM mail_messages WHERE account_id = ?1",
                [account_id],
                |row| row.get(0),
            )?)
        })
    }
}

const ACCOUNT_COLUMNS: &str = "id, name, email, host, port, security, auth_method, username, \
    folders, enabled, last_sync_at, last_error";

fn get_account_row(conn: &Connection, id: i64) -> Result<Option<Account>> {
    conn.query_row(
        &format!("SELECT {ACCOUNT_COLUMNS} FROM mail_accounts WHERE id = ?1"),
        [id],
        account_from_row,
    )
    .optional()?
    .transpose()
}

/// Maps a row; the inner `Result` carries values that fail this crate's own parsing.
fn account_from_row(row: &Row<'_>) -> rusqlite::Result<Result<Account>> {
    let security: String = row.get(5)?;
    let auth: String = row.get(6)?;
    let folders: String = row.get(8)?;
    let account = (|| -> Result<Account> {
        Ok(Account {
            id: row.get(0)?,
            config: AccountConfig {
                name: row.get(1)?,
                email: row.get(2)?,
                host: row.get(3)?,
                port: row.get(4)?,
                security: security.parse::<Security>()?,
                auth: auth.parse::<AuthMethod>()?,
                username: row.get(7)?,
                folders: serde_json::from_str(&folders).map_err(|_| {
                    Error::InvalidAccount("stored folder list is not valid".to_owned())
                })?,
            },
            enabled: row.get::<_, i64>(9)? != 0,
            last_sync_at: row.get(10)?,
            last_error: row.get(11)?,
        })
    })();
    Ok(account)
}

fn message_from_row(row: &Row<'_>) -> rusqlite::Result<StoredMessage> {
    Ok(StoredMessage {
        id: row.get(0)?,
        account_id: row.get(1)?,
        folder: row.get(2)?,
        uid: row.get(3)?,
        uid_validity: row.get(4)?,
        message_id: row.get(5)?,
        in_reply_to: row.get(6)?,
        references: parse_list(&row.get::<_, String>(7)?),
        subject: row.get(8)?,
        from_name: row.get(9)?,
        from_addr: row.get(10)?,
        to_addrs: parse_list(&row.get::<_, String>(11)?),
        cc_addrs: parse_list(&row.get::<_, String>(12)?),
        sent_at: row.get(13)?,
        received_at: row.get(14)?,
        body_text: row.get(15)?,
        body_truncated: row.get::<_, i64>(16)? != 0,
        size_bytes: row.get(17)?,
        is_seen: row.get::<_, i64>(18)? != 0,
        ai_blocked: row.get::<_, i64>(19)? != 0,
    })
}

fn json(list: &[String]) -> String {
    serde_json::to_string(list).unwrap_or_else(|_| "[]".to_owned())
}

fn parse_list(value: &str) -> Vec<String> {
    serde_json::from_str(value).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::tests::sample;
    use crate::parse::ParsedMessage;
    use crate::policy::{NewRule, PolicyStore};
    use crate::source::FetchedMessage;

    fn store() -> (MailStore, Account) {
        let store = MailStore::new(Database::open_in_memory().expect("db"));
        let account = store.insert_account(&sample()).expect("account");
        (store, account)
    }

    fn fetched(uid: u32, from: &str, message_id: Option<&str>) -> FetchedMessage {
        FetchedMessage {
            uid,
            size: 100,
            seen: false,
            received_at: Some(format!("2026-11-25T10:00:{uid:02}Z")),
            message: ParsedMessage {
                message_id: message_id.map(str::to_owned),
                subject: format!("subject {uid}"),
                from_addr: from.to_owned(),
                to_addrs: vec!["me@example.com".to_owned()],
                body_text: format!("body {uid}"),
                ..ParsedMessage::default()
            },
        }
    }

    fn batch(validity: u32, messages: Vec<FetchedMessage>) -> FetchBatch {
        let last_uid = messages.iter().map(|m| m.uid).max().unwrap_or(0);
        FetchBatch {
            uid_validity: validity,
            reset: false,
            messages,
            checkpoint: Checkpoint {
                uid_validity: validity,
                last_uid,
            },
            has_more: false,
        }
    }

    #[test]
    fn account_round_trip_and_unique_name() {
        let (store, account) = store();
        assert_eq!(account.config, sample());
        assert!(account.enabled);
        assert_eq!(account.last_sync_at, None);

        assert_eq!(
            store.get_account(account.id).unwrap(),
            Some(account.clone())
        );
        assert_eq!(
            store.list_accounts().unwrap(),
            std::slice::from_ref(&account)
        );
        assert_eq!(store.get_account(999).unwrap(), None);

        let err = store.insert_account(&sample()).expect_err("duplicate name");
        assert!(matches!(err, Error::InvalidAccount(_)), "{err}");
    }

    #[test]
    fn insert_rejects_invalid_config_at_the_storage_boundary() {
        let (store, _) = store();
        let bad = AccountConfig {
            name: "remote-plain".to_owned(),
            security: Security::Plain,
            ..sample()
        };
        assert!(matches!(
            store.insert_account(&bad),
            Err(Error::InvalidAccount(_))
        ));
    }

    #[test]
    fn sync_result_is_recorded() {
        let (store, account) = store();
        store.record_sync_result(account.id, Some("boom")).unwrap();
        let a = store.get_account(account.id).unwrap().unwrap();
        assert_eq!(a.last_error.as_deref(), Some("boom"));
        assert_eq!(a.last_sync_at, None);

        store.record_sync_result(account.id, None).unwrap();
        let a = store.get_account(account.id).unwrap().unwrap();
        assert_eq!(a.last_error, None);
        assert!(a.last_sync_at.is_some());
    }

    #[test]
    fn batch_is_stored_blocked_by_default_and_is_idempotent() {
        let (store, account) = store();
        let b = batch(
            7,
            vec![
                fetched(1, "a@example.com", Some("m1@x")),
                fetched(2, "b@example.com", Some("m2@x")),
            ],
        );

        let first = store.apply_batch(account.id, "INBOX", &b).unwrap();
        assert_eq!(
            first,
            StoreOutcome {
                inserted: 2,
                blocked: 2,
                skipped: 0,
                readopted: 0
            }
        );
        let second = store.apply_batch(account.id, "INBOX", &b).unwrap();
        assert_eq!(second.inserted, 0);
        assert_eq!(second.skipped, 2);

        assert_eq!(store.count_messages(account.id).unwrap(), 2);
        let messages = store.list_messages(account.id, 10).unwrap();
        assert_eq!(messages[0].uid, 2, "newest first");
        assert!(messages.iter().all(|m| m.ai_blocked));
        assert_eq!(messages[1].to_addrs, ["me@example.com"]);
        assert_eq!(
            store.checkpoint(account.id, "INBOX").unwrap(),
            Some(Checkpoint {
                uid_validity: 7,
                last_uid: 2
            })
        );
        assert_eq!(store.checkpoint(account.id, "Other").unwrap(), None);
    }

    #[test]
    fn allowed_senders_are_not_blocked() {
        let (store, account) = store();
        let policy = PolicyStore::new(store.database().clone());
        policy
            .upsert_rule(&NewRule {
                account_id: account.id,
                sender_pattern: Some("@trusted.com".to_owned()),
                folder_pattern: None,
                providers: vec!["local".to_owned()],
            })
            .unwrap();

        let outcome = store
            .apply_batch(
                account.id,
                "INBOX",
                &batch(
                    1,
                    vec![
                        fetched(1, "x@trusted.com", None),
                        fetched(2, "y@other.com", None),
                    ],
                ),
            )
            .unwrap();

        assert_eq!(outcome.inserted, 2);
        assert_eq!(outcome.blocked, 1);
        let messages = store.list_messages(account.id, 10).unwrap();
        let by_uid = |uid| messages.iter().find(|m| m.uid == uid).unwrap();
        assert!(!by_uid(1).ai_blocked);
        assert!(by_uid(2).ai_blocked);
    }

    #[test]
    fn changing_rules_recomputes_blocked_flags_of_stored_mail() {
        let (store, account) = store();
        let policy = PolicyStore::new(store.database().clone());
        store
            .apply_batch(
                account.id,
                "INBOX",
                &batch(
                    1,
                    vec![fetched(1, "x@a.com", None), fetched(2, "y@b.com", None)],
                ),
            )
            .unwrap();
        let blocked = |store: &MailStore| -> Vec<bool> {
            let mut messages = store.list_messages(account.id, 10).unwrap();
            messages.sort_by_key(|m| m.uid);
            messages.iter().map(|m| m.ai_blocked).collect()
        };
        assert_eq!(blocked(&store), [true, true]);

        let rule = policy
            .upsert_rule(&NewRule::for_account(account.id, vec!["local".to_owned()]))
            .unwrap();
        assert_eq!(blocked(&store), [false, false]);

        policy
            .upsert_rule(&NewRule {
                account_id: account.id,
                sender_pattern: Some("y@b.com".to_owned()),
                folder_pattern: None,
                providers: vec![],
            })
            .unwrap();
        assert_eq!(blocked(&store), [false, true]);

        policy.delete_rule(rule.id).unwrap();
        assert_eq!(blocked(&store), [true, true]);
    }

    #[test]
    fn uid_validity_reset_readopts_known_messages_instead_of_duplicating() {
        let (store, account) = store();
        store
            .apply_batch(
                account.id,
                "INBOX",
                &batch(
                    1,
                    vec![
                        fetched(10, "a@x.com", Some("same@x")),
                        fetched(11, "b@x.com", Some("other@x")),
                    ],
                ),
            )
            .unwrap();
        let original_id = store
            .list_messages(account.id, 10)
            .unwrap()
            .into_iter()
            .find(|m| m.uid == 10)
            .unwrap()
            .id;

        let mut reset = batch(
            2,
            vec![
                fetched(1, "a@x.com", Some("same@x")),
                fetched(2, "c@x.com", Some("brand-new@x")),
            ],
        );
        reset.reset = true;
        let outcome = store.apply_batch(account.id, "INBOX", &reset).unwrap();

        assert_eq!(outcome.readopted, 1);
        assert_eq!(outcome.inserted, 1);
        let adopted = store.get_message(original_id).unwrap().unwrap();
        assert_eq!((adopted.uid, adopted.uid_validity), (1, 2));
        assert_eq!(store.count_messages(account.id).unwrap(), 3);
        assert_eq!(
            store
                .checkpoint(account.id, "INBOX")
                .unwrap()
                .unwrap()
                .uid_validity,
            2
        );
    }

    #[test]
    fn readoption_requires_the_same_sender_and_keeps_the_block_flag_consistent() {
        let (store, account) = store();
        let policy = PolicyStore::new(store.database().clone());
        policy
            .upsert_rule(&NewRule {
                account_id: account.id,
                sender_pattern: Some("@allowed.example".to_owned()),
                folder_pattern: None,
                providers: vec!["p".to_owned()],
            })
            .unwrap();
        // A blocked mail from a sensitive sender is stored first.
        store
            .apply_batch(
                account.id,
                "INBOX",
                &batch(
                    1,
                    vec![fetched(10, "clinic@sensitive.example", Some("dup@x"))],
                ),
            )
            .unwrap();

        // After a UIDVALIDITY reset an allowed sender reuses the same Message-ID.
        let mut reset = batch(
            2,
            vec![fetched(1, "someone@allowed.example", Some("dup@x"))],
        );
        reset.reset = true;
        let outcome = store.apply_batch(account.id, "INBOX", &reset).unwrap();

        assert_eq!(outcome.readopted, 0);
        assert_eq!(outcome.inserted, 1);
        let mut rows = store.list_messages(account.id, 10).unwrap();
        rows.sort_by_key(|m| m.id);
        assert_eq!(rows.len(), 2);
        // The sensitive row keeps its own sender and its block flag; the new row is separate.
        assert_eq!(rows[0].from_addr, "clinic@sensitive.example");
        assert!(rows[0].ai_blocked);
        assert_eq!(rows[1].from_addr, "someone@allowed.example");
        assert!(!rows[1].ai_blocked);
    }

    #[test]
    fn deleting_an_account_removes_its_data() {
        let (store, account) = store();
        let policy = PolicyStore::new(store.database().clone());
        policy
            .upsert_rule(&NewRule::for_account(account.id, vec!["p".to_owned()]))
            .unwrap();
        store
            .apply_batch(
                account.id,
                "INBOX",
                &batch(1, vec![fetched(1, "a@b.c", None)]),
            )
            .unwrap();

        store.delete_account(account.id).unwrap();

        assert_eq!(store.count_messages(account.id).unwrap(), 0);
        assert!(policy.list_rules(None).unwrap().is_empty());
        assert_eq!(store.checkpoint(account.id, "INBOX").unwrap(), None);
        assert!(matches!(
            store.delete_account(account.id),
            Err(Error::AccountNotFound(_))
        ));
    }

    #[test]
    fn hostile_content_is_stored_verbatim_and_never_interpreted() {
        let (store, account) = store();
        let mut m = fetched(1, "a@b.c", None);
        m.message.subject = "'); DROP TABLE mail_messages; --".to_owned();
        m.message.body_text = "<script>alert(1)</script>".to_owned();
        store
            .apply_batch(account.id, "INBOX", &batch(1, vec![m]))
            .unwrap();

        let stored = &store.list_messages(account.id, 1).unwrap()[0];
        assert_eq!(stored.subject, "'); DROP TABLE mail_messages; --");
        assert_eq!(stored.body_text, "<script>alert(1)</script>");
    }
}
