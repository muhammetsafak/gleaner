//! Application configuration (`config.toml`).
//!
//! The config never holds secrets: passwords, tokens and API keys live in the OS keyring
//! (see [`crate::secrets`]). Unknown keys are rejected so that a mistyped or secret-bearing
//! key (`api_key = "..."`) fails loudly instead of being silently ignored.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Root of the config file. A missing file yields [`Config::default`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    pub feeds: FeedsConfig,
    pub mail: MailConfig,
    pub ai: AiConfig,
    pub oauth: OauthConfig,
}

/// Local web server settings. The bind address is fixed to `127.0.0.1` and is not configurable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    /// TCP port on `127.0.0.1`.
    pub port: u16,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self { port: 7878 }
    }
}

/// RSS pipeline settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FeedsConfig {
    /// Minutes between feed fetch and scoring cycles.
    pub refresh_interval_minutes: u32,
    /// Minimum score (0-100) for an item to appear in the brief.
    pub score_threshold: u8,
    /// Maximum number of items shown in the brief.
    pub max_brief_items: u32,
    /// Number of headlines scored per AI call.
    pub score_batch_size: u32,
    /// Number of liked/disliked examples fed back into the scoring prompt.
    pub feedback_examples: u32,
}

impl Default for FeedsConfig {
    fn default() -> Self {
        Self {
            refresh_interval_minutes: 60,
            score_threshold: 70,
            max_brief_items: 20,
            score_batch_size: 40,
            feedback_examples: 10,
        }
    }
}

/// Mail pipeline settings. Accounts themselves live in the database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MailConfig {
    /// Minutes between mail sync and triage cycles.
    pub sync_interval_minutes: u32,
    /// Classify and summarize in a single AI call.
    pub combine_classify_and_summarize: bool,
    /// Maximum number of AI calls per day for mail triage.
    pub daily_call_limit: u32,
    /// Number of earlier thread messages included as context.
    pub thread_context_messages: u32,
    /// Maximum number of body bytes kept per message.
    pub max_body_bytes: u32,
}

impl Default for MailConfig {
    fn default() -> Self {
        Self {
            sync_interval_minutes: 10,
            combine_classify_and_summarize: true,
            daily_call_limit: 500,
            thread_context_messages: 3,
            max_body_bytes: 64 * 1024,
        }
    }
}

/// AI provider registry and task routing.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AiConfig {
    /// Named providers, e.g. `[ai.providers.local]`.
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Task name (`mail_classify`, `feed_score`, ...) to provider name.
    pub tasks: BTreeMap<String, String>,
}

/// Which adapter a provider entry uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    ClaudeApi,
    ClaudeCli,
    Openai,
    Ollama,
    /// Deterministic provider for tests and QA; never talks to a network.
    Fake,
}

/// One named AI provider. API keys are not stored here; they live in the keyring.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    pub kind: ProviderKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Base URL for HTTP providers (Ollama, OpenAI-compatible endpoints).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Executable for the Claude Code CLI provider (defaults to `claude`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
}

fn default_timeout_secs() -> u64 {
    60
}

fn default_max_retries() -> u32 {
    2
}

/// OAuth application settings for mail providers that require it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OauthConfig {
    /// Application (client) ID registered for Microsoft 365 / Outlook.
    pub microsoft_client_id: Option<String>,
    /// Tenant to authenticate against (`common` when absent).
    pub microsoft_tenant: Option<String>,
}

impl Config {
    /// Loads the config from `path`. A missing file yields the defaults.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::from_toml_str(&text, &path.display().to_string()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let config = Self::default();
                config.validate()?;
                Ok(config)
            }
            Err(err) => Err(Error::io(path, err)),
        }
    }

    /// Parses and validates a TOML document. `origin` names the source in error messages.
    pub fn from_toml_str(text: &str, origin: &str) -> Result<Self> {
        let config: Self = toml::from_str(text).map_err(|source| Error::ConfigParse {
            path: origin.to_owned(),
            detail: describe_parse_error(text, &source),
        })?;
        config.validate()?;
        Ok(config)
    }

    /// Checks cross-field and range constraints.
    pub fn validate(&self) -> Result<()> {
        let invalid = |msg: String| Err(Error::ConfigInvalid(msg));

        if self.server.port == 0 {
            return invalid("server.port must be between 1 and 65535".to_owned());
        }
        if self.feeds.refresh_interval_minutes == 0 {
            return invalid("feeds.refresh_interval_minutes must be at least 1".to_owned());
        }
        if self.feeds.score_threshold > 100 {
            return invalid("feeds.score_threshold must be between 0 and 100".to_owned());
        }
        if self.feeds.max_brief_items == 0 {
            return invalid("feeds.max_brief_items must be at least 1".to_owned());
        }
        if !(1..=100).contains(&self.feeds.score_batch_size) {
            return invalid("feeds.score_batch_size must be between 1 and 100".to_owned());
        }
        if self.feeds.feedback_examples > 50 {
            return invalid("feeds.feedback_examples must be at most 50".to_owned());
        }
        if self.mail.sync_interval_minutes == 0 {
            return invalid("mail.sync_interval_minutes must be at least 1".to_owned());
        }
        if self.mail.thread_context_messages > 20 {
            return invalid("mail.thread_context_messages must be at most 20".to_owned());
        }
        if self.mail.max_body_bytes < 1024 {
            return invalid("mail.max_body_bytes must be at least 1024".to_owned());
        }

        for (name, provider) in &self.ai.providers {
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
            {
                return invalid(format!(
                    "ai.providers.{name}: provider names use lowercase letters, digits, '-' and '_'"
                ));
            }
            if provider.timeout_secs == 0 {
                return invalid(format!(
                    "ai.providers.{name}.timeout_secs must be at least 1"
                ));
            }
            if let Some(url) = &provider.base_url
                && !(url.starts_with("http://") || url.starts_with("https://"))
            {
                return invalid(format!(
                    "ai.providers.{name}.base_url must start with http:// or https://"
                ));
            }
        }
        for (task, provider) in &self.ai.tasks {
            if !self.ai.providers.contains_key(provider) {
                // The value is deliberately not echoed: a mistyped entry may hold a secret.
                return invalid(format!(
                    "ai.tasks.{task} refers to a provider that is not defined under [ai.providers]"
                ));
            }
        }
        Ok(())
    }
}

