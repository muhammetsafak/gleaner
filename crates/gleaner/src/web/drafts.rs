//! Reply drafts: generate one for a mail, read and edit it, put it into the account's Drafts
//! folder.
//!
//! **Nothing on these pages sends mail**, and there is no button or route that could. The
//! draft text is AI output derived from untrusted mail: it is displayed (escaped), edited by
//! the reader and, on request, stored in the mailbox's Drafts folder; the reader then opens it
//! in their own mail client and decides. Generating a draft goes through the provider policy
//! (ADR-008) inside `gleaner-mail`; a mail the policy blocks is refused before any provider is
//! touched, and its row on "Bugün" carries no draft button in the first place.
//!
//! Every state-changing request is a POST with a CSRF token (checked by [`super::security`]).
//! Notices after a redirect come from a fixed set of keys, never from request text. The two
//! long-running operations (the AI call and the mailbox write) run as their own task, so a
//! reader who navigates away cannot cancel them half-way: an abandoned save would otherwise
//! leave a copy in the mailbox that Gleaner does not know about.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use chrono::Utc;
use gleaner_mail::drafts::{MAX_DRAFT_BODY_CHARS, MAX_DRAFT_SUBJECT_CHARS};
use gleaner_mail::{Draft, DraftStatus, Error as MailError};
use serde::Deserialize;

use super::mail::{MailWeb, TodayData};
use super::{AppError, AppState, datetime_part, render_with_status, see_other};

/// How long the reader waits for the AI to write a draft.
const GENERATE_LIMIT: Duration = Duration::from_secs(150);
/// How long the reader waits for the mailbox to take a draft.
const SAVE_LIMIT: Duration = Duration::from_secs(60);

// -- the link a "Bugün" row shows ---------------------------------------------------------

/// A draft of a mail, as linked from its row on "Bugün".
#[derive(Debug, Clone)]
pub struct DraftLink {
    pub id: i64,
    /// Stored in the mailbox; no longer editable.
    pub saved: bool,
    /// `YYYY-MM-DD HH:MM UTC` of the last change.
    pub updated: String,
}

/// Fills in the drafts of every mail listed in `data`. Synchronous: call it from the blocking
/// pool.
pub(super) fn attach_links(mail: &MailWeb, data: &mut TodayData) -> gleaner_mail::Result<()> {
    let ids: Vec<i64> = data
        .accounts
        .iter()
        .flat_map(|account| account.groups.iter())
        .flat_map(|group| group.items.iter().map(|item| item.id))
        .collect();
    let mut by_mail = draft_links(mail, &ids)?;
    for account in &mut data.accounts {
        for group in &mut account.groups {
            for item in &mut group.items {
                item.drafts = by_mail.remove(&item.id).unwrap_or_default();
            }
        }
    }
    Ok(())
}

/// The drafts of all `message_ids`, newest first per mail, in one query. (The ids are integers
/// from our own tables, so they are written into the statement directly.)
fn draft_links(
    mail: &MailWeb,
    message_ids: &[i64],
) -> gleaner_mail::Result<HashMap<i64, Vec<DraftLink>>> {
    let mut links: HashMap<i64, Vec<DraftLink>> = HashMap::new();
    if message_ids.is_empty() {
        return Ok(links);
    }
    let list = message_ids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT id, message_id, status, updated_at FROM mail_drafts          WHERE message_id IN ({list}) ORDER BY id DESC"
    );
    let rows = mail.mail_store().database().with_conn(|conn| {
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    })?;
    for (id, message_id, status, updated_at) in rows {
        links.entry(message_id).or_default().push(DraftLink {
            id,
            saved: status == DraftStatus::Saved.as_str(),
            updated: datetime_part(&updated_at),
        });
    }
    Ok(links)
}

