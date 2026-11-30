//! The provider interface, request/response types, errors and the shared timeout and
//! retry policy.

use std::fmt;
use std::future::Future;
use std::time::Duration;

use async_trait::async_trait;
use gleaner_core::config::ProviderConfig;
use serde_json::Value;

use crate::task::Task;

/// Output budget used when a request does not set one.
pub const DEFAULT_MAX_TOKENS: u32 = 1024;

/// Upper bound for `max_retries`, whatever the config says.
pub const MAX_RETRIES: u32 = 10;

/// Longest `Retry-After` a provider may ask us to wait before a retry.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

/// One AI call.
///
/// The prompt usually contains mail or feed content, so `Debug` prints only its size.
#[derive(Clone)]
pub struct Request {
    pub task: Task,
    /// Instructions that frame the task. Kept apart from `prompt` so adapters can place it
    /// in the provider's system slot.
    pub system: Option<String>,
    /// The (untrusted) content to work on plus the question.
    pub prompt: String,
    /// JSON Schema the answer must satisfy. When set, `Response::json` is always `Some`
    /// and already validated.
    pub schema: Option<Value>,
    pub max_tokens: u32,
}

impl Request {
    pub fn new(task: Task, prompt: impl Into<String>) -> Self {
        Self {
            task,
            system: None,
            prompt: prompt.into(),
            schema: None,
            max_tokens: DEFAULT_MAX_TOKENS,
        }
    }

    pub fn with_system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    pub fn with_schema(mut self, schema: Value) -> Self {
        self.schema = Some(schema);
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = max_tokens;
        self
    }
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("task", &self.task)
            .field("system_bytes", &self.system.as_ref().map(String::len))
            .field("prompt_bytes", &self.prompt.len())
            .field("has_schema", &self.schema.is_some())
            .field("max_tokens", &self.max_tokens)
            .finish()
    }
}

/// Token accounting, when the provider reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// The answer to a [`Request`].
#[derive(Clone)]
pub struct Response {
    /// The raw answer text (the JSON document serialized, for structured output).
    pub text: String,
    /// The parsed answer, present exactly when the request carried a schema. It has been
    /// validated against that schema.
    pub json: Option<Value>,
    /// Name of the provider entry that produced the answer.
    pub provider: String,
    pub model: Option<String>,
    pub usage: Option<Usage>,
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("text_bytes", &self.text.len())
            .field("has_json", &self.json.is_some())
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("usage", &self.usage)
            .finish()
    }
}

/// Everything that can go wrong in the AI layer.
///
/// Messages never contain prompts, model output, or secrets; schema violations carry JSON
/// pointers only.
#[derive(Debug, Clone, thiserror::Error)]
pub enum AiError {
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("output schema is not a valid JSON Schema: {0}")]
    InvalidSchema(String),
    #[error("invalid provider configuration: {0}")]
    Config(String),
    #[error("unknown task '{0}'")]
    UnknownTask(String),
    #[error("provider '{0}' is not defined")]
    UnknownProvider(String),
    #[error("no provider is routed for task '{0}'")]
    TaskNotRouted(Task),
    #[error("provider '{name}' is unavailable: {reason}")]
    ProviderUnavailable { name: String, reason: String },
    #[error("no API key is stored for provider '{0}'")]
    MissingApiKey(String),
    #[error("the call timed out after {0:?}")]
    Timeout(Duration),
    #[error("transport error: {0}")]
    Transport(String),
    #[error("the provider answered HTTP {status}: {message}")]
    Http {
        status: u16,
        message: String,
        retry_after: Option<Duration>,
    },
    #[error("the provider rejected the credentials (HTTP {0})")]
    Auth(u16),
    #[error("provider process error: {0}")]
    Process(String),
    /// A provider process reported a temporary condition (overload, rate limit).
    #[error("temporary provider failure: {0}")]
    Transient(String),
    #[error("the provider's answer could not be used: {0}")]
    BadResponse(String),
    #[error("the answer is not valid JSON: {0}")]
    OutputNotJson(String),
    #[error("the answer does not match the schema: {0}")]
    SchemaViolation(String),
    #[error("secret store error: {0}")]
    Secrets(String),
}

impl AiError {
    /// Whether repeating the identical call might succeed.
    ///
    /// Network failures, rate limits and server errors are transient. Timeouts are not
    /// retried (a retry would multiply the wait), and neither are rejected credentials,
    /// bad requests or answers that fail validation.
    pub fn is_retryable(&self) -> bool {
        match self {
            AiError::Transport(_) | AiError::Transient(_) => true,
            AiError::Http { status, .. } => matches!(*status, 408 | 429 | 500..=599),
            _ => false,
        }
    }

