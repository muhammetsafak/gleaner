//! The feed list: subscribe by URL, import an OPML file, unsubscribe.
//!
//! Successful changes redirect back to the list with numeric counters in the query string
//! (never reader-supplied text), so the notice cannot be used to inject content. Validation
//! problems re-render the page with status 422.

use askama::Template;
use axum::Form;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use gleaner_feeds::fetch::display_url;
use gleaner_feeds::opml::{MAX_OPML_BYTES, parse_opml};
use gleaner_feeds::{Error as FeedsError, Feed};
use serde::Deserialize;

use super::{AppError, AppState, datetime_part, render, render_with_status, see_other};

/// How a notice above the list is styled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Success,
    Error,
}

#[derive(Debug, Clone)]
pub struct Notice {
    pub kind: NoticeKind,
    pub text: String,
}

impl Notice {
    fn success(text: impl Into<String>) -> Self {
        Self {
            kind: NoticeKind::Success,
            text: text.into(),
        }
    }

    fn error(text: impl Into<String>) -> Self {
        Self {
            kind: NoticeKind::Error,
            text: text.into(),
        }
    }
}

/// How the last fetch of a feed went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedStatus {
    Ok,
    Failing,
    Waiting,
}

#[derive(Debug, Clone)]
pub struct FeedView {
    pub id: i64,
    pub name: String,
    pub url: String,
    pub items: u32,
    pub status: FeedStatus,
    pub status_text: String,
}

impl FeedView {
    fn from_feed(feed: Feed) -> Self {
        let (status, status_text) = match (&feed.last_error, &feed.last_fetched_at) {
            (Some(error), _) => (
                FeedStatus::Failing,
                format!(
                    "Son çekim başarısız ({} kez üst üste): {error}",
                    feed.consecutive_failures.max(1)
                ),
            ),
            (None, Some(at)) => (FeedStatus::Ok, format!("Son çekim {}", datetime_part(at))),
            (None, None) => (FeedStatus::Waiting, "Henüz çekilmedi".to_owned()),
        };
        Self {
            id: feed.id,
            name: feed
                .title
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| "(başlıksız akış)".to_owned()),
            url: display_url(&feed.url),
            items: feed.item_count,
            status,
            status_text,
        }
    }
}

#[derive(Template)]
#[template(path = "feeds.html")]
struct FeedsPage {
    active: &'static str,
    csrf: String,
    feeds: Vec<FeedView>,
    notice: Option<Notice>,
    /// What the reader typed in the URL field, kept when the form is shown again.
    typed_url: String,
}

async fn build_page(
    state: &AppState,
    notice: Option<Notice>,
    typed_url: String,
) -> Result<FeedsPage, AppError> {
    let feeds = state.store().blocking(|store| store.list_feeds()).await?;
    Ok(FeedsPage {
        active: "feeds",
        csrf: state.csrf_token().to_owned(),
        feeds: feeds.into_iter().map(FeedView::from_feed).collect(),
        notice,
        typed_url,
    })
}

/// Counters the redirects carry back to the page.
#[derive(Debug, Default, Deserialize)]
pub struct NoticeQuery {
    added: Option<u32>,
    exists: Option<u32>,
    removed: Option<u32>,
    imported: Option<u32>,
    already: Option<u32>,
    skipped: Option<u32>,
}

impl NoticeQuery {
    fn into_notice(self) -> Option<Notice> {
        if let Some(imported) = self.imported {
            let mut text = format!("OPML içe aktarıldı: {imported} yeni akış eklendi");
            if let Some(already) = self.already.filter(|n| *n > 0) {
                text.push_str(&format!(", {already} akış zaten listedeydi"));
            }
            if let Some(skipped) = self.skipped.filter(|n| *n > 0) {
                text.push_str(&format!(
                    ", {skipped} kayıt atlandı (geçersiz ya da tekrarlı adres)"
                ));
            }
            text.push('.');
            return Some(Notice::success(text));
        }
        if self.added.is_some() {
            return Some(Notice::success(
                "Akış eklendi. İlk haberler birkaç dakika içinde brifinge düşer.",
            ));
        }
        if self.exists.is_some() {
            return Some(Notice::success("Bu akış zaten listede."));
        }
        if self.removed.is_some() {
            return Some(Notice::success("Akış kaldırıldı."));
        }
        None
    }
}