// -- the page -----------------------------------------------------------------------------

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
    fn success(text: &str) -> Self {
        Self {
            kind: NoticeKind::Success,
            text: text.to_owned(),
        }
    }

    fn error(text: impl Into<String>) -> Self {
        Self {
            kind: NoticeKind::Error,
            text: text.into(),
        }
    }
}

/// A draft with the context around it, ready to render.
#[derive(Debug, Clone)]
pub struct DraftView {
    pub id: i64,
    pub subject: String,
    pub body: String,
    /// Frozen: stored in the mailbox.
    pub saved: bool,
    pub saved_at: Option<String>,
    pub created: String,
    /// The provider entry that wrote the first version.
    pub provider: String,
    /// The recipient: the sender of the mail that is answered.
    pub to: String,
    pub mail_id: i64,
    pub mail_subject: String,
    /// The mail can be previewed (it is not blocked from AI).
    pub mail_viewable: bool,
    pub account: String,
}

#[derive(Template)]
#[template(path = "draft.html")]
struct DraftPage {
    active: &'static str,
    csrf: String,
    notice: Option<Notice>,
    /// `None` when there is nothing to edit (a draft could not be made).
    draft: Option<DraftView>,
    max_subject: usize,
    max_body: usize,
}

impl DraftPage {
    fn new(state: &AppState, notice: Option<Notice>, draft: Option<DraftView>) -> Self {
        Self {
            active: "today",
            csrf: state.csrf_token().to_owned(),
            notice,
            draft,
            max_subject: MAX_DRAFT_SUBJECT_CHARS,
            max_body: MAX_DRAFT_BODY_CHARS,
        }
    }
}

fn view_of(mail: &MailWeb, draft: Draft) -> gleaner_mail::Result<DraftView> {
    let message = mail.mail_store().get_message(draft.message_id)?;
    let account = match &message {
        Some(message) => mail
            .mail_store()
            .get_account(message.account_id)?
            .map(|account| account.config.name)
            .unwrap_or_default(),
        None => String::new(),
    };
    let (to, mail_subject, viewable) = match &message {
        Some(message) => (
            message.from_addr.clone(),
            message.subject.clone(),
            !message.ai_blocked,
        ),
        None => (String::new(), String::new(), false),
    };
    Ok(DraftView {
        id: draft.id,
        subject: draft.subject,
        body: draft.body,
        saved: draft.status == DraftStatus::Saved,
        saved_at: draft.saved_at.as_deref().map(datetime_part),
        created: datetime_part(&draft.created_at),
        provider: draft.provider,
        to,
        mail_id: draft.message_id,
        mail_subject,
        mail_viewable: viewable,
        account,
    })
}

/// Reads the draft `id` from the store. `None` when it does not exist.
async fn load_view(mail: &MailWeb, id: i64) -> Result<Option<DraftView>, AppError> {
    mail.blocking(move |mail| match mail.pipeline().draft_store().get(id)? {
        Some(draft) => view_of(mail, draft).map(Some),
        None => Ok(None),
    })
    .await
}

