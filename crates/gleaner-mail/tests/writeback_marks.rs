//! Label write-back against an in-memory source: which marks are written, when nothing is,
//! and what a changed classification does.

mod triage_common;
mod writeback_common;

use std::sync::Arc;

use gleaner_mail::writeback::{MAX_WRITES_PER_CYCLE, apply_marks};
use gleaner_mail::{Capabilities, Category, Error, Pipeline, WritebackStore};
use triage_common::*;
use writeback_common::*;

fn store(env: &Env) -> WritebackStore {
    WritebackStore::new(&env.mail)
}

/// One triaged message in INBOX, with write-back switched on. The account allows the `fake`
/// provider: mail no provider may see gets no mark (ADR-008).
fn one_message(category: Category) -> (Env, WritebackStore, i64) {
    let mut env = Env::new();
    env.allow_all(&["fake"]);
    let message = env.add(spec("boss@example.com", "Hello", "body"));
    triage_as(&env, message.id, category);
    let store = store(&env);
    store.set_enabled(env.account.id, true).expect("enable");
    (env, store, message.id)
}

async fn run(
    env: &Env,
    store: &WritebackStore,
    server: &FakeServer,
) -> gleaner_mail::AccountWriteback {
    let pending = store.pending(env.account.id).expect("pending");
    let mut source = server.source();
    apply_marks(source.as_mut(), store, env.account.id, &pending, NOW).await
}

#[test]
fn writeback_is_off_until_the_account_turns_it_on() {
    let env = Env::new();
    let store = store(&env);
    assert!(!store.is_enabled(env.account.id).unwrap());
    store.set_enabled(env.account.id, true).unwrap();
    assert!(store.is_enabled(env.account.id).unwrap());
    store.set_enabled(env.account.id, false).unwrap();
    assert!(!store.is_enabled(env.account.id).unwrap());
    assert!(matches!(
        store.set_enabled(9999, true),
        Err(Error::AccountNotFound(9999))
    ));
}

#[tokio::test]
async fn writeback_gmail_adds_the_category_label_once() {
    let (env, store, id) = one_message(Category::Urgent);
    let server = FakeServer::new(Server::gmail());

    let report = run(&env, &store, &server).await;

    assert_eq!((report.written, report.skipped, report.failed), (1, 0, 0));
    assert_eq!(report.error, None);
    assert_eq!(
        server.ops(),
        vec![
            Op::Open("INBOX".to_owned()),
            Op::SetLabel("INBOX".to_owned(), 1, "Gleaner/Urgent".to_owned()),
        ]
    );
    assert_eq!(store.applied(id).unwrap(), Some(Category::Urgent));

    // Nothing changed, so a second pass has nothing to do.
    assert!(store.pending(env.account.id).unwrap().is_empty());
}

#[tokio::test]
async fn writeback_reclassification_removes_the_old_gmail_label() {
    let (env, store, id) = one_message(Category::Urgent);
    let server = FakeServer::new(Server::gmail());
    run(&env, &store, &server).await;
    server.clear_ops();

    triage_as(&env, id, Category::Noise);
    let pending = store.pending(env.account.id).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].applied, Some(Category::Urgent));
    let report = run(&env, &store, &server).await;

    assert_eq!(report.written, 1);
    assert_eq!(
        server.writes(),
        vec![
            Op::RemoveLabel("INBOX".to_owned(), 1, "Gleaner/Urgent".to_owned()),
            Op::SetLabel("INBOX".to_owned(), 1, "Gleaner/Noise".to_owned()),
        ]
    );
    assert_eq!(store.applied(id).unwrap(), Some(Category::Noise));
}

#[tokio::test]
async fn writeback_keyword_is_written_where_the_folder_allows_keywords() {
    let (env, store, id) = one_message(Category::Today);
    let server = FakeServer::new(Server::imap());

    let report = run(&env, &store, &server).await;

    assert_eq!(report.written, 1);
    assert_eq!(
        server.writes(),
        vec![Op::SetFlag(
            "INBOX".to_owned(),
            1,
            "Gleaner-Today".to_owned(),
            true
        )]
    );

    // Reclassified: the old keyword goes, the new one comes.
    server.clear_ops();
    triage_as(&env, id, Category::Info);
    run(&env, &store, &server).await;
    assert_eq!(
        server.writes(),
        vec![
            Op::SetFlag("INBOX".to_owned(), 1, "Gleaner-Today".to_owned(), false),
            Op::SetFlag("INBOX".to_owned(), 1, "Gleaner-Info".to_owned(), true),
        ]
    );
    assert_eq!(store.applied(id).unwrap(), Some(Category::Info));
}

