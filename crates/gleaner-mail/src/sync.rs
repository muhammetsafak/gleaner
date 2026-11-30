//! The sync loop: pull new mail from a [`MailSource`] into the local store.

use gleaner_core::Secrets;

use crate::Result;
use crate::account::{Account, load_credentials};
use crate::imap::ImapSource;
use crate::source::{FetchLimits, MailSource};
use crate::store::{MailStore, StoreOutcome};

/// Upper bound on fetch rounds per folder and sync, so a huge backlog cannot pin the loop.
/// The rest is picked up by the next sync.
const MAX_ROUNDS_PER_FOLDER: u32 = 50;

/// What happened to one folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderReport {
    pub folder: String,
    pub outcome: StoreOutcome,
    /// The folder's `UIDVALIDITY` changed during this sync.
    pub reset: bool,
    /// Error text when this folder failed; other folders are still synced.
    pub error: Option<String>,
}

/// Result of syncing one account.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SyncReport {
    pub folders: Vec<FolderReport>,
}

impl SyncReport {
    pub fn inserted(&self) -> u32 {
        self.folders.iter().map(|f| f.outcome.inserted).sum()
    }

    pub fn blocked(&self) -> u32 {
        self.folders.iter().map(|f| f.outcome.blocked).sum()
    }

    pub fn skipped(&self) -> u32 {
        self.folders.iter().map(|f| f.outcome.skipped).sum()
    }

    /// Error texts of the failed folders.
    pub fn errors(&self) -> Vec<String> {
        self.folders
            .iter()
            .filter_map(|f| f.error.as_ref().map(|e| format!("{}: {e}", f.folder)))
            .collect()
    }
}

/// Syncs every configured folder of `account` through `source`.
///
/// The folder checkpoint only moves together with the stored messages, so a crash between
/// fetch and store re-fetches instead of losing mail. The outcome is recorded on the account
/// (`last_sync_at` / `last_error`).
pub async fn sync_account(
    source: &mut dyn MailSource,
    store: &MailStore,
    account: &Account,
    limits: &FetchLimits,
) -> Result<SyncReport> {
    let mut report = SyncReport::default();

    for folder in &account.config.folders {
        let mut folder_report = FolderReport {
            folder: folder.clone(),
            outcome: StoreOutcome::default(),
            reset: false,
            error: None,
        };
        if let Err(err) = sync_folder(
            source,
            store,
            account.id,
            folder,
            limits,
            &mut folder_report,
        )
        .await
        {
            tracing::warn!(account = account.id, %folder, error = %err, "folder sync failed");
            folder_report.error = Some(err.to_string());
        }
        report.folders.push(folder_report);
    }

    let errors = report.errors();
    if errors.is_empty() {
        store.record_sync_result(account.id, None)?;
    } else {
        store.record_sync_result(account.id, Some(&errors.join("; ")))?;
    }
    tracing::info!(
        account = account.id,
        inserted = report.inserted(),
        blocked = report.blocked(),
        "mail sync finished"
    );
    Ok(report)
}

async fn sync_folder(
    source: &mut dyn MailSource,
    store: &MailStore,
    account_id: i64,
    folder: &str,
    limits: &FetchLimits,
    report: &mut FolderReport,
) -> Result<()> {
    for _ in 0..MAX_ROUNDS_PER_FOLDER {
        let checkpoint = store.checkpoint(account_id, folder)?;
        let batch = source.fetch_new(folder, checkpoint, limits).await?;
        let outcome = store.apply_batch(account_id, folder, &batch)?;

        report.reset |= batch.reset;
        report.outcome.inserted += outcome.inserted;
        report.outcome.blocked += outcome.blocked;
        report.outcome.skipped += outcome.skipped;
        report.outcome.readopted += outcome.readopted;

        if !batch.has_more {
            break;
        }
    }
    Ok(())
}

