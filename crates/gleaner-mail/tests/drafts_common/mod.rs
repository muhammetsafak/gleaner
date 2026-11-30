//! Shared fixtures for the draft tests. The test file that uses this module must also declare
//! `#[path = "triage_common/mod.rs"] mod triage_common;`.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use gleaner_ai::{Registry, Task};
use gleaner_core::config::MailConfig;
use gleaner_mail::{
    Account, Capabilities, Checkpoint, DraftStore, Drafter, Error, FetchBatch, FetchLimits,
    FolderInfo, MailSource, Result, SourceConnector,
};
use serde_json::json;

use crate::triage_common::Env;

/// A draft answer as the model returns it.
pub fn draft_answer(body: &str) -> String {
    json!({ "body": body }).to_string()
}

/// A registry with both fake providers and `mail_draft` routed to `route`.
pub fn registry_routed_to(env: &Env, route: &str) -> Arc<Registry> {
    let mut registry = Registry::new();
    registry.insert(Arc::new(env.fake.clone()));
    registry.insert(Arc::new(env.other.clone()));
    registry.route(Task::MailDraft, route).expect("route");
    Arc::new(registry)
}

/// What the recording mailbox saw.
#[derive(Default)]
pub struct Mailbox {
    /// Every message handed to `append_draft`, in order.
    pub appended: Vec<Vec<u8>>,
    /// Sessions opened.
    pub connects: usize,
    /// Sessions closed.
    pub closes: usize,
}

/// Runs in the middle of an `APPEND`, to play something that happens while a save is in flight.
pub type AppendHook = Box<dyn Fn() + Send + Sync>;

/// How the recording source misbehaves, if at all.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Works,
    /// `capabilities().drafts` is `false`.
    NoDrafts,
    /// `append_draft` fails.
    AppendFails,
    /// The connection cannot be opened.
    ConnectFails,
}

/// A connector whose sources record drafts in memory. It has no send operation to record:
/// `MailSource` has none.
#[derive(Clone)]
pub struct RecordingConnector {
    pub mailbox: Arc<Mutex<Mailbox>>,
    mode: Arc<Mutex<Mode>>,
    hook: Arc<Mutex<Option<Arc<AppendHook>>>>,
}

impl RecordingConnector {
    pub fn new(mode: Mode) -> Self {
        Self {
            mailbox: Arc::new(Mutex::new(Mailbox::default())),
            mode: Arc::new(Mutex::new(mode)),
            hook: Arc::new(Mutex::new(None)),
        }
    }

    /// Calls `hook` while every following `append_draft` is in progress.
    pub fn on_append(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.hook.lock().unwrap() = Some(Arc::new(Box::new(hook)));
    }

    pub fn set_mode(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }

    pub fn appended(&self) -> Vec<Vec<u8>> {
        self.mailbox.lock().unwrap().appended.clone()
    }

    pub fn connects(&self) -> usize {
        self.mailbox.lock().unwrap().connects
    }

    pub fn closes(&self) -> usize {
        self.mailbox.lock().unwrap().closes
    }
}

#[async_trait]
impl SourceConnector for RecordingConnector {
    async fn connect(&self, _account: &Account) -> Result<Box<dyn MailSource>> {
        let mode = *self.mode.lock().unwrap();
        if mode == Mode::ConnectFails {
            return Err(Error::Connection("cannot reach the server".to_owned()));
        }
        self.mailbox.lock().unwrap().connects += 1;
        Ok(Box::new(RecordingSource {
            mailbox: Arc::clone(&self.mailbox),
            mode,
            hook: self.hook.lock().unwrap().clone(),
        }))
    }
}

struct RecordingSource {
    mailbox: Arc<Mutex<Mailbox>>,
    mode: Mode,
    hook: Option<Arc<AppendHook>>,
}

#[async_trait]
impl MailSource for RecordingSource {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            drafts: self.mode != Mode::NoDrafts,
            ..Capabilities::default()
        }
    }

    async fn list_folders(&mut self) -> Result<Vec<FolderInfo>> {
        Ok(vec![])
    }

    async fn fetch_new(
        &mut self,
        _folder: &str,
        _checkpoint: Option<Checkpoint>,
        _limits: &FetchLimits,
    ) -> Result<FetchBatch> {
        Err(Error::Unsupported("fetching in this test source"))
    }

    async fn append_draft(&mut self, rfc822: &[u8]) -> Result<()> {
        if self.mode == Mode::AppendFails {
            return Err(Error::Imap("APPEND was rejected".to_owned()));
        }
        // Give a concurrent caller the chance to run, so a missing lock would show.
        tokio::task::yield_now().await;
        if let Some(hook) = &self.hook {
            hook();
        }
        self.mailbox.lock().unwrap().appended.push(rfc822.to_vec());
        Ok(())
    }

    async fn close(&mut self) {
        self.mailbox.lock().unwrap().closes += 1;
    }
}

/// A drafter over the env's database with `mail_draft` routed to `route`.
pub fn drafter(env: &Env, route: &str, connector: &RecordingConnector) -> Drafter {
    drafter_with(
        env,
        registry_routed_to(env, route),
        connector,
        MailConfig::default(),
    )
}

pub fn drafter_with(
    env: &Env,
    registry: Arc<Registry>,
    connector: &RecordingConnector,
    config: MailConfig,
) -> Drafter {
    Drafter::new(
        DraftStore::new(env.mail.clone()),
        env.policy.clone(),
        registry,
        Arc::new(connector.clone()),
        config,
    )
}
