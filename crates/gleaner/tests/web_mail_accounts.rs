//! The accounts page: the list, the connection test and the policy rules (view and edit).

mod web_common;
mod web_mail_common;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::http::StatusCode;
use gleaner_mail::{
    Account, Capabilities, Checkpoint, FetchBatch, FetchLimits, FolderInfo, MailSource,
    SourceConnector,
};
use web_common::{assert_status, location, text};
use web_mail_common::MailHarness;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A source that lists a fixed set of folders. (Written out by hand: this crate has no
/// `async-trait` dependency.)
struct FolderSource {
    folders: Vec<&'static str>,
}

impl MailSource for FolderSource {
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    fn list_folders<'life0, 'async_trait>(
        &'life0 mut self,
    ) -> BoxFuture<'async_trait, gleaner_mail::Result<Vec<FolderInfo>>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        let folders = self
            .folders
            .iter()
            .map(|name| FolderInfo {
                name: (*name).to_owned(),
                delimiter: Some("/".to_owned()),
                selectable: true,
            })
            .collect();
        Box::pin(async move { Ok(folders) })
    }

    fn fetch_new<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 mut self,
        _folder: &'life1 str,
        _checkpoint: Option<Checkpoint>,
        _limits: &'life2 FetchLimits,
    ) -> BoxFuture<'async_trait, gleaner_mail::Result<FetchBatch>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { unreachable!("the connection test never fetches") })
    }

    fn close<'life0, 'async_trait>(&'life0 mut self) -> BoxFuture<'async_trait, ()>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async {})
    }
}

struct FolderConnector {
    folders: Vec<&'static str>,
}

impl SourceConnector for FolderConnector {
    fn connect<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _account: &'life1 Account,
    ) -> BoxFuture<'async_trait, gleaner_mail::Result<Box<dyn MailSource>>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let folders = self.folders.clone();
        Box::pin(async move { Ok(Box::new(FolderSource { folders }) as Box<dyn MailSource>) })
    }
}

