use std::time::Duration;

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;

use super::catalog::{self, Api, Entry};
use super::choice::{self, Task};
use super::cli::{CliClient, CliKind};
use super::client::AiClient;
use super::local::LocalClient;
use crate::config::{Config, NamedModel};
use crate::db::backend::DatabaseBackend;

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
    /// The backend of a task: the provider and the model of the settings, or
    /// of the config, with patterns resolved.
    pub async fn for_task(config: &Config, db: &dyn DatabaseBackend, task: Task) -> Result<Self> {
        let c = choice::current(config, db, task);
        let e = catalog::entry(&config.ai, &c.provider)?;
        let model = choice::settle(&e, &c.model, Some(db)).await?;
        Self::connect(config, &e, model)
    }

    /// Build an AiBackend from config, with an optional model override.
    /// Without network: a pattern must have been resolved before.
    pub fn from_config(config: &Config, model: &str) -> Result<Self> {
        let e = catalog::entry(&config.ai, &config.ai.provider)?;
        let model = choice::settled(&e, model)?;
        Self::connect(config, &e, model)
    }

    /// Backend of a provider for an exact model (`None`: the CLI's own).
    pub fn connect(config: &Config, e: &Entry, model: Option<String>) -> Result<Self> {
        let timeout = config.ai.timeout_secs;
        // Written for the provider of `[ai]`.
        let same = catalog::canonical(&config.ai.provider) == e.id;
        let max_tokens = config.ai.max_tokens.filter(|_| same);
        Self::open(e, model, max_tokens, timeout)
    }

    fn open(
        e: &Entry,
        model: Option<String>,
        max_tokens: Option<u32>,
        timeout_secs: u64,
    ) -> Result<Self> {
        match (e.api(), CliKind::from_provider(&e.id)) {
            (Api::Local, _) => Ok(Self::Local(LocalClient::new(&model.unwrap_or_default())?)),
            (Api::Cli, Some(kind)) => {
                let secs = e.provider.timeout_secs.unwrap_or(timeout_secs);
                let timeout = Duration::from_secs(secs);
                Ok(Self::Cli(CliClient::new(kind, model, timeout)))
            }
            _ => AiClient::connect(e, model.unwrap_or_default(), max_tokens, timeout_secs)
                .map(Self::Remote),
        }
    }

    /// The backend of a named model (`[ai.models.<name>]`).
    pub fn named(config: &Config, name: &str) -> Result<Self> {
        let (e, m, timeout) = named_model(config, name)?;
        choice::settled(&e, m.model.as_deref().unwrap_or_default())
            .and_then(|model| Self::open(&e, model, m.max_tokens, timeout))
            .with_context(|| format!("model '{name}'"))
    }

    /// [`Self::named`], with a pattern resolved.
    pub async fn named_in(config: &Config, db: &dyn DatabaseBackend, name: &str) -> Result<Self> {
        let (e, m, timeout) = named_model(config, name)?;
        choice::settle(&e, m.model.as_deref().unwrap_or_default(), Some(db))
            .await
            .and_then(|model| Self::open(&e, model, m.max_tokens, timeout))
            .with_context(|| format!("model '{name}'"))
    }

    /// One tiny billed call, to test a provider.
    pub async fn ping(self) -> Result<()> {
        match self {
            AiBackend::Remote(ai) => ai.ping().await,
            other => {
                let prompt = "Answer with this JSON: {\"ok\": true}";
                let answer: Result<serde_json::Value> = other.complete(prompt, prompt).await;
                answer.map(|_| ())
            }
        }
    }

    /// Call the AI and deserialize the JSON response into T. Every system
    /// prompt (built-in or from the config) gets the untrusted-data clause,
    /// see `ai::untrusted`.
    pub async fn complete<T: DeserializeOwned>(&self, system: &str, user: &str) -> Result<T> {
        self.complete_shared(system, "", user).await
    }

    /// What answers: the exact model, not the pattern of the config, and where
    /// it runs. A stored answer is only good for the same one.
    pub fn identity(&self) -> String {
        match self {
            AiBackend::Remote(ai) => ai.identity(),
            AiBackend::Local(_) => "local".into(),
            AiBackend::Cli(cli) => cli.identity(),
            #[cfg(test)]
            AiBackend::Mock(_) => "mock".into(),
        }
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

/// Provider, settings and longest wait of `[ai.models.<name>]`.
fn named_model<'a>(config: &'a Config, name: &str) -> Result<(Entry, &'a NamedModel, u64)> {
    let m = config
        .ai
        .models
        .get(name)
        .with_context(|| format!("unknown model '{name}': add [ai.models.{name}]"))?;
    let mut e = catalog::entry(&config.ai, &m.provider)
        .with_context(|| format!("model '{name}'"))?
        .with_endpoint(m.base_url.clone());
    e.provider.timeout_secs = m.timeout_secs.or(e.provider.timeout_secs);
    let timeout = match e.api() {
        Api::Cli => CLI_TIMEOUT_SECS,
        _ => config.ai.timeout_secs,
    };
    Ok((e, m, timeout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_named_model_sets_its_own_wait() {
        let c: Config = toml::from_str(
            "[ai]\ntimeout_secs = 9\n[ai.providers.groq]\ntimeout_secs = 8\n\
             [ai.models.a]\nprovider = 'groq'\ntimeout_secs = 7\n\
             [ai.models.b]\nprovider = 'groq'\n[ai.models.c]\nprovider = 'xai'",
        )
        .unwrap();
        let wait = |name| {
            let (e, _, default) = named_model(&c, name).unwrap();
            e.provider.timeout_secs.unwrap_or(default)
        };
        assert_eq!(["a", "b", "c"].map(wait), [7, 8, 9]);
    }
}
