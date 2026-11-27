//! Local web interface: the brief, today's mail with its reply drafts, the feed list, the mail
//! accounts and the settings, served on `127.0.0.1`.
//!
//! The server binds loopback only (see `cli::serve`). [`security::guard`] wraps every route:
//! Host header check against DNS rebinding, Origin check and a CSRF token on every POST, plus
//! the security headers. Pages are askama templates (escaped by default); feed text is plain
//! text in the database and is escaped again when rendered; mail is stored as plain text and
//! rendered escaped, so no mail markup, script or remote image ever reaches a page. Nothing on
//! these pages is acted on automatically: AI output (scores, summaries, reasons) is only
//! displayed; the only thing a reply draft can end up in is the mailbox's Drafts folder, and
//! nothing here sends mail.

pub mod accounts;
pub mod brief;
pub mod drafts;
pub mod feeds;
pub mod mail;
pub mod security;
pub mod settings;

use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::middleware;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use gleaner_core::config::FeedsConfig;
use gleaner_feeds::Store;
use gleaner_feeds::opml::MAX_OPML_BYTES;
use tokio::sync::Notify;

pub use mail::MailWeb;

/// The stylesheet.
const APP_CSS: &str = include_str!("../../static/app.css");

/// htmx 2.0.11, `dist/htmx.min.js` of the npm package `htmx.org@2.0.11`
/// (sha256 `d6fdc75f204e6bdefa99b69bf1e6d4ac69b8a364f77929f45c13476b4000f717`). Served from
/// this binary; no CDN is ever contacted.
const HTMX_JS: &str = include_str!("../../static/htmx.min.js");

/// Room for the multipart envelope around an OPML file.
const MULTIPART_OVERHEAD: usize = 64 * 1024;

/// Shared state of the handlers. Cheap to clone.
#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    feeds: FeedsConfig,
    port: u16,
    csrf: String,
    refresh: Option<Arc<Notify>>,
    mail: Option<MailWeb>,
}

impl AppState {
    /// State for a server on `127.0.0.1:port`. A fresh CSRF token is generated.
    pub fn new(store: Store, feeds: FeedsConfig, port: u16) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                feeds,
                port,
                csrf: security::generate_token(),
                refresh: None,
                mail: None,
            }),
        }
    }

    /// Gives the mail pages (today, accounts, preview and the brief's mail section) their
    /// data. Without it they behave as if no mail account existed.
    pub fn with_mail(self, mail: MailWeb) -> Self {
        let inner = &*self.inner;
        Self {
            inner: Arc::new(Inner {
                store: inner.store.clone(),
                feeds: inner.feeds.clone(),
                port: inner.port,
                csrf: inner.csrf.clone(),
                refresh: inner.refresh.clone(),
                mail: Some(mail),
            }),
        }
    }

    /// Wakes `notify` whenever the feed list changes, so new feeds are fetched without waiting
    /// for the next scheduled cycle.
    pub fn with_refresh(self, notify: Arc<Notify>) -> Self {
        let inner = &*self.inner;
        Self {
            inner: Arc::new(Inner {
                store: inner.store.clone(),
                feeds: inner.feeds.clone(),
                port: inner.port,
                csrf: inner.csrf.clone(),
                refresh: Some(notify),
                mail: inner.mail.clone(),
            }),
        }
    }

    pub fn store(&self) -> &Store {
        &self.inner.store
    }

    pub fn feeds_config(&self) -> &FeedsConfig {
        &self.inner.feeds
    }

    /// The mail side, when `gleaner serve` (or a test) wired it in.
    pub fn mail(&self) -> Option<&MailWeb> {
        self.inner.mail.as_ref()
    }

    pub fn port(&self) -> u16 {
        self.inner.port
    }

    /// The token every state-changing request must carry.
    pub fn csrf_token(&self) -> &str {
        &self.inner.csrf
    }

    fn request_refresh(&self) {
        if let Some(notify) = &self.inner.refresh {
            notify.notify_one();
        }
    }
}

/// Builds the application router.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(brief::page))
        .route("/items/{id}/feedback", post(brief::feedback))
        .route("/today", get(mail::today))
        .route("/mail/{id}", get(mail::preview))
        .route("/mail/{id}/draft", post(drafts::generate))
        .route("/drafts/{id}", get(drafts::page).post(drafts::update))
        .route("/drafts/{id}/save", post(drafts::save))
        .route("/drafts/{id}/delete", post(drafts::delete))
        .route("/accounts", get(accounts::page))
        .route("/accounts/{id}/test", post(accounts::test_connection))
        .route("/accounts/{id}/writeback", post(accounts::set_writeback))
        .route("/accounts/{id}/rules", post(accounts::save_rule))
        .route(
            "/accounts/{id}/rules/{rule_id}/delete",
            post(accounts::delete_rule),
        )
        .route("/feeds", get(feeds::page).post(feeds::add))
        .route(
            "/feeds/opml",
            post(feeds::import).layer(DefaultBodyLimit::max(MAX_OPML_BYTES + MULTIPART_OVERHEAD)),
        )
        .route("/feeds/{id}/delete", post(feeds::delete))
        .route("/settings", get(settings::page).post(settings::save))
        .route("/static/app.css", get(app_css))
        .route("/static/htmx.min.js", get(htmx_js))
        .fallback(not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security::guard,
        ))
        .with_state(state)
}

