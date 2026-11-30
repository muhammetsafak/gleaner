//! Config-driven provider registry and task routing.

use std::sync::Arc;

use gleaner_ai::{AiError, FakeProvider, Registry, Request, Task};
use gleaner_core::{Config, Secrets};
use serde_json::json;

fn registry(toml: &str) -> Result<Registry, AiError> {
    let config = Config::from_toml_str(toml, "test").expect("test config must parse");
    Registry::from_config(&config.ai, &Secrets::in_memory())
}

const TWO_FAKES: &str = r#"
    [ai.providers.local]
    kind = "fake"

    [ai.providers.cloud]
    kind = "fake"

    [ai.tasks]
    mail_classify = "local"
    mail_summarize = "local"
    feed_score = "cloud"
"#;

#[tokio::test]
async fn tasks_reach_the_provider_they_are_routed_to() {
    let registry = registry(TWO_FAKES).unwrap();
    assert_eq!(registry.route_of(Task::MailClassify), Some("local"));
    assert_eq!(registry.route_of(Task::FeedScore), Some("cloud"));

    let classify = registry
        .complete(&Request::new(Task::MailClassify, "mail"))
        .await
        .unwrap();
    let score = registry
        .complete(&Request::new(Task::FeedScore, "headline"))
        .await
        .unwrap();
    assert_eq!(classify.provider, "local");
    assert_eq!(score.provider, "cloud");
}

#[tokio::test]
async fn a_task_without_a_route_is_refused_not_defaulted() {
    let registry = registry(TWO_FAKES).unwrap();
    for task in [Task::MailDraft, Task::Digest] {
        let error = registry
            .complete(&Request::new(task, "x"))
            .await
            .unwrap_err();
        assert!(
            matches!(error, AiError::TaskNotRouted(t) if t == task),
            "{error:?}"
        );
    }
    assert!(registry.route_of(Task::Digest).is_none());
}

#[test]
fn an_empty_config_routes_nothing() {
    let registry = registry("").unwrap();
    assert_eq!(registry.provider_names().count(), 0);
    assert!(matches!(
        registry.provider_for(Task::Digest),
        Err(AiError::TaskNotRouted(Task::Digest))
    ));
}

#[test]
fn unknown_task_names_in_the_config_are_rejected() {
    let error = registry(
        r#"
        [ai.providers.local]
        kind = "fake"
        [ai.tasks]
        mail_delete = "local"
        "#,
    )
    .unwrap_err();
    assert!(matches!(error, AiError::UnknownTask(name) if name == "mail_delete"));
}

#[tokio::test]
async fn providers_that_cannot_be_built_report_why_when_used() {
    let registry = registry(
        r#"
        [ai.providers.gpt]
        kind = "openai"

        [ai.providers.cloud]
        kind = "claude_api"

        [ai.providers.local]
        kind = "fake"

        [ai.tasks]
        feed_score = "gpt"
        mail_classify = "cloud"
        digest = "local"
        "#,
    )
    .expect("one broken provider must not fail the registry");

    let mut unavailable: Vec<_> = registry.unavailable().into_iter().map(|(n, _)| n).collect();
    unavailable.sort_unstable();
    assert_eq!(unavailable, ["cloud", "gpt"]);

    for task in [Task::FeedScore, Task::MailClassify] {
        let error = registry
            .complete(&Request::new(task, "x"))
            .await
            .unwrap_err();
        assert!(
            matches!(error, AiError::ProviderUnavailable { .. }),
            "{error:?}"
        );
    }
    // The healthy provider still works.
    registry
        .complete(&Request::new(Task::Digest, "x"))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_claude_cli_entry_builds_without_a_model() {
    let registry = registry(
        r#"
        [ai.providers.sub]
        kind = "claude_cli"
        command = "definitely-not-installed-claude"
        timeout_secs = 5
        max_retries = 0

        [ai.tasks]
        digest = "sub"
        "#,
    )
    .unwrap();
    assert!(registry.unavailable().is_empty());
    // Built fine, but the executable is missing: the error is a process error.
    let error = registry
        .complete(&Request::new(Task::Digest, "x"))
        .await
        .unwrap_err();
    assert!(matches!(error, AiError::Process(_)), "{error:?}");
}

#[tokio::test]
async fn manually_registered_providers_route_like_configured_ones() {
    let fake = FakeProvider::new("probe");
    let mut registry = Registry::new();
    registry.insert(Arc::new(fake.clone()));
    registry.route(Task::Digest, "probe").unwrap();
    assert!(matches!(
        registry.route(Task::FeedScore, "ghost"),
        Err(AiError::UnknownProvider(_))
    ));

    let schema =
        json!({"type": "object", "required": ["n"], "properties": {"n": {"type": "integer"}}});
    let response = registry
        .complete(&Request::new(Task::Digest, "x").with_schema(schema))
        .await
        .unwrap();
    assert_eq!(response.json.unwrap(), json!({"n": 0}));
    assert_eq!(fake.calls(), 1);
    assert_eq!(registry.provider("probe").unwrap().name(), "probe");
}
