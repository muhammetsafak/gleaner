//! Adapter for the OpenAI Chat Completions API (and compatible endpoints).
//!
//! Structured output uses `response_format` of type `json_schema`. The API key is read from
//! the OS keyring on every call and is only ever sent in the `Authorization` header, marked
//! sensitive.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use gleaner_core::Secrets;
use gleaner_core::config::ProviderConfig;
use gleaner_core::secrets::keys;
use reqwest::header::{AUTHORIZATION, HeaderValue, RETRY_AFTER};
use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::provider::{AiError, AiProvider, CallPolicy, Request, Response, Usage};
use crate::schema::{self, Output, Prepared};

const DEFAULT_BASE_URL: &str = "https://api.openai.com";
/// Name of the response format.
const FORMAT_NAME: &str = "respond";
/// Wrapper property used when the requested schema is not an object, because the root of a
/// `json_schema` response format must be an object.
const WRAP_KEY: &str = "value";
const MAX_ERROR_MESSAGE_CHARS: usize = 200;

/// Talks to `POST {base_url}/v1/chat/completions`.
pub struct OpenAiProvider {
    name: String,
    model: String,
    endpoint: Url,
    secrets: Secrets,
    client: Client,
    policy: CallPolicy,
}

impl fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiProvider")
            .field("name", &self.name)
            .field("model", &self.model)
            .field("endpoint", &self.endpoint.as_str())
            .finish_non_exhaustive()
    }
}

impl OpenAiProvider {
    /// Builds the provider from its config entry. `model` is required. A custom `base_url`
    /// (an OpenAI-compatible server) must use https unless it points at the local machine,
    /// so the API key never crosses the network in clear text.
    pub fn new(name: &str, config: &ProviderConfig, secrets: Secrets) -> Result<Self, AiError> {
        let model = config
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .ok_or_else(|| AiError::Config(format!("ai.providers.{name}.model is required")))?;
        let base = config.base_url.as_deref().unwrap_or(DEFAULT_BASE_URL);
        let endpoint = completions_endpoint(base)
            .map_err(|reason| AiError::Config(format!("ai.providers.{name}.base_url {reason}")))?;
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            // Following a redirect would carry the bearer token to wherever it points.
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
        let mut messages = Vec::with_capacity(2);
        if let Some(system) = &request.system {
            messages.push(json!({"role": "system", "content": system}));
        }
        messages.push(json!({"role": "user", "content": request.prompt}));
        let mut body = json!({
            "model": self.model,
            "max_completion_tokens": request.max_tokens,
            "messages": messages,
        });
        if let Some(schema) = &request.schema {
            // Not `strict`: strict mode only accepts a narrow schema subset, and the answer
            // is validated against the full schema here anyway.
            body["response_format"] = json!({
                "type": "json_schema",
                "json_schema": {
                    "name": FORMAT_NAME,
                    "schema": wrap_schema(schema, wrapped),
                    "strict": false,
                },
            });
        }
        body
    }

    async fn attempt(&self, api_key: &HeaderValue, body: &Value) -> Result<ApiResponse, AiError> {
        let response = self
            .client
            .post(self.endpoint.clone())
            .header(AUTHORIZATION, api_key.clone())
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
        let choice = api
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| AiError::BadResponse("the answer contains no choices".into()))?;
        if choice
            .message
            .refusal
            .as_deref()
            .is_some_and(|refusal| !refusal.trim().is_empty())
        {
            return Err(AiError::BadResponse("the model refused to answer".into()));
        }
        let content = choice.message.content.unwrap_or_default();

        let output = if prepared.has_schema() {
            if choice.finish_reason.as_deref() == Some("length") {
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
        Ok(Response {
            text,
            json,
            provider: self.name.clone(),
            model: Some(api.model.unwrap_or_else(|| self.model.clone())),
            usage: api.usage.map(|usage| Usage {
                input_tokens: usage.prompt_tokens,
                output_tokens: usage.completion_tokens,
            }),
        })
    }
}

#[async_trait]
impl AiProvider for OpenAiProvider {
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
        let mut header = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| {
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

fn wrap_schema(schema: &Value, wrapped: bool) -> Value {
    if wrapped {
        json!({
            "type": "object",
            "properties": {WRAP_KEY: schema},
            "required": [WRAP_KEY],
            "additionalProperties": false,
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

fn completions_endpoint(base: &str) -> Result<Url, String> {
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
    let path = format!("{}/v1/chat/completions", url.path().trim_end_matches('/'));
    // `set_path`, not `join`: a path starting with `//` would be read by `join` as a
    // scheme-relative URL and swap the host that was just checked.
    url.set_path(&path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

fn http_error(status: StatusCode, retry_after: Option<Duration>, body: &str) -> AiError {
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return AiError::Auth(status.as_u16());
    }
    let message = serde_json::from_str::<ApiErrorBody>(body)
        .map(|parsed| match parsed.error.kind {
            Some(kind) => format!("{kind}: {}", parsed.error.message),
            None => parsed.error.message,
        })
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
    choices: Vec<Choice>,
    model: Option<String>,
    usage: Option<ApiUsage>,
}

#[derive(Deserialize)]
struct Choice {
    message: ChoiceMessage,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ChoiceMessage {
    content: Option<String>,
    refusal: Option<String>,
}

#[derive(Deserialize)]
struct ApiUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
}

#[derive(Deserialize)]
struct ApiErrorBody {
    error: ApiErrorDetail,
}

#[derive(Deserialize)]
struct ApiErrorDetail {
    #[serde(rename = "type")]
    kind: Option<String>,
    message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_defaults_and_scheme_rules() {
        assert_eq!(
            completions_endpoint(DEFAULT_BASE_URL).unwrap().as_str(),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            completions_endpoint("http://127.0.0.1:8080/")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:8080/v1/chat/completions"
        );
        assert_eq!(
            completions_endpoint("https://proxy.example/openai/")
                .unwrap()
                .as_str(),
            "https://proxy.example/openai/v1/chat/completions"
        );
        assert!(completions_endpoint("http://api.example.com").is_err());
        assert!(completions_endpoint("https://user:pw@api.example.com").is_err());
        assert!(completions_endpoint("not a url").is_err());
    }

    #[test]
    fn a_double_slash_path_cannot_change_the_host() {
        let endpoint = completions_endpoint("http://localhost//evil.example").unwrap();
        assert_eq!(endpoint.host_str(), Some("localhost"));
        assert_eq!(endpoint.scheme(), "http");
        assert_eq!(
            endpoint.as_str(),
            "http://localhost//evil.example/v1/chat/completions"
        );
        let endpoint = completions_endpoint("http://127.0.0.1//10.0.0.5:11434").unwrap();
        assert_eq!(endpoint.host_str(), Some("127.0.0.1"));
    }
}
