//! The mail accounts page: the account list, a connection test and the provider policy rules
//! (ADR-008) of every account, viewable and editable.
//!
//! Accounts are added and removed with `gleaner accounts` (the password goes to the OS keyring
//! from a terminal prompt, never through a web form). The rules are the only thing this page
//! writes; they decide which AI providers may see which mail, and every change is a POST with a
//! CSRF token. Notices after a redirect come from a fixed set of keys, never from request text.

use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use gleaner_mail::{Account, Error as MailError, NewRule, PolicyRule};
use serde::Deserialize;

use super::mail::{CONNECTION_TEST_TIMEOUT, MailWeb};
use super::{AppError, AppState, datetime_part, render, render_with_status, see_other};

/// A rule of an account, ready to render.
#[derive(Debug, Clone)]
pub struct RuleView {
    pub id: i64,
    pub sender: Option<String>,
    pub folder: Option<String>,
    pub providers: Vec<String>,
}

impl RuleView {
    fn from_rule(rule: PolicyRule) -> Self {
        Self {
            id: rule.id,
            sender: rule.sender_pattern,
            folder: rule.folder_pattern,
            providers: rule.providers,
        }
    }
}

/// One provider checkbox of the rule form.
#[derive(Debug, Clone)]
pub struct ProviderChoice {
    pub name: String,
    pub checked: bool,
}

/// The rule form of one account, with what to prefill.
#[derive(Debug, Clone)]
pub struct RuleForm {
    pub sender: String,
    pub folder: String,
    pub choices: Vec<ProviderChoice>,
    /// The rule being edited; `None` for a new rule.
    pub rule_id: Option<i64>,
    pub error: Option<String>,
}

/// The outcome of a connection test.
#[derive(Debug, Clone)]
pub struct TestOutcome {
    pub ok: bool,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct AccountView {
    pub id: i64,
    pub name: String,
    pub email: String,
    pub server: String,
    pub security: &'static str,
    pub auth: &'static str,
    pub folders: String,
    pub enabled: bool,
    pub last_sync: Option<String>,
    pub last_error: Option<String>,
    pub messages: u32,
    pub rules: Vec<RuleView>,
    /// Label write-back (the triage category as a label or keyword in the mailbox) is on.
    pub writeback: bool,
    pub form: RuleForm,
    pub test: Option<TestOutcome>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Success,
    Error,
}

#[derive(Debug, Clone)]
pub struct Notice {
    pub kind: NoticeKind,
    pub text: &'static str,
}

#[derive(Template)]
#[template(path = "accounts.html")]
struct AccountsPage {
    active: &'static str,
    csrf: String,
    accounts: Vec<AccountView>,
    notice: Option<Notice>,
}

/// What the page is rendered with besides the stored data.
#[derive(Default)]
struct PageExtras {
    notice: Option<Notice>,
    /// Rule to load into its account's form.
    edit_rule: Option<i64>,
    /// A form to show instead of the stored state: `(account id, form)`.
    form: Option<(i64, RuleForm)>,
    /// A connection test result: `(account id, outcome)`.
    test: Option<(i64, TestOutcome)>,
}

fn security_label(account: &Account) -> &'static str {
    use gleaner_mail::Security;
    match account.config.security {
        Security::Tls => "TLS",
        Security::StartTls => "STARTTLS",
        Security::Plain => "Şifrelenmemiş (yalnız yerel sunucu)",
    }
}

fn auth_label(account: &Account) -> &'static str {
    use gleaner_mail::AuthMethod;
    match account.config.auth {
        AuthMethod::Password => "Parola",
        AuthMethod::Xoauth2 => "OAuth (XOAUTH2)",
    }
}

fn blank_form(mail: &MailWeb) -> RuleForm {
    RuleForm {
        sender: String::new(),
        folder: String::new(),
        choices: mail
            .providers()
            .iter()
            .map(|name| ProviderChoice {
                name: name.clone(),
                checked: false,
            })
            .collect(),
        rule_id: None,
        error: None,
    }
}

