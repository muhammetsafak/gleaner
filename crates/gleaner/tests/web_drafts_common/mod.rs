//! Shared fixtures for the reply draft web tests: a mailbox that records what is stored in it
//! (written by hand, this crate has no `async-trait` dependency) and a harness around it.
//! The mailbox has no send operation to record: `MailSource` has none.
#![allow(dead_code)]

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use gleaner_mail::{
    Account, Capabilities, Checkpoint, Draft, DraftStore, FetchBatch, FetchLimits, FolderInfo,
    MailSource, SourceConnector, StoredMessage,
};
use serde_json::json;

use super::web_common::{assert_status, location};
use super::web_mail_common::MailHarness;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// How the mailbox behaves.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Works,
    /// `append_draft` fails the way a missing Drafts folder does.
    AppendFails,
}

#[derive(Default)]
struct Log {
    appended: Vec<Vec<u8>>,
    connects: usize,
    fails: bool,
}

/// Runs in the middle of an `APPEND`, to play something that happens while a save is in flight.
type Hook = Box<dyn Fn() + Send + Sync>;

/// A connector whose sources record the drafts handed to them.
#[derive(Clone)]
pub struct Mailbox {
    log: Arc<Mutex<Log>>,
    hook: Arc<Mutex<Option<Hook>>>,
}

impl Mailbox {
    pub fn new(mode: Mode) -> Self {
        Self {
            log: Arc::new(Mutex::new(Log {
                fails: mode == Mode::AppendFails,
                ..Log::default()
            })),
            hook: Arc::new(Mutex::new(None)),
        }
    }

    pub fn set_mode(&self, mode: Mode) {
        self.log.lock().expect("log").fails = mode == Mode::AppendFails;
    }

    pub fn on_append(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.hook.lock().expect("hook") = Some(Box::new(hook));
    }

    /// Every message stored so far, as raw RFC 822 bytes.
    pub fn appended(&self) -> Vec<Vec<u8>> {
        self.log.lock().expect("log").appended.clone()
    }

    pub fn connects(&self) -> usize {
        self.log.lock().expect("log").connects
    }
}

impl SourceConnector for Mailbox {
    fn connect<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _account: &'life1 Account,
    ) -> BoxFuture<'async_trait, gleaner_mail::Result<Box<dyn MailSource>>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        self.log.lock().expect("log").connects += 1;
        let source = Source {
            log: Arc::clone(&self.log),
            hook: Arc::clone(&self.hook),
        };
        Box::pin(async move { Ok(Box::new(source) as Box<dyn MailSource>) })
    }
}

struct Source {
    log: Arc<Mutex<Log>>,
    hook: Arc<Mutex<Option<Hook>>>,
}

impl MailSource for Source {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            drafts: true,
            ..Capabilities::default()
        }
    }

    fn list_folders<'life0, 'async_trait>(
        &'life0 mut self,
    ) -> BoxFuture<'async_trait, gleaner_mail::Result<Vec<FolderInfo>>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn fetch_new<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 mut self,
        _folder: &'life1 str,
        _checkpoint: Option<Checkpoint>,
        _limits: &'life2 FetchLimits,
    ) -> BoxFuture<'async_trait, gleaner_mail::Result<FetchBatch>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { unreachable!("drafts never fetch") })
    }

    fn append_draft<'life0, 'life1, 'async_trait>(
        &'life0 mut self,
        rfc822: &'life1 [u8],
    ) -> BoxFuture<'async_trait, gleaner_mail::Result<()>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let bytes = rfc822.to_vec();
        let log = Arc::clone(&self.log);
        let hook = Arc::clone(&self.hook);
        Box::pin(async move {
            if log.lock().expect("log").fails {
                return Err(gleaner_mail::Error::Imap(
                    "the Drafts folder does not exist".to_owned(),
                ));
            }
            if let Some(hook) = hook.lock().expect("hook").as_ref() {
                hook();
            }
            log.lock().expect("log").appended.push(bytes);
            Ok(())
        })
    }

    fn close<'life0, 'async_trait>(&'life0 mut self) -> BoxFuture<'async_trait, ()>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async {})
    }
}

/// A draft answer as the model returns it.
pub fn draft_answer(body: &str) -> String {
    json!({ "body": body }).to_string()
}

/// A harness whose mailbox records drafts. The account `work` allows the provider `fake`.
pub struct DraftHarness {
    pub app: MailHarness,
    pub mailbox: Mailbox,
    pub account: Account,
}

impl DraftHarness {
    pub fn new() -> Self {
        let mailbox = Mailbox::new(Mode::Works);
        let app = MailHarness::with_connector(Arc::new(mailbox.clone()));
        let account = app.add_account("work");
        app.allow_all(&account, &["fake"]);
        Self {
            app,
            mailbox,
            account,
        }
    }

    /// A mail the policy allows, from `boss@corp.example`.
    pub fn allowed_mail(&mut self, subject: &str, body: &str) -> StoredMessage {
        let message = self
            .app
            .add_message(&self.account, "boss@corp.example", subject, body, 10);
        assert!(!message.ai_blocked);
        message
    }

    /// An allowed mail that is triaged, so "Bugün" lists it.
    pub fn listed(&mut self, subject: &str) -> StoredMessage {
        let message = self.allowed_mail(subject, "Please send the budget.");
        self.app.triage(&message, "today", "Budget request.");
        message
    }

    /// Generates a draft through the real route and returns it.
    pub async fn generate(&self, message: &StoredMessage, body: &str) -> Draft {
        self.app.fake.queue_response(draft_answer(body));
        let response = self
            .app
            .post_form(&format!("/mail/{}/draft", message.id), "")
            .await;
        assert_status(&response, StatusCode::SEE_OTHER);
        let target = location(&response);
        assert!(target.ends_with("?notice=generated"), "{target}");
        let id: i64 = target
            .trim_start_matches("/drafts/")
            .split('?')
            .next()
            .and_then(|id| id.parse().ok())
            .expect("draft id in the redirect");
        self.draft(id)
    }

    pub fn drafts(&self) -> DraftStore {
        DraftStore::new(self.app.mail.clone())
    }

    pub fn draft(&self, id: i64) -> Draft {
        self.drafts().get(id).expect("read").expect("draft")
    }
}

/// Percent-encodes `text` for a urlencoded form body.
pub fn encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The `subject` and `body` fields of an edit form.
pub fn edit_fields(subject: &str, body: &str) -> String {
    format!("subject={}&body={}", encode(subject), encode(body))
}