    fn retry_after(&self) -> Option<Duration> {
        match self {
            AiError::Http { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

/// An AI backend. All AI calls in the application go through this trait.
#[async_trait]
pub trait AiProvider: Send + Sync {
    /// The name of the provider entry in `[ai.providers.<name>]`.
    fn name(&self) -> &str;

    /// Runs one call, including the provider's own timeout and retry handling. When the
    /// request carries a schema the returned `Response::json` is validated against it.
    async fn complete(&self, request: &Request) -> Result<Response, AiError>;
}

/// Per-attempt timeout plus retry with exponential backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallPolicy {
    /// Limit for a single attempt.
    pub timeout: Duration,
    /// Extra attempts after the first one.
    pub max_retries: u32,
    /// Delay before the first retry; doubles each time.
    pub base_delay: Duration,
    /// Upper bound for the backoff delay.
    pub max_delay: Duration,
}

impl CallPolicy {
    pub fn new(timeout: Duration, max_retries: u32) -> Self {
        Self {
            timeout,
            max_retries,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(8),
        }
    }

    /// Builds the policy from a provider entry. Retries are capped at [`MAX_RETRIES`] so a
    /// typo in the config cannot keep one call hanging for hours.
    pub fn from_config(config: &ProviderConfig) -> Self {
        Self::new(
            Duration::from_secs(config.timeout_secs),
            config.max_retries.min(MAX_RETRIES),
        )
    }

    pub fn with_base_delay(mut self, base_delay: Duration) -> Self {
        self.base_delay = base_delay;
        self
    }

    fn backoff(&self, retry_index: u32) -> Duration {
        let factor = 2u32.saturating_pow(retry_index);
        self.base_delay.saturating_mul(factor).min(self.max_delay)
    }

    /// Runs `attempt` until it succeeds, fails with a non-retryable error, or the retries
    /// are used up. Each attempt is cut off after `timeout`; the attempt's future is
    /// dropped then, which is how adapters get to clean up (the CLI adapter kills its
    /// child process on drop).
    pub async fn run<T, F, Fut>(&self, provider: &str, mut attempt: F) -> Result<T, AiError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, AiError>>,
    {
        let mut retry_index = 0;
        loop {
            let outcome = match tokio::time::timeout(self.timeout, attempt()).await {
                Ok(outcome) => outcome,
                Err(_) => return Err(AiError::Timeout(self.timeout)),
            };
            let error = match outcome {
                Ok(value) => return Ok(value),
                Err(error) => error,
            };
            if !error.is_retryable() || retry_index >= self.max_retries {
                return Err(error);
            }
            let delay = error
                .retry_after()
                .map(|wait| wait.min(MAX_RETRY_AFTER))
                .unwrap_or_else(|| self.backoff(retry_index));
            tracing::warn!(
                provider,
                retry = retry_index + 1,
                delay_ms = delay.as_millis() as u64,
                "AI call failed with a retryable error: {error}"
            );
            tokio::time::sleep(delay).await;
            retry_index += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    fn fast(retries: u32) -> CallPolicy {
        CallPolicy::new(Duration::from_secs(5), retries).with_base_delay(Duration::from_millis(1))
    }

    fn transient() -> AiError {
        AiError::Transport("connection reset".into())
    }

    #[tokio::test]
    async fn retries_transient_errors_then_succeeds() {
        let calls = AtomicU32::new(0);
        let result = fast(2)
            .run("p", || async {
                if calls.fetch_add(1, Ordering::SeqCst) < 2 {
                    Err(transient())
                } else {
                    Ok("done")
                }
            })
            .await;
        assert_eq!(result.unwrap(), "done");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn gives_up_after_max_retries() {
        let calls = AtomicU32::new(0);
        let result: Result<(), _> = fast(2)
            .run("p", || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(transient())
            })
            .await;
        assert!(matches!(result, Err(AiError::Transport(_))));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn does_not_retry_permanent_errors() {
        let calls = AtomicU32::new(0);
        let result: Result<(), _> = fast(5)
            .run("p", || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(AiError::Auth(401))
            })
            .await;
        assert!(matches!(result, Err(AiError::Auth(401))));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn times_out_without_retrying() {
        let calls = AtomicU32::new(0);
        let policy = CallPolicy::new(Duration::from_millis(30), 3);
        let result: Result<(), _> = policy
            .run("p", || async {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(10)).await;
                Ok(())
            })
            .await;
        assert!(matches!(result, Err(AiError::Timeout(_))));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn backoff_doubles_and_is_capped() {
        let policy = CallPolicy::new(Duration::from_secs(1), 9);
        assert_eq!(policy.backoff(0), Duration::from_millis(500));
        assert_eq!(policy.backoff(1), Duration::from_secs(1));
        assert_eq!(policy.backoff(2), Duration::from_secs(2));
        assert_eq!(policy.backoff(30), Duration::from_secs(8));
    }

    #[test]
    fn config_retries_are_capped() {
        let config = ProviderConfig {
            kind: gleaner_core::config::ProviderKind::Fake,
            model: None,
            base_url: None,
            command: None,
            timeout_secs: 5,
            max_retries: 1_000_000,
        };
        assert_eq!(CallPolicy::from_config(&config).max_retries, MAX_RETRIES);
    }

    #[test]
    fn http_retryability() {
        let http = |status| AiError::Http {
            status,
            message: String::new(),
            retry_after: None,
        };
        assert!(http(429).is_retryable());
        assert!(http(503).is_retryable());
        assert!(!http(400).is_retryable());
        assert!(!AiError::SchemaViolation(String::new()).is_retryable());
        assert!(AiError::Transient(String::new()).is_retryable());
    }
}