#[tokio::test]
async fn the_page_lists_accounts_with_their_settings_and_no_secret() {
    let app = MailHarness::new();
    let account = app.add_account("work");
    app.mail
        .record_sync_result(account.id, Some("connection error: timed out"))
        .expect("record");

    let response = app.get("/accounts").await;
    assert_status(&response, StatusCode::OK);
    let page = text(response).await;

    assert!(page.contains("work@example.com"));
    assert!(page.contains("imap.example.com:993"));
    assert!(page.contains("TLS"));
    assert!(page.contains("INBOX"));
    assert!(page.contains("Son eşitleme başarısız: connection error: timed out"));
    assert!(page.contains("Bağlantıyı dene"));
    assert!(
        !page.to_lowercase().contains("password"),
        "no secret fields"
    );
    assert!(
        page.contains(&format!(r#"action="/accounts/{}/test""#, account.id)),
        "{page}"
    );
}

#[tokio::test]
async fn an_account_without_rules_is_shown_as_default_deny() {
    let app = MailHarness::new();
    app.add_account("work");
    let page = text(app.get("/accounts").await).await;
    assert!(
        page.contains("hiçbir AI provider'ına gönderilmez"),
        "{page}"
    );
}

#[tokio::test]
async fn existing_rules_are_listed_with_scope_and_providers() {
    let app = MailHarness::new();
    let account = app.add_account("work");
    app.allow_all(&account, &["fake"]);
    app.policy
        .upsert_rule(&gleaner_mail::NewRule {
            account_id: account.id,
            sender_pattern: Some("@secret.example".to_owned()),
            folder_pattern: None,
            providers: vec![],
        })
        .expect("block rule");

    let page = text(app.get("/accounts").await).await;
    assert!(page.contains("<code>@secret.example</code>"), "{page}");
    assert!(page.contains("<code>fake</code>"));
    assert!(page.contains("Hiçbiri: AI'ya gönderilmez"));
}

#[tokio::test]
async fn saving_a_rule_needs_a_csrf_token() {
    let app = MailHarness::new();
    let account = app.add_account("work");
    let path = format!("/accounts/{}/rules", account.id);

    let refused = app
        .post_form_without_token(&path, "sender=&folder=&provider=fake")
        .await;
    assert_status(&refused, StatusCode::FORBIDDEN);
    assert_eq!(app.rule_count(&account), 0, "nothing was written");

    let wrong = app
        .send(web_common::form_request(
            &path,
            "sender=&folder=&provider=fake&csrf_token=nope".into(),
        ))
        .await;
    assert_status(&wrong, StatusCode::FORBIDDEN);
    assert_eq!(app.rule_count(&account), 0);
}

#[tokio::test]
async fn deleting_a_rule_needs_a_csrf_token() {
    let app = MailHarness::new();
    let account = app.add_account("work");
    app.allow_all(&account, &["fake"]);
    let rule = app.policy.list_rules(Some(account.id)).unwrap().remove(0);

    let refused = app
        .post_form_without_token(
            &format!("/accounts/{}/rules/{}/delete", account.id, rule.id),
            "x=1",
        )
        .await;
    assert_status(&refused, StatusCode::FORBIDDEN);
    assert_eq!(app.rule_count(&account), 1);
}

#[tokio::test]
async fn a_posted_rule_is_written_to_the_database() {
    let app = MailHarness::new();
    let account = app.add_account("work");

    let response = app
        .post_form(
            &format!("/accounts/{}/rules", account.id),
            "sender=%40Secret.Example&folder=INBOX&provider=other&provider=fake",
        )
        .await;
    assert_status(&response, StatusCode::SEE_OTHER);
    assert!(location(&response).starts_with("/accounts?notice=rule_saved"));

    let rules = app.policy.list_rules(Some(account.id)).unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].sender_pattern.as_deref(), Some("@secret.example"));
    assert_eq!(rules[0].folder_pattern.as_deref(), Some("INBOX"));
    assert_eq!(rules[0].providers, vec!["fake", "other"]);

    let page = text(app.get(&location(&response)).await).await;
    assert!(page.contains("Kural kaydedildi"), "{page}");
}

#[tokio::test]
async fn an_account_wide_rule_with_no_provider_is_an_explicit_block() {
    let app = MailHarness::new();
    let account = app.add_account("work");

    let response = app
        .post_form(
            &format!("/accounts/{}/rules", account.id),
            "sender=&folder=",
        )
        .await;
    assert_status(&response, StatusCode::SEE_OTHER);
    let rules = app.policy.list_rules(Some(account.id)).unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].sender_pattern, None);
    assert!(rules[0].providers.is_empty());
}

#[tokio::test]
async fn posting_the_same_scope_again_replaces_the_providers() {
    let app = MailHarness::new();
    let account = app.add_account("work");
    let path = format!("/accounts/{}/rules", account.id);
    app.post_form(&path, "sender=%40a.example&folder=&provider=fake")
        .await;
    app.post_form(&path, "sender=%40a.example&folder=&provider=other")
        .await;

    let rules = app.policy.list_rules(Some(account.id)).unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].providers, vec!["other"]);
}

#[tokio::test]
async fn a_rule_change_re_evaluates_stored_mail() {
    let mut app = MailHarness::new();
    let account = app.add_account("work");
    let message = app.add_message(&account, "a@example.org", "Hello", "body", 10);
    assert!(message.ai_blocked, "default deny at store time");

    app.post_form(
        &format!("/accounts/{}/rules", account.id),
        "sender=&folder=&provider=fake",
    )
    .await;

    let after = app.mail.get_message(message.id).unwrap().unwrap();
    assert!(!after.ai_blocked, "the new rule opened the mail to `fake`");
}

