//! Label write-back into a real IMAP mailbox (GreenMail): the triage category lands on the
//! message as an IMAP keyword, a changed classification replaces it, and an account with
//! write-back off is never touched.
//!
//! ```text
//! docker compose -f docker/greenmail/compose.yml up -d
//! cargo test -p gleaner-mail --features it-greenmail writeback
//! docker compose -f docker/greenmail/compose.yml down
//! ```
//!
//! GreenMail does not speak the Gmail extension, so this covers the keyword path; the Gmail
//! command lines are pinned by `writeback_wire.rs`.

#![cfg(feature = "it-greenmail")]

use std::sync::Arc;

use async_imap::types::Flag;
use async_imap::{Client, Session};
use futures::TryStreamExt;
use gleaner_ai::{FakeProvider, Registry, Task};
use gleaner_core::config::MailConfig;
use gleaner_core::{Database, Secrets};
use gleaner_mail::account::add_account;
use gleaner_mail::{
    AccountConfig, AuthMethod, MailStore, NewRule, Pipeline, PolicyStore, Security,
};
use serde_json::json;
use tokio::net::TcpStream;
use tokio::sync::Mutex;

const HOST: &str = "127.0.0.1";
const USER: &str = "gleaner";
const PASSWORD: &str = "gleaner-test";

/// The tests share one mailbox, so they take turns.
static MAILBOX: Mutex<()> = Mutex::const_new(());

