//! Integration tests against a real IMAP server (GreenMail).
//!
//! ```text
//! docker compose -f docker/greenmail/compose.yml up -d
//! cargo test -p gleaner-mail --features it-greenmail
//! docker compose -f docker/greenmail/compose.yml down
//! ```
//!
//! The tests talk to the plain IMAP port 3143 (override with `GREENMAIL_IMAP_PORT`) as user
//! `gleaner` / `gleaner-test`. Each test empties the INBOX and loads the seed messages from
//! `docker/greenmail/seed/` first, so they are repeatable; a lock keeps them from running
//! against the shared mailbox at the same time.

#![cfg(feature = "it-greenmail")]

use async_imap::{Client, Session};
use futures::TryStreamExt;
use gleaner_core::{Database, Secrets};
use gleaner_mail::account::add_account;
use gleaner_mail::sync::sync_imap_account;
use gleaner_mail::{
    AccountConfig, AuthMethod, Error, FetchLimits, ImapSource, MailSource, MailStore, NewRule,
    PolicyStore, Security,
};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

const HOST: &str = "127.0.0.1";
const USER: &str = "gleaner";
const PASSWORD: &str = "gleaner-test";

const SEEDS: [&[u8]; 5] = [
    include_bytes!("../../../docker/greenmail/seed/01-kickoff.eml"),
    include_bytes!("../../../docker/greenmail/seed/02-newsletter.eml"),
    include_bytes!("../../../docker/greenmail/seed/03-clinic.eml"),
    include_bytes!("../../../docker/greenmail/seed/04-invoice.eml"),
    include_bytes!("../../../docker/greenmail/seed/05-outage.eml"),
];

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

/// A raw session for test setup (the product code has no write path yet).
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

fn crlf(raw: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(raw)
        .replace("\r\n", "\n")
        .replace('\n', "\r\n");
    text.into_bytes()
}

/// Empties the INBOX and loads the seed messages.
async fn reset_and_seed() {
    let mut session = raw_session().await;
    session.select("INBOX").await.expect("select");
    // Both commands fail harmlessly on an empty mailbox.
    if let Ok(stream) = session.store("1:*", "+FLAGS (\\Deleted)").await {
        let _ = stream.try_collect::<Vec<_>>().await;
    }
    if let Ok(stream) = session.expunge().await {
        let _ = stream.try_collect::<Vec<_>>().await;
    }
    for seed in SEEDS {
        session
            .append("INBOX", None, None, crlf(seed))
            .await
            .expect("append seed");
    }
    let _ = session.logout().await;
}

async fn unseen_count() -> usize {
    let mut session = raw_session().await;
    session.examine("INBOX").await.expect("examine");
    let unseen = session.search("UNSEEN").await.expect("search");
    let _ = session.logout().await;
    unseen.len()
}

struct Harness {
    store: MailStore,
    secrets: Secrets,
    account: gleaner_mail::Account,
}

fn harness(name: &str, password: &str) -> Harness {
    let store = MailStore::new(Database::open_in_memory().expect("db"));
    let secrets = Secrets::in_memory();
    let account = add_account(&store, &secrets, account_config(name), password).expect("account");
    Harness {
        store,
        secrets,
        account,
    }
}

#[tokio::test]
async fn fetches_the_seed_mail_over_plain_and_does_not_fetch_it_again() {
    let _guard = MAILBOX.lock().await;
    reset_and_seed().await;
    let h = harness("it-first", PASSWORD);
    let limits = FetchLimits::default();

    let first = sync_imap_account(&h.store, &h.secrets, &h.account, &limits)
        .await
        .expect("first sync");
    assert_eq!(first.inserted(), 5, "{first:?}");
    assert!(first.errors().is_empty(), "{:?}", first.errors());
    assert_eq!(
        first.blocked(),
        5,
        "no rule, so all mail is blocked from AI"
    );

    let second = sync_imap_account(&h.store, &h.secrets, &h.account, &limits)
        .await
        .expect("second sync");
    assert_eq!(second.inserted(), 0, "{second:?}");
    assert_eq!(
        second.skipped(),
        0,
        "nothing was even returned again: {second:?}"
    );
    assert_eq!(h.store.count_messages(h.account.id).unwrap(), 5);

    let account = h.store.get_account(h.account.id).unwrap().unwrap();
    assert!(account.last_sync_at.is_some());
    assert_eq!(account.last_error, None);
}