#[tokio::test]
async fn a_provider_that_is_not_configured_is_refused() {
    let app = MailHarness::new();
    let account = app.add_account("work");

    let response = app
        .post_form(
            &format!("/accounts/{}/rules", account.id),
            "sender=&folder=&provider=ghost",
        )
        .await;
    assert_status(&response, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        text(response)
            .await
            .contains("yapılandırmada tanımlı değil")
    );
    assert_eq!(app.rule_count(&account), 0);
}

#[tokio::test]
async fn an_invalid_pattern_re_renders_the_form_with_what_was_typed() {
    let app = MailHarness::new();
    let account = app.add_account("work");

    let response = app
        .post_form(
            &format!("/accounts/{}/rules", account.id),
            "sender=has+spaces+inside&folder=Work&provider=fake",
        )
        .await;
    assert_status(&response, StatusCode::UNPROCESSABLE_ENTITY);
    let page = text(response).await;
    assert!(page.contains("Kural geçersiz"), "{page}");
    assert!(
        page.contains(r#"value="has spaces inside""#),
        "typed sender stays"
    );
    assert!(page.contains(r#"value="Work""#));
    assert!(
        page.contains(r#"value="fake" checked"#),
        "ticked provider stays"
    );
    assert_eq!(app.rule_count(&account), 0);
}

#[tokio::test]
async fn the_edit_link_loads_a_rule_into_the_form() {
    let app = MailHarness::new();
    let account = app.add_account("work");
    app.policy
        .upsert_rule(&gleaner_mail::NewRule {
            account_id: account.id,
            sender_pattern: Some("@sirket.com".to_owned()),
            folder_pattern: Some("INBOX".to_owned()),
            providers: vec!["other".to_owned()],
        })
        .unwrap();
    let rule = app.policy.list_rules(Some(account.id)).unwrap().remove(0);

    let plain = text(app.get("/accounts").await).await;
    assert!(plain.contains("Kural ekle"));
    assert!(plain.contains(&format!("/accounts?edit={}", rule.id)));

    let page = text(app.get(&format!("/accounts?edit={}", rule.id)).await).await;
    assert!(page.contains("Kuralı düzenle"), "{page}");
    assert!(page.contains(r#"value="@sirket.com""#));
    assert!(page.contains(r#"value="other" checked"#));
    assert!(!page.contains(r#"value="fake" checked"#));
}

#[tokio::test]
async fn deleting_a_rule_removes_it() {
    let app = MailHarness::new();
    let account = app.add_account("work");
    app.allow_all(&account, &["fake"]);
    let rule = app.policy.list_rules(Some(account.id)).unwrap().remove(0);

    let response = app
        .post_form(
            &format!("/accounts/{}/rules/{}/delete", account.id, rule.id),
            "x=1",
        )
        .await;
    assert_status(&response, StatusCode::SEE_OTHER);
    assert!(location(&response).starts_with("/accounts?notice=rule_deleted"));
    assert_eq!(app.rule_count(&account), 0);
}

#[tokio::test]
async fn a_rule_cannot_be_deleted_through_another_account() {
    let app = MailHarness::new();
    let work = app.add_account("work");
    let home = app.add_account("home");
    app.allow_all(&work, &["fake"]);
    let rule = app.policy.list_rules(Some(work.id)).unwrap().remove(0);

    let response = app
        .post_form(
            &format!("/accounts/{}/rules/{}/delete", home.id, rule.id),
            "x=1",
        )
        .await;
    assert_status(&response, StatusCode::NOT_FOUND);
    assert_eq!(app.rule_count(&work), 1, "the rule is still there");
}

#[tokio::test]
async fn rules_of_an_unknown_account_are_a_404() {
    let app = MailHarness::new();
    let response = app
        .post_form("/accounts/999/rules", "sender=&folder=&provider=fake")
        .await;
    assert_status(&response, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_notice_query_only_selects_fixed_messages() {
    let app = MailHarness::new();
    app.add_account("work");
    let page = text(
        app.get("/accounts?notice=%3Cscript%3Ealert(1)%3C/script%3E")
            .await,
    )
    .await;
    assert!(!page.contains("alert(1)"));
}

// -- connection test ---------------------------------------------------------------------

#[tokio::test]
async fn a_failing_connection_test_reports_the_error_without_a_secret() {
    // The default connector has no password for the account, so it fails before any network.
    let app = MailHarness::new();
    let account = app.add_account("work");

    let response = app
        .post_form(&format!("/accounts/{}/test", account.id), "x=1")
        .await;
    assert_status(&response, StatusCode::OK);
    let page = text(response).await;
    assert!(page.contains("Bağlantı kurulamadı"), "{page}");
    assert!(page.contains("<h1>Hesaplar</h1>"), "full page without htmx");
}

#[tokio::test]
async fn an_htmx_connection_test_returns_just_the_result_fragment() {
    let app = MailHarness::with_connector(Arc::new(FolderConnector {
        folders: vec!["INBOX", "Sent"],
    }));
    let account = app.add_account("work");

    let response = app
        .post_htmx(&format!("/accounts/{}/test", account.id))
        .await;
    assert_status(&response, StatusCode::OK);
    let fragment = text(response).await;
    assert!(!fragment.contains("<html"), "{fragment}");
    assert!(fragment.contains("notice-success"));
    assert!(fragment.contains("Bağlantı başarılı. Sunucuda 2 klasör görünüyor."));
}

#[tokio::test]
async fn folders_that_the_server_lacks_are_called_out() {
    let app = MailHarness::with_connector(Arc::new(FolderConnector {
        folders: vec!["Sent"],
    }));
    let account = app.add_account("work");

    let fragment = text(
        app.post_htmx(&format!("/accounts/{}/test", account.id))
            .await,
    )
    .await;
    assert!(fragment.contains("notice-error"), "{fragment}");
    assert!(fragment.contains("sunucuda bulunamadı: INBOX"));
}

#[tokio::test]
async fn the_connection_test_needs_a_csrf_token_and_an_existing_account() {
    let app = MailHarness::new();
    let account = app.add_account("work");
    let refused = app
        .post_form_without_token(&format!("/accounts/{}/test", account.id), "x=1")
        .await;
    assert_status(&refused, StatusCode::FORBIDDEN);

    let missing = app.post_form("/accounts/999/test", "x=1").await;
    assert_status(&missing, StatusCode::NOT_FOUND);
}

// -- editing a rule ----------------------------------------------------------------------

#[tokio::test]
async fn the_edit_form_carries_the_rule_id() {
    let app = MailHarness::new();
    let account = app.add_account("work");
    app.allow_all(&account, &["fake"]);
    let rule = app.policy.list_rules(Some(account.id)).unwrap().remove(0);

    let plain = text(app.get("/accounts").await).await;
    assert!(
        !plain.contains(r#"name="rule_id""#),
        "a new-rule form has no id"
    );
    let edit = text(app.get(&format!("/accounts?edit={}", rule.id)).await).await;
    assert!(
        edit.contains(&format!(r#"name="rule_id" value="{}""#, rule.id)),
        "{edit}"
    );
}

#[tokio::test]
async fn editing_a_rule_into_a_new_scope_leaves_no_old_rule_behind() {
    let mut app = MailHarness::new();
    let account = app.add_account("work");
    // Account-wide `fake`, as in the report: the owner narrows it to INBOX.
    app.allow_all(&account, &["fake"]);
    let rule = app.policy.list_rules(Some(account.id)).unwrap().remove(0);

    let response = app
        .post_form(
            &format!("/accounts/{}/rules", account.id),
            &format!("rule_id={}&sender=&folder=INBOX&provider=fake", rule.id),
        )
        .await;
    assert_status(&response, StatusCode::SEE_OTHER);

    let rules = app.policy.list_rules(Some(account.id)).unwrap();
    assert_eq!(rules.len(), 1, "the account-wide rule is gone: {rules:?}");
    assert_eq!(rules[0].id, rule.id, "edited in place");
    assert_eq!(rules[0].folder_pattern.as_deref(), Some("INBOX"));
    // Mail outside INBOX is no longer open to `fake`.
    assert!(
        !app.policy
            .evaluate(account.id, "a@example.org", "Secret")
            .unwrap()
            .is_allowed()
    );
    // And stored mail was re-evaluated.
    let message = app.add_message(&account, "a@example.org", "Hello", "body", 5);
    assert!(!message.ai_blocked, "INBOX mail stays allowed");
}

#[tokio::test]
async fn editing_a_sender_rule_to_another_sender_removes_the_first_sender() {
    let app = MailHarness::new();
    let account = app.add_account("work");
    app.policy
        .upsert_rule(&gleaner_mail::NewRule {
            account_id: account.id,
            sender_pattern: Some("@a.com".to_owned()),
            folder_pattern: None,
            providers: vec!["fake".to_owned()],
        })
        .unwrap();
    let rule = app.policy.list_rules(Some(account.id)).unwrap().remove(0);

    app.post_form(
        &format!("/accounts/{}/rules", account.id),
        &format!("rule_id={}&sender=%40b.com&folder=&provider=fake", rule.id),
    )
    .await;

    assert!(
        !app.policy
            .evaluate(account.id, "x@a.com", "INBOX")
            .unwrap()
            .is_allowed()
    );
    assert!(
        app.policy
            .evaluate(account.id, "x@b.com", "INBOX")
            .unwrap()
            .is_allowed()
    );
    assert_eq!(app.rule_count(&account), 1);
}

#[tokio::test]
async fn editing_a_rule_of_another_account_or_a_missing_one_is_a_404_and_changes_nothing() {
    let app = MailHarness::new();
    let work = app.add_account("work");
    let home = app.add_account("home");
    app.allow_all(&work, &["fake"]);
    let rule = app.policy.list_rules(Some(work.id)).unwrap().remove(0);

    let foreign = app
        .post_form(
            &format!("/accounts/{}/rules", home.id),
            &format!("rule_id={}&sender=&folder=INBOX&provider=other", rule.id),
        )
        .await;
    assert_status(&foreign, StatusCode::NOT_FOUND);
    let missing = app
        .post_form(
            &format!("/accounts/{}/rules", work.id),
            "rule_id=9999&sender=&folder=INBOX&provider=other",
        )
        .await;
    assert_status(&missing, StatusCode::NOT_FOUND);
    let junk = app
        .post_form(
            &format!("/accounts/{}/rules", work.id),
            "rule_id=abc&sender=&folder=INBOX&provider=other",
        )
        .await;
    assert_status(&junk, StatusCode::NOT_FOUND);

    assert_eq!(app.policy.list_rules(Some(work.id)).unwrap(), vec![rule]);
    assert_eq!(app.rule_count(&home), 0);
}

#[tokio::test]
async fn a_refused_edit_keeps_the_form_in_edit_mode() {
    let app = MailHarness::new();
    let account = app.add_account("work");
    app.allow_all(&account, &["fake"]);
    let rule = app.policy.list_rules(Some(account.id)).unwrap().remove(0);

    let response = app
        .post_form(
            &format!("/accounts/{}/rules", account.id),
            &format!(
                "rule_id={}&sender=bad+pattern&folder=&provider=fake",
                rule.id
            ),
        )
        .await;
    assert_status(&response, StatusCode::UNPROCESSABLE_ENTITY);
    let page = text(response).await;
    assert!(page.contains("Kuralı düzenle"), "{page}");
    assert!(page.contains(&format!(r#"name="rule_id" value="{}""#, rule.id)));
    assert_eq!(app.policy.list_rules(Some(account.id)).unwrap(), vec![rule]);
}
