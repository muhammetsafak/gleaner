//! Saving a draft into the mailbox: what the stored message looks like, that it happens once,
//! and that nothing is ever sent.

mod drafts_common;
#[path = "triage_common/mod.rs"]
mod triage_common;

use std::sync::Arc;

use gleaner_core::config::MailConfig;
use gleaner_mail::{Draft, DraftStatus, Error, Pipeline};
use triage_common::{Env, Spec, noon, spec};

use drafts_common::{Mode, RecordingConnector, draft_answer, drafter, registry_routed_to};

const REPLY: &str = "Hi Dana,\n\nThanks, I will send the budget by Friday.\n\nBest";

fn env_with_thread() -> (Env, gleaner_mail::StoredMessage) {
    let mut env = Env::new();
    env.allow_all(&["fake"]);
    let message = env.add(Spec {
        message_id: Some("kickoff@corp.example"),
        in_reply_to: Some("root@corp.example"),
        references: &["root@corp.example"],
        ..spec("boss@corp.example", "Kickoff", "Please send the budget.")
    });
    (env, message)
}

/// Reads the stored message back the way a sync would.
fn read_back(bytes: &[u8]) -> gleaner_mail::parse::ParsedMessage {
    gleaner_mail::parse::parse_message(bytes, 64 * 1024).expect("a well-formed message")
}

#[tokio::test]
async fn a_saved_draft_replies_to_the_original_and_is_marked_saved() {
    let (env, message) = env_with_thread();
    env.fake.queue_response(draft_answer(REPLY));
    let connector = RecordingConnector::new(Mode::Works);
    let drafter = drafter(&env, "fake", &connector);
    let draft = drafter
        .generate_draft(message.id, noon())
        .await
        .expect("draft");

    let later = "2026-11-27T12:30:00Z".parse().unwrap();
    let saved = drafter
        .save_to_mailbox(draft.id, later)
        .await
        .expect("saved");

    assert_eq!(saved.status, DraftStatus::Saved);
    assert_eq!(saved.saved_at.as_deref(), Some("2026-11-27T12:30:00Z"));
    assert_eq!(drafter.store().get(draft.id).unwrap(), Some(saved));

    let appended = connector.appended();
    assert_eq!(appended.len(), 1);
    let text = String::from_utf8(appended[0].clone()).expect("utf-8");
    let stored = read_back(&appended[0]);
    assert_eq!(stored.in_reply_to.as_deref(), Some("kickoff@corp.example"));
    assert_eq!(
        stored.references,
        ["root@corp.example", "kickoff@corp.example"]
    );
    assert_eq!(stored.subject, "Re: Kickoff");
    assert_eq!(stored.from_addr, "me@example.com");
    assert_eq!(stored.to_addrs, ["boss@corp.example"]);
    assert!(stored.cc_addrs.is_empty(), "{text}");
    assert!(!text.contains("\r\nBcc:"), "{text}");
    assert!(
        stored
            .body_text
            .contains("Thanks, I will send the budget by Friday."),
        "{}",
        stored.body_text
    );
    assert!(
        stored
            .message_id
            .as_deref()
            .is_some_and(|id| id.starts_with("gleaner-draft-") && id.ends_with("@example.com")),
        "{text}"
    );
    assert!(
        text.contains("\r\nDate: Fri, 27 Nov 2026 12:30:00 +0000\r\n"),
        "{text}"
    );
    assert_eq!(connector.connects(), 1);
    assert_eq!(connector.closes(), 1, "the session is always closed");
}