fn notice_for(key: &str) -> Option<Notice> {
    match key {
        "generated" => Some(Notice::success(
            "Taslak hazır. Metni AI yazdı; kullanmadan önce dikkatle oku ve düzenle. Posta kutusuna kaydedilene kadar yalnız Gleaner'da durur. Hiçbir şey gönderilmedi.",
        )),
        "edited" => Some(Notice::success("Değişiklikler kaydedildi.")),
        "saved" => Some(Notice::success(
            "Taslak hesabın Taslaklar klasörüne kaydedildi. Mail gönderilmedi: göndermek için taslağı kendi mail istemcinde aç.",
        )),
        _ => None,
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct PageQuery {
    notice: Option<String>,
}

pub async fn page(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<PageQuery>,
) -> Result<Response, AppError> {
    let mail = state.mail().ok_or(AppError::NotFound)?;
    let draft = load_view(mail, id).await?.ok_or(AppError::NotFound)?;
    let notice = query.notice.as_deref().and_then(notice_for);
    render_with_status(StatusCode::OK, &DraftPage::new(&state, notice, Some(draft)))
}

// -- long-running work ---------------------------------------------------------------------

enum Attempt<T> {
    Done(T),
    Failed(MailError),
    TimedOut,
}

/// The reason behind a `MailError::Draft`, in Turkish for the cases a reader can run into; any
/// other reason is shown as `gleaner-mail` words it.
fn draft_detail(detail: &str) -> String {
    if detail.contains("no usable sender address") {
        "mailin yanıtlanabilecek geçerli bir gönderen adresi yok".to_owned()
    } else if detail.contains("cannot be used as a sender") {
        "hesabın adresi gönderen olarak kullanılamıyor".to_owned()
    } else {
        detail.to_owned()
    }
}

/// Runs `work` as its own task and waits for it up to `limit`. When the reader goes away or the
/// wait runs out, the task still finishes.
async fn detached<T, F>(work: F, limit: Duration) -> Result<Attempt<T>, AppError>
where
    T: Send + 'static,
    F: Future<Output = gleaner_mail::Result<T>> + Send + 'static,
{
    let handle = tokio::spawn(work);
    match tokio::time::timeout(limit, handle).await {
        Ok(Ok(Ok(value))) => Ok(Attempt::Done(value)),
        Ok(Ok(Err(error))) => Ok(Attempt::Failed(error)),
        Ok(Err(joined)) => Err(AppError::internal(joined)),
        Err(_) => Ok(Attempt::TimedOut),
    }
}

// -- generate ------------------------------------------------------------------------------

pub async fn generate(
    State(state): State<AppState>,
    Path(message_id): Path<i64>,
) -> Result<Response, AppError> {
    let mail = state.mail().ok_or(AppError::NotFound)?;
    let pipeline = Arc::clone(mail.pipeline());
    let attempt = detached(
        async move { pipeline.generate_draft(message_id).await },
        GENERATE_LIMIT,
    )
    .await?;
    let (status, text) = match attempt {
        Attempt::Done(draft) => {
            return Ok(see_other(&format!("/drafts/{}?notice=generated", draft.id)));
        }
        Attempt::TimedOut => (
            StatusCode::GATEWAY_TIMEOUT,
            "AI taslağı zamanında yazamadı. Taslak daha sonra hazır olabilir; Bugün sayfasında bu mailin satırına bak.".to_owned(),
        ),
        Attempt::Failed(error) => match error {
            MailError::MessageNotFound(_) | MailError::AccountNotFound(_) => {
                return Err(AppError::NotFound);
            }
            MailError::AiBlocked(_) => (
                StatusCode::FORBIDDEN,
                "Taslak üretilmedi: izin kuralların bu mailin AI'ya gönderilmesini engelliyor. Kuralları Hesaplar sayfasında düzenleyebilirsin.".to_owned(),
            ),
            MailError::Ai(detail) => {
                tracing::warn!("draft generation failed: {detail}");
                (
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "AI taslağı yazamadı ({detail}). Yapılandırmada mail_draft görevine bir AI provider'ı atandığından ve hesabın izin kuralının o provider'a izin verdiğinden emin ol."
                    ),
                )
            }
            MailError::Draft(detail) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                format!(
                    "Bu mail için taslak oluşturulamadı: {}.",
                    draft_detail(&detail)
                ),
            ),
            other => return Err(other.into()),
        },
    };
    render_with_status(
        status,
        &DraftPage::new(&state, Some(Notice::error(text)), None),
    )
}

// -- edit ----------------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct DraftForm {
    subject: String,
    body: String,
}

/// What happened to an edit.
enum Edit {
    Updated(Draft),
    /// The text was refused; the reader sees why and keeps what they typed.
    Invalid(String),
    /// The draft is in the mailbox already and cannot change.
    Frozen,
    Missing,
}