#[tokio::test]
async fn writeback_is_skipped_when_the_folder_forbids_keywords() {
    let (env, store, id) = one_message(Category::Urgent);
    let mut server = Server::imap();
    server.keywords = false;
    let server = FakeServer::new(server);

    let report = run(&env, &store, &server).await;

    assert_eq!((report.written, report.skipped, report.failed), (0, 1, 0));
    assert_eq!(report.error, None);
    assert!(server.writes().is_empty(), "{:?}", server.ops());
    assert_eq!(store.applied(id).unwrap(), None);
}

#[tokio::test]
async fn writeback_a_skipped_message_is_not_retried_every_cycle() {
    let env = Env::new();
    let mut server = Server::imap();
    server.keywords = false;
    let server = FakeServer::new(server);
    let pipeline = pipeline(&env, &server, "urgent");
    pipeline
        .writeback_store()
        .set_enabled(env.account.id, true)
        .expect("enable");

    let report = pipeline.run_cycle().await.expect("cycle");
    assert_eq!(report.writeback.len(), 1);
    assert_eq!(report.writeback[0].skipped, 1);
    assert_eq!(server.connects(), 2, "sync, then one write-back attempt");

    // The server will not take the keyword: later cycles do not even connect for it.
    for _ in 0..2 {
        let report = pipeline.run_cycle().await.expect("later cycle");
        assert!(report.writeback.is_empty(), "{report:?}");
    }
    assert_eq!(server.connects(), 4, "only the syncs connected");
    assert!(server.writes().is_empty());
    let message_id = env.mail.list_messages(env.account.id, 10).unwrap()[0].id;
    assert_eq!(
        pipeline.writeback_store().applied(message_id).unwrap(),
        None,
        "a skipped message has no mark to remove later"
    );

    // A new classification is tried again; once the server takes it, the mark is written
    // and nothing old is removed (none was ever written).
    server.with(|s| s.keywords = true);
    triage_as(&env, message_id, Category::Noise);
    let report = pipeline.run_cycle().await.expect("after reclassification");
    assert_eq!(report.writeback[0].written, 1);
    assert_eq!(
        server.writes(),
        vec![Op::SetFlag(
            "INBOX".to_owned(),
            1,
            "Gleaner-Noise".to_owned(),
            true
        )]
    );
}

#[tokio::test]
async fn writeback_turning_it_off_and_on_again_retries_skipped_messages() {
    let (env, store, id) = one_message(Category::Urgent);
    let mut server = Server::imap();
    server.keywords = false;
    let server = FakeServer::new(server);
    run(&env, &store, &server).await;
    assert!(store.pending(env.account.id).unwrap().is_empty());

    server.with(|s| s.keywords = true);
    store.set_enabled(env.account.id, false).unwrap();
    store.set_enabled(env.account.id, true).unwrap();
    assert_eq!(store.pending(env.account.id).unwrap().len(), 1);

    let report = run(&env, &store, &server).await;
    assert_eq!(report.written, 1);
    assert_eq!(store.applied(id).unwrap(), Some(Category::Urgent));
}

#[tokio::test]
async fn writeback_a_skip_does_not_make_gleaner_forget_a_mark_it_wrote() {
    let (env, store, id) = one_message(Category::Urgent);
    let server = FakeServer::new(Server::imap());
    run(&env, &store, &server).await;
    assert_eq!(store.applied(id).unwrap(), Some(Category::Urgent));

    // The folder stops allowing keywords, and the mail is reclassified: skipped, not written.
    server.with(|s| s.keywords = false);
    triage_as(&env, id, Category::Noise);
    let report = run(&env, &store, &server).await;
    assert_eq!((report.written, report.skipped), (0, 1));
    assert_eq!(
        store.applied(id).unwrap(),
        Some(Category::Urgent),
        "the keyword is still on the server and still on record"
    );
    assert!(store.pending(env.account.id).unwrap().is_empty());

    // The owner switches write-back off and on again after the server changed back.
    server.with(|s| s.keywords = true);
    server.clear_ops();
    store.set_enabled(env.account.id, false).unwrap();
    store.set_enabled(env.account.id, true).unwrap();
    let pending = store.pending(env.account.id).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].applied, Some(Category::Urgent));
    run(&env, &store, &server).await;

    assert_eq!(
        server.writes(),
        vec![
            Op::SetFlag("INBOX".to_owned(), 1, "Gleaner-Urgent".to_owned(), false),
            Op::SetFlag("INBOX".to_owned(), 1, "Gleaner-Noise".to_owned(), true),
        ],
        "the old keyword is removed, not left next to the new one"
    );
    assert_eq!(store.applied(id).unwrap(), Some(Category::Noise));
}

