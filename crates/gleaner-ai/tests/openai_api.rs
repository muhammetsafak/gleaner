//! `OpenAiProvider` against a wiremock server: request and response mapping, structured
//! output, retries, error mapping and key handling.

use std::time::{Duration, Instant};

use gleaner_ai::{AiError, AiProvider, CallPolicy, OpenAiProvider, Registry, Request, Task};
use gleaner_core::config::{ProviderConfig, ProviderKind};
use gleaner_core::secrets::keys;
use gleaner_core::{Config, Secrets};
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const API_KEY: &str = "sk-test-key-1234567890";

fn config(server: &MockServer) -> ProviderConfig {
    ProviderConfig {
        kind: ProviderKind::Openai,
        model: Some("gpt-test-model".to_owned()),
        base_url: Some(server.uri()),
        command: None,
        timeout_secs: 5,
        max_retries: 2,
    }
}

fn secrets_with_key() -> Secrets {
    let secrets = Secrets::in_memory();
    secrets
        .set(&keys::provider_api_key("gpt"), API_KEY)
        .unwrap();
    secrets
}

fn provider(server: &MockServer) -> OpenAiProvider {
    OpenAiProvider::new("gpt", &config(server), secrets_with_key())
        .unwrap()
        .with_policy(
            CallPolicy::new(Duration::from_secs(5), 2).with_base_delay(Duration::from_millis(1)),
        )
}

fn reply(content: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "model": "gpt-test-model-2026-01-01",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content, "refusal": null},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 12, "completion_tokens": 5, "total_tokens": 17}
    }))
}

fn classify_schema() -> Value {
    json!({
        "type": "object",
        "properties": {"priority": {"enum": ["high", "normal", "low"]}},
        "required": ["priority"],
        "additionalProperties": false
    })
}

async fn received_bodies(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect()
}

#[tokio::test]
async fn maps_the_request_and_a_text_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header(
            "authorization",
            format!("Bearer {API_KEY}").as_str(),
        ))
        .and(body_partial_json(json!({
            "model": "gpt-test-model",
            "max_completion_tokens": 256,
            "messages": [
                {"role": "system", "content": "You summarize mail."},
                {"role": "user", "content": "Summarize this."}
            ]
        })))
        .respond_with(reply("A short summary."))
        .expect(1)
        .mount(&server)
        .await;

    let request = Request::new(Task::MailSummarize, "Summarize this.")
        .with_system("You summarize mail.")
        .with_max_tokens(256);
    let response = provider(&server).complete(&request).await.unwrap();

    assert_eq!(response.text, "A short summary.");
    assert!(response.json.is_none());
    assert_eq!(response.provider, "gpt");
    assert_eq!(response.model.as_deref(), Some("gpt-test-model-2026-01-01"));
    let usage = response.usage.unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (12, 5));
    // No schema, so no response format is sent.
    assert!(
        received_bodies(&server).await[0]
            .get("response_format")
            .is_none()
    );
}

#[tokio::test]
async fn structured_output_sends_a_json_schema_response_format() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(reply("{\"priority\": \"high\"}"))
        .expect(1)
        .mount(&server)
        .await;

    let request = Request::new(Task::MailClassify, "Classify.").with_schema(classify_schema());
    let response = provider(&server).complete(&request).await.unwrap();

    assert_eq!(response.json.unwrap(), json!({"priority": "high"}));
    let body = &received_bodies(&server).await[0];
    assert_eq!(body["response_format"]["type"], "json_schema");
    assert_eq!(body["response_format"]["json_schema"]["name"], "respond");
    assert_eq!(
        body["response_format"]["json_schema"]["schema"],
        classify_schema()
    );
    // No system message when the request has none.
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn non_object_schemas_are_wrapped_and_unwrapped() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(reply("{\"value\": [1, 2, 3]}"))
        .mount(&server)
        .await;

    let schema = json!({"type": "array", "items": {"type": "integer"}});
    let request = Request::new(Task::FeedScore, "Score.").with_schema(schema.clone());
    let response = provider(&server).complete(&request).await.unwrap();

    assert_eq!(response.json.unwrap(), json!([1, 2, 3]));
    let sent = &received_bodies(&server).await[0]["response_format"]["json_schema"]["schema"];
    assert_eq!(sent["type"], "object");
    assert_eq!(sent["properties"]["value"], schema);
}

