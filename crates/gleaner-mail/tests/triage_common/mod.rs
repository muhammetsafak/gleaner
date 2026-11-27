//! Shared fixtures for the triage and digest tests: a database with one account, FakeProvider
//! registries and a helper that stores messages through the real `apply_batch`.
#![allow(dead_code)]

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gleaner_ai::{FakeProvider, Registry, Task};
use gleaner_core::Database;
use gleaner_core::config::MailConfig;
use gleaner_mail::parse::ParsedMessage;
use gleaner_mail::{
    Account, AccountConfig, AuthMethod, Checkpoint, FetchBatch, FetchLimits, FetchedMessage,
    FolderInfo, MailSource, MailStore, NewRule, PolicyStore, Result, Security, StoredMessage,
    TriageStore, Triager,
};
use serde_json::json;

pub const FOLDER: &str = "INBOX";

/// 2026-11-27 10:00:00 UTC.
pub fn noon() -> DateTime<Utc> {
    "2026-11-27T10:00:00Z".parse().expect("timestamp")
}

pub struct Env {
    pub db: Database,
    pub mail: MailStore,
    pub policy: PolicyStore,
    pub account: Account,
    /// The provider named `fake`; `other` is a second, independent one.
    pub fake: FakeProvider,
    pub other: FakeProvider,
    pub registry: Arc<Registry>,
    next_uid: u32,
}

impl Env {
    /// A fresh database, one account and a registry with two fake providers. `mail_classify`
    /// and `digest` are routed to `fake`.
    pub fn new() -> Self {
        let db = Database::open_in_memory().expect("db");
        let mail = MailStore::new(db.clone());
        let account = mail
            .insert_account(&AccountConfig {
                name: "work".to_owned(),
                email: "me@example.com".to_owned(),
                host: "imap.example.com".to_owned(),
                port: 993,
                security: Security::Tls,
                auth: AuthMethod::Password,
                username: "me@example.com".to_owned(),
                folders: vec![FOLDER.to_owned()],
            })
            .expect("account");
        let fake = FakeProvider::new("fake");
        let other = FakeProvider::new("other");
        let mut registry = Registry::new();
        registry.insert(Arc::new(fake.clone()));
        registry.insert(Arc::new(other.clone()));
        registry.route(Task::MailClassify, "fake").expect("route");
        registry.route(Task::MailSummarize, "fake").expect("route");
        registry.route(Task::Digest, "fake").expect("route");
        Self {
            policy: PolicyStore::new(db.clone()),
            db,
            mail,
            account,
            fake,
            other,
            registry: Arc::new(registry),
            next_uid: 1,
        }
    }

    /// Allows `providers` for all of the account's mail.
    pub fn allow_all(&self, providers: &[&str]) {
        self.policy
            .upsert_rule(&NewRule::for_account(
                self.account.id,
                providers.iter().map(|p| (*p).to_owned()).collect(),
            ))
            .expect("rule");
    }

    /// Adds a sender-scoped rule.
    pub fn rule_for_sender(&self, pattern: &str, providers: &[&str]) {
        self.policy
            .upsert_rule(&NewRule {
                account_id: self.account.id,
                sender_pattern: Some(pattern.to_owned()),
                folder_pattern: None,
                providers: providers.iter().map(|p| (*p).to_owned()).collect(),
            })
            .expect("rule");
    }

    pub fn triager(&self, config: MailConfig) -> Triager {
        Triager::new(
            TriageStore::new(self.mail.clone()),
            self.policy.clone(),
            Arc::clone(&self.registry),
            config,
        )
    }

    pub fn triage_store(&self) -> TriageStore {
        TriageStore::new(self.mail.clone())
    }

