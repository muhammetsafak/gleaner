//! Adapter for a local (or self-hosted) Ollama server.
//!
//! Ollama keeps mail and feed content on the user's own machine, which makes it the
//! provider for sensitive accounts. Structured output passes the JSON Schema in the
//! `format` field of `/api/chat`. No credentials are involved.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use gleaner_core::config::ProviderConfig;
use reqwest::header::RETRY_AFTER;
use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::provider::{AiError, AiProvider, CallPolicy, Request, Response, Usage};
use crate::schema::{self, Output, Prepared};

const DEFAULT_BASE_URL: &str = "http://127.0.0.1:11434";
/// Wrapper property used when the requested schema is not an object.
const WRAP_KEY: &str = "value";
const MAX_ERROR_MESSAGE_CHARS: usize = 200;

/// Talks to `POST {base_url}/api/chat`.
pub struct OllamaProvider {
    name: String,
    model: String,
    endpoint: Url,
    /// `host:port`, for the "server is not running" message.
    authority: String,
    client: Client,
    policy: CallPolicy,
}

impl fmt::Debug for OllamaProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OllamaProvider")
            .field("name", &self.name)
            .field("model", &self.model)
            .field("endpoint", &self.endpoint.as_str())
            .finish_non_exhaustive()
    }
}

impl OllamaProvider {
    /// Builds the provider from its config entry. `model` is required. `base_url` defaults
    /// to the local server; a remote server must use https because the prompt carries mail
    /// content.
    pub fn new(name: &str, config: &ProviderConfig) -> Result<Self, AiError> {
        let model = config
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .ok_or_else(|| AiError::Config(format!("ai.providers.{name}.model is required")))?;
        let base = config.base_url.as_deref().unwrap_or(DEFAULT_BASE_URL);
        let endpoint = chat_endpoint(base)
            .map_err(|reason| AiError::Config(format!("ai.providers.{name}.base_url {reason}")))?;
        let authority = match (endpoint.host_str(), endpoint.port_or_known_default()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_owned(),
            _ => "the configured address".to_owned(),
        };
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| AiError::Config(format!("cannot build the HTTP client: {error}")))?;
        Ok(Self {
            name: name.to_owned(),
            model: model.to_owned(),
            endpoint,
            authority,
            client,
            policy: CallPolicy::from_config(config),
        })
    }

    /// Replaces the timeout/retry policy (tests use a short backoff).
    pub fn with_policy(mut self, policy: CallPolicy) -> Self {
        self.policy = policy;
        self
    }

    fn body(&self, request: &Request, wrapped: bool) -> Value {
        let mut system = request.system.clone();
        let mut format = None;
        if let Some(schema) = &request.schema {
            let schema = wrap_schema(schema, wrapped);
            // Small local models follow the schema much better when it is also in the text.
            let instruction = format!(
                "Answer only with a JSON document that satisfies this JSON Schema:\n{schema}"
            );
            system = Some(match system {
                Some(system) => format!("{system}\n\n{instruction}"),
                None => instruction,
            });
            format = Some(schema);
        }
        let mut messages = Vec::with_capacity(2);
        if let Some(system) = system {
            messages.push(json!({"role": "system", "content": system}));
        }
        messages.push(json!({"role": "user", "content": request.prompt}));
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "stream": false,
            "options": {"num_predict": request.max_tokens},
        });
        if let Some(format) = format {
            body["format"] = format;
        }
        body
    }

    async fn attempt(&self, body: &Value) -> Result<ApiResponse, AiError> {
        let response = self
            .client
            .post(self.endpoint.clone())
            .json(body)
            .send()
            .await
            .map_err(|error| self.transport_error(error))?;

        let status = response.status();
        if status.is_success() {
            return response
                .json::<ApiResponse>()
                .await
                .map_err(|error| AiError::BadResponse(error.without_url().to_string()));
        }
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        let text = response.text().await.unwrap_or_default();
        Err(http_error(status, retry_after, &text, &self.model))
    }

    /// A refused connection means the server is not running. That is reported as an
    /// unavailable provider with a hint instead of a bare transport error, and it is not
    /// retried: the server will not appear within the backoff. Any other connect failure
    /// (DNS, TLS certificate, connect timeout) keeps its real cause and stays a retryable
    /// transport error, so it is not mistaken for a stopped server.
    fn transport_error(&self, error: reqwest::Error) -> AiError {
        if error.is_connect() && connection_refused(&error) {
            return AiError::ProviderUnavailable {
                name: self.name.clone(),
                reason: format!(
                    "cannot connect to Ollama at {}; is the server running (`ollama serve`)?",
                    self.authority
                ),
            };
        }
        AiError::Transport(error_chain(error))
    }

    fn interpret(
        &self,
        prepared: &Prepared,
        wrapped: bool,
        api: ApiResponse,
    ) -> Result<Response, AiError> {
        if let Some(error) = api.error {
            return Err(AiError::BadResponse(truncate(&error)));
        }
        let content = api
            .message
            .map(|message| message.content)
            .unwrap_or_default();

        let output = if prepared.has_schema() {
            if api.done_reason.as_deref() == Some("length") {
                return Err(AiError::BadResponse(
                    "the answer was cut off at the token limit".into(),
                ));
            }
            if wrapped {
                unwrap_document(&content)?
            } else {
                Output::Text(content)
            }
        } else if content.trim().is_empty() {
            return Err(AiError::BadResponse("the answer contains no text".into()));
        } else {
            Output::Text(content)
        };

        let (text, json) = prepared.finish(output)?;
        let usage = match (api.prompt_eval_count, api.eval_count) {
            (None, None) => None,
            (input, output) => Some(Usage {
                input_tokens: input.unwrap_or(0),
                output_tokens: output.unwrap_or(0),
            }),
        };
        Ok(Response {
            text,
            json,
            provider: self.name.clone(),
            model: Some(api.model.unwrap_or_else(|| self.model.clone())),
            usage,
        })
    }
}