async fn app_css() -> Response {
    static_asset("text/css; charset=utf-8", APP_CSS)
}

async fn htmx_js() -> Response {
    static_asset("text/javascript; charset=utf-8", HTMX_JS)
}

fn static_asset(content_type: &'static str, body: &'static str) -> Response {
    (
        [
            (CONTENT_TYPE, content_type),
            (CACHE_CONTROL, "public, max-age=3600"),
        ],
        body,
    )
        .into_response()
}

async fn not_found() -> Response {
    error_page(
        StatusCode::NOT_FOUND,
        "Sayfa bulunamadı",
        "Aradığın sayfa yok.",
    )
}

/// A handler failure that is shown to the reader as a plain page.
#[derive(Debug)]
pub enum AppError {
    NotFound,
    /// Logged; the reader only sees a generic message.
    Internal(String),
}

impl AppError {
    fn internal(error: impl std::fmt::Display) -> Self {
        Self::Internal(error.to_string())
    }
}

impl From<gleaner_feeds::Error> for AppError {
    fn from(error: gleaner_feeds::Error) -> Self {
        match error {
            gleaner_feeds::Error::ItemNotFound(_) | gleaner_feeds::Error::FeedNotFound(_) => {
                Self::NotFound
            }
            other => Self::internal(other),
        }
    }
}

impl From<gleaner_mail::Error> for AppError {
    fn from(error: gleaner_mail::Error) -> Self {
        match error {
            gleaner_mail::Error::AccountNotFound(_) => Self::NotFound,
            other => Self::internal(other),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        match self {
            Self::NotFound => error_page(
                StatusCode::NOT_FOUND,
                "Bulunamadı",
                "İstenen kayıt artık yok.",
            ),
            Self::Internal(detail) => {
                tracing::error!("request failed: {detail}");
                error_page(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Bir şeyler ters gitti",
                    "İşlem tamamlanamadı. Ayrıntı Gleaner günlüğünde.",
                )
            }
        }
    }
}

/// A minimal, fully static error page (no reader-supplied text goes into it).
fn error_page(status: StatusCode, title: &'static str, message: &'static str) -> Response {
    let body = format!(
        "<!DOCTYPE html><html lang=\"tr\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <meta name=\"color-scheme\" content=\"light dark\">\
         <title>{title} · Gleaner</title><link rel=\"stylesheet\" href=\"/static/app.css\"></head>\
         <body><main class=\"wrap page\"><h1>{title}</h1><p>{message}</p>\
         <p><a href=\"/\">Brifinge dön</a></p></main></body></html>"
    );
    (status, Html(body)).into_response()
}

/// Renders a template into an HTML response.
fn render<T: Template>(template: &T) -> Result<Html<String>, AppError> {
    template.render().map(Html).map_err(AppError::internal)
}

/// Like [`render`] with an explicit status (validation errors).
fn render_with_status<T: Template>(status: StatusCode, template: &T) -> Result<Response, AppError> {
    Ok((status, render(template)?).into_response())
}

fn see_other(location: &str) -> Response {
    Redirect::to(location).into_response()
}

/// `YYYY-MM-DD` of an RFC 3339 timestamp.
fn date_part(timestamp: &str) -> String {
    timestamp.get(..10).unwrap_or(timestamp).to_owned()
}

/// `YYYY-MM-DD HH:MM UTC` of an RFC 3339 timestamp.
fn datetime_part(timestamp: &str) -> String {
    match timestamp.get(..16) {
        Some(prefix) => format!("{} UTC", prefix.replace('T', " ")),
        None => timestamp.to_owned(),
    }
}

/// The URL when it is safe to put in an `href`: only `http` and `https` links are offered.
fn safe_link(url: Option<&str>) -> Option<String> {
    let url = url?.trim();
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://")).then(|| url.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_http_links_are_offered() {
        assert_eq!(
            safe_link(Some("https://a.example/x")).as_deref(),
            Some("https://a.example/x")
        );
        assert!(safe_link(Some("HTTP://a.example")).is_some());
        assert!(safe_link(Some("javascript:alert(1)")).is_none());
        assert!(safe_link(Some("  javascript:alert(1)")).is_none());
        assert!(safe_link(Some("data:text/html,x")).is_none());
        assert!(safe_link(Some("")).is_none());
        assert!(safe_link(None).is_none());
    }

    #[test]
    fn timestamps_are_shortened() {
        assert_eq!(date_part("2026-11-24T08:00:00Z"), "2026-11-24");
        assert_eq!(
            datetime_part("2026-11-24T08:05:00Z"),
            "2026-11-24 08:05 UTC"
        );
        assert_eq!(date_part("x"), "x");
    }
}
