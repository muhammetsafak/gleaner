//! The brief page: items, empty states, escaping and 👍/👎.

mod web_common;

use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, HOST};
use axum::http::{Request, StatusCode};
use gleaner_feeds::Rating;
use web_common::{Harness, location, text};

fn rating_of(app: &Harness, id: i64) -> Option<Rating> {
    app.store
        .brief_items(0, 100, chrono::DateTime::UNIX_EPOCH)
        .unwrap()
        .into_iter()
        .find(|item| item.id == id)
        .unwrap()
        .rating
}

fn htmx_post(app: &Harness, path: &str, fields: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(HOST, "127.0.0.1:7878")
        .header("hx-request", "true")
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("{fields}&csrf_token={}", app.token())))
        .unwrap()
}

#[tokio::test]
async fn items_above_the_threshold_are_listed_best_first_with_summary_reason_and_link() {
    let app = Harness::new();
    app.seed(&[
        (
            "Medium story",
            Some("https://a.example/m"),
            "Medium summary",
            75,
        ),
        ("Top story", Some("https://a.example/t"), "Top summary", 95),
        (
            "Minor story",
            Some("https://a.example/n"),
            "Minor summary",
            20,
        ),
    ]);
    let page = text(app.get("/").await).await;

    assert!(
        page.contains("Top story") && page.contains("Medium story"),
        "{page}"
    );
    assert!(
        !page.contains("Minor story"),
        "below the threshold stays out"
    );
    assert!(
        page.find("Top story") < page.find("Medium story"),
        "best first"
    );
    assert!(page.contains("Top summary"));
    assert!(page.contains("Neden önemli:") && page.contains("reason for Top story"));
    assert!(page.contains(r#"href="https://a.example/t""#));
    assert!(page.contains(r#"rel="noopener noreferrer""#));
    assert!(page.contains("Seed Feed"));
    assert!(
        page.contains(r#"id="mail""#),
        "the mail section placeholder exists"
    );
    assert!(!page.contains("Bugün önemli bir şey yok"));
}

#[tokio::test]
async fn nothing_above_the_threshold_renders_the_empty_state() {
    let app = Harness::new();
    app.seed(&[
        ("Celebrity news", None, "Gossip", 12),
        ("Weather", None, "Rain", 40),
    ]);
    let page = text(app.get("/").await).await;

    assert!(page.contains("Bugün önemli bir şey yok."), "{page}");
    assert!(
        page.contains("Son 7 günde 70 puan eşiğini geçen haber yok"),
        "{page}"
    );
    assert!(!page.contains("Celebrity news"));
    assert!(!page.contains(r#"class="items""#));
}

#[tokio::test]
async fn the_threshold_comes_from_the_config() {
    let config = gleaner_core::config::FeedsConfig {
        score_threshold: 30,
        ..Default::default()
    };
    let app = Harness::with_config(config);
    app.seed(&[("Weather", None, "Rain", 40)]);
    let page = text(app.get("/").await).await;
    assert!(page.contains("Weather"), "{page}");
}

#[tokio::test]
async fn the_empty_state_explains_each_situation() {
    let app = Harness::new();
    let none = text(app.get("/").await).await;
    assert!(none.contains("Henüz takip ettiğin bir akış yok"), "{none}");
    assert!(none.contains(r#"href="/feeds""#));

    app.store
        .add_feed("https://seed.example/feed.xml", None)
        .unwrap();
    let no_items = text(app.get("/").await).await;
    assert!(no_items.contains("Henüz haber gelmedi"), "{no_items}");
}

#[tokio::test]
async fn unscored_items_are_reported_as_waiting() {
    let app = Harness::new();
    let now = chrono::Utc::now();
    let feed = app
        .store
        .add_feed("https://seed.example/feed.xml", None)
        .unwrap();
    app.store
        .record_fetch_ok(
            feed.id,
            &gleaner_feeds::store::FetchMeta::default(),
            &[gleaner_feeds::NewItem {
                guid: "g".into(),
                url: None,
                title: "Fresh".into(),
                excerpt: String::new(),
                author: None,
                published_at: Some(now.to_rfc3339()),
            }],
            now,
        )
        .unwrap();
    let page = text(app.get("/").await).await;
    assert!(page.contains("Haberler puanlanmayı bekliyor"), "{page}");
    assert!(page.contains("feed_score"));
}

#[tokio::test]
async fn feed_text_is_escaped() {
    let app = Harness::new();
    app.seed(&[(
        "<script>alert('title')</script>",
        Some("javascript:alert('link')"),
        "<img src=x onerror=alert('summary')>",
        90,
    )]);
    let page = text(app.get("/").await).await;

    assert!(!page.contains("<script>alert"), "{page}");
    assert!(page.contains("&#60;script&#62;alert"), "{page}");
    assert!(!page.contains("<img src=x"), "{page}");
    assert!(page.contains("&#60;img src=x"), "{page}");
    assert!(
        !page.contains("javascript:"),
        "unsafe link scheme is not offered: {page}"
    );
}

#[tokio::test]
async fn a_thumbs_up_is_stored_in_the_database() {
    let app = Harness::new();
    let ids = app.seed(&[("Story", None, "s", 90)]);

    let response = app
        .post_form(&format!("/items/{}/feedback", ids[0]), "rating=up")
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response), format!("/#item-{}", ids[0]));
    assert_eq!(rating_of(&app, ids[0]), Some(Rating::Up));

    let page = text(app.get("/").await).await;
    assert!(
        page.contains(r#"aria-pressed="true""#),
        "the page shows the stored rating"
    );
    assert!(page.contains("value=\"clear\""));
}

#[tokio::test]
async fn an_htmx_rating_answers_with_the_updated_buttons() {
    let app = Harness::new();
    let ids = app.seed(&[("Story", None, "s", 90)]);
    let path = format!("/items/{}/feedback", ids[0]);

    let down = app.send(htmx_post(&app, &path, "rating=down")).await;
    assert_eq!(down.status(), StatusCode::OK);
    let fragment = text(down).await;
    assert_eq!(rating_of(&app, ids[0]), Some(Rating::Down));
    assert!(
        fragment.starts_with("<form"),
        "only the buttons come back: {fragment}"
    );
    assert!(!fragment.contains("<html"), "{fragment}");
    assert!(
        fragment.contains(&format!(r#"id="fb-{}-down""#, ids[0])),
        "{fragment}"
    );
    let pressed = fragment.matches(r#"aria-pressed="true""#).count();
    assert_eq!(pressed, 1, "{fragment}");

    // Pressing the active button again withdraws the rating.
    let cleared = app.send(htmx_post(&app, &path, "rating=clear")).await;
    assert_eq!(cleared.status(), StatusCode::OK);
    let fragment = text(cleared).await;
    assert_eq!(rating_of(&app, ids[0]), None);
    assert!(!fragment.contains(r#"aria-pressed="true""#), "{fragment}");

    // Switching from up to down replaces the rating.
    app.send(htmx_post(&app, &path, "rating=up")).await;
    app.send(htmx_post(&app, &path, "rating=down")).await;
    assert_eq!(rating_of(&app, ids[0]), Some(Rating::Down));
}

#[tokio::test]
async fn rating_a_missing_item_or_with_a_bad_value_fails_cleanly() {
    let app = Harness::new();
    let ids = app.seed(&[("Story", None, "s", 90)]);

    let missing = app.post_form("/items/9999/feedback", "rating=up").await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    let bad = app
        .post_form(&format!("/items/{}/feedback", ids[0]), "rating=sideways")
        .await;
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    assert_eq!(rating_of(&app, ids[0]), None);
}

#[tokio::test]
async fn unknown_pages_answer_404() {
    let app = Harness::new();
    let response = app.get("/nope").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(text(response).await.contains("Sayfa bulunamadı"));
}