#[tokio::test]
async fn parsed_fields_of_the_seed_mail_are_correct() {
    let _guard = MAILBOX.lock().await;
    reset_and_seed().await;
    let h = harness("it-fields", PASSWORD);
    sync_imap_account(&h.store, &h.secrets, &h.account, &FetchLimits::default())
        .await
        .expect("sync");

    let messages = h.store.list_messages(h.account.id, 10).unwrap();
    let by_subject = |needle: &str| {
        messages
            .iter()
            .find(|m| m.subject.contains(needle))
            .unwrap_or_else(|| panic!("no message with subject containing {needle:?}"))
    };

    let kickoff = by_subject("kickoff");
    assert_eq!(kickoff.from_addr, "boss@corp.example");
    assert_eq!(kickoff.from_name.as_deref(), Some("Dana Boss"));
    assert_eq!(
        kickoff.message_id.as_deref(),
        Some("seed-kickoff@corp.example")
    );
    assert!(kickoff.body_text.contains("send me the draft budget"));
    assert_eq!(kickoff.folder, "INBOX");
    assert!(!kickoff.is_seen);
    assert!(kickoff.received_at.is_some());

    let clinic = by_subject("Tahlil sonuçları");
    assert!(clinic.body_text.contains("Tahlil sonuçlarınız hazır"));

    let newsletter = by_subject("This week in Rust");
    assert!(newsletter.body_text.contains("A new release is out"));
    for forbidden in ["<script", "evil.example", "tracker.newsletter.example"] {
        assert!(
            !newsletter.body_text.contains(forbidden),
            "{forbidden} leaked into {:?}",
            newsletter.body_text
        );
    }

    let outage = by_subject("URGENT");
    assert_eq!(
        outage.in_reply_to.as_deref(),
        Some("seed-earlier-alert@alerts.example")
    );

    let invoice = by_subject("Invoice");
    assert!(invoice.body_text.contains("1,240.00 EUR"));
    assert!(
        !invoice.body_text.contains("JVBERi0"),
        "attachment must not be in the body"
    );
}

#[tokio::test]
async fn reading_does_not_mark_mail_as_seen() {
    let _guard = MAILBOX.lock().await;
    reset_and_seed().await;
    let h = harness("it-peek", PASSWORD);

    sync_imap_account(&h.store, &h.secrets, &h.account, &FetchLimits::default())
        .await
        .expect("sync");

    assert_eq!(
        unseen_count().await,
        5,
        "BODY.PEEK must leave the mail unread"
    );
}

#[tokio::test]
async fn mail_that_arrives_later_is_picked_up_by_the_next_sync_only() {
    let _guard = MAILBOX.lock().await;
    reset_and_seed().await;
    let h = harness("it-later", PASSWORD);
    let limits = FetchLimits::default();
    sync_imap_account(&h.store, &h.secrets, &h.account, &limits)
        .await
        .expect("first sync");

    let mut session = raw_session().await;
    session
        .append(
            "INBOX",
            None,
            None,
            crlf(b"From: late@example.com\nTo: gleaner@localhost\nSubject: Late arrival\nMessage-ID: <late-1@example.com>\n\nStill here.\n"),
        )
        .await
        .expect("append");
    let _ = session.logout().await;

    let second = sync_imap_account(&h.store, &h.secrets, &h.account, &limits)
        .await
        .expect("second sync");
    assert_eq!(second.inserted(), 1, "{second:?}");
    let third = sync_imap_account(&h.store, &h.secrets, &h.account, &limits)
        .await
        .expect("third sync");
    assert_eq!(third.inserted(), 0);
    assert_eq!(h.store.count_messages(h.account.id).unwrap(), 6);
}

#[tokio::test]
async fn first_sync_takes_only_the_newest_messages() {
    let _guard = MAILBOX.lock().await;
    reset_and_seed().await;
    let h = harness("it-initial", PASSWORD);
    let limits = FetchLimits {
        initial_messages: 2,
        ..FetchLimits::default()
    };

    let report = sync_imap_account(&h.store, &h.secrets, &h.account, &limits)
        .await
        .expect("sync");

    assert_eq!(report.inserted(), 2);
    let subjects: Vec<String> = h
        .store
        .list_messages(h.account.id, 10)
        .unwrap()
        .into_iter()
        .map(|m| m.subject)
        .collect();
    assert!(
        subjects.iter().any(|s| s.contains("URGENT")),
        "{subjects:?}"
    );
    assert!(
        subjects.iter().any(|s| s.contains("Invoice")),
        "{subjects:?}"
    );
}

