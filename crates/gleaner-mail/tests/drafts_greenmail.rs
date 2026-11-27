//! Saving a reply draft into a real IMAP mailbox (GreenMail).
//!
//! ```text
//! docker compose -f docker/greenmail/compose.yml up -d
//! cargo test -p gleaner-mail --features it-greenmail
//! docker compose -f docker/greenmail/compose.yml down
//! ```
//!
//! GreenMail has no SPECIAL-USE and no Drafts folder to begin with, so the tests create a
//! folder named `Drafts` (the name-based fallback of the folder lookup; the `\Drafts`
//! attribute path is covered by unit tests of the lookup). Each test empties it first.

#![cfg(feature = "it-greenmail")]

use std::sync::Arc;

use async_imap::types::Flag;
use async_imap::{Client, Session};
use futures::TryStreamExt;
use gleaner_ai::{FakeProvider, Registry, Task};
use gleaner_core::config::MailConfig;
use gleaner_core::{Database, Secrets};
use gleaner_mail::account::add_account;
use gleaner_mail::sync::sync_imap_account;
use gleaner_mail::{
    AccountConfig, AuthMethod, DraftStatus, Error, FetchLimits, MailStore, NewRule, Pipeline,
    PolicyStore, Security,
};
use serde_json::json;
use tokio::net::TcpStream;
use tokio::sync::Mutex;

const HOST: &str = "127.0.0.1";
const USER: &str = "gleaner";
const PASSWORD: &str = "gleaner-test";
const DRAFTS: &str = "Drafts";
/// Where the Drafts folder waits while a test needs the account to have none.
const PARKED: &str = "ParkedFolder";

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

/// Deletes every message of `folder`.
async fn empty(session: &mut Session<TcpStream>, folder: &str) {
    session.select(folder).await.expect("select");
    // Both commands fail harmlessly on an empty mailbox.
    if let Ok(stream) = session.store("1:*", "+FLAGS (\\Deleted)").await {
        let _ = stream.try_collect::<Vec<_>>().await;
    }
    if let Ok(stream) = session.expunge().await {
        let _ = stream.try_collect::<Vec<_>>().await;
    }
}

/// An empty INBOX holding one mail from the boss, and an empty `Drafts` folder (created when
/// `with_drafts_folder`, removed otherwise).
async fn reset(with_drafts_folder: bool) {
    let mut session = raw_session().await;
    empty(&mut session, "INBOX").await;
    session
        .append(
            "INBOX",
            None,
            None,
            b"From: Dana Boss <boss@corp.example>\r\n\
              To: gleaner@localhost\r\n\
              Subject: Kickoff\r\n\
              Date: Thu, 26 Nov 2026 09:00:00 +0000\r\n\
              Message-ID: <it-draft-1@corp.example>\r\n\
              In-Reply-To: <it-root@corp.example>\r\n\
              References: <it-root@corp.example>\r\n\
              \r\n\
              Please send me the draft budget by Friday.\r\n",
        )
        .await
        .expect("append mail");
    // A test that died halfway may have left the folder parked.
    let _ = session.rename(PARKED, DRAFTS).await;
    // CREATE of an existing folder fails; that is fine.
    let _ = session.create(DRAFTS).await;
    empty(&mut session, DRAFTS).await;
    let _ = session.logout().await;
    if !with_drafts_folder {
        // GreenMail cannot DELETE a folder (it drops the connection), but it can RENAME.
        // From a session that does not have the folder selected.
        let mut session = raw_session().await;
        session.rename(DRAFTS, PARKED).await.expect("park Drafts");
        let _ = session.logout().await;
    }
}

struct Setup {
    pipeline: Pipeline,
    store: MailStore,
    message_id: i64,
    fake: FakeProvider,
}

/// Syncs the INBOX of a fresh account, allows the fake AI provider and builds a pipeline with
/// the real IMAP connector.
async fn setup(name: &str, answer: &str) -> Setup {
    let db = Database::open_in_memory().expect("db");
    let store = MailStore::new(db.clone());
    let secrets = Secrets::in_memory();
    let account = add_account(&store, &secrets, account_config(name), PASSWORD).expect("account");
    PolicyStore::new(db.clone())
        .upsert_rule(&NewRule::for_account(account.id, vec!["fake".to_owned()]))
        .expect("rule");

    let report = sync_imap_account(&store, &secrets, &account, &FetchLimits::default())
        .await
        .expect("sync");
    assert_eq!(report.inserted(), 1, "{report:?}");
    let message_id = store.list_messages(account.id, 10).expect("list")[0].id;

    let fake = FakeProvider::new("fake")
        .with_response(Task::MailDraft, json!({ "body": answer }).to_string());
    let mut registry = Registry::new();
    registry.insert(Arc::new(fake.clone()));
    registry.route(Task::MailDraft, "fake").expect("route");
    let pipeline = Pipeline::new(db, Arc::new(registry), MailConfig::default(), secrets);
    Setup {
        pipeline,
        store,
        message_id,
        fake,
    }
}

