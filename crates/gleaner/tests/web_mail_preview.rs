//! The mail preview: mail HTML never reaches the page as markup, remote images are not
//! loaded, and nothing from the mail can run.

mod web_common;
mod web_mail_common;

use axum::http::StatusCode;
use web_common::{assert_status, text};
use web_mail_common::MailHarness;

const HTML_MAIL: &str = "From: Mallory <mallory@example.org>\r\n\
To: me@example.com\r\n\
Subject: Your invoice\r\n\
Date: Fri, 27 Nov 2026 09:00:00 +0000\r\n\
Message-ID: <inv-1@example.org>\r\n\
MIME-Version: 1.0\r\n\
Content-Type: text/html; charset=utf-8\r\n\
\r\n\
<html><body><script>alert('xss-in-script')</script>\
<p>Please pay <b>now</b>.</p>\
<img src=\"https://tracker.example.net/pixel.gif?id=42\" width=\"1\" height=\"1\">\
<a href=\"javascript:alert(2)\">click</a>\
<div onclick=\"alert(3)\" style=\"background:url(https://tracker.example.net/bg.png)\">box</div>\
</body></html>";

#[tokio::test]
async fn script_and_remote_images_of_a_html_mail_are_gone() {
    let mut app = MailHarness::new();
    let account = app.add_account("work");
    app.allow_all(&account, &["fake"]);
    let message = app.add_raw(&account, HTML_MAIL);
    assert!(!message.ai_blocked);

    let response = app.get(&format!("/mail/{}", message.id)).await;
    assert_status(&response, StatusCode::OK);
    let page = text(response).await;

    assert!(
        page.contains("Please pay") && page.contains("now"),
        "{page}"
    );
    assert!(!page.contains("<script>alert"), "{page}");
    assert!(!page.contains("xss-in-script"), "script content is dropped");
    assert!(
        !page.contains("tracker.example.net"),
        "no remote image or url"
    );
    assert!(!page.contains("onclick") && !page.contains("javascript:"));
    // The only markup on the page is the page's own: no <img> at all, no mail-made link.
    assert!(!page.contains("<img"), "{page}");
    assert!(!page.contains("alert(3)"));
    assert!(
        page.contains("hiçbir şey yüklenmez"),
        "the page says nothing is loaded"
    );
}

#[tokio::test]
async fn markup_typed_in_a_plain_text_mail_is_shown_as_text() {
    let mut app = MailHarness::new();
    let account = app.add_account("work");
    app.allow_all(&account, &["fake"]);
    let message = app.add_message(
        &account,
        "dev@example.org",
        "About <script> tags",
        "Use <script>alert(1)</script> and <img src=\"https://tracker.example.net/x.gif\"> carefully",
        5,
    );

    let page = text(app.get(&format!("/mail/{}", message.id)).await).await;
    assert!(!page.contains("<script>alert(1)"), "{page}");
    assert!(!page.contains("<img src=\"https://tracker"), "{page}");
    assert!(
        page.contains("&lt;script&gt;alert(1)&lt;/script&gt;")
            || page.contains("&#60;script&#62;alert(1)")
    );
}

#[tokio::test]
async fn the_preview_shows_the_headers_and_the_triage_result() {
    let mut app = MailHarness::new();
    let account = app.add_account("work");
    app.allow_all(&account, &["fake"]);
    let message = app.add_message(
        &account,
        "boss@example.org",
        "Launch plan",
        "Plain body line",
        5,
    );
    app.triage_full(
        &message,
        "today",
        "The launch moved up.",
        "The boss asked directly.",
        Some("Reply with the schedule"),
        Some("2026-12-01"),
    );

    let page = text(app.get(&format!("/mail/{}", message.id)).await).await;
    assert!(page.contains("Launch plan") && page.contains("boss@example.org"));
    assert!(page.contains("Plain body line"));
    assert!(page.contains("work · INBOX"));
    assert!(page.contains("The launch moved up.") && page.contains("The boss asked directly."));
    assert!(page.contains("Reply with the schedule") && page.contains("2026-12-01"));
    assert!(page.contains("hiçbir işlem tetiklemez"));
}

#[tokio::test]
async fn a_missing_mail_is_a_404() {
    let app = MailHarness::new();
    assert_status(&app.get("/mail/9999").await, StatusCode::NOT_FOUND);
    assert_status(
        &app.get("/mail/not-a-number").await,
        StatusCode::BAD_REQUEST,
    );
}