pub async fn page(
    State(state): State<AppState>,
    Query(query): Query<NoticeQuery>,
) -> Result<Response, AppError> {
    let page = build_page(&state, query.into_notice(), String::new()).await?;
    Ok(axum::response::IntoResponse::into_response(render(&page)?))
}

#[derive(Deserialize)]
pub struct AddForm {
    url: String,
}

pub async fn add(
    State(state): State<AppState>,
    Form(form): Form<AddForm>,
) -> Result<Response, AppError> {
    let url = form.url.trim().to_owned();
    let typed = url.clone();
    match state
        .store()
        .blocking(move |store| store.add_feed(&url, None))
        .await
    {
        Ok(outcome) if outcome.created => {
            state.request_refresh();
            Ok(see_other("/feeds?added=1"))
        }
        Ok(_) => Ok(see_other("/feeds?exists=1")),
        Err(FeedsError::InvalidUrl(reason)) => {
            let notice = Notice::error(invalid_url_message(&reason));
            let page = build_page(&state, Some(notice), typed).await?;
            render_with_status(StatusCode::UNPROCESSABLE_ENTITY, &page)
        }
        Err(other) => Err(other.into()),
    }
}

pub async fn import(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Result<Response, AppError> {
    let mut file: Option<Vec<u8>> = None;
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(_) => return opml_error(&state, "Yüklenen dosya okunamadı.").await,
        };
        if field.name() != Some("opml") {
            continue;
        }
        match field.bytes().await {
            Ok(bytes) => file = Some(bytes.to_vec()),
            Err(_) => return opml_error(&state, "Yüklenen dosya okunamadı.").await,
        }
    }

    let Some(bytes) = file.filter(|bytes| !bytes.is_empty()) else {
        return opml_error(&state, "Bir OPML dosyası seç.").await;
    };
    if bytes.len() > MAX_OPML_BYTES {
        return opml_error(
            &state,
            &format!(
                "Dosya {} MB'tan büyük olamaz.",
                MAX_OPML_BYTES / (1024 * 1024)
            ),
        )
        .await;
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return opml_error(&state, "Dosya UTF-8 metin olmalı.").await;
    };
    let parsed = match parse_opml(&text) {
        Ok(parsed) => parsed,
        Err(FeedsError::Opml(_)) => {
            return opml_error(&state, "Dosya geçerli bir OPML belgesi değil.").await;
        }
        Err(other) => return Err(other.into()),
    };

    let skipped = parsed.skipped;
    let report = state
        .store()
        .blocking(move |store| store.import_feeds(&parsed.feeds))
        .await?;
    if report.added > 0 {
        state.request_refresh();
    }
    Ok(see_other(&format!(
        "/feeds?imported={}&already={}&skipped={}",
        report.added, report.already_subscribed, skipped
    )))
}

/// The store's reasons are English; the page shows them in Turkish.
fn invalid_url_message(reason: &str) -> &'static str {
    if reason.contains("absolute") {
        "Bu geçerli bir adres değil; https://... biçiminde tam adres gir."
    } else if reason.contains("http") {
        "Yalnız http ve https adresleri eklenebilir."
    } else if reason.contains("host") {
        "Adreste alan adı yok."
    } else {
        "Bu adres akış olarak eklenemedi."
    }
}

async fn opml_error(state: &AppState, message: &str) -> Result<Response, AppError> {
    let page = build_page(state, Some(Notice::error(message)), String::new()).await?;
    render_with_status(StatusCode::UNPROCESSABLE_ENTITY, &page)
}

pub async fn delete(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    state
        .store()
        .blocking(move |store| store.remove_feed(id))
        .await?;
    Ok(see_other("/feeds?removed=1"))
}
