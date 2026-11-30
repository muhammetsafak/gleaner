//! Editing a draft and putting it into the Drafts folder: the POSTs need the CSRF token, the
//! text on screen is what reaches the mailbox, and a draft in the mailbox is frozen.

mod web_common;
mod web_drafts_common;
mod web_mail_common;

use axum::http::StatusCode;
use chrono::Utc;
use gleaner_ai::Task;
use gleaner_mail::DraftStatus;
use gleaner_mail::parse::parse_message;
use web_common::{assert_status, location, text};
use web_drafts_common::{DraftHarness, Mode, edit_fields};

const EDITED_SUBJECT: &str = "Re: Bütçe talebi (güncel)";
const EDITED_BODY: &str =
    "Merhaba Ayşe,\n\nBütçeyi cuma gününe kadar göndereceğim.\n\nSevgiler,\nMuhammet";

/// A draft of a listed mail, ready to be edited.
async fn fixture() -> (DraftHarness, i64) {
    let mut app = DraftHarness::new();
    let message = app.listed("Budget request");
    let draft = app
        .generate(&message, "Hi,\n\nFirst version.\n\nBest")
        .await;
    (app, draft.id)
}

#[tokio::test]
async fn saving_needs_the_csrf_token_and_touches_nothing_without_it() {
    let (app, id) = fixture().await;

    let response = app
        .app
        .post_form_without_token(&format!("/drafts/{id}/save"), &edit_fields("Re: x", "y"))
        .await;

    assert_status(&response, StatusCode::FORBIDDEN);
    assert!(app.mailbox.appended().is_empty());
    assert_eq!(app.mailbox.connects(), 0);
    let stored = app.draft(id);
    assert_eq!(stored.status, DraftStatus::Draft);
    assert_eq!(stored.subject, "Re: Budget request");
}

#[tokio::test]
async fn every_draft_post_needs_the_csrf_token() {
    let (app, id) = fixture().await;
    let fields = edit_fields("Re: x", "y");

    for path in [
        format!("/drafts/{id}"),
        format!("/drafts/{id}/save"),
        format!("/drafts/{id}/delete"),
        "/mail/1/draft".to_owned(),
    ] {
        let response = app.app.post_form_without_token(&path, &fields).await;
        assert_status(&response, StatusCode::FORBIDDEN);
    }
    assert_eq!(app.draft(id).body, "Hi,\n\nFirst version.\n\nBest");
}

#[tokio::test]
async fn the_edited_text_reaches_the_mailbox_unchanged() {
    let (app, id) = fixture().await;
    let calls_before = app.app.fake.calls();

    let response = app
        .app
        .post_form(
            &format!("/drafts/{id}/save"),
            &edit_fields(EDITED_SUBJECT, EDITED_BODY),
        )
        .await;

    assert_status(&response, StatusCode::SEE_OTHER);
    assert_eq!(location(&response), format!("/drafts/{id}?notice=saved"));

    // Exactly one message was stored, and it is what the reader typed.
    let appended = app.mailbox.appended();
    assert_eq!(appended.len(), 1);
    let stored = parse_message(&appended[0], 64 * 1024).expect("a message");
    assert_eq!(stored.subject, EDITED_SUBJECT);
    assert_eq!(stored.body_text.trim(), EDITED_BODY);
    assert_eq!(stored.to_addrs, vec!["boss@corp.example".to_owned()]);
    // The text was stored by Gleaner as typed, and the draft is frozen.
    let draft = app.draft(id);
    assert_eq!(draft.status, DraftStatus::Saved);
    assert_eq!(draft.subject, EDITED_SUBJECT);
    assert_eq!(draft.body, EDITED_BODY);
    // Saving does not ask the AI for anything.
    assert_eq!(app.app.fake.calls(), calls_before);
}

