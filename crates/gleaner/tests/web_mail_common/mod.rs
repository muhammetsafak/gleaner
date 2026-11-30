//! Shared helpers for the mail web tests: a router over an in-memory database with mail wired
//! in, accounts, stored messages, triage rows and digests written straight into the tables.
#![allow(dead_code)]

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, HOST};
use axum::http::{Request, Response};
use chrono::{DateTime, Duration, Utc};
use gleaner::web::{AppState, MailWeb, router};
use gleaner_ai::{FakeProvider, Registry, Task};
use gleaner_core::config::{FeedsConfig, MailConfig};
use gleaner_core::{Database, Secrets};
use gleaner_feeds::Store;
use gleaner_mail::parse::ParsedMessage;
use gleaner_mail::{
    Account, AccountConfig, AuthMethod, Checkpoint, FetchBatch, FetchedMessage, ImapConnector,
    MailStore, NewRule, Pipeline, PolicyStore, Security, SourceConnector, StoredMessage,
};
use tower::ServiceExt;

use super::web_common::{HOST_OK, PORT};

pub const FOLDER: &str = "INBOX";

pub struct MailHarness {
    pub router: Router,
    pub state: AppState,
    pub db: Database,
    pub mail: MailStore,
    pub policy: PolicyStore,
    pub fake: FakeProvider,
    next_uid: u32,
}

impl MailHarness {
    /// The default wiring: an IMAP connector without any stored password, so a connection test
    /// fails without touching the network.
    pub fn new() -> Self {
        Self::with_connector(Arc::new(ImapConnector::new(Secrets::in_memory())))
    }

    pub fn with_connector(connector: Arc<dyn SourceConnector>) -> Self {
        let db = Database::open_in_memory().expect("database");
        let fake = FakeProvider::new("fake");
        let other = FakeProvider::new("other");
        let mut registry = Registry::new();
        registry.insert(Arc::new(fake.clone()));
        registry.insert(Arc::new(other));
        registry.route(Task::MailClassify, "fake").expect("route");
        registry.route(Task::MailSummarize, "fake").expect("route");
        registry.route(Task::Digest, "fake").expect("route");
        registry.route(Task::MailDraft, "fake").expect("route");
        let pipeline = Arc::new(Pipeline::with_connector(
            db.clone(),
            Arc::new(registry),
            MailConfig::default(),
            Arc::clone(&connector),
        ));
        let mail = pipeline.store().clone();
        let state = AppState::new(Store::new(db.clone()), FeedsConfig::default(), PORT).with_mail(
            MailWeb::new(pipeline, connector, vec!["fake".into(), "other".into()]),
        );
        Self {
            router: router(state.clone()),
            state,
            policy: PolicyStore::new(db.clone()),
            db,
            mail,
            fake,
            next_uid: 1,
        }
    }

    pub fn token(&self) -> String {
        self.state.csrf_token().to_owned()
    }

    pub async fn send(&self, request: Request<Body>) -> Response<Body> {
        self.router
            .clone()
            .oneshot(request)
            .await
            .expect("response")
    }

    pub async fn get(&self, path: &str) -> Response<Body> {
        self.send(super::web_common::get_request(path)).await
    }

    /// A urlencoded POST that carries the CSRF token.
    pub async fn post_form(&self, path: &str, fields: &str) -> Response<Body> {
        let body = format!("{fields}&csrf_token={}", self.token());
        self.send(super::web_common::form_request(path, body)).await
    }

    /// A urlencoded POST without any CSRF token.
    pub async fn post_form_without_token(&self, path: &str, fields: &str) -> Response<Body> {
        self.send(super::web_common::form_request(path, fields.to_owned()))
            .await
    }