#[tokio::test]
async fn json_in_a_code_fence_is_accepted() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(reply("```json\n{\"priority\": \"low\"}\n```"))
        .mount(&server)
        .await;

    let request = Request::new(Task::MailClassify, "Classify.").with_schema(classify_schema());
    let response = provider(&server).complete(&request).await.unwrap();
    assert_eq!(response.json.unwrap(), json!({"priority": "low"}));
}

#[tokio::test]
async fn output_that_violates_the_schema_is_an_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(reply("{\"priority\": \"urgent!!\"}"))
        // Validation failures are not retried.
        .expect(1)
        .mount(&server)
        .await;

    let request = Request::new(Task::MailClassify, "Classify.").with_schema(classify_schema());
    let error = provider(&server).complete(&request).await.unwrap_err();

    assert!(matches!(error, AiError::SchemaViolation(_)), "{error:?}");
    assert!(!error.to_string().contains("urgent"), "{error}");
}

#[tokio::test]
async fn prose_instead_of_json_is_an_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(reply("I cannot do that."))
        .mount(&server)
        .await;

    let request = Request::new(Task::MailClassify, "Classify.").with_schema(classify_schema());
    let error = provider(&server).complete(&request).await.unwrap_err();
    assert!(matches!(error, AiError::OutputNotJson(_)), "{error:?}");
}

#[tokio::test]
async fn a_refusal_is_reported_without_its_text() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {"role": "assistant", "content": null, "refusal": "secret reason"},
                "finish_reason": "stop"
            }]
        })))
        .mount(&server)
        .await;

    let request = Request::new(Task::MailClassify, "Classify.").with_schema(classify_schema());
    let error = provider(&server).complete(&request).await.unwrap_err();
    assert!(matches!(error, AiError::BadResponse(_)), "{error:?}");
    assert!(!error.to_string().contains("secret reason"));
}

#[tokio::test]
async fn an_answer_cut_off_at_the_token_limit_is_an_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {"role": "assistant", "content": "{\"priority\": \"hi"},
                "finish_reason": "length"
            }]
        })))
        .mount(&server)
        .await;

    let request = Request::new(Task::MailClassify, "Classify.").with_schema(classify_schema());
    let error = provider(&server).complete(&request).await.unwrap_err();
    assert!(matches!(error, AiError::BadResponse(_)), "{error:?}");
}

#[tokio::test]
async fn an_empty_text_answer_is_an_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(reply("   "))
        .mount(&server)
        .await;
    let error = provider(&server)
        .complete(&Request::new(Task::Digest, "Digest."))
        .await
        .unwrap_err();
    assert!(matches!(error, AiError::BadResponse(_)), "{error:?}");
}

