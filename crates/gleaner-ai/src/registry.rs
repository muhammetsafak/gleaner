//! The provider registry: named providers built from configuration, and the task to
//! provider routing table.
//!
//! Routing is explicit. A task with no `[ai.tasks]` entry has no provider and fails with
//! `AiError::TaskNotRouted`; there is no silent default, so content never reaches a
//! provider the user did not pick for that kind of work.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use gleaner_core::Secrets;
use gleaner_core::config::{AiConfig, ProviderConfig, ProviderKind};

use crate::claude_api::ClaudeApiProvider;
use crate::claude_cli::ClaudeCliProvider;
use crate::fake::FakeProvider;
use crate::provider::{AiError, AiProvider, Request, Response};
use crate::task::Task;

enum Slot {
    Ready(Arc<dyn AiProvider>),
    /// Defined in the config but not usable; the reason is reported when it is requested.
    Unavailable(String),
}

/// Providers by name plus the task routing table. Share it as `Arc<Registry>`.
#[derive(Default)]
pub struct Registry {
    providers: BTreeMap<String, Slot>,
    routes: BTreeMap<Task, String>,
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registry")
            .field("providers", &self.providers.keys().collect::<Vec<_>>())
            .field("routes", &self.routes)
            .finish()
    }
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds the registry from `[ai.providers.*]` and `[ai.tasks]`.
    ///
    /// A provider that cannot be built (a missing model, an adapter that does not exist
    /// yet) does not fail the whole registry: it is recorded as unavailable and reports its
    /// reason when a task routed to it runs. A task name that is not a known task is a
    /// config error, since it would otherwise silently route nothing.
    pub fn from_config(config: &AiConfig, secrets: &Secrets) -> Result<Self, AiError> {
        let mut registry = Self::new();
        for (name, provider_config) in &config.providers {
            let slot = match build_provider(name, provider_config, secrets) {
                Ok(provider) => Slot::Ready(provider),
                Err(error) => {
                    tracing::warn!(provider = %name, "AI provider is unavailable: {error}");
                    Slot::Unavailable(error.to_string())
                }
            };
            registry.providers.insert(name.clone(), slot);
        }
        for (task_name, provider_name) in &config.tasks {
            let task: Task = task_name.parse()?;
            registry.route(task, provider_name)?;
        }
        Ok(registry)
    }

    /// Adds a ready provider under its own name, replacing an earlier one of that name.
    pub fn insert(&mut self, provider: Arc<dyn AiProvider>) {
        self.providers
            .insert(provider.name().to_owned(), Slot::Ready(provider));
    }

    /// Routes `task` to the provider called `provider_name`.
    pub fn route(&mut self, task: Task, provider_name: &str) -> Result<(), AiError> {
        if !self.providers.contains_key(provider_name) {
            return Err(AiError::UnknownProvider(provider_name.to_owned()));
        }
        self.routes.insert(task, provider_name.to_owned());
        Ok(())
    }

    /// Name of the provider `task` is routed to, if any.
    pub fn route_of(&self, task: Task) -> Option<&str> {
        self.routes.get(&task).map(String::as_str)
    }

    /// Names of every defined provider, usable or not.
    pub fn provider_names(&self) -> impl Iterator<Item = &str> {
        self.providers.keys().map(String::as_str)
    }

    /// Defined providers that cannot be used, with the reason.
    pub fn unavailable(&self) -> Vec<(&str, &str)> {
        self.providers
            .iter()
            .filter_map(|(name, slot)| match slot {
                Slot::Unavailable(reason) => Some((name.as_str(), reason.as_str())),
                Slot::Ready(_) => None,
            })
            .collect()
    }

    /// The provider called `name`. The mail pipeline uses this to honour per-account
    /// provider rules (ADR-008).
    pub fn provider(&self, name: &str) -> Result<Arc<dyn AiProvider>, AiError> {
        match self.providers.get(name) {
            Some(Slot::Ready(provider)) => Ok(Arc::clone(provider)),
            Some(Slot::Unavailable(reason)) => Err(AiError::ProviderUnavailable {
                name: name.to_owned(),
                reason: reason.clone(),
            }),
            None => Err(AiError::UnknownProvider(name.to_owned())),
        }
    }

    /// The provider `task` is routed to.
    pub fn provider_for(&self, task: Task) -> Result<Arc<dyn AiProvider>, AiError> {
        let name = self.routes.get(&task).ok_or(AiError::TaskNotRouted(task))?;
        self.provider(name)
    }

    /// Runs `request` on the provider its task is routed to.
    pub async fn complete(&self, request: &Request) -> Result<Response, AiError> {
        self.provider_for(request.task)?.complete(request).await
    }
}

fn build_provider(
    name: &str,
    config: &ProviderConfig,
    secrets: &Secrets,
) -> Result<Arc<dyn AiProvider>, AiError> {
    Ok(match config.kind {
        ProviderKind::ClaudeApi => Arc::new(ClaudeApiProvider::new(name, config, secrets.clone())?),
        ProviderKind::ClaudeCli => Arc::new(ClaudeCliProvider::new(name, config)?),
        ProviderKind::Fake => Arc::new(FakeProvider::new(name)),
        ProviderKind::Openai | ProviderKind::Ollama => {
            return Err(AiError::Config(format!(
                "the {} adapter is not implemented yet",
                match config.kind {
                    ProviderKind::Openai => "openai",
                    _ => "ollama",
                }
            )));
        }
    })
}