#[tokio::test]
async fn writeback_a_new_category_after_a_skip_still_removes_the_old_mark() {
    let (env, store, id) = one_message(Category::Urgent);
    let server = FakeServer::new(Server::imap());
    run(&env, &store, &server).await;
    server.with(|s| s.keywords = false);
    triage_as(&env, id, Category::Noise);
    run(&env, &store, &server).await;

    // Another reclassification, with the server accepting keywords again.
    server.with(|s| s.keywords = true);
    server.clear_ops();
    triage_as(&env, id, Category::Today);
    run(&env, &store, &server).await;

    assert_eq!(
        server.writes(),
        vec![
            Op::SetFlag("INBOX".to_owned(), 1, "Gleaner-Urgent".to_owned(), false),
            Op::SetFlag("INBOX".to_owned(), 1, "Gleaner-Today".to_owned(), true),
        ]
    );
}

#[tokio::test]
async fn writeback_a_source_without_labels_or_flags_is_remembered_too() {
    let (env, store, _) = one_message(Category::Urgent);
    let server = FakeServer::new(Server::with(Capabilities::default()));

    run(&env, &store, &server).await;

    assert!(store.pending(env.account.id).unwrap().is_empty());
}

#[tokio::test]
async fn writeback_is_skipped_when_the_source_has_neither_labels_nor_flags() {
    let (env, store, _) = one_message(Category::Urgent);
    let server = FakeServer::new(Server::with(Capabilities::default()));

    let report = run(&env, &store, &server).await;

    assert_eq!((report.written, report.skipped), (0, 1));
    assert!(server.ops().is_empty(), "the folder is not even opened");
}

#[tokio::test]
async fn writeback_leaves_a_folder_alone_when_its_uid_validity_changed_on_the_server() {
    let (env, store, id) = one_message(Category::Urgent);
    let server = FakeServer::new(Server::gmail());
    server.with(|s| s.uid_validity = 2);

    let report = run(&env, &store, &server).await;

    assert_eq!((report.written, report.skipped), (0, 1));
    assert!(server.writes().is_empty());
    assert_eq!(store.applied(id).unwrap(), None);
}

#[test]
fn writeback_ignores_messages_whose_uid_validity_is_stale_in_the_database() {
    let (env, store, id) = one_message(Category::Urgent);
    assert_eq!(store.pending(env.account.id).unwrap().len(), 1);
    // The handover of a UIDVALIDITY change left this row on the old value.
    env.db
        .with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE mail_messages SET uid_validity = 0 WHERE id = ?1",
                [id],
            )?)
        })
        .expect("update");

    assert!(store.pending(env.account.id).unwrap().is_empty());
}

#[test]
fn writeback_only_considers_finished_triage() {
    let mut env = Env::new();
    env.allow_all(&["fake"]);
    let untriaged = env.add(spec("a@example.com", "one", "b"));
    let failed = env.add(spec("b@example.com", "two", "b"));
    let done = env.add(spec("c@example.com", "three", "b"));
    env.db
        .with_conn(|conn| {
            conn.execute(
                "INSERT INTO mail_triage (message_id, status, attempts) VALUES (?1, 'failed', 1)",
                [failed.id],
            )?;
            Ok(())
        })
        .expect("failed row");
    triage_as(&env, done.id, Category::Info);

    let pending = store(&env).pending(env.account.id).unwrap();

    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].message_id, done.id);
    assert_ne!(pending[0].message_id, untriaged.id);
}