#[tokio::test]
async fn the_owners_edits_are_what_gets_saved() {
    let (env, message) = env_with_thread();
    env.fake.queue_response(draft_answer(REPLY));
    let connector = RecordingConnector::new(Mode::Works);
    let drafter = drafter(&env, "fake", &connector);
    let draft = drafter
        .generate_draft(message.id, noon())
        .await
        .expect("draft");
    drafter
        .store()
        .update(
            draft.id,
            "Re: Kickoff - budget",
            "Budget follows tomorrow.",
            noon(),
        )
        .expect("edit");

    drafter
        .save_to_mailbox(draft.id, noon())
        .await
        .expect("saved");

    let appended = connector.appended();
    let stored = read_back(&appended[0]);
    assert_eq!(stored.subject, "Re: Kickoff - budget");
    assert!(
        stored.body_text.contains("Budget follows tomorrow."),
        "{}",
        stored.body_text
    );
    assert!(
        !stored.body_text.contains("Thanks, I will send"),
        "{}",
        stored.body_text
    );
}

#[tokio::test]
async fn a_draft_is_saved_once_and_frozen_afterwards() {
    let (env, message) = env_with_thread();
    env.fake.queue_response(draft_answer(REPLY));
    let connector = RecordingConnector::new(Mode::Works);
    let drafter = drafter(&env, "fake", &connector);
    let draft = drafter
        .generate_draft(message.id, noon())
        .await
        .expect("draft");
    drafter
        .save_to_mailbox(draft.id, noon())
        .await
        .expect("saved");

    let again = drafter.save_to_mailbox(draft.id, noon()).await;
    assert!(matches!(again, Err(Error::Draft(_))), "{again:?}");
    assert_eq!(
        connector.appended().len(),
        1,
        "no second copy in the mailbox"
    );

    let edit = drafter.store().update(draft.id, "s", "b", noon());
    assert!(matches!(edit, Err(Error::Draft(_))), "{edit:?}");
    assert_eq!(drafter.store().get(draft.id).unwrap().unwrap().body, REPLY);
}

#[tokio::test]
async fn two_saves_at_once_store_one_copy() {
    let (env, message) = env_with_thread();
    env.fake.queue_response(draft_answer(REPLY));
    let connector = RecordingConnector::new(Mode::Works);
    let drafter = drafter(&env, "fake", &connector);
    let draft = drafter
        .generate_draft(message.id, noon())
        .await
        .expect("draft");

    let (a, b) = tokio::join!(
        drafter.save_to_mailbox(draft.id, noon()),
        drafter.save_to_mailbox(draft.id, noon())
    );

    assert_eq!(
        [a.is_ok(), b.is_ok()].iter().filter(|ok| **ok).count(),
        1,
        "{a:?} {b:?}"
    );
    assert_eq!(connector.appended().len(), 1);
}

#[tokio::test]
async fn a_failed_save_leaves_the_draft_editable_and_retryable() {
    let (env, message) = env_with_thread();
    env.fake.queue_response(draft_answer(REPLY));
    let connector = RecordingConnector::new(Mode::ConnectFails);
    let drafter = drafter(&env, "fake", &connector);
    let draft = drafter
        .generate_draft(message.id, noon())
        .await
        .expect("draft");

    let error = drafter
        .save_to_mailbox(draft.id, noon())
        .await
        .expect_err("cannot connect");
    assert!(matches!(error, Error::Connection(_)), "{error}");

    connector.set_mode(Mode::AppendFails);
    let error = drafter
        .save_to_mailbox(draft.id, noon())
        .await
        .expect_err("append rejected");
    assert!(matches!(error, Error::Imap(_)), "{error}");
    assert_eq!(
        connector.closes(),
        1,
        "the session of the failed append is closed"
    );

    connector.set_mode(Mode::NoDrafts);
    let error = drafter
        .save_to_mailbox(draft.id, noon())
        .await
        .expect_err("source cannot store drafts");
    assert!(matches!(error, Error::Unsupported(_)), "{error}");
    assert!(connector.appended().is_empty());

    let current = drafter.store().get(draft.id).unwrap().unwrap();
    assert_eq!(current.status, DraftStatus::Draft);
    assert_eq!(current.saved_at, None);
    drafter
        .store()
        .update(draft.id, "Re: Kickoff", "Edited after failures.", noon())
        .expect("still editable");

    connector.set_mode(Mode::Works);
    let saved = drafter
        .save_to_mailbox(draft.id, noon())
        .await
        .expect("retry");
    assert_eq!(saved.status, DraftStatus::Saved);
    assert_eq!(connector.appended().len(), 1);
}

