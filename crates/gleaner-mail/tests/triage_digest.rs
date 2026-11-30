//! The daily digest: only triaged mail, the policy applies again, one section per provider.

mod triage_common;

use chrono::NaiveDate;
use gleaner_ai::Task;
use gleaner_mail::{Category, Digester, TriageStore};
use triage_common::*;

fn day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, 27).unwrap()
}

fn digester(env: &Env, limit: u32) -> Digester {
    Digester::new(
        TriageStore::new(env.mail.clone()),
        env.policy.clone(),
        std::sync::Arc::clone(&env.registry),
        config(true, limit),
    )
}

#[tokio::test]
async fn digest_contains_only_triaged_mails() {
    let mut env = Env::new();
    env.allow_all(&["fake"]);
    env.rule_for_sender("@secret.example", &[]);
    let kept = env.add(spec("boss@example.com", "KEPT-SUBJECT", "body"));
    env.add(spec("hr@secret.example", "BLOCKED-SUBJECT", "body"));
    env.fake.queue_response(combined_answer("urgent"));
    env.triager(config(true, 100))
        .run(noon())
        .await
        .expect("triage");

    // Arrives after the triage pass: stored, but not triaged.
    env.add(spec("late@example.com", "PENDING-SUBJECT", "body"));

    let report = digester(&env, 100)
        .generate(day(), noon())
        .await
        .expect("digest");

    assert_eq!(report.triaged, 1);
    assert_eq!(report.sections, 1);
    let digest = Digester::store(&digester(&env, 100))
        .get(day())
        .unwrap()
        .expect("stored");
    let items: Vec<_> = digest.items().collect();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].message_id, kept.id);
    assert_eq!(items[0].subject, "KEPT-SUBJECT");
    assert_eq!(items[0].category, Category::Urgent);
    assert_eq!(
        items[0].expected_action.as_deref(),
        Some("Confirm the meeting time.")
    );

    // The digest prompt only ever held the triaged mail.
    let digest_request = env
        .fake
        .requests()
        .into_iter()
        .find(|r| r.task == Task::Digest)
        .expect("digest call");
    assert!(digest_request.prompt.contains("KEPT-SUBJECT"));
    assert!(!digest_request.prompt.contains("BLOCKED-SUBJECT"));
    assert!(!digest_request.prompt.contains("PENDING-SUBJECT"));
    assert!(digest_request.schema.is_some());
    assert!(!digest.sections[0].overview.is_empty());
}

#[tokio::test]
async fn noise_is_counted_but_not_listed_and_an_empty_day_costs_no_call() {
    let mut env = Env::new();
    env.allow_all(&["fake"]);
    env.add(spec("promo@example.com", "NOISY", "body"));
    env.fake.queue_response(combined_answer("noise"));
    env.triager(config(true, 100))
        .run(noon())
        .await
        .expect("triage");
    let calls = env.fake.calls();

    let report = digester(&env, 100)
        .generate(day(), noon())
        .await
        .expect("digest");

    assert_eq!((report.triaged, report.noise, report.sections), (1, 1, 0));
    assert_eq!(
        env.fake.calls(),
        calls,
        "nothing to summarize, nothing to pay for"
    );
    assert!(digester(&env, 100).store().get(day()).unwrap().is_none());
}