#[tokio::test]
async fn a_saved_draft_is_shown_frozen_and_cannot_be_saved_or_edited_again() {
    let (app, id) = fixture().await;
    let saved = app
        .app
        .post_form(
            &format!("/drafts/{id}/save"),
            &edit_fields(EDITED_SUBJECT, EDITED_BODY),
        )
        .await;
    assert_status(&saved, StatusCode::SEE_OTHER);

    let page = text(app.app.get(&format!("/drafts/{id}?notice=saved")).await).await;
    assert!(page.contains("Taslaklar klasörüne kaydedildi"), "{page}");
    assert!(page.contains("Mail gönderilmedi"));
    assert!(page.contains("Bütçeyi cuma gününe kadar göndereceğim."));
    assert!(!page.contains("<textarea"), "no editor for a frozen draft");
    assert!(!page.contains(&format!(r#"action="/drafts/{id}/save""#)));
    assert!(!page.contains("formaction"));

    for (path, fields) in [
        (
            format!("/drafts/{id}/save"),
            edit_fields("Re: again", "Second try"),
        ),
        (
            format!("/drafts/{id}"),
            edit_fields("Re: again", "Second try"),
        ),
    ] {
        let response = app.app.post_form(&path, &fields).await;
        assert_status(&response, StatusCode::CONFLICT);
        assert!(
            text(response)
                .await
                .contains("zaten posta kutusuna kaydedildi")
        );
    }
    assert_eq!(app.mailbox.appended().len(), 1, "no second copy");
    assert_eq!(app.draft(id).body, EDITED_BODY);

    let today = text(app.app.get("/today").await).await;
    assert!(today.contains("Kaydedilen taslağı aç"), "{today}");
}

#[tokio::test]
async fn a_mailbox_failure_keeps_the_text_and_the_draft_open_for_a_retry() {
    let (app, id) = fixture().await;
    app.mailbox.set_mode(Mode::AppendFails);

    let response = app
        .app
        .post_form(
            &format!("/drafts/{id}/save"),
            &edit_fields(EDITED_SUBJECT, EDITED_BODY),
        )
        .await;

    assert_status(&response, StatusCode::BAD_GATEWAY);
    let page = text(response).await;
    assert!(page.contains("kaydedilemedi"), "{page}");
    assert!(page.contains("Drafts folder does not exist"));
    assert!(page.contains("<textarea"), "still editable");
    assert!(page.contains("Bütçeyi cuma gününe kadar göndereceğim."));
    let stored = app.draft(id);
    assert_eq!(stored.status, DraftStatus::Draft);
    assert_eq!(stored.body, EDITED_BODY, "what was typed is kept");

    // Retrying once the mailbox works stores it.
    app.mailbox.set_mode(Mode::Works);
    let retry = app
        .app
        .post_form(
            &format!("/drafts/{id}/save"),
            &edit_fields(EDITED_SUBJECT, EDITED_BODY),
        )
        .await;
    assert_status(&retry, StatusCode::SEE_OTHER);
    assert_eq!(app.mailbox.appended().len(), 1);
    assert_eq!(app.draft(id).status, DraftStatus::Saved);
}

#[tokio::test]
async fn an_edit_during_the_save_is_reported_and_leaves_the_draft_open() {
    let (app, id) = fixture().await;
    let drafts = app.drafts();
    app.mailbox.on_append(move || {
        drafts
            .update(
                id,
                "Re: changed meanwhile",
                "Changed elsewhere.",
                Utc::now(),
            )
            .expect("concurrent edit");
    });

    let response = app
        .app
        .post_form(
            &format!("/drafts/{id}/save"),
            &edit_fields(EDITED_SUBJECT, EDITED_BODY),
        )
        .await;

    assert_status(&response, StatusCode::CONFLICT);
    let page = text(response).await;
    assert!(page.contains("başka bir yerden değiştirildi"), "{page}");
    assert!(
        page.contains("Changed elsewhere."),
        "the current text is shown"
    );
    assert_eq!(app.draft(id).status, DraftStatus::Draft);
}

#[tokio::test]
async fn a_refused_text_is_shown_with_what_was_typed_and_nothing_is_stored() {
    let (app, id) = fixture().await;

    let response = app
        .app
        .post_form(
            &format!("/drafts/{id}/save"),
            &edit_fields("Re: A typed subject", "   \n  "),
        )
        .await;

    assert_status(&response, StatusCode::UNPROCESSABLE_ENTITY);
    let page = text(response).await;
    assert!(page.contains("Mail metni boş olamaz."), "{page}");
    assert!(
        page.contains("Re: A typed subject"),
        "the typed subject stays"
    );
    assert!(app.mailbox.appended().is_empty());
    assert_eq!(
        app.draft(id).subject,
        "Re: Budget request",
        "stored text unchanged"
    );

    let empty_subject = app
        .app
        .post_form(&format!("/drafts/{id}"), &edit_fields("  ", "Some text"))
        .await;
    assert_status(&empty_subject, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(text(empty_subject).await.contains("Konu boş olamaz."));

    let too_long = app
        .app
        .post_form(
            &format!("/drafts/{id}"),
            &edit_fields(&"s".repeat(201), "Some text"),
        )
        .await;
    assert_status(&too_long, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn editing_without_saving_only_changes_gleaner() {
    let (app, id) = fixture().await;

    let response = app
        .app
        .post_form(
            &format!("/drafts/{id}"),
            &edit_fields(EDITED_SUBJECT, EDITED_BODY),
        )
        .await;

    assert_status(&response, StatusCode::SEE_OTHER);
    assert_eq!(location(&response), format!("/drafts/{id}?notice=edited"));
    let draft = app.draft(id);
    assert_eq!(draft.status, DraftStatus::Draft);
    assert_eq!(draft.body, EDITED_BODY);
    assert_eq!(app.mailbox.connects(), 0, "the mailbox was not touched");

    let page = text(app.app.get(&format!("/drafts/{id}?notice=edited")).await).await;
    assert!(page.contains("Değişiklikler kaydedildi."));
    assert!(page.contains(EDITED_SUBJECT));
    assert!(page.contains("Bütçeyi cuma gününe kadar göndereceğim."));
}

#[tokio::test]
async fn deleting_removes_the_draft_from_gleaner_only() {
    let (app, id) = fixture().await;

    let response = app.app.post_form(&format!("/drafts/{id}/delete"), "").await;

    assert_status(&response, StatusCode::SEE_OTHER);
    assert_eq!(location(&response), "/today");
    assert!(app.drafts().get(id).expect("read").is_none());
    assert_status(
        &app.app.get(&format!("/drafts/{id}")).await,
        StatusCode::NOT_FOUND,
    );
    let again = app.app.post_form(&format!("/drafts/{id}/delete"), "").await;
    assert_status(&again, StatusCode::NOT_FOUND);
    assert_eq!(app.mailbox.connects(), 0);
}

#[tokio::test]
async fn no_route_sends_mail() {
    let (app, id) = fixture().await;

    for path in [
        format!("/drafts/{id}/send"),
        format!("/mail/{id}/send"),
        format!("/mail/{id}/reply"),
    ] {
        let response = app.app.post_form(&path, &edit_fields("Re: x", "y")).await;
        assert_status(&response, StatusCode::NOT_FOUND);
    }
    assert!(app.mailbox.appended().is_empty());
    assert_eq!(
        app.app.fake.calls_for(Task::MailDraft),
        1,
        "only the generation"
    );
}

#[tokio::test]
async fn the_length_limit_counts_line_breaks_as_the_one_character_they_are_stored_as() {
    let (app, id) = fixture().await;
    // 100 lines of 198 characters plus 100 line breaks: 19,900 characters stored, but 20,000 +
    // as submitted by a browser, which sends every line break as CRLF.
    let line = "x".repeat(198);
    let lines = vec![line.as_str(); 100];
    let typed = lines.join("\r\n");
    assert!(
        typed.chars().count() > 19_900 && typed.replace("\r\n", "\n").chars().count() <= 20_000
    );
    let long = format!("{typed}\r\n{}", "y".repeat(90));
    assert!(long.chars().count() > 20_000);
    assert!(long.replace("\r\n", "\n").chars().count() <= 20_000);

    let response = app
        .app
        .post_form(&format!("/drafts/{id}"), &edit_fields("Re: long", &long))
        .await;

    assert_status(&response, StatusCode::SEE_OTHER);
    let stored = app.draft(id);
    assert!(!stored.body.contains('\r'));
    assert!(stored.body.chars().count() <= 20_000);

    // Past the limit once normalized, it is still refused.
    let too_long = format!("{}\r\n{}", "x".repeat(19_990), "y".repeat(20));
    let refused = app
        .app
        .post_form(
            &format!("/drafts/{id}"),
            &edit_fields("Re: long", &too_long),
        )
        .await;
    assert_status(&refused, StatusCode::UNPROCESSABLE_ENTITY);
}