#[tokio::test]
async fn an_edit_made_while_the_save_is_in_flight_is_not_reported_as_saved() {
    let (env, message) = env_with_thread();
    env.fake.queue_response(draft_answer(REPLY));
    let connector = RecordingConnector::new(Mode::Works);
    let drafter = drafter(&env, "fake", &connector);
    let draft = drafter
        .generate_draft(message.id, noon())
        .await
        .expect("draft");
    // The owner edits the draft (second tab, autosave) while the APPEND is running.
    let store = drafter.store().clone();
    let id = draft.id;
    connector.on_append(move || {
        store
            .update(id, "Re: Kickoff", "Rewritten during the save.", noon())
            .expect("the draft is still editable while the save runs");
    });

    let error = drafter
        .save_to_mailbox(draft.id, noon())
        .await
        .expect_err("the mailbox copy is stale");

    assert!(matches!(error, Error::Draft(_)), "{error}");
    let mailbox_copy = read_back(&connector.appended()[0]);
    assert!(
        mailbox_copy.body_text.contains("Thanks, I will send"),
        "the mailbox has the text that was current when the save started"
    );
    let current = drafter.store().get(draft.id).unwrap().unwrap();
    assert_eq!(
        current.status,
        DraftStatus::Draft,
        "it must not claim to be saved"
    );
    assert_eq!(current.saved_at, None);
    assert_eq!(
        current.body, "Rewritten during the save.",
        "the edit is kept"
    );

    // Saving again stores the new text and freezes the draft.
    connector.on_append(|| {});
    let saved = drafter
        .save_to_mailbox(draft.id, noon())
        .await
        .expect("saved");
    assert_eq!(saved.status, DraftStatus::Saved);
    let appended = connector.appended();
    assert_eq!(appended.len(), 2);
    assert!(
        read_back(&appended[1])
            .body_text
            .contains("Rewritten during the save.")
    );
}

#[tokio::test]
async fn saving_something_that_does_not_exist_is_an_error_and_touches_nothing() {
    let (env, _message) = env_with_thread();
    let connector = RecordingConnector::new(Mode::Works);
    let drafter = drafter(&env, "fake", &connector);

    assert!(matches!(
        drafter.save_to_mailbox(77, noon()).await,
        Err(Error::DraftNotFound(77))
    ));
    assert_eq!(connector.connects(), 0);
}

#[tokio::test]
async fn the_pipeline_writes_drafts_on_request_only() {
    let (env, message) = env_with_thread();
    let connector = RecordingConnector::new(Mode::Works);
    let registry = registry_routed_to(&env, "fake");
    let pipeline = Pipeline::with_connector(
        env.db.clone(),
        Arc::clone(&registry),
        MailConfig::default(),
        Arc::new(connector.clone()),
    )
    .with_clock(noon);

    // Cycles triage mail, but never write drafts or touch a mailbox for one.
    pipeline.run_cycle().await.expect("cycle");
    assert_eq!(env.fake.calls_for(gleaner_ai::Task::MailDraft), 0);
    assert!(pipeline.draft_store().list_recent(10).unwrap().is_empty());

    env.fake.queue_response(draft_answer(REPLY));
    let draft: Draft = pipeline.generate_draft(message.id).await.expect("draft");
    assert_eq!(draft.created_at, "2026-11-27T10:00:00Z");
    assert!(connector.appended().is_empty(), "generating does not save");

    let saved = pipeline
        .save_draft_to_mailbox(draft.id)
        .await
        .expect("saved");
    assert_eq!(saved.status, DraftStatus::Saved);
    assert_eq!(connector.appended().len(), 1);
}