fn form_of_rule(mail: &MailWeb, rule: &RuleView) -> RuleForm {
    let mut form = blank_form(mail);
    form.sender = rule.sender.clone().unwrap_or_default();
    form.folder = rule.folder.clone().unwrap_or_default();
    for choice in &mut form.choices {
        choice.checked = rule.providers.contains(&choice.name);
    }
    form.rule_id = Some(rule.id);
    form
}

async fn build_page(state: &AppState, extras: PageExtras) -> Result<AccountsPage, AppError> {
    let csrf = state.csrf_token().to_owned();
    let Some(mail) = state.mail() else {
        return Ok(AccountsPage {
            active: "accounts",
            csrf,
            accounts: Vec::new(),
            notice: extras.notice,
        });
    };

    let loaded = mail
        .blocking(|mail| {
            let mut rows = Vec::new();
            for account in mail.mail_store().list_accounts()? {
                let messages = mail.mail_store().count_messages(account.id)?;
                let rules = mail.policy().list_rules(Some(account.id))?;
                let writeback = mail.pipeline().writeback_store().is_enabled(account.id)?;
                rows.push((account, messages, rules, writeback));
            }
            Ok(rows)
        })
        .await?;

    let accounts = loaded
        .into_iter()
        .map(|(account, messages, rules, writeback)| {
            let rules: Vec<RuleView> = rules.into_iter().map(RuleView::from_rule).collect();
            let mut form = match extras
                .edit_rule
                .and_then(|id| rules.iter().find(|r| r.id == id))
            {
                Some(rule) => form_of_rule(mail, rule),
                None => blank_form(mail),
            };
            if let Some((id, typed)) = &extras.form
                && *id == account.id
            {
                form = typed.clone();
            }
            let test = extras
                .test
                .as_ref()
                .filter(|(id, _)| *id == account.id)
                .map(|(_, outcome)| outcome.clone());
            AccountView {
                id: account.id,
                name: account.config.name.clone(),
                email: account.config.email.clone(),
                server: format!("{}:{}", account.config.host, account.config.port),
                security: security_label(&account),
                auth: auth_label(&account),
                folders: account.config.folders.join(", "),
                enabled: account.enabled,
                last_sync: account.last_sync_at.as_deref().map(datetime_part),
                last_error: account.last_error.clone(),
                messages,
                rules,
                writeback,
                form,
                test,
            }
        })
        .collect();

    Ok(AccountsPage {
        active: "accounts",
        csrf,
        accounts,
        notice: extras.notice,
    })
}

#[derive(Debug, Default, Deserialize)]
pub struct PageQuery {
    notice: Option<String>,
    /// Id of a rule to load into the form.
    edit: Option<i64>,
}

fn notice_for(key: &str) -> Option<Notice> {
    match key {
        "rule_saved" => Some(Notice {
            kind: NoticeKind::Success,
            text: "Kural kaydedildi. Bu hesabın kayıtlı mailleri yeni kurala göre yeniden değerlendirildi.",
        }),
        "rule_deleted" => Some(Notice {
            kind: NoticeKind::Success,
            text: "Kural silindi. Bu hesabın kayıtlı mailleri kalan kurallara göre yeniden değerlendirildi.",
        }),
        "writeback_on" => Some(Notice {
            kind: NoticeKind::Success,
            text: "Etiket geri yazma açıldı. Bir sonraki eşitlemeden başlayarak ayıklanan mailler posta kutusunda etiketlenir.",
        }),
        "writeback_off" => Some(Notice {
            kind: NoticeKind::Success,
            text: "Etiket geri yazma kapatıldı. Posta kutusuna artık hiçbir şey yazılmaz; daha önce yazılan etiketler yerinde kalır.",
        }),
        _ => None,
    }
}

pub async fn page(
    State(state): State<AppState>,
    Query(query): Query<PageQuery>,
) -> Result<Response, AppError> {
    let extras = PageExtras {
        notice: query.notice.as_deref().and_then(notice_for),
        edit_rule: query.edit,
        ..PageExtras::default()
    };
    let page = build_page(&state, extras).await?;
    Ok(render(&page)?.into_response())
}