#[tokio::test]
async fn writeback_failure_keeps_the_message_pending_for_the_next_cycle() {
    let (env, store, id) = one_message(Category::Urgent);
    let server = FakeServer::new(Server::gmail());
    server.with(|s| s.fail_adds = true);

    let report = run(&env, &store, &server).await;

    assert_eq!((report.written, report.failed), (0, 1));
    assert!(
        report
            .error
            .as_deref()
            .unwrap()
            .contains("STORE was rejected")
    );
    assert_eq!(store.applied(id).unwrap(), None);
    assert_eq!(store.pending(env.account.id).unwrap().len(), 1);

    server.with(|s| s.fail_adds = false);
    let report = run(&env, &store, &server).await;
    assert_eq!(report.written, 1);
    assert!(store.pending(env.account.id).unwrap().is_empty());
}

#[tokio::test]
async fn writeback_a_failing_old_label_removal_does_not_block_the_new_label() {
    let (env, store, id) = one_message(Category::Urgent);
    let server = FakeServer::new(Server::gmail());
    run(&env, &store, &server).await;
    server.clear_ops();
    server.with(|s| s.fail_removes = true);

    triage_as(&env, id, Category::Today);
    let report = run(&env, &store, &server).await;

    assert_eq!((report.written, report.failed), (1, 0));
    assert_eq!(
        server.writes(),
        vec![Op::SetLabel(
            "INBOX".to_owned(),
            1,
            "Gleaner/Today".to_owned()
        )]
    );
    assert_eq!(store.applied(id).unwrap(), Some(Category::Today));
}

#[tokio::test]
async fn writeback_per_cycle_cap_leaves_the_rest_for_later() {
    let mut env = Env::new();
    env.allow_all(&["fake"]);
    for n in 0..(MAX_WRITES_PER_CYCLE + 5) {
        let message = env.add(spec("a@example.com", &format!("mail {n}"), "b"));
        triage_as(&env, message.id, Category::Info);
    }
    let store = store(&env);
    let server = FakeServer::new(Server::gmail());

    let report = run(&env, &store, &server).await;

    assert_eq!(report.written, MAX_WRITES_PER_CYCLE);
    assert_eq!(store.pending(env.account.id).unwrap().len(), 5);
}

fn fetched(uid: u32, from: &str, subject: &str) -> gleaner_mail::FetchedMessage {
    gleaner_mail::FetchedMessage {
        uid,
        size: 100,
        seen: false,
        received_at: Some(format!("2026-11-26T09:00:{uid:02}Z")),
        message: gleaner_mail::parse::ParsedMessage {
            subject: subject.to_owned(),
            from_addr: from.to_owned(),
            body_text: "body".to_owned(),
            ..Default::default()
        },
    }
}

/// A pipeline over a fake server holding one mail, with the fake provider allowed and
/// answering `category`.
fn pipeline(env: &Env, server: &FakeServer, category: &str) -> Pipeline {
    env.allow_all(&["fake"]);
    env.fake.queue_response(combined_answer(category));
    server.with(|s| s.messages = vec![fetched(1, "boss@example.com", "Meeting")]);
    Pipeline::with_connector(
        env.db.clone(),
        Arc::clone(&env.registry),
        config(true, 100),
        Arc::new(server.clone()),
    )
    .with_clock(noon)
}

#[tokio::test]
async fn writeback_off_by_default_writes_nothing_and_connects_only_to_sync() {
    let env = Env::new();
    let server = FakeServer::new(Server::gmail());
    let pipeline = pipeline(&env, &server, "urgent");

    let report = pipeline.run_cycle().await.expect("cycle");

    assert_eq!(report.triage.triaged, 1);
    assert!(report.writeback.is_empty());
    assert_eq!(server.connects(), 1, "only the sync connected");
    assert!(server.ops().is_empty(), "{:?}", server.ops());
}

#[tokio::test]
async fn writeback_follows_triage_in_the_cycle_and_is_not_repeated() {
    let env = Env::new();
    let server = FakeServer::new(Server::gmail());
    let pipeline = pipeline(&env, &server, "urgent");
    pipeline
        .writeback_store()
        .set_enabled(env.account.id, true)
        .expect("enable");

    let report = pipeline.run_cycle().await.expect("cycle");

    assert_eq!(report.writeback.len(), 1);
    assert_eq!(report.writeback[0].written, 1);
    assert_eq!(
        server.writes(),
        vec![Op::SetLabel(
            "INBOX".to_owned(),
            1,
            "Gleaner/Urgent".to_owned()
        )]
    );
    assert_eq!(server.connects(), 2, "sync, then write-back");

    // Nothing left to write: no new write-back connection, no new report.
    server.clear_ops();
    let report = pipeline.run_cycle().await.expect("second cycle");
    assert!(report.writeback.is_empty());
    assert_eq!(server.connects(), 3, "only the sync connected again");
    assert!(server.ops().is_empty());
}