/// Describes a parse error without echoing values from the file.
///
/// `toml` and `serde` messages for type mismatches and unknown enum variants quote the
/// offending value, which may be a secret that was wrongly put in the file. Only messages
/// that name keys (unknown or missing fields) are passed through; everything else is
/// reduced to a generic text plus the line number.
fn describe_parse_error(text: &str, err: &toml::de::Error) -> String {
    let message = err.message();
    let names_only_keys =
        message.starts_with("unknown field") || message.starts_with("missing field");
    let message = if names_only_keys {
        message
    } else {
        "invalid value or syntax (details withheld because the value may be a secret)"
    };
    match err.span() {
        Some(span) => {
            let line = text.get(..span.start).unwrap_or("").matches('\n').count() + 1;
            format!("{message} (line {line})")
        }
        None => message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        Config::default().validate().expect("defaults validate");
    }

    #[test]
    fn missing_file_yields_defaults() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config = Config::load(&tmp.path().join("absent.toml")).expect("load");
        assert_eq!(config, Config::default());
    }

    #[test]
    fn parses_partial_file_and_fills_defaults() {
        let config = Config::from_toml_str(
            r#"
            [server]
            port = 9000

            [ai.providers.local]
            kind = "ollama"
            base_url = "http://127.0.0.1:11434"
            model = "llama3"

            [ai.tasks]
            feed_score = "local"
            "#,
            "test",
        )
        .expect("parse");

        assert_eq!(config.server.port, 9000);
        assert_eq!(config.feeds, FeedsConfig::default());
        let local = &config.ai.providers["local"];
        assert_eq!(local.kind, ProviderKind::Ollama);
        assert_eq!(local.timeout_secs, 60);
        assert_eq!(config.ai.tasks["feed_score"], "local");
    }

    #[test]
    fn rejects_secret_bearing_keys() {
        let err = Config::from_toml_str(
            r#"
            [ai.providers.cloud]
            kind = "claude_api"
            api_key = "sk-should-not-be-here"
            "#,
            "test",
        )
        .expect_err("unknown key must fail");
        assert!(matches!(err, Error::ConfigParse { .. }));
        assert!(!err.to_string().contains("sk-should-not-be-here"));
    }

    #[test]
    fn error_messages_never_echo_values() {
        let secret = "sk-ant-very-secret";
        for doc in [
            format!("[ai.tasks]\napi_key = \"{secret}\"\n"),
            format!("[ai.providers.p]\nkind = \"{secret}\"\n"),
            format!("[server]\nport = \"{secret}\"\n"),
            format!("[feeds]\nscore_threshold = {secret}\n"),
        ] {
            let err = Config::from_toml_str(&doc, "test").expect_err("must fail");
            assert!(!err.to_string().contains(secret), "{doc}: {err}");
        }
    }

    #[test]
    fn rejects_task_with_unknown_provider() {
        let err = Config::from_toml_str("[ai.tasks]\nfeed_score = \"ghost\"\n", "test")
            .expect_err("unknown provider must fail");
        assert!(matches!(err, Error::ConfigInvalid(_)));
    }

    #[test]
    fn rejects_out_of_range_values() {
        for doc in [
            "[server]\nport = 0\n",
            "[feeds]\nscore_threshold = 101\n",
            "[feeds]\nrefresh_interval_minutes = 0\n",
            "[mail]\nmax_body_bytes = 10\n",
        ] {
            assert!(Config::from_toml_str(doc, "test").is_err(), "{doc}");
        }
    }

    #[test]
    fn round_trips_through_toml() {
        let original = Config::default();
        let text = toml::to_string(&original).expect("serialize");
        let parsed = Config::from_toml_str(&text, "round-trip").expect("parse");
        assert_eq!(original, parsed);
    }
}