fn port() -> u16 {
    std::env::var("GREENMAIL_IMAP_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(3143)
}

fn account_config(name: &str) -> AccountConfig {
    AccountConfig {
        name: name.to_owned(),
        email: "gleaner@localhost".to_owned(),
        host: HOST.to_owned(),
        port: port(),
        security: Security::Plain,
        auth: AuthMethod::Password,
        username: USER.to_owned(),
        folders: vec!["INBOX".to_owned()],
    }
}

/// A raw session for test setup and for looking at what the product wrote.
async fn raw_session() -> Session<TcpStream> {
    let tcp = TcpStream::connect((HOST, port()))
        .await
        .expect("GreenMail is not reachable; start it with docker/greenmail/compose.yml");
    let mut client = Client::new(tcp);
    client
        .read_response()
        .await
        .expect("greeting")
        .expect("greeting present");
    client
        .login(USER, PASSWORD)
        .await
        .map_err(|(err, _)| err)
        .expect("login")
}

/// An INBOX holding exactly one mail.
async fn reset() {
    let mut session = raw_session().await;
    session.select("INBOX").await.expect("select");
    // Both commands fail harmlessly on an empty mailbox.
    if let Ok(stream) = session.store("1:*", "+FLAGS (\\Deleted)").await {
        let _ = stream.try_collect::<Vec<_>>().await;
    }
    if let Ok(stream) = session.expunge().await {
        let _ = stream.try_collect::<Vec<_>>().await;
    }
    session
        .append(
            "INBOX",
            None,
            None,
            b"From: Dana Boss <boss@corp.example>\r\n\
              To: gleaner@localhost\r\n\
              Subject: Kickoff\r\n\
              Date: Thu, 26 Nov 2026 09:00:00 +0000\r\n\
              Message-ID: <it-writeback-1@corp.example>\r\n\
              \r\n\
              Please confirm the kickoff time today.\r\n",
        )
        .await
        .expect("append mail");
    let _ = session.logout().await;
}

/// The keywords and system flags of the only message, as the server reports them.
async fn flags_on_server() -> (Vec<String>, bool) {
    let mut session = raw_session().await;
    session.examine("INBOX").await.expect("examine");
    let fetches: Vec<_> = session
        .fetch("1:*", "(FLAGS)")
        .await
        .expect("fetch")
        .try_collect()
        .await
        .expect("collect");
    let _ = session.logout().await;
    assert_eq!(fetches.len(), 1, "exactly one mail");
    let keywords = fetches[0]
        .flags()
        .filter_map(|flag| match flag {
            Flag::Custom(name) => Some(name.to_string()),
            _ => None,
        })
        .collect();
    let seen = fetches[0].flags().any(|flag| matches!(flag, Flag::Seen));
    (keywords, seen)
}

struct Setup {
    pipeline: Pipeline,
    db: Database,
    store: MailStore,
    account_id: i64,
}

fn answer(category: &str) -> String {
    json!({
        "category": category,
        "reason": "A person is waiting.",
        "summary": "Asks to confirm the kickoff time.",
        "expected_action": "Confirm the time.",
        "deadline": "2026-11-28"
    })
    .to_string()
}

/// A fresh database with an account on GreenMail, the fake AI provider allowed, and a real
/// IMAP pipeline. The fake provider answers `category` once.
fn setup(name: &str, category: &str, writeback: bool) -> Setup {
    let db = Database::open_in_memory().expect("db");
    let store = MailStore::new(db.clone());
    let secrets = Secrets::in_memory();
    let account = add_account(&store, &secrets, account_config(name), PASSWORD).expect("account");
    PolicyStore::new(db.clone())
        .upsert_rule(&NewRule::for_account(account.id, vec!["fake".to_owned()]))
        .expect("rule");

    let fake = FakeProvider::new("fake");
    fake.queue_response(answer(category));
    let mut registry = Registry::new();
    registry.insert(Arc::new(fake));
    registry.route(Task::MailClassify, "fake").expect("route");
    registry.route(Task::MailSummarize, "fake").expect("route");
    registry.route(Task::Digest, "fake").expect("route");
    let config = MailConfig {
        combine_classify_and_summarize: true,
        ..MailConfig::default()
    };
    let pipeline = Pipeline::new(db.clone(), Arc::new(registry), config, secrets);
    if writeback {
        pipeline
            .writeback_store()
            .set_enabled(account.id, true)
            .expect("enable");
    }
    Setup {
        pipeline,
        db,
        store,
        account_id: account.id,
    }
}

#[tokio::test]
async fn writeback_greenmail_writes_the_category_as_a_keyword_and_replaces_it() {
    let _guard = MAILBOX.lock().await;
    reset().await;
    let s = setup("it-writeback", "urgent", true);

    let report = s.pipeline.run_cycle().await.expect("cycle");

    assert_eq!(report.triage.triaged, 1, "{report:?}");
    assert_eq!(report.writeback.len(), 1, "{report:?}");
    assert_eq!(report.writeback[0].written, 1, "{report:?}");
    assert_eq!(report.writeback[0].error, None);
    let (keywords, seen) = flags_on_server().await;
    assert_eq!(keywords, vec!["Gleaner-Urgent".to_owned()]);
    assert!(!seen, "marking a mail does not read it");

    // The same classification is not written again: no write-back report next time.
    let report = s.pipeline.run_cycle().await.expect("second cycle");
    assert!(report.writeback.is_empty(), "{report:?}");

    // Reclassified: the old keyword goes, the new one stays alone.
    s.db.with_conn(|conn| Ok(conn.execute("UPDATE mail_triage SET category = 'noise'", [])?))
        .expect("reclassify");
    let report = s.pipeline.run_cycle().await.expect("third cycle");
    assert_eq!(report.writeback[0].written, 1, "{report:?}");
    let (keywords, seen) = flags_on_server().await;
    assert_eq!(keywords, vec!["Gleaner-Noise".to_owned()]);
    assert!(!seen);
}

#[tokio::test]
async fn writeback_greenmail_leaves_an_account_with_writeback_off_untouched() {
    let _guard = MAILBOX.lock().await;
    reset().await;
    let s = setup("it-writeback-off", "urgent", false);

    let report = s.pipeline.run_cycle().await.expect("cycle");

    assert_eq!(report.triage.triaged, 1, "{report:?}");
    assert!(report.writeback.is_empty());
    let (keywords, _) = flags_on_server().await;
    assert!(keywords.is_empty(), "{keywords:?}");
    let message_id = s.store.list_messages(s.account_id, 10).expect("list")[0].id;
    assert_eq!(
        s.pipeline.writeback_store().applied(message_id).unwrap(),
        None
    );
}
