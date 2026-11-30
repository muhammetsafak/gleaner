//! Settings: the interest profile text and the latest 👍/👎 feedback.

use askama::Template;
use axum::Form;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use gleaner_feeds::Error as FeedsError;
use gleaner_feeds::profile::MAX_PROFILE_CHARS;
use serde::Deserialize;

use super::{AppError, AppState, render, render_with_status, see_other};

/// How many liked and disliked headlines are listed.
const FEEDBACK_LIST_LIMIT: u32 = 10;

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsPage {
    active: &'static str,
    csrf: String,
    profile: String,
    max_profile_chars: usize,
    saved: bool,
    error: Option<String>,
    liked: Vec<String>,
    disliked: Vec<String>,
    refresh_interval_minutes: u32,
    score_threshold: u8,
    max_brief_items: u32,
}

#[derive(Debug, Default, Deserialize)]
pub struct SavedQuery {
    saved: Option<u32>,
}

async fn build_page(
    state: &AppState,
    profile: Option<String>,
    saved: bool,
    error: Option<String>,
) -> Result<SettingsPage, AppError> {
    let (stored_profile, examples) = state
        .store()
        .blocking(|store| {
            Ok((
                store.interest_profile()?,
                store.feedback_examples(FEEDBACK_LIST_LIMIT)?,
            ))
        })
        .await?;
    let config = state.feeds_config();
    Ok(SettingsPage {
        active: "settings",
        csrf: state.csrf_token().to_owned(),
        // On a failed save the text the reader typed stays in the box.
        profile: profile.or(stored_profile).unwrap_or_default(),
        max_profile_chars: MAX_PROFILE_CHARS,
        saved,
        error,
        liked: examples.liked,
        disliked: examples.disliked,
        refresh_interval_minutes: config.refresh_interval_minutes,
        score_threshold: config.score_threshold,
        max_brief_items: config.max_brief_items,
    })
}

pub async fn page(
    State(state): State<AppState>,
    Query(query): Query<SavedQuery>,
) -> Result<Response, AppError> {
    let page = build_page(&state, None, query.saved.is_some(), None).await?;
    Ok(render(&page)?.into_response())
}

#[derive(Deserialize)]
pub struct ProfileForm {
    profile: String,
}

pub async fn save(
    State(state): State<AppState>,
    Form(form): Form<ProfileForm>,
) -> Result<Response, AppError> {
    let text = form.profile.clone();
    match state
        .store()
        .blocking(move |store| store.set_interest_profile(&text))
        .await
    {
        Ok(()) => Ok(see_other("/settings?saved=1")),
        Err(FeedsError::InvalidInput(_)) => {
            let message = format!("İlgi profili en fazla {MAX_PROFILE_CHARS} karakter olabilir.");
            let page = build_page(&state, Some(form.profile), false, Some(message)).await?;
            render_with_status(StatusCode::UNPROCESSABLE_ENTITY, &page)
        }
        Err(other) => Err(other.into()),
    }
}
