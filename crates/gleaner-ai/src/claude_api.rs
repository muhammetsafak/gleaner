//! Adapter for the Anthropic Messages API.
//!
//! Structured output uses a forced tool call: the schema becomes the input schema of a
//! single `respond` tool and the model must call it, which yields a JSON document instead
//! of prose. The API key is read from the OS keyring on every call and is only ever sent in
//! the `x-api-key` header, marked sensitive.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use gleaner_core::Secrets;
use gleaner_core::config::ProviderConfig;
use gleaner_core::secrets::keys;
use reqwest::header::{HeaderValue, RETRY_AFTER};
use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::provider::{AiError, AiProvider, CallPolicy, Request, Response, Usage};
use crate::schema::{self, Output, Prepared};

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const API_VERSION: &str = "2023-06-01";
const TOOL_NAME: &str = "respond";
/// Wrapper property used when the requested schema is not an object, because tool input
/// schemas must be objects.
const WRAP_KEY: &str = "value";
const MAX_ERROR_MESSAGE_CHARS: usize = 200;

/// Talks to `POST {base_url}/v1/messages`.
pub struct ClaudeApiProvider {
    name: String,
    model: String,
    endpoint: Url,
    secrets: Secrets,
    client: Client,
    policy: CallPolicy,
}

impl fmt::Debug for ClaudeApiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaudeApiProvider")
            .field("name", &self.name)
            .field("model", &self.model)
            .field("endpoint", &self.endpoint.as_str())
            .finish_non_exhaustive()
    }
}

impl ClaudeApiProvider {
    /// Builds the provider from its config entry. `model` is required. A custom `base_url`
    /// must use https unless it points at the local machine, so the API key never crosses
    /// the network in clear text.
    pub fn new(name: &str, config: &ProviderConfig, secrets: Secrets) -> Result<Self, AiError> {
        let model = config
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .ok_or_else(|| AiError::Config(format!("ai.providers.{name}.model is required")))?;
        let base = config.base_url.as_deref().unwrap_or(DEFAULT_BASE_URL);
        let endpoint = messages_endpoint(base)
            .map_err(|reason| AiError::Config(format!("ai.providers.{name}.base_url {reason}")))?;
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            // The Messages API never redirects. Following one would carry `x-api-key` (which
            // reqwest does not strip) to wherever the redirect points, over any scheme.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| AiError::Config(format!("cannot build the HTTP client: {error}")))?;
        Ok(Self {
            name: name.to_owned(),
            model: model.to_owned(),
            endpoint,
            secrets,
            client,
            policy: CallPolicy::from_config(config),
        })
    }

    /// Replaces the timeout/retry policy (tests use a short backoff).
    pub fn with_policy(mut self, policy: CallPolicy) -> Self {
        self.policy = policy;
        self
    }

    async fn api_key(&self) -> Result<String, AiError> {
        let secrets = self.secrets.clone();
        let key_name = keys::provider_api_key(&self.name);
        let stored = tokio::task::spawn_blocking(move || secrets.get(&key_name))
            .await
            .map_err(|error| AiError::Secrets(error.to_string()))?
            .map_err(|error| AiError::Secrets(error.to_string()))?;
        stored
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty())
            .ok_or_else(|| AiError::MissingApiKey(self.name.clone()))
    }

    fn body(&self, request: &Request, wrapped: bool) -> Value {
        let mut body = json!({
            "model": self.model,
            "max_tokens": request.max_tokens,
            "messages": [{"role": "user", "content": request.prompt}],
        });
        if let Some(system) = &request.system {
            body["system"] = json!(system);
        }
        if let Some(schema) = &request.schema {
            let input_schema = if wrapped {
                json!({
                    "type": "object",
                    "properties": {WRAP_KEY: schema},
                    "required": [WRAP_KEY],
                })
            } else {
                schema.clone()
            };
            body["tools"] = json!([{
                "name": TOOL_NAME,
                "description": "Return the answer as a JSON document.",
                "input_schema": input_schema,
            }]);
            body["tool_choice"] = json!({"type": "tool", "name": TOOL_NAME});
        }
        body
    }

    async fn attempt(&self, api_key: &HeaderValue, body: &Value) -> Result<ApiResponse, AiError> {
        let response = self
            .client
            .post(self.endpoint.clone())
            .header("x-api-key", api_key.clone())
            .header("anthropic-version", API_VERSION)
            .json(body)
            .send()
            .await
            .map_err(|error| AiError::Transport(error.without_url().to_string()))?;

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
        Err(http_error(status, retry_after, &text))
    }

    fn interpret(
        &self,
        prepared: &Prepared,
        wrapped: bool,
        api: ApiResponse,
    ) -> Result<Response, AiError> {
        let mut text = String::new();
        let mut tool_input = None;
        for block in api.content {
            match block {
                Block::Text { text: part } => text.push_str(&part),
                Block::ToolUse { name, input } if name == TOOL_NAME && tool_input.is_none() => {
                    tool_input = Some(input);
                }
                Block::ToolUse { .. } | Block::Other => {}
            }
        }

        let output = if prepared.has_schema() {
            match tool_input {
                Some(input) if wrapped => match input.get(WRAP_KEY) {
                    Some(value) => Output::Json(value.clone()),
                    None => {
                        return Err(AiError::SchemaViolation(format!(
                            "/{WRAP_KEY} is missing from the tool input"
                        )));
                    }
                },
                Some(input) => Output::Json(input),
                // The model answered in prose despite the forced tool call; try the text.
                None => Output::Text(text),
            }
        } else if text.trim().is_empty() {
            return Err(AiError::BadResponse("the answer contains no text".into()));
        } else {
            Output::Text(text)
        };

        let (text, json) = prepared.finish(output)?;
        Ok(Response {
            text,
            json,
            provider: self.name.clone(),
            model: Some(api.model.unwrap_or_else(|| self.model.clone())),
            usage: api.usage.map(|usage| Usage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
            }),
        })
    }
}

