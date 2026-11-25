//! The feed list page and the settings page.

mod web_common;

use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, HOST};
use axum::http::{Request, StatusCode};
use web_common::{Harness, location, text};

const SAMPLE_OPML: &str = include_str!("../../gleaner-feeds/tests/fixtures/sample.opml");
const BOUNDARY: &str = "----gleaner-test-boundary";

/// A multipart upload with the CSRF token in the query string, like the page's form.
fn upload(app: &Harness, field: &str, filename: &str, content: &[u8]) -> Request<Body> {
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{field}\"; \
             filename=\"{filename}\"\r\nContent-Type: text/x-opml\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(content);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    Request::builder()
        .method("POST")
        .uri(format!("/feeds/opml?csrf_token={}", app.token()))
        .header(HOST, "127.0.0.1:7878")
        .header(
            CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn an_empty_list_says_so_and_offers_both_ways_to_add() {
    let app = Harness::new();
    let page = text(app.get("/feeds").await).await;
    assert!(page.contains("Henüz akış yok"), "{page}");
    assert!(page.contains(r#"name="url""#) && page.contains(r#"name="opml""#));
    assert!(page.contains(r#"<label for="feed-url">"#));
}

#[tokio::test]
async fn adding_a_feed_lists_it_and_is_idempotent() {
    let app = Harness::new();
    let added = app
        .post_form("/feeds", "url=https%3A%2F%2Fnews.example%2Frss.xml")
        .await;
    assert_eq!(added.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&added), "/feeds?added=1");

    let page = text(app.get("/feeds?added=1").await).await;
    assert!(page.contains("Akış eklendi"), "{page}");
    assert!(page.contains("https://news.example/rss.xml"), "{page}");
    assert!(page.contains("Henüz çekilmedi"));

    let again = app
        .post_form("/feeds", "url=https%3A%2F%2Fnews.example%2Frss.xml")
        .await;
    assert_eq!(location(&again), "/feeds?exists=1");
    assert_eq!(app.store.list_feeds().unwrap().len(), 1);
}

#[tokio::test]
async fn a_bad_address_is_explained_and_kept_in_the_field() {
    let app = Harness::new();
    for (typed, expected) in [
        ("not+a+url", "geçerli bir adres değil"),
        ("ftp%3A%2F%2Fexample.com%2Ffeed", "http ve https"),
    ] {
        let response = app.post_form("/feeds", &format!("url={typed}")).await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let page = text(response).await;
        assert!(page.contains(expected), "{page}");
        assert!(page.contains(r#"role="alert""#));
    }
    assert!(app.store.list_feeds().unwrap().is_empty());
}

#[tokio::test]
async fn feed_credentials_are_not_shown() {
    let app = Harness::new();
    app.store
        .add_feed("https://user:secret@news.example/rss.xml?token=abc", None)
        .unwrap();
    let page = text(app.get("/feeds").await).await;
    assert!(page.contains("news.example/rss.xml"), "{page}");
    assert!(
        !page.contains("secret") && !page.contains("token=abc"),
        "{page}"
    );
}

#[tokio::test]
async fn feed_titles_and_errors_are_escaped() {
    let app = Harness::new();
    let feed = app
        .store
        .add_feed(
            "https://news.example/rss.xml",
            Some("<script>alert(1)</script>"),
        )
        .unwrap();
    app.store
        .record_fetch_error(feed.id, "<b>boom</b>", chrono::Utc::now())
        .unwrap();
    let page = text(app.get("/feeds").await).await;
    assert!(!page.contains("<script>alert"), "{page}");
    assert!(!page.contains("<b>boom"), "{page}");
    assert!(page.contains("status-bad"));
}

#[tokio::test]
async fn removing_a_feed_deletes_it() {
    let app = Harness::new();
    let feed = app
        .store
        .add_feed("https://news.example/rss.xml", None)
        .unwrap();

    let response = app
        .post_form(&format!("/feeds/{}/delete", feed.id), "")
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response), "/feeds?removed=1");
    assert!(app.store.list_feeds().unwrap().is_empty());
    assert!(
        text(app.get("/feeds?removed=1").await)
            .await
            .contains("Akış kaldırıldı")
    );

    let missing = app.post_form("/feeds/999/delete", "").await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_opml_upload_subscribes_to_its_feeds() {
    let app = Harness::new();
    let response = app
        .send(upload(&app, "opml", "feeds.opml", SAMPLE_OPML.as_bytes()))
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response), "/feeds?imported=3&already=0&skipped=0");
    assert_eq!(app.store.list_feeds().unwrap().len(), 3);

    let page = text(app.get(&location(&response)).await).await;
    assert!(page.contains("3 yeni akış eklendi"), "{page}");
    assert!(page.contains("Tech Weekly"));

    // Uploading it again changes nothing.
    let again = app
        .send(upload(&app, "opml", "feeds.opml", SAMPLE_OPML.as_bytes()))
        .await;
    assert_eq!(location(&again), "/feeds?imported=0&already=3&skipped=0");
    assert_eq!(app.store.list_feeds().unwrap().len(), 3);
}

#[tokio::test]
async fn a_broken_or_missing_opml_is_reported_and_imports_nothing() {
    let app = Harness::new();
    for request in [
        upload(&app, "opml", "x.opml", b"this is not xml"),
        upload(&app, "opml", "x.opml", &[0xff, 0xfe, 0x00]),
        upload(&app, "opml", "x.opml", b""),
        upload(&app, "other", "x.opml", SAMPLE_OPML.as_bytes()),
    ] {
        let response = app.send(request).await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(text(response).await.contains(r#"role="alert""#));
    }
    assert!(app.store.list_feeds().unwrap().is_empty());
}

#[tokio::test]
async fn an_opml_upload_without_the_token_is_refused() {
    let app = Harness::new();
    let mut request = upload(&app, "opml", "feeds.opml", SAMPLE_OPML.as_bytes());
    *request.uri_mut() = "/feeds/opml".parse().unwrap();
    assert_eq!(app.send(request).await.status(), StatusCode::FORBIDDEN);
    assert!(app.store.list_feeds().unwrap().is_empty());
}

#[tokio::test]
async fn the_profile_is_saved_and_shown_again() {
    let app = Harness::new();
    let empty = text(app.get("/settings").await).await;
    assert!(empty.contains(r#"<label for="profile">"#), "{empty}");

    let saved = app
        .post_form("/settings", "profile=Rust+and+databases%0Anot+sports")
        .await;
    assert_eq!(saved.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&saved), "/settings?saved=1");
    assert_eq!(
        app.store.interest_profile().unwrap().as_deref(),
        Some("Rust and databases\nnot sports")
    );

    let page = text(app.get("/settings?saved=1").await).await;
    assert!(page.contains("İlgi profili kaydedildi"), "{page}");
    assert!(page.contains("Rust and databases\nnot sports"), "{page}");
}

#[tokio::test]
async fn a_profile_that_is_too_long_is_refused_and_the_text_is_kept() {
    let app = Harness::new();
    app.store.set_interest_profile("old profile").unwrap();
    let long = "a".repeat(4001);
    let response = app.post_form("/settings", &format!("profile={long}")).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let page = text(response).await;
    assert!(page.contains("en fazla 4000 karakter"), "{page}");
    assert!(page.contains(&long), "the reader's text is not lost");
    assert_eq!(
        app.store.interest_profile().unwrap().as_deref(),
        Some("old profile")
    );
}

#[tokio::test]
async fn the_profile_text_is_escaped() {
    let app = Harness::new();
    app.store
        .set_interest_profile("</textarea><script>alert(1)</script>")
        .unwrap();
    let page = text(app.get("/settings").await).await;
    assert!(!page.contains("<script>alert"), "{page}");
    assert!(!page.contains("</textarea><script"), "{page}");
}

#[tokio::test]
async fn recent_feedback_and_the_config_are_listed() {
    let app = Harness::new();
    let ids = app.seed(&[
        ("Liked story", None, "s", 90),
        ("Disliked story", None, "s", 80),
    ]);
    app.post_form(&format!("/items/{}/feedback", ids[0]), "rating=up")
        .await;
    app.post_form(&format!("/items/{}/feedback", ids[1]), "rating=down")
        .await;

    let page = text(app.get("/settings").await).await;
    let liked = page.find("Faydalı bulduklarım").unwrap();
    let disliked = page.find("Alakasız bulduklarım").unwrap();
    let liked_story = page.find("Liked story").unwrap();
    let disliked_story = page.find("Disliked story").unwrap();
    assert!(liked < liked_story && liked_story < disliked, "{page}");
    assert!(disliked < disliked_story, "{page}");
    assert!(
        page.contains("60 dakika") && page.contains("70 / 100"),
        "{page}"
    );
}

#[tokio::test]
async fn an_oversized_form_gets_a_turkish_413_page_and_the_box_has_a_limit() {
    let app = Harness::new();
    let huge = "a".repeat(70_000);
    let response = app.post_form("/settings", &format!("profile={huge}")).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let page = text(response).await;
    assert!(page.contains("Gönderilen veri çok büyük"), "{page}");
    assert!(!page.contains("Request body"), "{page}");

    let settings = text(app.get("/settings").await).await;
    assert!(settings.contains(r#"maxlength="4000""#), "{settings}");
}