#[async_trait]
impl AiProvider for OllamaProvider {
    fn name(&self) -> &str {
        &self.name
    }

    async fn complete(&self, request: &Request) -> Result<Response, AiError> {
        let prepared = schema::prepare(request)?;
        let wrapped = request
            .schema
            .as_ref()
            .is_some_and(|schema| schema.get("type").and_then(Value::as_str) != Some("object"));
        let body = self.body(request, wrapped);

        let api = self.policy.run(&self.name, || self.attempt(&body)).await?;
        self.interpret(&prepared, wrapped, api)
    }
}

fn wrap_schema(schema: &Value, wrapped: bool) -> Value {
    if wrapped {
        json!({
            "type": "object",
            "properties": {WRAP_KEY: schema},
            "required": [WRAP_KEY],
        })
    } else {
        schema.clone()
    }
}

/// Pulls the wrapped value out of the model's `{"value": ...}` document.
fn unwrap_document(content: &str) -> Result<Output, AiError> {
    let document = schema::extract_json(content)?;
    match document.get(WRAP_KEY) {
        Some(value) => Ok(Output::Json(value.clone())),
        None => Err(AiError::SchemaViolation(format!(
            "/{WRAP_KEY} is missing from the answer"
        ))),
    }
}

fn chat_endpoint(base: &str) -> Result<Url, String> {
    let mut url = Url::parse(base.trim()).map_err(|_| "is not a valid URL".to_owned())?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("must not contain credentials".to_owned());
    }
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    match url.scheme() {
        "https" => {}
        "http" if local => {}
        _ => return Err("must use https (http is only allowed for localhost)".to_owned()),
    }
    let path = format!("{}/api/chat", url.path().trim_end_matches('/'));
    // `set_path`, not `join`: a path starting with `//` would be read by `join` as a
    // scheme-relative URL and swap the host that was just checked.
    url.set_path(&path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// The error and its sources, joined, without the request URL.
fn error_chain(error: reqwest::Error) -> String {
    let mut sources = String::new();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        sources.push_str(": ");
        sources.push_str(&cause.to_string());
        source = cause.source();
    }
    format!("{}{sources}", error.without_url())
}

/// Whether the failure is an OS-level "connection refused" (nothing listens on the port).
fn connection_refused(error: &reqwest::Error) -> bool {
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<std::io::Error>()
            && io.kind() == std::io::ErrorKind::ConnectionRefused
        {
            return true;
        }
        source = cause.source();
    }
    false
}

fn truncate(message: &str) -> String {
    message.chars().take(MAX_ERROR_MESSAGE_CHARS).collect()
}

fn http_error(
    status: StatusCode,
    retry_after: Option<Duration>,
    body: &str,
    model: &str,
) -> AiError {
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return AiError::Auth(status.as_u16());
    }
    let mut message = serde_json::from_str::<ApiErrorBody>(body)
        .map(|parsed| parsed.error)
        .unwrap_or_else(|_| status.canonical_reason().unwrap_or("error").to_owned());
    if status == StatusCode::NOT_FOUND {
        message.push_str(&format!(" (pull the model first: `ollama pull {model}`)"));
    }
    AiError::Http {
        status: status.as_u16(),
        message: truncate(&message),
        retry_after,
    }
}

#[derive(Deserialize)]
struct ApiResponse {
    model: Option<String>,
    message: Option<ApiMessage>,
    done_reason: Option<String>,
    prompt_eval_count: Option<u64>,
    eval_count: Option<u64>,
    /// Ollama can report a failure inside a 200 response when it happens mid-generation.
    error: Option<String>,
}

#[derive(Deserialize)]
struct ApiMessage {
    #[serde(default)]
    content: String,
}

#[derive(Deserialize)]
struct ApiErrorBody {
    error: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_defaults_and_scheme_rules() {
        assert_eq!(
            chat_endpoint(DEFAULT_BASE_URL).unwrap().as_str(),
            "http://127.0.0.1:11434/api/chat"
        );
        assert_eq!(
            chat_endpoint("http://localhost:11434/").unwrap().as_str(),
            "http://localhost:11434/api/chat"
        );
        assert_eq!(
            chat_endpoint("https://ollama.example/proxy")
                .unwrap()
                .as_str(),
            "https://ollama.example/proxy/api/chat"
        );
        assert!(chat_endpoint("http://192.168.1.20:11434").is_err());
        assert!(chat_endpoint("https://user:pw@ollama.example").is_err());
        assert!(chat_endpoint("not a url").is_err());
    }

    #[test]
    fn a_double_slash_path_cannot_change_the_host() {
        let endpoint = chat_endpoint("http://localhost//evil.example").unwrap();
        assert_eq!(endpoint.host_str(), Some("localhost"));
        assert_eq!(endpoint.scheme(), "http");
        assert_eq!(endpoint.as_str(), "http://localhost//evil.example/api/chat");
        let endpoint = chat_endpoint("http://127.0.0.1//10.0.0.5:11434").unwrap();
        assert_eq!(endpoint.host_str(), Some("127.0.0.1"));
    }
}