    /// Stores one message. Rules must exist before this call for `ai_blocked` to be right.
    pub fn add(&mut self, spec: Spec<'_>) -> StoredMessage {
        let uid = self.next_uid;
        self.next_uid += 1;
        let fetched = FetchedMessage {
            uid,
            size: 100,
            seen: false,
            // Later uid = later mail.
            received_at: Some(format!("2026-11-26T10:{:02}:{:02}Z", uid / 60, uid % 60)),
            message: spec.parsed(),
        };
        let batch = FetchBatch {
            uid_validity: 1,
            reset: false,
            checkpoint: Checkpoint {
                uid_validity: 1,
                last_uid: uid,
            },
            messages: vec![fetched],
            has_more: false,
        };
        self.mail
            .apply_batch(self.account.id, FOLDER, &batch)
            .expect("apply");
        self.mail
            .list_messages(self.account.id, 1000)
            .expect("list")
            .into_iter()
            .find(|m| m.uid == uid)
            .expect("stored")
    }
}

/// What a test says about a message.
#[derive(Default, Clone)]
pub struct Spec<'a> {
    pub from: &'a str,
    pub subject: &'a str,
    pub body: &'a str,
    pub message_id: Option<&'a str>,
    pub in_reply_to: Option<&'a str>,
    pub references: &'a [&'a str],
}

impl Spec<'_> {
    fn parsed(&self) -> ParsedMessage {
        ParsedMessage {
            message_id: self.message_id.map(str::to_owned),
            in_reply_to: self.in_reply_to.map(str::to_owned),
            references: self.references.iter().map(|r| (*r).to_owned()).collect(),
            subject: self.subject.to_owned(),
            from_addr: self.from.to_owned(),
            to_addrs: vec!["me@example.com".to_owned()],
            body_text: self.body.to_owned(),
            ..ParsedMessage::default()
        }
    }
}

pub fn spec<'a>(from: &'a str, subject: &'a str, body: &'a str) -> Spec<'a> {
    Spec {
        from,
        subject,
        body,
        ..Spec::default()
    }
}

pub fn config(combine: bool, daily_limit: u32) -> MailConfig {
    MailConfig {
        combine_classify_and_summarize: combine,
        daily_call_limit: daily_limit,
        ..MailConfig::default()
    }
}

/// A combined triage answer.
pub fn combined_answer(category: &str) -> String {
    json!({
        "category": category,
        "reason": "A person is waiting for an answer.",
        "summary": "Asks to confirm the meeting.",
        "expected_action": "Confirm the meeting time.",
        "deadline": "2026-11-28"
    })
    .to_string()
}

/// A mailbox that hands out a fixed set of messages once.
pub struct StaticSource {
    pub messages: Vec<FetchedMessage>,
}

#[async_trait]
impl MailSource for StaticSource {
    fn capabilities(&self) -> gleaner_mail::Capabilities {
        gleaner_mail::Capabilities::default()
    }

    async fn list_folders(&mut self) -> Result<Vec<FolderInfo>> {
        Ok(vec![])
    }

    async fn fetch_new(
        &mut self,
        _folder: &str,
        checkpoint: Option<Checkpoint>,
        _limits: &FetchLimits,
    ) -> Result<FetchBatch> {
        let last_uid = self.messages.iter().map(|m| m.uid).max().unwrap_or(0);
        let messages = if checkpoint.is_some() {
            Vec::new()
        } else {
            self.messages.clone()
        };
        Ok(FetchBatch {
            uid_validity: 1,
            reset: false,
            messages,
            checkpoint: Checkpoint {
                uid_validity: 1,
                last_uid,
            },
            has_more: false,
        })
    }

    async fn close(&mut self) {}
}

/// A registry with both fake providers, `mail_classify` and `mail_summarize` routed as given
/// and `digest` routed to `fake`.
pub fn registry_with(env: &Env, classify: &str, summarize: &str) -> Arc<Registry> {
    let mut registry = Registry::new();
    registry.insert(Arc::new(env.fake.clone()));
    registry.insert(Arc::new(env.other.clone()));
    registry.route(Task::MailClassify, classify).expect("route");
    registry
        .route(Task::MailSummarize, summarize)
        .expect("route");
    registry.route(Task::Digest, "fake").expect("route");
    Arc::new(registry)
}
