//! Gleaner AI provider layer: the `AiProvider` trait, the registry with task routing, JSON
//! Schema validation of structured output, and the Claude API, Claude Code CLI, OpenAI,
//! Ollama and fake adapters.
//!
//! Every AI call in the application goes through [`AiProvider::complete`]. Which provider
//! serves which [`Task`] is decided by configuration ([`Registry::from_config`]). AI output
//! is treated as untrusted text: it is validated against the request's schema and handed
//! back to the caller, never executed.

pub mod claude_api;
pub mod claude_cli;
pub mod fake;
pub mod ollama;
pub mod openai;
pub mod provider;
pub mod registry;
pub mod schema;
pub mod task;

pub use claude_api::ClaudeApiProvider;
pub use claude_cli::ClaudeCliProvider;
pub use fake::FakeProvider;
pub use ollama::OllamaProvider;
pub use openai::OpenAiProvider;
pub use provider::{AiError, AiProvider, CallPolicy, Request, Response, Usage};
pub use registry::Registry;
pub use task::Task;
