//! Shared helpers for the web integration tests.
#![allow(dead_code)]

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{CONTENT_TYPE, HOST, LOCATION};
use axum::http::{Request, Response, StatusCode};
use chrono::Utc;
use gleaner::web::{AppState, router};
use gleaner_core::Database;
use gleaner_core::config::FeedsConfig;
use gleaner_feeds::Store;
use gleaner_feeds::store::{FetchMeta, NewItem, ScoreUpdate};
use tower::ServiceExt;

pub const PORT: u16 = 7878;
pub const HOST_OK: &str = "127.0.0.1:7878";

/// A router over an in-memory database.
pub struct Harness {
    pub router: Router,
    pub state: AppState,
    pub store: Store,
}

impl Harness {
    pub fn new() -> Self {
        Self::with_config(FeedsConfig::default())
    }

    pub fn with_config(config: FeedsConfig) -> Self {
        let store = Store::new(Database::open_in_memory().expect("database"));
        let state = AppState::new(store.clone(), config, PORT);
        Self {
            router: router(state.clone()),
            state,
            store,
        }
    }

    pub fn token(&self) -> String {
        self.state.csrf_token().to_owned()
    }

    pub async fn send(&self, request: Request<Body>) -> Response<Body> {
        self.router
            .clone()
            .oneshot(request)
            .await
            .expect("response")
    }

    pub async fn get(&self, path: &str) -> Response<Body> {
        self.send(get_request(path)).await
    }

    /// A urlencoded POST that carries the CSRF token as a form field.
    pub async fn post_form(&self, path: &str, fields: &str) -> Response<Body> {
        let body = format!("{fields}&csrf_token={}", self.token());
        self.send(form_request(path, body)).await
    }

    /// Adds one feed with `items` `(title, url, summary, score)`, all scored and inside the
    /// brief window. Returns the item ids in the order given.
    pub fn seed(&self, items: &[(&str, Option<&str>, &str, u8)]) -> Vec<i64> {
        let now = Utc::now();
        let feed = self
            .store
            .add_feed("https://seed.example/feed.xml", Some("Seed Feed"))
            .expect("feed");
        let new_items: Vec<NewItem> = items
            .iter()
            .enumerate()
            .map(|(position, (title, url, _, _))| NewItem {
                guid: format!("guid-{position}"),
                url: url.map(str::to_owned),
                title: (*title).to_owned(),
                excerpt: String::new(),
                author: None,
                published_at: Some(now.to_rfc3339()),
            })
            .collect();
        self.store
            .record_fetch_ok(
                feed.id,
                &FetchMeta {
                    title: Some("Seed Feed".into()),
                    ..FetchMeta::default()
                },
                &new_items,
                now,
            )
            .expect("items");
        let pending = self
            .store
            .pending_items(3, now - chrono::Duration::days(30), 100)
            .expect("pending");
        let mut ids = Vec::new();
        let mut updates = Vec::new();
        for (title, _, summary, score) in items {
            let item = pending
                .iter()
                .find(|candidate| candidate.title == *title)
                .expect("seeded item");
            ids.push(item.id);
            updates.push(ScoreUpdate {
                item_id: item.id,
                score: *score,
                reason: format!("reason for {title}"),
                summary: (*summary).to_owned(),
            });
        }
        self.store.apply_scores(&updates, &[], now).expect("scores");
        ids
    }
}

pub fn get_request(path: &str) -> Request<Body> {
    Request::builder()
        .uri(path)
        .header(HOST, HOST_OK)
        .body(Body::empty())
        .expect("request")
}

pub fn form_request(path: &str, body: String) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(HOST, HOST_OK)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .expect("request")
}

pub async fn text(response: Response<Body>) -> String {
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body");
    String::from_utf8(bytes.to_vec()).expect("utf-8 body")
}

pub fn location(response: &Response<Body>) -> String {
    response
        .headers()
        .get(LOCATION)
        .expect("Location header")
        .to_str()
        .expect("ascii")
        .to_owned()
}

pub fn assert_status(response: &Response<Body>, expected: StatusCode) {
    assert_eq!(response.status(), expected);
}