/// Validates what the reader typed (in the reader's language) and stores it. Synchronous: call
/// it from the blocking pool.
fn apply_edit(mail: &MailWeb, id: i64, subject: &str, body: &str) -> gleaner_mail::Result<Edit> {
    let invalid = |text: String| Ok(Edit::Invalid(text));
    if subject.trim().is_empty() {
        return invalid("Konu boş olamaz.".to_owned());
    }
    if subject.chars().count() > MAX_DRAFT_SUBJECT_CHARS {
        return invalid(format!(
            "Konu en çok {MAX_DRAFT_SUBJECT_CHARS} karakter olabilir."
        ));
    }
    if body.trim().is_empty() {
        return invalid("Mail metni boş olamaz.".to_owned());
    }
    // Browsers submit line breaks as CRLF; the limit counts each as the single LF it is stored as.
    if body.replace("\r\n", "\n").chars().count() > MAX_DRAFT_BODY_CHARS {
        return invalid(format!(
            "Mail metni en çok {MAX_DRAFT_BODY_CHARS} karakter olabilir."
        ));
    }
    let store = mail.pipeline().draft_store();
    match store.update(id, subject, body, Utc::now()) {
        Ok(draft) => Ok(Edit::Updated(draft)),
        Err(MailError::DraftNotFound(_)) => Ok(Edit::Missing),
        Err(MailError::Draft(_)) => match store.get(id)? {
            None => Ok(Edit::Missing),
            Some(draft) if draft.status == DraftStatus::Saved => Ok(Edit::Frozen),
            Some(_) => invalid(
                "Konu ya da metin geçersiz: boş olmamalı ve yalnız denetim karakterlerinden oluşmamalı.".to_owned(),
            ),
        },
        Err(other) => Err(other),
    }
}

/// Runs an edit and turns the refusals into the page the reader sees. `Ok(Ok(draft))` is an edit
/// that went through.
async fn edit_or_page(
    state: &AppState,
    id: i64,
    form: DraftForm,
) -> Result<Result<Draft, Response>, AppError> {
    let mail = state.mail().ok_or(AppError::NotFound)?;
    let DraftForm { subject, body } = form;
    let typed = (subject.clone(), body.clone());
    let edit = mail
        .blocking(move |mail| apply_edit(mail, id, &subject, &body))
        .await?;
    match edit {
        Edit::Updated(draft) => Ok(Ok(draft)),
        Edit::Missing => Err(AppError::NotFound),
        Edit::Frozen => {
            let draft = load_view(mail, id).await?.ok_or(AppError::NotFound)?;
            let notice = Notice::error(
                "Bu taslak zaten posta kutusuna kaydedildi; artık değiştirilemez. Metni değiştirmek için taslağı kendi mail istemcinde düzenle.",
            );
            Ok(Err(render_with_status(
                StatusCode::CONFLICT,
                &DraftPage::new(state, Some(notice), Some(draft)),
            )?))
        }
        Edit::Invalid(text) => {
            let mut draft = load_view(mail, id).await?.ok_or(AppError::NotFound)?;
            // The reader keeps what they typed so nothing is lost on a refusal.
            (draft.subject, draft.body) = typed;
            Ok(Err(render_with_status(
                StatusCode::UNPROCESSABLE_ENTITY,
                &DraftPage::new(state, Some(Notice::error(text)), Some(draft)),
            )?))
        }
    }
}

pub async fn update(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Form(form): Form<DraftForm>,
) -> Result<Response, AppError> {
    match edit_or_page(&state, id, form).await? {
        Ok(draft) => Ok(see_other(&format!("/drafts/{}?notice=edited", draft.id))),
        Err(page) => Ok(page),
    }
}

// -- save to the mailbox ---------------------------------------------------------------------

