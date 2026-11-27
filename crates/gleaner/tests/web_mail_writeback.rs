//! The label write-back switch on the accounts page: off by default, a CSRF-protected POST sets
//! the state, the page shows it.

mod web_common;
mod web_mail_common;

use axum::http::StatusCode;
use gleaner_mail::WritebackStore;
use web_common::{assert_status, location, text};
use web_mail_common::MailHarness;

fn enabled(app: &MailHarness, account_id: i64) -> bool {
    WritebackStore::new(&app.mail)
        .is_enabled(account_id)
        .expect("read switch")
}

#[tokio::test]
async fn write_back_is_off_by_default_and_the_page_says_so() {
    let app = MailHarness::new();
    let account = app.add_account("work");

    let page = text(app.get("/accounts").await).await;

    assert!(!enabled(&app, account.id));
    assert!(page.contains("Etiket geri yazma"), "{page}");
    assert!(page.contains("Kapalı"));
    assert!(page.contains("Geri yazmayı aç"));
    assert!(!page.contains("Geri yazmayı kapat"));
    assert!(page.contains(&format!(r#"action="/accounts/{}/writeback""#, account.id)));
    assert!(page.contains(r#"name="enabled" value="1""#));
}

#[tokio::test]
async fn turning_it_on_and_off_is_a_csrf_post_and_shows_in_the_page() {
    let app = MailHarness::new();
    let account = app.add_account("work");
    let path = format!("/accounts/{}/writeback", account.id);

    let on = app.post_form(&path, "enabled=1").await;
    assert_status(&on, StatusCode::SEE_OTHER);
    assert_eq!(
        location(&on),
        format!("/accounts?notice=writeback_on#account-{}", account.id)
    );
    assert!(enabled(&app, account.id));

    let page = text(app.get("/accounts?notice=writeback_on").await).await;
    assert!(page.contains("Etiket geri yazma açıldı"), "{page}");
    assert!(page.contains("Açık"));
    assert!(page.contains("Geri yazmayı kapat"));
    assert!(page.contains(r#"name="enabled" value="0""#));

    // Submitting the same target again keeps it on.
    assert_status(
        &app.post_form(&path, "enabled=1").await,
        StatusCode::SEE_OTHER,
    );
    assert!(enabled(&app, account.id));

    let off = app.post_form(&path, "enabled=0").await;
    assert_status(&off, StatusCode::SEE_OTHER);
    assert_eq!(
        location(&off),
        format!("/accounts?notice=writeback_off#account-{}", account.id)
    );
    assert!(!enabled(&app, account.id));
    let page = text(app.get("/accounts?notice=writeback_off").await).await;
    assert!(page.contains("Etiket geri yazma kapatıldı"), "{page}");
}

#[tokio::test]
async fn the_switch_needs_the_csrf_token() {
    let app = MailHarness::new();
    let account = app.add_account("work");

    let response = app
        .post_form_without_token(&format!("/accounts/{}/writeback", account.id), "enabled=1")
        .await;

    assert_status(&response, StatusCode::FORBIDDEN);
    assert!(!enabled(&app, account.id));
}

#[tokio::test]
async fn the_switch_is_per_account() {
    let app = MailHarness::new();
    let work = app.add_account("work");
    let home = app.add_account("home");

    app.post_form(&format!("/accounts/{}/writeback", work.id), "enabled=1")
        .await;

    assert!(enabled(&app, work.id));
    assert!(!enabled(&app, home.id));
}

#[tokio::test]
async fn an_unknown_account_or_a_bad_value_changes_nothing() {
    let app = MailHarness::new();
    let account = app.add_account("work");

    let missing = app.post_form("/accounts/9999/writeback", "enabled=1").await;
    assert_status(&missing, StatusCode::NOT_FOUND);

    let bad = app
        .post_form(
            &format!("/accounts/{}/writeback", account.id),
            "enabled=yes",
        )
        .await;
    assert_status(&bad, StatusCode::BAD_REQUEST);
    assert!(!enabled(&app, account.id));
}
