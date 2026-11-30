//! The brief page: important RSS items with summary, reason, source link and 👍/👎, and the
//! day's mail summary (see [`super::mail`]).

use askama::Template;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{Datelike, Duration, Local, Utc};
use gleaner_feeds::store::BRIEF_WINDOW_DAYS;
use gleaner_feeds::{BriefItem, Rating};
use serde::Deserialize;

use super::mail::{self, MailSection, MailStatus, WINDOW_HOURS};
use super::{AppError, AppState, date_part, render, safe_link, see_other};

/// Why the brief has nothing to show, and what the reader can do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmptyState {
    /// No feed is subscribed yet.
    NoFeeds,
    /// Feeds exist but no item has been fetched.
    NoItems,
    /// Items exist but none is scored yet.
    WaitingForScores,
    /// Items were scored and none inside the brief window reached the threshold. The counters
    /// of `Store::counts` are lifetime totals, so no number is shown for this state.
    NothingImportant,
}

/// The state of the two rating buttons of one item.
#[derive(Debug, Clone)]
pub struct FeedbackView {
    pub id: i64,
    pub up: bool,
    pub down: bool,
}

/// One item of the brief, ready to render.
#[derive(Debug, Clone)]
pub struct ItemView {
    pub id: i64,
    pub title: String,
    pub link: Option<String>,
    pub source: String,
    pub date: String,
    pub score: u8,
    pub summary: String,
    pub reason: String,
    pub up: bool,
    pub down: bool,
}

impl ItemView {
    fn from_item(item: BriefItem) -> Self {
        Self {
            id: item.id,
            title: item.title,
            link: safe_link(item.url.as_deref()),
            source: item.feed_title.unwrap_or_default(),
            date: item
                .published_at
                .as_deref()
                .map(date_part)
                .unwrap_or_default(),
            score: item.score,
            summary: item.summary,
            reason: item.reason,
            up: item.rating == Some(Rating::Up),
            down: item.rating == Some(Rating::Down),
        }
    }
}

#[derive(Template)]
#[template(path = "brief.html")]
struct BriefPage {
    active: &'static str,
    csrf: String,
    today: String,
    items: Vec<ItemView>,
    empty: Option<EmptyState>,
    threshold: u8,
    window_days: i64,
    mail: MailSection,
    window_hours: i64,
}

#[derive(Template)]
#[template(path = "feedback.html")]
struct FeedbackFragment {
    csrf: String,
    item: FeedbackView,
}

const MONTHS: [&str; 12] = [
    "Ocak", "Şubat", "Mart", "Nisan", "Mayıs", "Haziran", "Temmuz", "Ağustos", "Eylül", "Ekim",
    "Kasım", "Aralık",
];
const WEEKDAYS: [&str; 7] = [
    "Pazartesi",
    "Salı",
    "Çarşamba",
    "Perşembe",
    "Cuma",
    "Cumartesi",
    "Pazar",
];

/// `25 Kasım 2026, Çarşamba`.
fn long_date(date: chrono::NaiveDate) -> String {
    format!(
        "{} {} {}, {}",
        date.day(),
        MONTHS[date.month0() as usize],
        date.year(),
        WEEKDAYS[date.weekday().num_days_from_monday() as usize]
    )
}

pub async fn page(State(state): State<AppState>) -> Result<Response, AppError> {
    let threshold = state.feeds_config().score_threshold;
    let limit = state.feeds_config().max_brief_items;
    let since = Utc::now() - Duration::days(BRIEF_WINDOW_DAYS);
    let (items, counts) = state
        .store()
        .blocking(move |store| Ok((store.brief_items(threshold, limit, since)?, store.counts()?)))
        .await?;

    let empty = if !items.is_empty() {
        None
    } else if counts.feeds == 0 {
        Some(EmptyState::NoFeeds)
    } else if counts.items == 0 {
        Some(EmptyState::NoItems)
    } else if counts.scored == 0 {
        Some(EmptyState::WaitingForScores)
    } else {
        Some(EmptyState::NothingImportant)
    };

    let page = BriefPage {
        active: "brief",
        csrf: state.csrf_token().to_owned(),
        today: long_date(Local::now().date_naive()),
        items: items.into_iter().map(ItemView::from_item).collect(),
        empty,
        threshold,
        window_days: BRIEF_WINDOW_DAYS,
        mail: mail::section(&state).await,
        window_hours: WINDOW_HOURS,
    };
    Ok(render(&page)?.into_response())
}

#[derive(Deserialize)]
pub struct FeedbackForm {
    /// `up`, `down`, or `clear` to withdraw the current rating.
    rating: String,
}

pub async fn feedback(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(form): Form<FeedbackForm>,
) -> Result<Response, AppError> {
    let rating = match form.rating.as_str() {
        "up" => Some(Rating::Up),
        "down" => Some(Rating::Down),
        "clear" => None,
        _ => return Ok((StatusCode::BAD_REQUEST, "Unknown rating").into_response()),
    };
    state
        .store()
        .blocking(move |store| match rating {
            Some(rating) => store.set_feedback(id, rating),
            None => store.clear_feedback(id),
        })
        .await?;

    if headers.contains_key("hx-request") {
        let fragment = FeedbackFragment {
            csrf: state.csrf_token().to_owned(),
            item: FeedbackView {
                id,
                up: rating == Some(Rating::Up),
                down: rating == Some(Rating::Down),
            },
        };
        Ok(render(&fragment)?.into_response())
    } else {
        Ok(see_other(&format!("/#item-{id}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_date_is_turkish() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 11, 25).unwrap();
        assert_eq!(long_date(date), "25 Kasım 2026, Çarşamba");
        let date = chrono::NaiveDate::from_ymd_opt(2026, 3, 7).unwrap();
        assert_eq!(long_date(date), "7 Mart 2026, Cumartesi");
    }
}
