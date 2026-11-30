//! `OllamaProvider` against a wiremock server: request and response mapping, structured
//! output, error mapping, and the case where the server is not running.

use std::net::TcpListener;
use std::time::{Duration, Instant};

use gleaner_ai::{AiError, AiProvider, CallPolicy, OllamaProvider, Registry, Request, Task};
use gleaner_core::config::{ProviderConfig, ProviderKind};
use gleaner_core::{Config, Secrets};
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn config_for(base_url: String) -> ProviderConfig {
    ProviderConfig {
        kind: ProviderKind::Ollama,
        model: Some("llama-test".to_owned()),
        base_url: Some(base_url),
        command: None,
        timeout_secs: 5,
        max_retries: 2,
    }
}

fn provider(server: &MockServer) -> OllamaProvider {
    OllamaProvider::new("local", &config_for(server.uri()))
        .unwrap()
        .with_policy(
            CallPolicy::new(Duration::from_secs(5), 2).with_base_delay(Duration::from_millis(1)),
        )
}

fn reply(content: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "model": "llama-test:latest",
        "created_at": "2026-01-01T00:00:00Z",
        "message": {"role": "assistant", "content": content},
        "done": true,
        "done_reason": "stop",
        "prompt_eval_count": 14,
        "eval_count": 6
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
        .and(path("/api/chat"))
        .and(body_partial_json(json!({
            "model": "llama-test",
            "stream": false,
            "options": {"num_predict": 256},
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
    assert_eq!(response.provider, "local");
    assert_eq!(response.model.as_deref(), Some("llama-test:latest"));
    let usage = response.usage.unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (14, 6));
    // No schema, so no format is sent.
    assert!(received_bodies(&server).await[0].get("format").is_none());
}

#[tokio::test]
async fn structured_output_passes_the_schema_as_format() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(reply("{\"priority\": \"high\"}"))
        .expect(1)
        .mount(&server)
        .await;

    let request = Request::new(Task::MailClassify, "Classify.")
        .with_system("You classify mail.")
        .with_schema(classify_schema());
    let response = provider(&server).complete(&request).await.unwrap();

    assert_eq!(response.json.unwrap(), json!({"priority": "high"}));
    let body = &received_bodies(&server).await[0];
    assert_eq!(body["format"], classify_schema());
    // The schema is repeated in the system message, after the caller's own instructions.
    let system = body["messages"][0]["content"].as_str().unwrap();
    assert!(system.starts_with("You classify mail."), "{system}");
    assert!(system.contains("\"priority\""), "{system}");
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
    let format = &received_bodies(&server).await[0]["format"];
    assert_eq!(format["type"], "object");
    assert_eq!(format["properties"]["value"], schema);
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
async fn an_answer_cut_off_at_the_token_limit_is_an_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "message": {"role": "assistant", "content": "{\"priority\": \"hi"},
            "done": true,
            "done_reason": "length"
        })))
        .mount(&server)
        .await;

    let request = Request::new(Task::MailClassify, "Classify.").with_schema(classify_schema());
    let error = provider(&server).complete(&request).await.unwrap_err();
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
async fn an_unknown_model_points_at_ollama_pull() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(404)
                .set_body_json(json!({"error": "model \"llama-test\" not found"})),
        )
        // A missing model is not transient.
        .expect(1)
        .mount(&server)
        .await;

    let error = provider(&server)
        .complete(&Request::new(Task::Digest, "Digest."))
        .await
        .unwrap_err();
    match error {
        AiError::Http {
            status: 404,
            message,
            ..
        } => {
            assert!(message.contains("not found"), "{message}");
            assert!(message.contains("ollama pull llama-test"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn retries_server_errors_then_succeeds() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({"error": "busy"})))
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
async fn an_error_inside_a_200_response_is_reported() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"error": "model runner has stopped"})),
        )
        .mount(&server)
        .await;

    let error = provider(&server)
        .complete(&Request::new(Task::Digest, "Digest."))
        .await
        .unwrap_err();
    assert!(matches!(error, AiError::BadResponse(_)), "{error:?}");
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

/// A loopback port nothing listens on.
fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

#[tokio::test]
async fn a_refused_connection_says_the_server_is_not_running() {
    let port = closed_port();
    let provider = OllamaProvider::new("local", &config_for(format!("http://127.0.0.1:{port}")))
        .unwrap()
        // A long backoff proves the refusal is not retried.
        .with_policy(
            CallPolicy::new(Duration::from_secs(5), 2).with_base_delay(Duration::from_secs(10)),
        );

    let started = Instant::now();
    let error = provider
        .complete(&Request::new(Task::Digest, "Digest."))
        .await
        .unwrap_err();

    assert!(started.elapsed() < Duration::from_secs(5));
    match &error {
        AiError::ProviderUnavailable { name, reason } => {
            assert_eq!(name, "local");
            assert!(reason.contains(&format!("127.0.0.1:{port}")), "{reason}");
            assert!(reason.contains("ollama serve"), "{reason}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn construction_rejects_unsafe_or_incomplete_config() {
    let mut no_model = config_for("http://127.0.0.1:11434".to_owned());
    no_model.model = None;
    let error = OllamaProvider::new("local", &no_model).unwrap_err();
    assert!(matches!(error, AiError::Config(_)));

    let cleartext = config_for("http://ollama.example.com:11434".to_owned());
    let error = OllamaProvider::new("local", &cleartext).unwrap_err();
    assert!(matches!(error, AiError::Config(_)));

    // The default base URL is the local server.
    let mut default_url = config_for(String::new());
    default_url.base_url = None;
    OllamaProvider::new("local", &default_url).unwrap();
}

#[tokio::test]
async fn redirects_are_not_followed() {
    let elsewhere = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(reply("should never be reached"))
        .expect(0)
        .mount(&elsewhere)
        .await;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(307)
                .insert_header("location", format!("{}/api/chat", elsewhere.uri())),
        )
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
async fn the_registry_builds_and_routes_an_ollama_entry() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(reply("routed"))
        .expect(1)
        .mount(&server)
        .await;

    let toml = format!(
        r#"
        [ai.providers.local]
        kind = "ollama"
        model = "llama-test"
        base_url = "{}"
        max_retries = 0

        [ai.tasks]
        digest = "local"
        "#,
        server.uri()
    );
    let config = Config::from_toml_str(&toml, "test").unwrap();
    let registry = Registry::from_config(&config.ai, &Secrets::in_memory()).unwrap();
    assert!(registry.unavailable().is_empty());

    let response = registry
        .complete(&Request::new(Task::Digest, "Digest."))
        .await
        .unwrap();
    assert_eq!(response.text, "routed");
    assert_eq!(response.provider, "local");
}

#[tokio::test]
async fn an_ollama_entry_without_a_model_is_unavailable_in_the_registry() {
    let config = Config::from_toml_str(
        r#"
        [ai.providers.local]
        kind = "ollama"

        [ai.tasks]
        digest = "local"
        "#,
        "test",
    )
    .unwrap();
    let registry = Registry::from_config(&config.ai, &Secrets::in_memory()).unwrap();
    let error = registry
        .complete(&Request::new(Task::Digest, "Digest."))
        .await
        .unwrap_err();
    assert!(
        matches!(error, AiError::ProviderUnavailable { .. }),
        "{error:?}"
    );
}