    /// An htmx-style POST (fragment response expected).
    pub async fn post_htmx(&self, path: &str) -> Response<Body> {
        let request = Request::builder()
            .method("POST")
            .uri(path)
            .header(HOST, HOST_OK)
            .header("hx-request", "true")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("csrf_token={}", self.token())))
            .expect("request");
        self.send(request).await
    }

    pub fn add_account(&self, name: &str) -> Account {
        self.mail
            .insert_account(&AccountConfig {
                name: name.to_owned(),
                email: format!("{name}@example.com"),
                host: "imap.example.com".to_owned(),
                port: 993,
                security: Security::Tls,
                auth: AuthMethod::Password,
                username: format!("{name}@example.com"),
                folders: vec![FOLDER.to_owned()],
            })
            .expect("account")
    }

    /// Allows `providers` for all mail of the account.
    pub fn allow_all(&self, account: &Account, providers: &[&str]) {
        self.policy
            .upsert_rule(&NewRule::for_account(
                account.id,
                providers.iter().map(|p| (*p).to_owned()).collect(),
            ))
            .expect("rule");
    }

    /// Stores a message received `minutes_ago` minutes ago. Rules must exist before the call
    /// for `ai_blocked` to be right.
    pub fn add_message(
        &mut self,
        account: &Account,
        from: &str,
        subject: &str,
        body: &str,
        minutes_ago: i64,
    ) -> StoredMessage {
        self.store(
            account,
            ParsedMessage {
                subject: subject.to_owned(),
                from_addr: from.to_owned(),
                to_addrs: vec![account.config.email.clone()],
                body_text: body.to_owned(),
                ..ParsedMessage::default()
            },
            minutes_ago,
        )
    }

    /// Stores a message that went through the real parser from raw RFC 822 bytes.
    pub fn add_raw(&mut self, account: &Account, raw: &str) -> StoredMessage {
        let parsed = gleaner_mail::parse::parse_message(raw.as_bytes(), 64 * 1024).expect("parse");
        self.store(account, parsed, 5)
    }

    fn store(
        &mut self,
        account: &Account,
        message: ParsedMessage,
        minutes_ago: i64,
    ) -> StoredMessage {
        let uid = self.next_uid;
        self.next_uid += 1;
        let received: DateTime<Utc> = Utc::now() - Duration::minutes(minutes_ago);
        let batch = FetchBatch {
            uid_validity: 1,
            reset: false,
            checkpoint: Checkpoint {
                uid_validity: 1,
                last_uid: uid,
            },
            messages: vec![FetchedMessage {
                uid,
                size: 100,
                seen: false,
                received_at: Some(received.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
                message,
            }],
            has_more: false,
        };
        self.mail
            .apply_batch(account.id, FOLDER, &batch)
            .expect("apply");
        self.mail
            .list_messages(account.id, 1000)
            .expect("list")
            .into_iter()
            .find(|m| m.uid == uid)
            .expect("stored")
    }

    /// Marks a message as triaged now.
    pub fn triage(&self, message: &StoredMessage, category: &str, summary: &str) {
        self.triage_full(
            message,
            category,
            summary,
            "A reason",
            Some("An action"),
            None,
        );
    }

    pub fn triage_full(
        &self,
        message: &StoredMessage,
        category: &str,
        summary: &str,
        reason: &str,
        action: Option<&str>,
        deadline: Option<&str>,
    ) {
        let sql = format!(
            "INSERT INTO mail_triage (message_id, status, category, reason, summary, \
             expected_action, deadline, provider, model, attempts, triaged_at)
             VALUES ({id}, 'done', '{category}', {reason}, {summary}, {action}, {deadline}, \
             'fake', NULL, 1, '{now}')",
            id = message.id,
            reason = quote(reason),
            summary = quote(summary),
            action = action.map_or("NULL".to_owned(), quote),
            deadline = deadline.map_or("NULL".to_owned(), quote),
            now = Utc::now().format("%Y-%m-%dT%H:%M:%SZ"),
        );
        self.exec(&sql);
    }

    /// Writes a digest section for today (UTC).
    pub fn digest(&self, provider: &str, overview: &str, message_ids: &[i64]) {
        let ids = format!(
            "[{}]",
            message_ids
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(",")
        );
        let sql = format!(
            "INSERT INTO mail_digests (day, provider, model, overview, message_ids, created_at)
             VALUES ('{day}', {provider}, NULL, {overview}, '{ids}', '{now}')",
            day = Utc::now().date_naive(),
            provider = quote(provider),
            overview = quote(overview),
            now = Utc::now().format("%Y-%m-%dT%H:%M:%SZ"),
        );
        self.exec(&sql);
    }

    fn exec(&self, sql: &str) {
        self.db
            .with_conn(|conn| {
                conn.execute_batch(sql)?;
                Ok(())
            })
            .expect("sql");
    }

    /// Number of stored policy rules of the account.
    pub fn rule_count(&self, account: &Account) -> usize {
        self.policy
            .list_rules(Some(account.id))
            .expect("rules")
            .len()
    }
}

/// An SQL string literal.
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}
