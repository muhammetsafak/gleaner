//! The "Bugün" page and the brief's mail section: priority groups per account, blocked mail
//! without content, digest, empty states and escaping of AI output.

mod web_common;
mod web_mail_common;

use axum::http::StatusCode;
use web_common::{Harness, assert_status, text};
use web_mail_common::MailHarness;

#[tokio::test]
async fn without_any_account_the_page_explains_how_to_add_one() {
    let app = MailHarness::new();
    let response = app.get("/today").await;
    assert_status(&response, StatusCode::OK);
    let page = text(response).await;
    assert!(page.contains("Henüz bağlı bir mail hesabı yok"), "{page}");
    assert!(page.contains("gleaner accounts add"));
}

#[tokio::test]
async fn an_app_without_mail_wired_in_behaves_like_no_account() {
    let app = Harness::new();
    let today = text(app.get("/today").await).await;
    assert!(today.contains("Henüz bağlı bir mail hesabı yok"));
    let accounts = text(app.get("/accounts").await).await;
    assert!(accounts.contains("Henüz mail hesabı yok"));
    assert_status(&app.get("/mail/1").await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_account_without_recent_mail_shows_the_quiet_state() {
    let app = MailHarness::new();
    app.add_account("work");
    let page = text(app.get("/today").await).await;
    assert!(page.contains("gösterilecek mail yok"), "{page}");
}

#[tokio::test]
async fn mail_is_grouped_by_account_and_then_by_priority() {
    let mut app = MailHarness::new();
    let work = app.add_account("work");
    let home = app.add_account("home");
    app.allow_all(&work, &["fake"]);
    app.allow_all(&home, &["fake"]);

    let info = app.add_message(&work, "news@example.org", "Weekly info", "body", 50);
    let urgent = app.add_message(&work, "boss@example.org", "Server is down", "body", 40);
    let today = app.add_message(&work, "hr@example.org", "Sign the form", "body", 30);
    let other = app.add_message(&home, "bank@example.org", "Card statement", "body", 20);
    let noise = app.add_message(&work, "promo@example.org", "Big sale", "body", 10);
    app.triage(&info, "info", "A weekly overview.");
    app.triage_full(
        &urgent,
        "urgent",
        "Production is down.",
        "A customer-facing outage.",
        Some("Restart the database"),
        Some("2026-11-28"),
    );
    app.triage(&today, "today", "A form needs a signature.");
    app.triage(&other, "info", "Your statement is ready.");
    app.triage(&noise, "noise", "Advertising.");

    let page = text(app.get("/today").await).await;

    assert!(page.contains("Server is down") && page.contains("Production is down."));
    assert!(page.contains("Restart the database"), "expected action");
    assert!(page.contains(r#"datetime="2026-11-28""#), "deadline");
    assert!(page.contains("A customer-facing outage."), "reason");
    assert!(page.contains(&format!(r#"href="/mail/{}""#, urgent.id)));

    // Within an account: urgent, then today, then info.
    let at = |needle: &str| {
        page.find(needle)
            .unwrap_or_else(|| panic!("{needle} missing"))
    };
    assert!(at("Server is down") < at("Sign the form"));
    assert!(at("Sign the form") < at("Weekly info"));
    // Accounts are separate sections, in account order.
    assert!(at("Weekly info") < at("Card statement"));
    assert!(
        page.contains(r#"id="account-heading-1""#) && page.contains(r#"id="account-heading-2""#)
    );
    assert!(
        page.contains("1 acil · 1 bugün yapılacak · 2 bilgi"),
        "{page}"
    );

    // Noise is counted, never listed.
    assert!(!page.contains("Big sale") && !page.contains("Advertising."));
    assert!(page.contains("1 mail önemsiz bulundu"));
}

#[tokio::test]
async fn blocked_mail_is_labelled_and_its_body_never_appears() {
    let mut app = MailHarness::new();
    let account = app.add_account("work");
    // No rule at all: default deny, so the mail is stored blocked.
    let blocked = app.add_message(
        &account,
        "hr@secret.example",
        "Salary review",
        "TOP-SECRET-BODY-CONTENT",
        10,
    );
    assert!(blocked.ai_blocked);

    let response = app.get("/today").await;
    assert_status(&response, StatusCode::OK);
    let page = text(response).await;

    assert!(page.contains("AI'ya gönderilmedi (kural)"), "{page}");
    assert!(page.contains("Salary review"), "sender and subject stay");
    assert!(!page.contains("TOP-SECRET-BODY-CONTENT"));
    assert!(
        !page.contains(&format!("/mail/{}", blocked.id)),
        "blocked mail has no preview link"
    );

    // Nor does a direct request for it show anything.
    let preview = app.get(&format!("/mail/{}", blocked.id)).await;
    assert_status(&preview, StatusCode::NOT_FOUND);
    assert!(!text(preview).await.contains("TOP-SECRET-BODY-CONTENT"));
}

#[tokio::test]
async fn a_blocked_mail_that_was_triaged_before_the_rule_changed_shows_no_triage_content() {
    let mut app = MailHarness::new();
    let account = app.add_account("work");
    app.allow_all(&account, &["fake"]);
    let message = app.add_message(&account, "a@example.org", "Quarterly numbers", "body", 10);
    app.triage(&message, "urgent", "OLD-AI-SUMMARY");

    // The owner now blocks everything for the account; the stored flag is recomputed.
    app.policy
        .upsert_rule(&gleaner_mail::NewRule::for_account(account.id, vec![]))
        .expect("block rule");

    let page = text(app.get("/today").await).await;
    assert!(page.contains("AI'ya gönderilmedi (kural)"), "{page}");
    assert!(!page.contains("OLD-AI-SUMMARY"));
}

#[tokio::test]
async fn untriaged_mail_is_reported_as_waiting() {
    let mut app = MailHarness::new();
    let account = app.add_account("work");
    app.allow_all(&account, &["fake"]);
    app.add_message(&account, "a@example.org", "Not triaged yet", "body", 10);

    let page = text(app.get("/today").await).await;
    assert!(page.contains("1 mail ayıklanmayı bekliyor"), "{page}");
    assert!(
        !page.contains("Not triaged yet"),
        "waiting mail is not listed"
    );
}

#[tokio::test]
async fn ai_output_and_mail_fields_are_escaped() {
    let mut app = MailHarness::new();
    let account = app.add_account("work");
    app.allow_all(&account, &["fake"]);
    let message = app.add_message(
        &account,
        "evil@example.org",
        "<script>alert('subject')</script>",
        "body",
        10,
    );
    app.triage_full(
        &message,
        "urgent",
        "<img src=x onerror=alert(1)>",
        "<b>reason</b>",
        Some("<script>steal()</script>"),
        None,
    );
    app.digest("fake", "<script>alert('digest')</script>", &[message.id]);

    let page = text(app.get("/today").await).await;
    assert!(!page.contains("<script>alert"), "{page}");
    assert!(!page.contains("<img src=x"));
    assert!(!page.contains("<b>reason</b>"));
    assert!(!page.contains("<script>steal"));
    assert!(page.contains("&lt;script&gt;") || page.contains("&#60;script&#62;"));
}

#[tokio::test]
async fn the_digest_appears_on_the_today_page_and_in_the_brief() {
    let mut app = MailHarness::new();
    let account = app.add_account("work");
    app.allow_all(&account, &["fake"]);
    let message = app.add_message(&account, "boss@example.org", "Launch plan", "body", 10);
    app.triage(&message, "urgent", "Launch is tomorrow.");
    app.digest(
        "fake",
        "Two things need you today: the launch plan and the budget.",
        &[message.id],
    );

    let today = text(app.get("/today").await).await;
    assert!(today.contains("Günlük özet"));
    assert!(today.contains("Two things need you today"), "{today}");

    let brief = text(app.get("/").await).await;
    assert!(brief.contains(r#"id="mail""#));
    assert!(brief.contains("Two things need you today"), "{brief}");
    assert!(brief.contains("1 acil"), "{brief}");
    assert!(brief.contains(r#"href="/today""#));
    assert!(
        !brief.contains("henüz yok"),
        "the placeholder text is gone from the brief"
    );
}

#[tokio::test]
async fn the_brief_lists_the_top_mails_even_without_a_digest() {
    let mut app = MailHarness::new();
    let account = app.add_account("work");
    app.allow_all(&account, &["fake"]);
    let urgent = app.add_message(
        &account,
        "boss@example.org",
        "Contract deadline",
        "body",
        10,
    );
    let info = app.add_message(&account, "news@example.org", "Just FYI", "body", 20);
    app.triage(&urgent, "urgent", "Sign by Friday.");
    app.triage(&info, "info", "Nothing to do.");

    let brief = text(app.get("/").await).await;
    assert!(brief.contains("Contract deadline") && brief.contains("Sign by Friday."));
    assert!(
        !brief.contains("Just FYI"),
        "info mail stays off the brief's short list"
    );
}

#[tokio::test]
async fn the_brief_without_accounts_points_to_the_accounts_page() {
    let app = MailHarness::new();
    let brief = text(app.get("/").await).await;
    assert!(brief.contains(r#"id="mail""#));
    assert!(brief.contains("Henüz bağlı bir mail hesabı yok"));
    assert!(brief.contains(r#"href="/accounts""#));
}

#[tokio::test]
async fn an_account_whose_sync_failed_is_called_out() {
    let app = MailHarness::new();
    let account = app.add_account("work");
    app.mail
        .record_sync_result(account.id, Some("authentication failed"))
        .expect("record");
    let page = text(app.get("/today").await).await;
    assert!(page.contains("1 hesap son eşitlemede hata verdi"), "{page}");
}

#[tokio::test]
async fn the_navigation_links_the_new_pages() {
    let app = MailHarness::new();
    let page = text(app.get("/today").await).await;
    assert!(
        page.contains(r#"href="/today" aria-current="page""#),
        "{page}"
    );
    assert!(page.contains(r#"href="/accounts""#));
}

#[tokio::test]
async fn a_digest_that_covers_a_now_blocked_mail_is_hidden() {
    let mut app = MailHarness::new();
    let account = app.add_account("work");
    app.allow_all(&account, &["fake"]);
    let message = app.add_message(&account, "hr@example.org", "Salary review", "body", 10);
    app.triage(&message, "urgent", "Salary talk.");
    app.digest(
        "fake",
        "STALE-DIGEST-TEXT about the salary review.",
        &[message.id],
    );
    assert!(
        text(app.get("/today").await)
            .await
            .contains("STALE-DIGEST-TEXT")
    );

    app.policy
        .upsert_rule(&gleaner_mail::NewRule::for_account(account.id, vec![]))
        .expect("block rule");

    let today = text(app.get("/today").await).await;
    let brief = text(app.get("/").await).await;
    assert!(!today.contains("STALE-DIGEST-TEXT"), "{today}");
    assert!(!brief.contains("STALE-DIGEST-TEXT"), "{brief}");
}

#[tokio::test]
async fn a_page_cut_at_the_row_limit_does_not_call_triaged_mail_waiting() {
    let mut app = MailHarness::new();
    let account = app.add_account("work");
    app.allow_all(&account, &["fake"]);
    // 200 older info mails and 150 newer noise mails: the 300-row list keeps all info mails
    // and cuts the 50 oldest noise mails, which are among the account's newest 200 mails.
    for i in 0..200 {
        let m = app.add_message(
            &account,
            "a@example.org",
            &format!("info {i}"),
            "b",
            600 + i,
        );
        app.triage(&m, "info", "s");
    }
    for i in 0..150 {
        let m = app.add_message(&account, "a@example.org", &format!("noise {i}"), "b", 1 + i);
        app.triage(&m, "noise", "s");
    }

    let page = text(app.get("/today").await).await;
    assert!(
        page.contains("ilk 300 tanesi okundu"),
        "the cut is announced"
    );
    assert!(
        !page.contains("ayıklanmayı bekliyor"),
        "triaged mail is not waiting: {page}"
    );
}