// -- connection test ---------------------------------------------------------------------

#[derive(Template)]
#[template(path = "account_test.html")]
struct TestFragment {
    test: TestOutcome,
}

async fn run_connection_test(mail: &MailWeb, account: &Account) -> TestOutcome {
    let attempt = async {
        let mut source = mail.connector().connect(account).await?;
        let folders = source.list_folders().await;
        source.close().await;
        folders
    };
    match tokio::time::timeout(CONNECTION_TEST_TIMEOUT, attempt).await {
        Ok(Ok(folders)) => {
            let missing: Vec<&String> = account
                .config
                .folders
                .iter()
                .filter(|wanted| {
                    !folders
                        .iter()
                        .any(|folder| folder.name.eq_ignore_ascii_case(wanted))
                })
                .collect();
            let mut text = format!(
                "Bağlantı başarılı. Sunucuda {} klasör görünüyor.",
                folders.len()
            );
            if !missing.is_empty() {
                let names: Vec<&str> = missing.iter().map(|name| name.as_str()).collect();
                text.push_str(&format!(
                    " Eşitlenecek şu klasörler sunucuda bulunamadı: {}.",
                    names.join(", ")
                ));
            }
            TestOutcome {
                ok: missing.is_empty(),
                text,
            }
        }
        Ok(Err(error)) => {
            tracing::info!(account = account.id, "connection test failed: {error}");
            TestOutcome {
                ok: false,
                text: format!("Bağlantı kurulamadı: {error}"),
            }
        }
        Err(_) => TestOutcome {
            ok: false,
            text: format!(
                "Bağlantı {} saniyede yanıt vermedi.",
                CONNECTION_TEST_TIMEOUT.as_secs()
            ),
        },
    }
}

pub async fn test_connection(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let mail = state.mail().ok_or(AppError::NotFound)?;
    let account = mail
        .blocking(move |mail| mail.mail_store().get_account(id))
        .await?
        .ok_or(AppError::NotFound)?;
    let outcome = run_connection_test(mail, &account).await;

    if headers.contains_key("hx-request") {
        Ok(render(&TestFragment { test: outcome })?.into_response())
    } else {
        let extras = PageExtras {
            test: Some((id, outcome)),
            ..PageExtras::default()
        };
        Ok(render(&build_page(&state, extras).await?)?.into_response())
    }
}

// -- rules -------------------------------------------------------------------------------

/// What the rule form posted.
struct PostedRule {
    /// Set when the form edits an existing rule.
    rule_id: Option<i64>,
    sender: String,
    folder: String,
    providers: Vec<String>,
}

fn parse_posted(fields: &[(String, String)]) -> Result<PostedRule, AppError> {
    let field = |name: &str| {
        fields
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.trim().to_owned())
            .unwrap_or_default()
    };
    let rule_id = match field("rule_id").as_str() {
        "" => None,
        id => Some(id.parse::<i64>().map_err(|_| AppError::NotFound)?),
    };
    Ok(PostedRule {
        rule_id,
        sender: field("sender"),
        folder: field("folder"),
        providers: fields
            .iter()
            .filter(|(key, _)| key == "provider")
            .map(|(_, value)| value.trim().to_owned())
            .collect(),
    })
}

