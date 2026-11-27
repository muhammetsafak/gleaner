//! Shared fixtures for the write-back tests: a mail source that records every write, and
//! helpers that put triage results straight into the database. The test file that uses this
//! module must also declare `mod triage_common;`.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use gleaner_mail::{
    Account, Capabilities, Category, Checkpoint, Error, FetchBatch, FetchLimits, FetchedMessage,
    FolderInfo, MailSource, Result, SourceConnector, WritableFolder,
};

use crate::triage_common::Env;

/// One write the source was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Open(String),
    SetLabel(String, u32, String),
    RemoveLabel(String, u32, String),
    SetFlag(String, u32, String, bool),
}

impl Op {
    /// Anything that changes a message (opening a folder does not).
    pub fn is_write(&self) -> bool {
        !matches!(self, Op::Open(_))
    }
}

/// What the fake server looks like and what it saw.
pub struct Server {
    pub capabilities: Capabilities,
    /// `PERMANENTFLAGS` allows keywords.
    pub keywords: bool,
    pub uid_validity: u32,
    /// Messages served by `fetch_new` (first sync only).
    pub messages: Vec<FetchedMessage>,
    pub ops: Vec<Op>,
    pub connects: usize,
    /// Connections beyond this many fail.
    pub max_connects: usize,
    /// `set_label` / `set_flag(.., true)` fail with an IMAP error while set.
    pub fail_adds: bool,
    /// `remove_label` / `set_flag(.., false)` fail with an IMAP error while set.
    pub fail_removes: bool,
    /// `remove_label` / `set_flag(.., false)` fail with a lost connection while set.
    pub drop_connection_on_removes: bool,
}

impl Server {
    pub fn gmail() -> Self {
        Self::with(Capabilities {
            labels: true,
            flags: true,
            drafts: true,
        })
    }

    pub fn imap() -> Self {
        Self::with(Capabilities {
            labels: false,
            flags: true,
            drafts: true,
        })
    }

    pub fn with(capabilities: Capabilities) -> Self {
        Self {
            capabilities,
            keywords: true,
            uid_validity: 1,
            messages: Vec::new(),
            ops: Vec::new(),
            connects: 0,
            max_connects: usize::MAX,
            fail_adds: false,
            fail_removes: false,
            drop_connection_on_removes: false,
        }
    }

    pub fn writes(&self) -> Vec<Op> {
        self.ops
            .iter()
            .filter(|op| op.is_write())
            .cloned()
            .collect()
    }
}

#[derive(Clone)]
pub struct FakeServer(pub Arc<Mutex<Server>>);

impl FakeServer {
    pub fn new(server: Server) -> Self {
        Self(Arc::new(Mutex::new(server)))
    }

    pub fn writes(&self) -> Vec<Op> {
        self.0.lock().unwrap().writes()
    }

    pub fn ops(&self) -> Vec<Op> {
        self.0.lock().unwrap().ops.clone()
    }

    pub fn connects(&self) -> usize {
        self.0.lock().unwrap().connects
    }

    pub fn clear_ops(&self) {
        self.0.lock().unwrap().ops.clear();
    }

    pub fn with(&self, f: impl FnOnce(&mut Server)) {
        f(&mut self.0.lock().unwrap());
    }

    pub fn source(&self) -> Box<dyn MailSource> {
        Box::new(FakeSource(Arc::clone(&self.0)))
    }
}

#[async_trait]
impl SourceConnector for FakeServer {
    async fn connect(&self, _account: &Account) -> Result<Box<dyn MailSource>> {
        {
            let mut server = self.0.lock().unwrap();
            if server.connects >= server.max_connects {
                return Err(Error::Connection("network is down".to_owned()));
            }
            server.connects += 1;
        }
        Ok(self.source())
    }
}

pub struct FakeSource(Arc<Mutex<Server>>);

#[async_trait]
impl MailSource for FakeSource {
    fn capabilities(&self) -> Capabilities {
        self.0.lock().unwrap().capabilities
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
        let server = self.0.lock().unwrap();
        let last_uid = server.messages.iter().map(|m| m.uid).max().unwrap_or(0);
        let messages = if checkpoint.is_some() {
            Vec::new()
        } else {
            server.messages.clone()
        };
        Ok(FetchBatch {
            uid_validity: server.uid_validity,
            reset: false,
            messages,
            checkpoint: Checkpoint {
                uid_validity: server.uid_validity,
                last_uid,
            },
            has_more: false,
        })
    }

    async fn open_for_write(&mut self, folder: &str) -> Result<WritableFolder> {
        let mut server = self.0.lock().unwrap();
        server.ops.push(Op::Open(folder.to_owned()));
        Ok(WritableFolder {
            uid_validity: server.uid_validity,
            keywords: server.keywords,
        })
    }

    async fn set_label(&mut self, folder: &str, uid: u32, label: &str) -> Result<()> {
        let mut server = self.0.lock().unwrap();
        if server.fail_adds {
            return Err(Error::Imap("STORE was rejected".to_owned()));
        }
        server
            .ops
            .push(Op::SetLabel(folder.to_owned(), uid, label.to_owned()));
        Ok(())
    }

    async fn remove_label(&mut self, folder: &str, uid: u32, label: &str) -> Result<()> {
        let mut server = self.0.lock().unwrap();
        if server.drop_connection_on_removes {
            return Err(Error::Connection("connection reset".to_owned()));
        }
        if server.fail_removes {
            return Err(Error::Imap("no such label".to_owned()));
        }
        server
            .ops
            .push(Op::RemoveLabel(folder.to_owned(), uid, label.to_owned()));
        Ok(())
    }

    async fn set_flag(&mut self, folder: &str, uid: u32, flag: &str, on: bool) -> Result<()> {
        let mut server = self.0.lock().unwrap();
        if !on && server.drop_connection_on_removes {
            return Err(Error::Connection("connection reset".to_owned()));
        }
        if (on && server.fail_adds) || (!on && server.fail_removes) {
            return Err(Error::Imap("STORE was rejected".to_owned()));
        }
        server
            .ops
            .push(Op::SetFlag(folder.to_owned(), uid, flag.to_owned(), on));
        Ok(())
    }

    async fn close(&mut self) {}
}

/// Records a finished triage for the message, as the triager would.
pub fn triage_as(env: &Env, message_id: i64, category: Category) {
    env.db
        .with_conn(|conn| {
            conn.execute(
                "INSERT INTO mail_triage (message_id, status, category, attempts, triaged_at)
                 VALUES (?1, 'done', ?2, 1, '2026-11-27T10:00:00Z')
                 ON CONFLICT(message_id) DO UPDATE SET
                     status = 'done', category = excluded.category,
                     updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')",
                rusqlite::params![message_id, category.as_str()],
            )?;
            Ok(())
        })
        .expect("triage row");
}

pub const NOW: &str = "2026-11-27T10:00:00Z";