/// Saves what the reader sees to the mailbox's Drafts folder. The text in the form is stored
/// first, so the mailbox copy is exactly what is on screen.
pub async fn save(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Form(form): Form<DraftForm>,
) -> Result<Response, AppError> {
    let edited = match edit_or_page(&state, id, form).await? {
        Ok(draft) => draft,
        Err(page) => return Ok(page),
    };
    let mail = state.mail().ok_or(AppError::NotFound)?;
    let pipeline = Arc::clone(mail.pipeline());
    let attempt = detached(
        async move { pipeline.save_draft_to_mailbox(id).await },
        SAVE_LIMIT,
    )
    .await?;

    let (status, text) = match attempt {
        Attempt::Done(draft) => {
            return Ok(see_other(&format!("/drafts/{}?notice=saved", draft.id)));
        }
        Attempt::TimedOut => (
            StatusCode::GATEWAY_TIMEOUT,
            "Posta sunucusu zamanında yanıt vermedi. Kayıt tamamlanmış olabilir: Taslaklar klasörüne bak, sonra bu sayfayı yenileyip taslağın durumunu kontrol et.".to_owned(),
        ),
        Attempt::Failed(error) => match error {
            MailError::DraftNotFound(_) | MailError::MessageNotFound(_) => {
                return Err(AppError::NotFound);
            }
            MailError::Draft(detail) => {
                // `Draft` covers three cases; the stored row tells them apart.
                let current = mail
                    .blocking(move |mail| mail.pipeline().draft_store().get(id))
                    .await?;
                match current {
                    None => return Err(AppError::NotFound),
                    Some(draft) if draft.status == DraftStatus::Saved => (
                        StatusCode::CONFLICT,
                        "Bu taslak zaten posta kutusuna kaydedildi.".to_owned(),
                    ),
                    Some(draft) if (&draft.subject, &draft.body) != (&edited.subject, &edited.body) => (
                        StatusCode::CONFLICT,
                        "Taslak kaydedilirken başka bir yerden değiştirildi. Posta kutusundaki kopya önceki metni içeriyor; aşağıdaki güncel metni kontrol edip yeniden kaydet ve Taslaklar klasöründeki eski kopyayı sil.".to_owned(),
                    ),
                    Some(_) => (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        format!(
                            "Taslak posta kutusuna yazılamadı: {}.",
                            draft_detail(&detail)
                        ),
                    ),
                }
            }
            MailError::Unsupported(_) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "Bu hesap taslak kaydetmeyi desteklemiyor.".to_owned(),
            ),
            failure @ (MailError::Imap(_)
            | MailError::Connection(_)
            | MailError::Tls(_)
            | MailError::Auth(_)) => {
                tracing::warn!("saving a draft to the mailbox failed: {failure}");
                (
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "Taslak posta kutusuna kaydedilemedi ({failure}). Metin Gleaner'da duruyor; hesabın Taslaklar klasörünün var olduğunu ve bağlantıyı Hesaplar sayfasında kontrol edip yeniden dene."
                    ),
                )
            }
            other => return Err(other.into()),
        },
    };
    let draft = load_view(mail, id).await?.ok_or(AppError::NotFound)?;
    render_with_status(
        status,
        &DraftPage::new(&state, Some(Notice::error(text)), Some(draft)),
    )
}

// -- delete ----------------------------------------------------------------------------------

/// Removes the draft from Gleaner. A copy already stored in the mailbox stays there.
pub async fn delete(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    let mail = state.mail().ok_or(AppError::NotFound)?;
    let removed = mail
        .blocking(move |mail| mail.pipeline().draft_store().delete(id))
        .await?;
    if removed {
        Ok(see_other("/today"))
    } else {
        Err(AppError::NotFound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_draft_reasons_are_in_turkish_and_others_pass_through() {
        assert_eq!(
            draft_detail("the message has no usable sender address to reply to"),
            "mailin yanıtlanabilecek geçerli bir gönderen adresi yok"
        );
        assert_eq!(
            draft_detail("the account's address cannot be used as a sender"),
            "hesabın adresi gönderen olarak kullanılamıyor"
        );
        assert_eq!(draft_detail("something else"), "something else");
    }
}