#[tokio::test]
async fn writeback_connection_failure_is_reported_and_does_not_fail_the_cycle() {
    let env = Env::new();
    let server = FakeServer::new(Server::gmail());
    let pipeline = pipeline(&env, &server, "today");
    pipeline
        .writeback_store()
        .set_enabled(env.account.id, true)
        .expect("enable");
    // The sync gets the one connection there is; write-back finds the network down.
    server.with(|s| s.max_connects = 1);

    let report = pipeline.run_cycle().await.expect("cycle");

    assert_eq!(report.triage.triaged, 1);
    assert_eq!(report.writeback.len(), 1);
    assert_eq!(report.writeback[0].written, 0);
    assert_eq!(report.writeback[0].failed, 1);
    assert!(
        report.writeback[0]
            .error
            .as_deref()
            .unwrap()
            .contains("network is down")
    );
}

#[test]
fn writeback_settings_and_marks_go_with_the_account() {
    let (env, store, id) = one_message(Category::Urgent);
    env.db
        .with_conn(|conn| {
            conn.execute(
                "INSERT INTO mail_writeback (message_id, category, uid, uid_validity, applied_at)
                 VALUES (?1, 'urgent', 1, 1, ?2)",
                rusqlite::params![id, NOW],
            )?;
            Ok(())
        })
        .expect("applied");

    env.mail.delete_account(env.account.id).expect("delete");

    let leftovers: i64 = env
        .db
        .with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT (SELECT COUNT(*) FROM mail_writeback)
                      + (SELECT COUNT(*) FROM mail_writeback_accounts)",
                [],
                |row| row.get(0),
            )?)
        })
        .expect("count");
    assert_eq!(leftovers, 0);
    assert!(!store.is_enabled(env.account.id).unwrap());
}

// --- ADR-008: mail no provider may process any more carries no mark ---

/// Two triaged mails from different senders; the account allows the `fake` provider.
fn two_senders() -> (Env, WritebackStore, i64, i64) {
    let mut env = Env::new();
    env.allow_all(&["fake"]);
    let hr = env.add(spec("hr@example.com", "Contract", "body"));
    let boss = env.add(spec("boss@example.com", "Hello", "body"));
    triage_as(&env, hr.id, Category::Urgent);
    triage_as(&env, boss.id, Category::Today);
    let store = store(&env);
    store.set_enabled(env.account.id, true).expect("enable");
    (env, store, hr.id, boss.id)
}

#[tokio::test]
async fn writeback_a_mail_blocked_after_triage_gets_no_label() {
    let (env, store, hr, boss) = two_senders();
    // The sender rule arrives after triage and before the first write-back.
    env.rule_for_sender("hr@example.com", &[]);

    let pending = store.pending(env.account.id).unwrap();
    assert_eq!(pending.len(), 1, "only the allowed mail is pending");
    assert_eq!(pending[0].message_id, boss);

    let server = FakeServer::new(Server::gmail());
    let report = run(&env, &store, &server).await;

    assert_eq!((report.written, report.removed, report.failed), (1, 0, 0));
    assert_eq!(
        server.writes(),
        vec![Op::SetLabel(
            "INBOX".to_owned(),
            2,
            "Gleaner/Today".to_owned()
        )],
        "nothing is written for the blocked mail"
    );
    assert_eq!(store.applied(hr).unwrap(), None);
    assert!(store.pending(env.account.id).unwrap().is_empty());
}

#[tokio::test]
async fn writeback_a_blocked_mail_alone_does_not_even_cause_a_connection() {
    let env = Env::new();
    let server = FakeServer::new(Server::gmail());
    let pipeline = pipeline(&env, &server, "urgent");

    // Cycle 1 syncs and triages the mail with write-back off.
    pipeline.run_cycle().await.expect("cycle");
    // The sender is blocked, then write-back is switched on.
    env.rule_for_sender("boss@example.com", &[]);
    pipeline
        .writeback_store()
        .set_enabled(env.account.id, true)
        .expect("enable");
    server.clear_ops();
    let connects = server.connects();

    let report = pipeline.run_cycle().await.expect("cycle with write-back");

    assert!(report.writeback.is_empty(), "{report:?}");
    assert_eq!(server.connects(), connects + 1, "only the sync connected");
    assert!(server.writes().is_empty(), "{:?}", server.ops());
}