#[tokio::test]
async fn the_policy_decides_which_stored_mail_is_blocked_from_ai() {
    let _guard = MAILBOX.lock().await;
    reset_and_seed().await;
    let h = harness("it-policy", PASSWORD);
    let policy = PolicyStore::new(h.store.database().clone());
    policy
        .upsert_rule(&NewRule {
            account_id: h.account.id,
            sender_pattern: Some("@corp.example".to_owned()),
            folder_pattern: None,
            providers: vec!["local".to_owned()],
        })
        .expect("rule");

    let report = sync_imap_account(&h.store, &h.secrets, &h.account, &FetchLimits::default())
        .await
        .expect("sync");

    assert_eq!(report.inserted(), 5);
    assert_eq!(report.blocked(), 4);
    for m in h.store.list_messages(h.account.id, 10).unwrap() {
        assert_eq!(
            m.ai_blocked,
            m.from_addr != "boss@corp.example",
            "{}",
            m.from_addr
        );
    }
    let decision = policy
        .evaluate(h.account.id, "boss@corp.example", "INBOX")
        .expect("evaluate");
    assert!(decision.permits("local"));
    assert!(
        !policy
            .evaluate(h.account.id, "ops@alerts.example", "INBOX")
            .unwrap()
            .is_allowed()
    );
}

#[tokio::test]
async fn a_wrong_password_is_an_auth_error_and_is_recorded() {
    let _guard = MAILBOX.lock().await;
    let h = harness("it-badpw", "definitely-wrong");

    let err = sync_imap_account(&h.store, &h.secrets, &h.account, &FetchLimits::default())
        .await
        .expect_err("login must fail");

    assert!(matches!(err, Error::Auth(_)), "{err}");
    assert!(!err.to_string().contains("definitely-wrong"));
    let account = h.store.get_account(h.account.id).unwrap().unwrap();
    assert!(account.last_error.is_some());
    assert_eq!(account.last_sync_at, None);
}

#[tokio::test]
async fn folders_are_listed_and_a_missing_folder_is_a_folder_error() {
    let _guard = MAILBOX.lock().await;
    reset_and_seed().await;
    let store = MailStore::new(Database::open_in_memory().expect("db"));
    let secrets = Secrets::in_memory();
    let account = add_account(
        &store,
        &secrets,
        AccountConfig {
            folders: vec!["INBOX".to_owned(), "DoesNotExist".to_owned()],
            ..account_config("it-folders")
        },
        PASSWORD,
    )
    .expect("account");

    let credentials = gleaner_mail::account::load_credentials(&account, &secrets).expect("creds");
    let mut source = ImapSource::connect(&account.config, &credentials)
        .await
        .expect("connect");
    let folders = source.list_folders().await.expect("list");
    assert!(
        folders.iter().any(|f| f.name == "INBOX" && f.selectable),
        "{folders:?}"
    );
    source.close().await;

    let report = sync_imap_account(&store, &secrets, &account, &FetchLimits::default())
        .await
        .expect("sync");
    assert_eq!(report.inserted(), 5, "INBOX still syncs");
    assert_eq!(report.errors().len(), 1, "{:?}", report.errors());
    assert!(report.errors()[0].starts_with("DoesNotExist:"));
}

#[tokio::test]
async fn label_and_flag_writes_are_not_supported_yet() {
    let _guard = MAILBOX.lock().await;
    let credentials = gleaner_mail::Credentials::Password(PASSWORD.to_owned());
    let mut source = ImapSource::connect(&account_config("it-write"), &credentials)
        .await
        .expect("connect");

    assert!(matches!(
        source.set_label("INBOX", 1, "x").await,
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        source.set_flag("INBOX", 1, "\\Seen", true).await,
        Err(Error::Unsupported(_))
    ));
    // Storing drafts works everywhere; labels and flags arrive with write-back.
    let capabilities = source.capabilities();
    assert!(capabilities.drafts && !capabilities.labels && !capabilities.flags);
    source.close().await;
}