#[tokio::test]
async fn only_the_requested_day_is_digested() {
    let mut env = Env::new();
    env.allow_all(&["fake"]);
    env.add(spec("a@example.com", "TODAYS", "body"));
    env.triager(config(true, 100))
        .run(noon())
        .await
        .expect("triage");

    let yesterday = NaiveDate::from_ymd_opt(2026, 11, 26).unwrap();
    let report = digester(&env, 100)
        .generate(yesterday, noon())
        .await
        .expect("digest");

    assert_eq!(report.triaged, 0);
    assert!(
        digester(&env, 100)
            .store()
            .get(yesterday)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_rule_added_after_triage_keeps_the_mail_out_of_the_digest() {
    let mut env = Env::new();
    env.allow_all(&["fake"]);
    env.add(spec("hr@secret.example", "LATER-BLOCKED", "body"));
    env.add(spec("boss@example.com", "STILL-ALLOWED", "body"));
    env.triager(config(true, 100))
        .run(noon())
        .await
        .expect("triage");

    // The user tightens the policy after the mail was triaged.
    env.rule_for_sender("@secret.example", &[]);
    let report = digester(&env, 100)
        .generate(day(), noon())
        .await
        .expect("digest");

    assert_eq!(report.blocked, 1);
    let request = env
        .fake
        .requests()
        .into_iter()
        .find(|r| r.task == Task::Digest)
        .unwrap();
    assert!(request.prompt.contains("STILL-ALLOWED"));
    assert!(!request.prompt.contains("LATER-BLOCKED"));
}

#[tokio::test]
async fn mails_go_to_the_provider_their_policy_permits_in_separate_sections() {
    let mut env = Env::new();
    env.allow_all(&["fake"]);
    // Mail from this sender may only be processed by `other`.
    env.rule_for_sender("@clinic.example", &["other"]);
    env.add(spec("a@example.com", "PLAIN-SUBJECT", "body"));
    env.add(spec("doc@clinic.example", "CLINIC-SUBJECT", "body"));
    env.triager(config(true, 100))
        .run(noon())
        .await
        .expect("triage");

    let report = digester(&env, 100)
        .generate(day(), noon())
        .await
        .expect("digest");

    assert_eq!(report.sections, 2);
    let digest = digester(&env, 100).store().get(day()).unwrap().unwrap();
    assert_eq!(digest.sections.len(), 2);
    for section in &digest.sections {
        let subjects: Vec<&str> = section.items.iter().map(|i| i.subject.as_str()).collect();
        match section.provider.as_str() {
            "fake" => assert_eq!(subjects, ["PLAIN-SUBJECT"]),
            "other" => assert_eq!(subjects, ["CLINIC-SUBJECT"]),
            other => panic!("unexpected provider {other}"),
        }
    }
    // Neither provider saw the other's mail, in triage or in the digest.
    for request in env.fake.requests() {
        assert!(!request.prompt.contains("CLINIC-SUBJECT"));
    }
    for request in env.other.requests() {
        assert!(!request.prompt.contains("PLAIN-SUBJECT"));
    }
    assert_eq!(env.other.calls_for(Task::Digest), 1);
}

#[tokio::test]
async fn the_daily_call_limit_applies_to_the_digest_too() {
    let mut env = Env::new();
    env.allow_all(&["fake"]);
    env.add(spec("a@example.com", "one", "body"));
    // The triage call uses the whole budget of 1.
    env.triager(config(true, 1))
        .run(noon())
        .await
        .expect("triage");

    let report = digester(&env, 1)
        .generate(day(), noon())
        .await
        .expect("digest");

    assert!(report.limit_reached);
    assert_eq!((report.calls, report.sections), (0, 0));
    assert_eq!(env.fake.calls_for(Task::Digest), 0);
}

#[tokio::test]
async fn regenerating_replaces_the_section_and_a_failing_provider_keeps_the_old_one() {
    let mut env = Env::new();
    env.allow_all(&["fake"]);
    env.add(spec("a@example.com", "one", "body"));
    env.triager(config(true, 100))
        .run(noon())
        .await
        .expect("triage");

    env.fake.queue_response(r#"{"overview": "First version."}"#);
    digester(&env, 100)
        .generate(day(), noon())
        .await
        .expect("first");
    env.fake
        .queue_response(r#"{"overview": "Second version."}"#);
    digester(&env, 100)
        .generate(day(), noon())
        .await
        .expect("second");
    let digest = digester(&env, 100).store().get(day()).unwrap().unwrap();
    assert_eq!(digest.sections.len(), 1);
    assert_eq!(digest.sections[0].overview, "Second version.");

    // An unusable answer reports an error and leaves the stored section alone.
    env.fake.queue_response("no json here");
    let report = digester(&env, 100)
        .generate(day(), noon())
        .await
        .expect("third");
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.sections, 0);
    let digest = digester(&env, 100).store().get(day()).unwrap().unwrap();
    assert_eq!(digest.sections[0].overview, "Second version.");
}