pub async fn save_rule(
    State(state): State<AppState>,
    Path(account_id): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Result<Response, AppError> {
    let mail = state.mail().ok_or(AppError::NotFound)?;
    let posted = parse_posted(&fields)?;

    let typed = |error: &str| {
        let mut form = blank_form(mail);
        form.sender = posted.sender.clone();
        form.folder = posted.folder.clone();
        for choice in &mut form.choices {
            choice.checked = posted.providers.contains(&choice.name);
        }
        form.rule_id = posted.rule_id;
        form.error = Some(error.to_owned());
        form
    };
    let refuse = |error: &str| {
        let extras = PageExtras {
            form: Some((account_id, typed(error))),
            ..PageExtras::default()
        };
        (extras, StatusCode::UNPROCESSABLE_ENTITY)
    };

    // Only providers that the configuration defines can be allowed from this page.
    if let Some(unknown) = posted
        .providers
        .iter()
        .find(|name| !mail.providers().contains(name))
    {
        tracing::info!(provider = %unknown, "rule form named a provider that is not configured");
        let (extras, status) = refuse("Seçilen provider yapılandırmada tanımlı değil.");
        return render_with_status(status, &build_page(&state, extras).await?);
    }

    let rule = NewRule {
        account_id,
        sender_pattern: Some(posted.sender.clone()).filter(|value| !value.is_empty()),
        folder_pattern: Some(posted.folder.clone()).filter(|value| !value.is_empty()),
        providers: posted.providers.clone(),
    };
    let editing = posted.rule_id;
    // Editing is one atomic replace: the edited rule moves to its new scope, so no rule with
    // the old scope (and its provider access) stays behind.
    let saved = mail
        .try_blocking(move |mail| match editing {
            Some(rule_id) => mail.policy().replace_rule(rule_id, &rule),
            None => mail.policy().upsert_rule(&rule).map(Some),
        })
        .await?;
    match saved {
        Ok(None) => Err(AppError::NotFound),
        Ok(Some(_)) => Ok(see_other(&format!(
            "/accounts?notice=rule_saved#account-{account_id}"
        ))),
        Err(MailError::InvalidRule(_)) => {
            let (extras, status) = refuse(
                "Kural geçersiz. Gönderen deseni boşluk içermeyen, en çok 254 karakterlik bir kalıp olmalı (örneğin @alan.adi); klasör adı en çok 255 karakter olmalı ve denetim karakteri içermemeli.",
            );
            render_with_status(status, &build_page(&state, extras).await?)
        }
        Err(other) => Err(other.into()),
    }
}

#[derive(Debug, Deserialize)]
pub struct WritebackForm {
    /// The state to set: `1` (on) or `0` (off). A target state, not a toggle, so a repeated
    /// submit cannot flip it back.
    enabled: String,
}

/// Turns label write-back on or off for one account. Off is the default. This only records the
/// choice; the marks themselves are written by the mail cycle.
pub async fn set_writeback(
    State(state): State<AppState>,
    Path(account_id): Path<i64>,
    Form(form): Form<WritebackForm>,
) -> Result<Response, AppError> {
    let mail = state.mail().ok_or(AppError::NotFound)?;
    let enabled = match form.enabled.as_str() {
        "1" => true,
        "0" => false,
        _ => {
            return Ok(super::error_page(
                StatusCode::BAD_REQUEST,
                "Geçersiz istek",
                "Geri yazma durumu 1 ya da 0 olmalı.",
            ));
        }
    };
    let found = mail
        .blocking(move |mail| {
            if mail.mail_store().get_account(account_id)?.is_none() {
                return Ok(false);
            }
            mail.pipeline()
                .writeback_store()
                .set_enabled(account_id, enabled)?;
            Ok(true)
        })
        .await?;
    if !found {
        return Err(AppError::NotFound);
    }
    let key = if enabled {
        "writeback_on"
    } else {
        "writeback_off"
    };
    Ok(see_other(&format!(
        "/accounts?notice={key}#account-{account_id}"
    )))
}

pub async fn delete_rule(
    State(state): State<AppState>,
    Path((account_id, rule_id)): Path<(i64, i64)>,
) -> Result<Response, AppError> {
    let mail = state.mail().ok_or(AppError::NotFound)?;
    // The rule must belong to the account in the path.
    let deleted = mail
        .blocking(move |mail| {
            let owned = mail
                .policy()
                .list_rules(Some(account_id))?
                .iter()
                .any(|rule| rule.id == rule_id);
            if !owned {
                return Ok(false);
            }
            mail.policy().delete_rule(rule_id)
        })
        .await?;
    if !deleted {
        return Err(AppError::NotFound);
    }
    Ok(see_other(&format!(
        "/accounts?notice=rule_deleted#account-{account_id}"
    )))
}