#[async_trait]
impl AiProvider for ClaudeApiProvider {
    fn name(&self) -> &str {
        &self.name
    }

    async fn complete(&self, request: &Request) -> Result<Response, AiError> {
        let prepared = schema::prepare(request)?;
        let wrapped = request
            .schema
            .as_ref()
            .is_some_and(|schema| schema.get("type").and_then(Value::as_str) != Some("object"));
        let key = self.api_key().await?;
        let mut header = HeaderValue::from_str(&key).map_err(|_| {
            AiError::Config("the stored API key contains invalid characters".into())
        })?;
        header.set_sensitive(true);
        let body = self.body(request, wrapped);

        let api = self
            .policy
            .run(&self.name, || self.attempt(&header, &body))
            .await?;
        self.interpret(&prepared, wrapped, api)
    }
}

fn messages_endpoint(base: &str) -> Result<Url, String> {
    let url = Url::parse(base.trim()).map_err(|_| "is not a valid URL".to_owned())?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    match url.scheme() {
        "https" => {}
        "http" if local => {}
        _ => return Err("must use https (http is only allowed for localhost)".to_owned()),
    }
    let path = format!("{}/v1/messages", url.path().trim_end_matches('/'));
    url.join(&path).map_err(|_| "is not a valid URL".to_owned())
}

fn http_error(status: StatusCode, retry_after: Option<Duration>, body: &str) -> AiError {
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return AiError::Auth(status.as_u16());
    }
    let message = serde_json::from_str::<ApiErrorBody>(body)
        .map(|parsed| format!("{}: {}", parsed.error.kind, parsed.error.message))
        .unwrap_or_else(|_| status.canonical_reason().unwrap_or("error").to_owned());
    AiError::Http {
        status: status.as_u16(),
        message: message.chars().take(MAX_ERROR_MESSAGE_CHARS).collect(),
        retry_after,
    }
}

#[derive(Deserialize)]
struct ApiResponse {
    #[serde(default)]
    content: Vec<Block>,
    model: Option<String>,
    usage: Option<ApiUsage>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
    Text {
        text: String,
    },
    ToolUse {
        name: String,
        input: Value,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct ApiUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
}

#[derive(Deserialize)]
struct ApiErrorBody {
    error: ApiErrorDetail,
}

#[derive(Deserialize)]
struct ApiErrorDetail {
    #[serde(rename = "type")]
    kind: String,
    message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_defaults_and_scheme_rules() {
        assert_eq!(
            messages_endpoint(DEFAULT_BASE_URL).unwrap().as_str(),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            messages_endpoint("http://127.0.0.1:8080/")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:8080/v1/messages"
        );
        assert_eq!(
            messages_endpoint("https://proxy.example/anthropic/")
                .unwrap()
                .as_str(),
            "https://proxy.example/anthropic/v1/messages"
        );
        assert!(messages_endpoint("http://api.example.com").is_err());
        assert!(messages_endpoint("not a url").is_err());
    }
}