/// Connects to the account's IMAP server, syncs it and logs out.
///
/// Fails before any sync when the account has no credentials or the connection or login
/// fails; that failure is recorded as the account's `last_error`.
pub async fn sync_imap_account(
    store: &MailStore,
    secrets: &Secrets,
    account: &Account,
    limits: &FetchLimits,
) -> Result<SyncReport> {
    let connected = async {
        let credentials = load_credentials(account, secrets)?;
        ImapSource::connect(&account.config, &credentials).await
    }
    .await;
    let mut source = match connected {
        Ok(source) => source,
        Err(err) => {
            store.record_sync_result(account.id, Some(&err.to_string()))?;
            return Err(err);
        }
    };
    let result = sync_account(&mut source, store, account, limits).await;
    source.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::tests::sample;
    use crate::parse::ParsedMessage;
    use crate::source::{Capabilities, Checkpoint, FetchBatch, FetchedMessage, FolderInfo};
    use async_trait::async_trait;
    use gleaner_core::Database;
    use std::collections::HashMap;

    /// An in-memory mailbox: messages per folder with ascending UIDs.
    #[derive(Default)]
    struct FakeSource {
        validity: u32,
        folders: HashMap<String, Vec<u32>>,
        fetch_calls: u32,
        fail_folder: Option<String>,
    }

    #[async_trait]
    impl MailSource for FakeSource {
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }

        async fn list_folders(&mut self) -> Result<Vec<FolderInfo>> {
            Ok(vec![])
        }

        async fn fetch_new(
            &mut self,
            folder: &str,
            checkpoint: Option<Checkpoint>,
            limits: &FetchLimits,
        ) -> Result<FetchBatch> {
            self.fetch_calls += 1;
            if self.fail_folder.as_deref() == Some(folder) {
                return Err(crate::Error::Imap("no such folder".to_owned()));
            }
            let uids = self.folders.get(folder).cloned().unwrap_or_default();
            let reset = checkpoint.is_some_and(|c| c.uid_validity != self.validity);
            let after = checkpoint
                .filter(|c| c.uid_validity == self.validity)
                .map_or(0, |c| c.last_uid);
            let pending: Vec<u32> = uids.into_iter().filter(|uid| *uid > after).collect();
            let take = pending.len().min(limits.batch_size as usize);
            let taken = &pending[..take];
            Ok(FetchBatch {
                uid_validity: self.validity,
                reset,
                messages: taken
                    .iter()
                    .map(|uid| FetchedMessage {
                        uid: *uid,
                        size: 10,
                        seen: false,
                        received_at: None,
                        message: ParsedMessage {
                            from_addr: "a@example.com".to_owned(),
                            subject: format!("m{uid}"),
                            message_id: Some(format!("m{uid}@v{}", self.validity)),
                            ..ParsedMessage::default()
                        },
                    })
                    .collect(),
                checkpoint: Checkpoint {
                    uid_validity: self.validity,
                    last_uid: taken.last().copied().unwrap_or(after),
                },
                has_more: pending.len() > take,
            })
        }

        async fn close(&mut self) {}
    }

    fn setup(folders: &[&str]) -> (MailStore, Account) {
        let store = MailStore::new(Database::open_in_memory().expect("db"));
        let account = store
            .insert_account(&crate::AccountConfig {
                folders: folders.iter().map(|f| (*f).to_owned()).collect(),
                ..sample()
            })
            .expect("account");
        (store, account)
    }

    #[tokio::test]
    async fn second_sync_does_not_fetch_again() {
        let (store, account) = setup(&["INBOX"]);
        let mut source = FakeSource {
            validity: 1,
            folders: HashMap::from([("INBOX".to_owned(), vec![1, 2, 3])]),
            ..FakeSource::default()
        };

        let first = sync_account(&mut source, &store, &account, &FetchLimits::default())
            .await
            .unwrap();
        assert_eq!(first.inserted(), 3);
        assert_eq!(first.blocked(), 3, "no rules, so every message is blocked");

        let second = sync_account(&mut source, &store, &account, &FetchLimits::default())
            .await
            .unwrap();
        assert_eq!(second.inserted(), 0);
        assert_eq!(second.skipped(), 0, "the source returned nothing to skip");
        assert_eq!(store.count_messages(account.id).unwrap(), 3);

        // New mail shows up in the next sync only.
        source.folders.get_mut("INBOX").unwrap().push(4);
        let third = sync_account(&mut source, &store, &account, &FetchLimits::default())
            .await
            .unwrap();
        assert_eq!(third.inserted(), 1);

        let stored = store.get_account(account.id).unwrap().unwrap();
        assert!(stored.last_sync_at.is_some());
        assert_eq!(stored.last_error, None);
    }

    #[tokio::test]
    async fn backlog_is_drained_in_batches() {
        let (store, account) = setup(&["INBOX"]);
        let mut source = FakeSource {
            validity: 1,
            folders: HashMap::from([("INBOX".to_owned(), (1..=25).collect())]),
            ..FakeSource::default()
        };
        let limits = FetchLimits {
            batch_size: 10,
            ..FetchLimits::default()
        };

        let report = sync_account(&mut source, &store, &account, &limits)
            .await
            .unwrap();

        assert_eq!(report.inserted(), 25);
        assert_eq!(source.fetch_calls, 3);
    }

    #[tokio::test]
    async fn one_failing_folder_does_not_stop_the_others() {
        let (store, account) = setup(&["INBOX", "Missing", "Work"]);
        let mut source = FakeSource {
            validity: 1,
            folders: HashMap::from([
                ("INBOX".to_owned(), vec![1]),
                ("Work".to_owned(), vec![1, 2]),
            ]),
            fail_folder: Some("Missing".to_owned()),
            ..FakeSource::default()
        };

        let report = sync_account(&mut source, &store, &account, &FetchLimits::default())
            .await
            .unwrap();

        assert_eq!(report.inserted(), 3);
        assert_eq!(report.errors().len(), 1);
        assert!(report.errors()[0].starts_with("Missing:"));
        let stored = store.get_account(account.id).unwrap().unwrap();
        assert!(stored.last_error.as_deref().unwrap().contains("Missing"));
        assert_eq!(stored.last_sync_at, None);
    }

    #[tokio::test]
    async fn uid_validity_change_is_reported() {
        let (store, account) = setup(&["INBOX"]);
        let mut source = FakeSource {
            validity: 1,
            folders: HashMap::from([("INBOX".to_owned(), vec![1, 2])]),
            ..FakeSource::default()
        };
        sync_account(&mut source, &store, &account, &FetchLimits::default())
            .await
            .unwrap();

        // The server renumbered the mailbox.
        source.validity = 2;
        source.folders.insert("INBOX".to_owned(), vec![101, 102]);
        let report = sync_account(&mut source, &store, &account, &FetchLimits::default())
            .await
            .unwrap();

        assert!(report.folders[0].reset);
        // The fake derives Message-IDs from the validity, so these count as new messages.
        assert_eq!(report.inserted(), 2);
        assert_eq!(
            store.checkpoint(account.id, "INBOX").unwrap().unwrap(),
            Checkpoint {
                uid_validity: 2,
                last_uid: 102
            }
        );
    }

    #[tokio::test]
    async fn write_methods_are_unsupported_by_default() {
        let mut source = FakeSource::default();
        assert!(matches!(
            source.set_label("INBOX", 1, "x").await,
            Err(crate::Error::Unsupported(_))
        ));
        assert!(matches!(
            source.set_flag("INBOX", 1, "\\Seen", true).await,
            Err(crate::Error::Unsupported(_))
        ));
        assert!(matches!(
            source.append_draft(b"Subject: x\r\n\r\n").await,
            Err(crate::Error::Unsupported(_))
        ));
        assert_eq!(source.capabilities(), Capabilities::default());
    }
}
