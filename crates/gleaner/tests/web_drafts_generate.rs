//! The "Taslak üret" button and draft generation: only mail the policy allows gets the button,
//! the request needs the CSRF token, and the AI's text is only ever displayed (escaped).

mod web_common;
mod web_drafts_common;
mod web_mail_common;

use axum::http::StatusCode;
use gleaner_ai::{AiError, Task};
use gleaner_mail::DraftStatus;
use web_common::{assert_status, text};
use web_drafts_common::DraftHarness;

#[tokio::test]
async fn an_allowed_mail_has_the_button_and_a_blocked_mail_does_not() {
    let mut app = DraftHarness::new();
    let allowed = app.listed("Budget request");
    // A second account without any rule: its mail is stored blocked.
    let locked = app.app.add_account("locked");
    let blocked = app.app.add_message(
        &locked,
        "hr@secret.example",
        "Salary review",
        "TOP-SECRET-BODY-CONTENT",
        10,
    );
    assert!(blocked.ai_blocked);

    let page = text(app.app.get("/today").await).await;

    assert!(
        page.contains(&format!(r#"action="/mail/{}/draft""#, allowed.id)),
        "{page}"
    );
    assert!(page.contains("Taslak üret"));
    assert!(page.contains("Salary review"), "the blocked mail is listed");
    assert!(
        !page.contains(&format!(r#"action="/mail/{}/draft""#, blocked.id)),
        "no draft button for a blocked mail"
    );
    assert_eq!(page.matches("Taslak üret").count(), 1);
    assert!(!page.contains("TOP-SECRET-BODY-CONTENT"));
}

#[tokio::test]
async fn the_button_form_carries_the_csrf_token() {
    let mut app = DraftHarness::new();
    let message = app.listed("Budget request");

    let page = text(app.app.get("/today").await).await;
    let action = format!(r#"action="/mail/{}/draft""#, message.id);
    let at = page.find(&action).expect("form");
    let start = page[..at].rfind("<form").expect("form start");
    let form = &page[start..at + page[at..].find("</form>").expect("form end")];

    assert!(form.contains(r#"method="post""#), "{form}");
    assert!(
        form.contains(&format!(r#"name="csrf_token" value="{}""#, app.app.token())),
        "{form}"
    );
}

#[tokio::test]
async fn generating_needs_the_csrf_token_and_calls_no_provider_without_it() {
    let mut app = DraftHarness::new();
    let message = app.listed("Budget request");

    let response = app
        .app
        .post_form_without_token(&format!("/mail/{}/draft", message.id), "x=1")
        .await;

    assert_status(&response, StatusCode::FORBIDDEN);
    assert_eq!(app.app.fake.calls_for(Task::MailDraft), 0);
    assert!(app.drafts().list_recent(10).expect("list").is_empty());
}

#[tokio::test]
async fn a_blocked_mail_is_refused_before_any_provider_is_called() {
    let app = DraftHarness::new();
    let mut harness = app;
    let locked = harness.app.add_account("locked");
    let blocked = harness.app.add_message(
        &locked,
        "hr@secret.example",
        "Salary review",
        "TOP-SECRET-BODY-CONTENT",
        10,
    );
    assert!(blocked.ai_blocked);

    let response = harness
        .app
        .post_form(&format!("/mail/{}/draft", blocked.id), "")
        .await;

    assert_status(&response, StatusCode::FORBIDDEN);
    let page = text(response).await;
    assert!(page.contains("engelliyor"), "{page}");
    assert!(!page.contains("TOP-SECRET-BODY-CONTENT"));
    assert_eq!(harness.app.fake.calls_for(Task::MailDraft), 0);
    assert_eq!(harness.app.fake.calls(), 0);
    assert!(harness.drafts().list_recent(10).expect("list").is_empty());
}

#[tokio::test]
async fn generating_stores_a_draft_and_opens_it_without_a_send_button() {
    let mut app = DraftHarness::new();
    let message = app.listed("Budget request");

    let draft = app
        .generate(&message, "Hi,\n\nI will send the budget by Friday.\n\nBest")
        .await;

    assert_eq!(draft.status, DraftStatus::Draft);
    assert_eq!(draft.subject, "Re: Budget request");
    assert_eq!(app.app.fake.calls_for(Task::MailDraft), 1);
    assert!(
        app.mailbox.appended().is_empty(),
        "nothing reached the mailbox"
    );
    assert_eq!(app.mailbox.connects(), 0);

    let response = app
        .app
        .get(&format!("/drafts/{}?notice=generated", draft.id))
        .await;
    assert_status(&response, StatusCode::OK);
    let page = text(response).await;
    assert!(page.contains("I will send the budget by Friday."), "{page}");
    assert!(page.contains("boss@corp.example"), "the recipient");
    assert!(page.contains("Re: Budget request"));
    assert!(page.contains("Hiçbir şey gönderilmedi"));
    assert!(page.contains("Taslaklara kaydet"));

    // No button or route sends anything: every button of the page is an edit, a save or a
    // delete.
    for chunk in page.split("<button").skip(1) {
        let label = chunk[..chunk.find("</button>").expect("end")].to_lowercase();
        assert!(!label.contains("gönder"), "send-like button: {label}");
        assert!(!label.contains("send"), "send-like button: {label}");
    }
    assert!(!page.contains("/send"));

    // "Bugün" links the draft from the mail's row.
    let today = text(app.app.get("/today").await).await;
    assert!(
        today.contains(&format!(r#"href="/drafts/{}""#, draft.id)),
        "{today}"
    );
    assert!(today.contains("Yeni taslak üret"));
}

#[tokio::test]
async fn ai_text_is_escaped_on_the_draft_page() {
    let mut app = DraftHarness::new();
    let message = app.listed("Budget request");

    let draft = app
        .generate(
            &message,
            "<script>alert('xss-in-draft')</script> & <img src=\"https://tracker.example.net/x.gif\">",
        )
        .await;

    let page = text(app.app.get(&format!("/drafts/{}", draft.id)).await).await;
    assert!(!page.contains("<script>alert"), "{page}");
    assert!(!page.contains("<img src"), "{page}");
    // askama writes numeric entities: `<` is `&#60;`, `&` is `&#38;`.
    assert!(page.contains("&#60;script&#62;"), "{page}");
    assert!(page.contains("&#38;"));
}

#[tokio::test]
async fn a_failing_ai_leaves_no_draft_and_says_so() {
    let mut app = DraftHarness::new();
    let message = app.listed("Budget request");
    app.app
        .fake
        .queue_error(AiError::Transport("connection reset".to_owned()));

    let response = app
        .app
        .post_form(&format!("/mail/{}/draft", message.id), "")
        .await;

    assert_status(&response, StatusCode::BAD_GATEWAY);
    let page = text(response).await;
    assert!(page.contains("AI taslağı yazamadı"), "{page}");
    assert!(page.contains("Taslak üretilemedi"));
    assert!(app.drafts().list_recent(10).expect("list").is_empty());
}

#[tokio::test]
async fn an_unknown_mail_or_draft_is_not_found() {
    let app = DraftHarness::new();

    let response = app.app.post_form("/mail/9999/draft", "").await;
    assert_status(&response, StatusCode::NOT_FOUND);
    assert_status(&app.app.get("/drafts/9999").await, StatusCode::NOT_FOUND);
    assert_eq!(app.app.fake.calls(), 0);
}

#[tokio::test]
async fn a_second_generation_makes_a_second_draft_and_both_are_linked() {
    let mut app = DraftHarness::new();
    let message = app.listed("Budget request");

    let first = app.generate(&message, "First version.").await;
    let second = app.generate(&message, "Second version.").await;

    assert_ne!(first.id, second.id);
    let today = text(app.app.get("/today").await).await;
    assert!(today.contains(&format!(r#"href="/drafts/{}""#, first.id)));
    assert!(today.contains(&format!(r#"href="/drafts/{}""#, second.id)));
}

#[tokio::test]
async fn a_mail_without_a_usable_sender_is_refused_in_turkish() {
    let mut app = DraftHarness::new();
    let message = app
        .app
        .add_message(&app.account, "", "No sender", "Hello there.", 10);
    assert!(!message.ai_blocked);

    let response = app
        .app
        .post_form(&format!("/mail/{}/draft", message.id), "")
        .await;

    assert_status(&response, StatusCode::UNPROCESSABLE_ENTITY);
    let page = text(response).await;
    assert!(
        page.contains("yanıtlanabilecek geçerli bir gönderen adresi yok"),
        "{page}"
    );
    assert!(!page.contains("no usable sender"));
    assert_eq!(app.app.fake.calls_for(Task::MailDraft), 0);
}