#[tokio::test]
async fn a_saved_draft_lands_in_the_drafts_folder_flagged_draft_with_the_reply_headers() {
    let _guard = MAILBOX.lock().await;
    reset(true).await;
    let s = setup(
        "it-draft-save",
        "Hi Dana,\n\nThe budget follows on Friday.\n\nBest",
    )
    .await;

    let draft = s
        .pipeline
        .generate_draft(s.message_id)
        .await
        .expect("generate");
    assert_eq!(s.fake.calls_for(Task::MailDraft), 1);
    let saved = s
        .pipeline
        .save_draft_to_mailbox(draft.id)
        .await
        .expect("save");
    assert_eq!(saved.status, DraftStatus::Saved);

    let mut session = raw_session().await;
    session.examine(DRAFTS).await.expect("examine Drafts");
    let fetches: Vec<_> = session
        .fetch("1:*", "(FLAGS BODY.PEEK[HEADER] BODY.PEEK[TEXT])")
        .await
        .expect("fetch")
        .try_collect()
        .await
        .expect("collect");
    assert_eq!(fetches.len(), 1, "exactly one draft in Drafts");
    let fetch = &fetches[0];
    let flags: Vec<Flag<'_>> = fetch.flags().collect();
    assert!(flags.contains(&Flag::Draft), "{flags:?}");

    let header = String::from_utf8_lossy(fetch.header().expect("header")).into_owned();
    assert!(
        header.contains("In-Reply-To: <it-draft-1@corp.example>"),
        "{header}"
    );
    assert!(
        header.contains("<it-root@corp.example>") && header.contains("<it-draft-1@corp.example>"),
        "{header}"
    );
    let references: String = header
        .split("References:")
        .nth(1)
        .expect("References header")
        .lines()
        .take(2)
        .collect();
    assert!(
        references.contains("<it-root@corp.example>")
            && references.contains("<it-draft-1@corp.example>"),
        "{references}"
    );
    assert!(header.contains("Subject: Re: Kickoff"), "{header}");
    assert!(header.contains("boss@corp.example"), "{header}");
    assert!(header.contains("gleaner@localhost"), "{header}");
    let text = String::from_utf8_lossy(fetch.text().expect("text")).into_owned();
    assert!(text.contains("The budget follows on Friday."), "{text}");

    // The original is untouched: still there, still unread.
    session.examine("INBOX").await.expect("examine INBOX");
    let unseen = session.search("UNSEEN").await.expect("search");
    assert_eq!(unseen.len(), 1, "the mail the draft answers stays unread");
    let _ = session.logout().await;
    // And nothing was sent anywhere: the only mailbox that changed is Drafts.
    assert_eq!(s.store.count_messages(saved_account(&s)).unwrap(), 1);

    let mut session = raw_session().await;
    empty(&mut session, DRAFTS).await;
    let _ = session.logout().await;
}

fn saved_account(s: &Setup) -> i64 {
    s.store
        .get_message(s.message_id)
        .expect("message")
        .expect("exists")
        .account_id
}

#[tokio::test]
async fn without_a_drafts_folder_saving_fails_cleanly_and_creates_nothing() {
    let _guard = MAILBOX.lock().await;
    reset(false).await;
    let s = setup("it-draft-nofolder", "Hello.").await;
    let draft = s
        .pipeline
        .generate_draft(s.message_id)
        .await
        .expect("generate");

    let error = s
        .pipeline
        .save_draft_to_mailbox(draft.id)
        .await
        .expect_err("there is nowhere to put it");

    assert!(
        matches!(&error, Error::Imap(message) if message.contains("Drafts")),
        "{error}"
    );
    let current = s.pipeline.draft_store().get(draft.id).unwrap().unwrap();
    assert_eq!(
        current.status,
        DraftStatus::Draft,
        "the draft is kept and can be retried"
    );

    // The folder was not created behind the owner's back.
    let mut session = raw_session().await;
    let folders: Vec<_> = session
        .list(Some(""), Some("*"))
        .await
        .expect("list")
        .try_collect()
        .await
        .expect("collect");
    assert!(
        folders.iter().all(|f| f.name() != DRAFTS),
        "{:?}",
        folders.iter().map(|f| f.name()).collect::<Vec<_>>()
    );

    // Once the folder exists, the same draft can be saved.
    session
        .rename(PARKED, DRAFTS)
        .await
        .expect("restore Drafts");
    let _ = session.logout().await;
    let saved = s
        .pipeline
        .save_draft_to_mailbox(draft.id)
        .await
        .expect("retry");
    assert_eq!(saved.status, DraftStatus::Saved);

    let mut session = raw_session().await;
    empty(&mut session, DRAFTS).await;
    let _ = session.logout().await;
}