#[tokio::test]
async fn writeback_a_gmail_label_is_removed_when_the_mail_becomes_blocked() {
    let (env, store, hr, boss) = two_senders();
    let server = FakeServer::new(Server::gmail());
    run(&env, &store, &server).await;
    assert_eq!(store.applied(hr).unwrap(), Some(Category::Urgent));
    server.clear_ops();

    env.rule_for_sender("hr@example.com", &[]);
    let pending = store.pending(env.account.id).unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].blocked);
    assert_eq!(pending[0].applied, Some(Category::Urgent));
    let report = run(&env, &store, &server).await;

    assert_eq!((report.written, report.removed, report.failed), (0, 1, 0));
    assert_eq!(
        server.writes(),
        vec![Op::RemoveLabel(
            "INBOX".to_owned(),
            1,
            "Gleaner/Urgent".to_owned()
        )]
    );
    assert_eq!(store.applied(hr).unwrap(), None);
    assert_eq!(
        store.applied(boss).unwrap(),
        Some(Category::Today),
        "the allowed mail keeps its label"
    );
    assert!(store.pending(env.account.id).unwrap().is_empty());
}

#[tokio::test]
async fn writeback_an_imap_keyword_is_removed_and_written_again_when_allowed_again() {
    let (env, store, hr, _) = two_senders();
    let server = FakeServer::new(Server::imap());
    run(&env, &store, &server).await;
    server.clear_ops();

    env.rule_for_sender("hr@example.com", &[]);
    let report = run(&env, &store, &server).await;
    assert_eq!(report.removed, 1);
    assert_eq!(
        server.writes(),
        vec![Op::SetFlag(
            "INBOX".to_owned(),
            1,
            "Gleaner-Urgent".to_owned(),
            false
        )]
    );
    assert_eq!(store.applied(hr).unwrap(), None);

    // A blocked mail stays quiet on later passes.
    server.clear_ops();
    assert!(store.pending(env.account.id).unwrap().is_empty());

    // Allowed again: the mark is written afresh.
    env.rule_for_sender("hr@example.com", &["fake"]);
    let report = run(&env, &store, &server).await;
    assert_eq!((report.written, report.removed), (1, 0));
    assert_eq!(
        server.writes(),
        vec![Op::SetFlag(
            "INBOX".to_owned(),
            1,
            "Gleaner-Urgent".to_owned(),
            true
        )]
    );
    assert_eq!(store.applied(hr).unwrap(), Some(Category::Urgent));
}

#[tokio::test]
async fn writeback_a_removal_cut_off_by_a_lost_connection_stays_on_record_and_is_retried() {
    let (env, store, hr, _) = two_senders();
    let server = FakeServer::new(Server::gmail());
    run(&env, &store, &server).await;
    server.clear_ops();
    server.with(|s| s.drop_connection_on_removes = true);
    env.rule_for_sender("hr@example.com", &[]);

    let report = run(&env, &store, &server).await;

    assert_eq!((report.removed, report.failed), (0, 1));
    assert!(report.error.is_some());
    assert_eq!(
        store.applied(hr).unwrap(),
        Some(Category::Urgent),
        "the label may still be on the server, so it is still on record"
    );
    assert_eq!(store.pending(env.account.id).unwrap().len(), 1);

    server.with(|s| s.drop_connection_on_removes = false);
    let report = run(&env, &store, &server).await;
    assert_eq!((report.removed, report.failed), (1, 0));
    assert_eq!(store.applied(hr).unwrap(), None);
    assert!(store.pending(env.account.id).unwrap().is_empty());
}

