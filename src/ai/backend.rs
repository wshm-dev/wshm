use std::time::Duration;

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;

use super::cli::{CliClient, CliKind};
use super::client::AiClient;
use super::local::LocalClient;
use crate::config::Config;

/// Longest wait for an answer of a CLI model.
const CLI_TIMEOUT_SECS: u64 = 300;

/// Unified AI backend: remote (API) or local (embedded llama.cpp).
pub enum AiBackend {
    Remote(AiClient),
    Local(LocalClient),
    /// Command-line tool of a provider, with its own login.
    Cli(CliClient),
    /// Canned JSON response (tests only).
    #[cfg(test)]
    Mock(String),
}

impl AiBackend {
    /// Build an AiBackend from config, with an optional model override.
    pub fn from_config(config: &Config, model: &str) -> Result<Self> {
        if config.ai.provider == "local" {
            Ok(Self::Local(LocalClient::new(model)?))
        } else {
            Ok(Self::Remote(AiClient::with_model(config, model)?))
        }
    }

    /// The backend of a named model (`[ai.models.<name>]`).
    pub fn named(config: &Config, name: &str) -> Result<Self> {
        let m = config
            .ai
            .models
            .get(name)
            .with_context(|| format!("unknown model '{name}': add [ai.models.{name}]"))?;
        match CliKind::from_provider(&m.provider) {
            Some(kind) => {
                let timeout = Duration::from_secs(m.timeout_secs.unwrap_or(CLI_TIMEOUT_SECS));
                Ok(Self::Cli(CliClient::new(kind, m.model.clone(), timeout)))
            }
            None => AiClient::named(config, m)
                .map(Self::Remote)
                .with_context(|| format!("model '{name}'")),
        }
    }

    /// Call the AI and deserialize the JSON response into T. Every system
    /// prompt (built-in or from the config) gets the untrusted-data clause,
    /// see `ai::untrusted`.
    pub async fn complete<T: DeserializeOwned>(&self, system: &str, user: &str) -> Result<T> {
        self.complete_shared(system, "", user).await
    }

    /// See [`AiClient::is_hosted`].
    pub fn is_hosted(&self) -> bool {
        matches!(self, AiBackend::Remote(ai) if ai.is_hosted())
    }

    /// [`complete`](Self::complete) of `shared` + `own`, see
    /// [`AiClient::complete_shared`].
    pub async fn complete_shared<T: DeserializeOwned>(
        &self,
        system: &str,
        shared: &str,
        own: &str,
    ) -> Result<T> {
        crate::pipelines::engine::note_ai_call();
        let system = super::untrusted::harden_system(system);
        match self {
            AiBackend::Remote(ai) => ai.complete_shared(&system, shared, own).await,
            AiBackend::Local(local) => local.complete(&system, &format!("{shared}{own}")),
            AiBackend::Cli(cli) => {
                let raw = cli.ask(&system, &format!("{shared}{own}")).await?;
                serde_json::from_str(super::client::extract_json_from(&raw))
                    .context("Failed to parse AI response as JSON")
            }
            #[cfg(test)]
            AiBackend::Mock(raw) => {
                let _ = (system, shared, own);
                Ok(serde_json::from_str(raw)?)
            }
        }
    }
}