#[tokio::test]
async fn a_broken_schema_fails_before_any_request() {
    let server = MockServer::start().await;
    let request =
        Request::new(Task::MailClassify, "Classify.").with_schema(json!({"type": "not-a-type"}));
    let error = provider(&server).complete(&request).await.unwrap_err();
    assert!(matches!(error, AiError::InvalidSchema(_)), "{error:?}");
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn retries_server_errors_then_succeeds() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({
            "error": {"message": "The engine is overloaded", "type": "server_error"}
        })))
        .up_to_n_times(2)
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(reply("finally"))
        .expect(1)
        .mount(&server)
        .await;

    let response = provider(&server)
        .complete(&Request::new(Task::Digest, "Digest."))
        .await
        .unwrap();
    assert_eq!(response.text, "finally");
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn gives_up_when_retries_are_exhausted() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .expect(3)
        .mount(&server)
        .await;

    let error = provider(&server)
        .complete(&Request::new(Task::Digest, "Digest."))
        .await
        .unwrap_err();
    assert!(
        matches!(error, AiError::Http { status: 500, .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn rate_limit_honours_retry_after() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "1"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(reply("ok"))
        .mount(&server)
        .await;

    let started = Instant::now();
    provider(&server)
        .complete(&Request::new(Task::Digest, "Digest."))
        .await
        .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(900));
}

#[tokio::test]
async fn bad_credentials_and_bad_requests_are_not_retried() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": {"message": "Incorrect API key provided", "type": "invalid_request_error"}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let error = provider(&server)
        .complete(&Request::new(Task::Digest, "Digest."))
        .await
        .unwrap_err();
    assert!(matches!(error, AiError::Auth(401)), "{error:?}");

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"message": "max_completion_tokens is too large", "type": "invalid_request_error"}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let error = provider(&server)
        .complete(&Request::new(Task::Digest, "Digest."))
        .await
        .unwrap_err();
    match error {
        AiError::Http {
            status: 400,
            message,
            ..
        } => {
            assert!(message.contains("invalid_request_error"), "{message}");
            assert!(message.contains("too large"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn a_slow_server_times_out() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(reply("late").set_delay(Duration::from_secs(5)))
        .mount(&server)
        .await;

    let policy = CallPolicy::new(Duration::from_millis(200), 2);
    let error = provider(&server)
        .with_policy(policy)
        .complete(&Request::new(Task::Digest, "Digest."))
        .await
        .unwrap_err();
    assert!(matches!(error, AiError::Timeout(_)), "{error:?}");
}

#[tokio::test]
async fn a_missing_api_key_fails_without_a_request() {
    let server = MockServer::start().await;
    let provider = OpenAiProvider::new("gpt", &config(&server), Secrets::in_memory()).unwrap();
    let error = provider
        .complete(&Request::new(Task::Digest, "Digest."))
        .await
        .unwrap_err();
    assert!(matches!(error, AiError::MissingApiKey(name) if name == "gpt"));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn the_api_key_never_shows_up_in_errors_or_debug_output() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let provider = provider(&server);
    let error = provider
        .complete(&Request::new(Task::Digest, "Digest."))
        .await
        .unwrap_err();
    assert!(!format!("{error} {error:?} {provider:?}").contains(API_KEY));
}

#[tokio::test]
async fn construction_rejects_unsafe_or_incomplete_config() {
    let server = MockServer::start().await;

    let mut no_model = config(&server);
    no_model.model = None;
    let error = OpenAiProvider::new("gpt", &no_model, Secrets::in_memory()).unwrap_err();
    assert!(matches!(error, AiError::Config(_)));

    let mut cleartext = config(&server);
    cleartext.base_url = Some("http://api.example.com".to_owned());
    let error = OpenAiProvider::new("gpt", &cleartext, Secrets::in_memory()).unwrap_err();
    assert!(matches!(error, AiError::Config(_)));
}

#[tokio::test]
async fn redirects_are_not_followed_so_the_key_stays_put() {
    let elsewhere = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(reply("should never be reached"))
        .expect(0)
        .mount(&elsewhere)
        .await;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(307).insert_header(
            "location",
            format!("{}/v1/chat/completions", elsewhere.uri()),
        ))
        .expect(1)
        .mount(&server)
        .await;

    let error = provider(&server)
        .complete(&Request::new(Task::Digest, "Digest."))
        .await
        .unwrap_err();
    assert!(
        matches!(error, AiError::Http { status: 307, .. }),
        "{error:?}"
    );
    assert!(elsewhere.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn the_registry_builds_and_routes_an_openai_entry() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(reply("routed"))
        .expect(1)
        .mount(&server)
        .await;

    let toml = format!(
        r#"
        [ai.providers.gpt]
        kind = "openai"
        model = "gpt-test-model"
        base_url = "{}"
        max_retries = 0

        [ai.tasks]
        digest = "gpt"
        "#,
        server.uri()
    );
    let config = Config::from_toml_str(&toml, "test").unwrap();
    let registry = Registry::from_config(&config.ai, &secrets_with_key()).unwrap();
    assert!(registry.unavailable().is_empty());

    let response = registry
        .complete(&Request::new(Task::Digest, "Digest."))
        .await
        .unwrap();
    assert_eq!(response.text, "routed");
    assert_eq!(response.provider, "gpt");
}