#[tokio::test]
async fn writeback_a_rule_that_arrives_while_the_cycle_runs_is_honoured() {
    let (env, store, hr, _) = two_senders();
    let pending = store.pending(env.account.id).unwrap();
    assert_eq!(pending.len(), 2, "both mails looked allowed");

    // The owner blocks the sender after `pending` was read and before the writes.
    env.rule_for_sender("hr@example.com", &[]);
    let server = FakeServer::new(Server::gmail());
    let mut source = server.source();
    let report = apply_marks(source.as_mut(), &store, env.account.id, &pending, NOW).await;

    assert_eq!((report.written, report.failed), (1, 0));
    assert_eq!(
        server.writes(),
        vec![Op::SetLabel(
            "INBOX".to_owned(),
            2,
            "Gleaner/Today".to_owned()
        )]
    );
    assert_eq!(store.applied(hr).unwrap(), None);
}

#[tokio::test]
async fn writeback_a_mark_the_server_says_is_gone_does_not_block_the_rest_of_the_folder() {
    let (env, store, hr, boss) = two_senders();
    let server = FakeServer::new(Server::gmail());
    run(&env, &store, &server).await;
    server.clear_ops();

    // The owner removed the label by hand and the server refuses to remove it again; the
    // sender is blocked, and a later mail of the folder (higher UID) needs a new mark.
    server.with(|s| s.fail_removes = true);
    env.rule_for_sender("hr@example.com", &[]);
    triage_as(&env, boss, Category::Info);

    let report = run(&env, &store, &server).await;

    assert_eq!(
        (report.removed, report.written, report.failed),
        (1, 1, 0),
        "{report:?}"
    );
    assert_eq!(store.applied(hr).unwrap(), None, "no longer on record");
    assert_eq!(store.applied(boss).unwrap(), Some(Category::Info));
    assert!(store.pending(env.account.id).unwrap().is_empty());
}

#[tokio::test]
async fn writeback_a_message_removed_with_its_account_during_the_cycle_is_left_alone() {
    let (env, store, _, _) = two_senders();
    let server = FakeServer::new(Server::gmail());
    run(&env, &store, &server).await;
    server.clear_ops();
    env.rule_for_sender("hr@example.com", &[]);
    triage_as(&env, 2, Category::Noise);
    let pending = store.pending(env.account.id).unwrap();
    assert_eq!(pending.len(), 2, "one removal and one rewrite are pending");

    // `gleaner accounts remove` runs in another terminal after `pending` was read.
    env.mail.delete_account(env.account.id).expect("delete");
    let mut source = server.source();
    let report = apply_marks(source.as_mut(), &store, env.account.id, &pending, NOW).await;

    assert!(server.writes().is_empty(), "{:?}", server.writes());
    assert_eq!((report.written, report.removed, report.failed), (0, 0, 0));
}

#[test]
fn writeback_pending_follows_the_rules_for_many_senders_in_one_pass() {
    let mut env = Env::new();
    env.allow_all(&["fake"]);
    // 60 senders on 3 domains; two are blocked, one of them with an exact allow on top.
    let mut by_domain = std::collections::HashMap::new();
    for n in 0..60 {
        let domain = ["blocked.example", "open.example", "mixed.example"][n % 3];
        let sender = format!("user{n}@{domain}");
        let message = env.add(spec(&sender, &format!("mail {n}"), "body"));
        triage_as(&env, message.id, Category::Info);
        by_domain.insert(message.id, domain);
    }
    env.rule_for_sender("@blocked.example", &[]);
    env.rule_for_sender("@mixed.example", &[]);
    env.rule_for_sender("user2@mixed.example", &["fake"]);
    let store = store(&env);
    store.set_enabled(env.account.id, true).expect("enable");

    let pending = store.pending(env.account.id).unwrap();

    // Nothing was written yet, so only mail that may be processed is pending: all of
    // open.example. An explicit block of a domain wins over a narrower allow (ADR-008), so the
    // exact exception on mixed.example opens nothing.
    assert_eq!(pending.len(), 20);
    assert!(pending.iter().all(|mark| !mark.blocked));
    assert!(
        pending
            .iter()
            .all(|mark| by_domain[&mark.message_id] == "open.example")
    );
    // The same answers as the per-mail policy lookup.
    for message in env.mail.list_messages(env.account.id, 100).unwrap() {
        let allowed = env
            .policy
            .evaluate(env.account.id, &message.from_addr, &message.folder)
            .unwrap()
            .is_allowed();
        assert_eq!(
            pending.iter().any(|mark| mark.message_id == message.id),
            allowed,
            "{}",
            message.from_addr
        );
    }
}
