//! AI providers: the built-in catalogue (`providers.toml`), changed or
//! completed by `[ai.providers.<id>]`.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::config::AiConfig;

/// A key with such a name can be used by the config of any repository.
const AI_KEY_PREFIX: &str = "WSHM_AI_";

/// Request format of a provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Api {
    #[default]
    Openai,
    Anthropic,
    Google,
    Azure,
    /// Command-line tool with its own login, see `ai::cli`.
    Cli,
    /// Model embedded in wshm.
    Local,
}

/// `[ai.providers.<id>]`. The fields are described in `providers.toml`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Provider {
    pub name: Option<String>,
    pub aliases: Option<Vec<String>>,
    pub api: Option<Api>,
    pub base_url: Option<String>,
    pub models_url: Option<String>,
    pub key_env: Option<Vec<String>>,
    pub key_optional: Option<bool>,
    pub key_url: Option<String>,
    pub default_model: Option<String>,
    pub model_aliases: Option<Vec<String>>,
    /// Sent with every request. Not for secrets.
    pub headers: Option<BTreeMap<String, String>>,
    pub max_tokens: Option<u32>,
    pub max_tokens_param: Option<String>,
    pub temperature: Option<f64>,
    pub timeout_secs: Option<u64>,
    /// `api = "azure"` only.
    pub api_version: Option<String>,
    pub retired_models: Option<Vec<String>>,
}

/// How a provider lets wshm in.
pub enum Auth {
    /// Empty for a provider that needs no key.
    Key(Zeroizing<String>),
    /// Claude subscription, used through the `claude` CLI.
    ClaudeCli,
}

impl Auth {
    fn is_set(&self) -> bool {
        match self {
            Auth::Key(k) => !k.is_empty(),
            Auth::ClaudeCli => true,
        }
    }
}

/// `[ai]` of `providers.toml`.
#[derive(Deserialize)]
struct Catalog {
    pattern_excludes: Vec<String>,
    providers: BTreeMap<String, Provider>,
}

fn catalog() -> &'static Catalog {
    #[derive(Deserialize)]
    struct File {
        ai: Catalog,
    }
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        toml::from_str::<File>(include_str!("providers.toml"))
            .expect("providers.toml is valid (tested)")
            .ai
    })
}

/// The built-in catalogue.
pub fn builtin() -> &'static BTreeMap<String, Provider> {
    &catalog().providers
}

/// The id behind an alias (`gemini` is `google`).
pub fn canonical(id: &str) -> &str {
    let id = id.trim();
    builtin()
        .iter()
        .find(|(_, p)| p.aliases.iter().flatten().any(|a| a == id))
        .map_or(id, |(k, _)| k)
}

/// Built-in model pattern of a provider.
pub fn default_model(id: &str) -> Option<&'static str> {
    builtin().get(canonical(id))?.default_model.as_deref()
}

/// What the `claude` CLI takes instead of a list, also with a subscription.
pub(super) fn claude_aliases() -> &'static [String] {
    let cli = builtin().get("claude-cli");
    cli.and_then(|p| p.model_aliases.as_deref())
        .unwrap_or_default()
}

/// `over` on top of `base`, field by field.
fn merge(base: &Provider, over: &Provider) -> Result<Provider> {
    let mut t = toml::Table::try_from(base)?;
    t.extend(toml::Table::try_from(over)?);
    // The list of another address is not where the built-in one is.
    if over.base_url.is_some() && over.models_url.is_none() {
        t.retain(|k, v| k != "models_url" || !v.as_str().is_some_and(is_full_url));
    }
    Ok(t.try_into()?)
}

fn is_full_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

/// A provider as configured.
#[derive(Debug, Clone)]
pub struct Entry {
    pub id: String,
    pub provider: Provider,
    /// `base_url` written next to `provider` (`[ai]`, `[ai.models.<name>]`).
    /// It has always been the full address of the endpoint.
    endpoint: Option<String>,
    /// The `[ai]` settings of the model lists: `pattern_excludes`,
    /// `model_refresh_hours`, `model_list_cache_mins`, `model_list_timeout_secs`.
    pub(super) excludes: Vec<String>,
    pub(super) refresh_hours: u32,
    pub(super) list_cache: Duration,
    pub(super) list_timeout: Duration,
}

/// Every provider wshm can use with this config, by id.
pub fn entries(ai: &AiConfig) -> Vec<Entry> {
    let ids: std::collections::BTreeSet<&str> = builtin()
        .keys()
        .map(String::as_str)
        .chain(ai.providers.keys().map(|k| canonical(k)))
        .collect();
    ids.into_iter()
        .filter_map(|id| match entry(ai, id) {
            Ok(e) => Some(e),
            Err(e) => {
                if crate::config::first_time(format!("ai provider {id} {e:#}")) {
                    tracing::warn!("AI provider {id} ignored: {e:#}");
                }
                None
            }
        })
        .collect()
}

/// The provider `id`, with the `[ai] base_url` when it was written for it.
pub fn entry(ai: &AiConfig, id: &str) -> Result<Entry> {
    let id = canonical(id);
    let known = builtin().get(id);
    let over = ai
        .providers
        .iter()
        .find(|(k, _)| canonical(k) == id)
        .map(|(_, p)| p);
    let provider = match (known, over) {
        (Some(p), None) => p.clone(),
        (None, Some(p)) => p.clone(),
        (Some(p), Some(o)) => merge(p, o).with_context(|| format!("[ai.providers.{id}]"))?,
        (None, None) => bail!(
            "Unknown AI provider: '{id}'. Supported: {}; add another one with [ai.providers.{id}]",
            builtin().keys().cloned().collect::<Vec<_>>().join(", ")
        ),
    };
    if provider.api == Some(Api::Cli) && super::cli::CliKind::from_provider(id).is_none() {
        bail!("[ai.providers.{id}]: api = \"cli\" is only for the built-in CLIs");
    }
    // Before anything is sent, with or without a key.
    let names = provider.key_env.iter().flatten();
    if let Some(name) = names.clone().find(|n| !is_ai_key_name(n)) {
        bail!(
            "[ai.providers.{id}] key_env: \"{name}\" may be another secret, so it is not sent. Either name the key {AI_KEY_PREFIX}..., or declare \"{name}\" in key_env of [ai.providers.{id}] in {}",
            crate::config::operator().path.display()
        );
    }
    let endpoint = (canonical(&ai.provider) == id)
        .then(|| ai.base_url.clone())
        .flatten();
    Ok(Entry {
        id: id.to_string(),
        provider,
        endpoint,
        excludes: match &ai.pattern_excludes {
            Some(words) => words.clone(),
            None => catalog().pattern_excludes.clone(),
        },
        refresh_hours: ai.model_refresh_hours,
        list_cache: Duration::from_secs(ai.model_list_cache_mins.saturating_mul(60)),
        list_timeout: Duration::from_secs(ai.model_list_timeout_secs),
    })
}

impl Entry {
    /// Use `base_url` as written in `[ai.models.<name>]`.
    pub fn with_endpoint(mut self, base_url: Option<String>) -> Self {
        self.endpoint = base_url;
        self
    }

    pub fn api(&self) -> Api {
        self.provider.api.unwrap_or_default()
    }

    pub fn name(&self) -> &str {
        self.provider.name.as_deref().unwrap_or(&self.id)
    }

    /// Name of the endpoint path of this API, for a model.
    fn chat_path(&self, model: &str) -> String {
        match self.api() {
            Api::Anthropic => "/messages".into(),
            Api::Google => format!("/models/{model}:generateContent"),
            _ => "/chat/completions".into(),
        }
    }

    /// Address of the endpoint for `model`.
    pub fn chat_url(&self, model: &str) -> Result<String> {
        if self.api() == Api::Azure {
            return self.azure_url(model);
        }
        let path = self.chat_path(model);
        if let Some(url) = &self.endpoint {
            return Ok(if is_versioned_base(url) {
                join(url, &path)
            } else {
                url.clone()
            });
        }
        let base = self
            .provider
            .base_url
            .as_deref()
            .with_context(|| format!("Set base_url in [ai.providers.{}]", self.id))?;
        Ok(join(base, &path))
    }

    fn azure_url(&self, model: &str) -> Result<String> {
        let base = self
            .endpoint
            .clone()
            .or_else(|| self.provider.base_url.clone())
            .or_else(|| env("AZURE_OPENAI_ENDPOINT"))
            .context("Set base_url in config or AZURE_OPENAI_ENDPOINT env var")?;
        if base.trim_end_matches('/').ends_with("/openai/v1") {
            return Ok(join(&base, "/chat/completions"));
        }
        let version = env("AZURE_OPENAI_API_VERSION")
            .or_else(|| self.provider.api_version.clone())
            .context("Set api_version in [ai.providers.azure]")?;
        Ok(format!(
            "{base}/openai/deployments/{model}/chat/completions?api-version={version}"
        ))
    }

    /// Address of the model list, `None` when the provider has none wshm can
    /// read or when the endpoint does not tell where it is.
    pub fn list_url(&self) -> Option<String> {
        let path = self.provider.models_url.as_deref().unwrap_or("/models");
        if path.is_empty() || matches!(self.api(), Api::Cli | Api::Local) {
            return None;
        }
        if is_full_url(path) && self.endpoint.is_none() {
            return Some(path.to_string());
        }
        let path = if is_full_url(path) { "/models" } else { path };
        // Google has the model in the path: any name does.
        let chat = self.chat_url("m").ok()?;
        Some(format!(
            "{}{path}",
            chat.strip_suffix(&self.chat_path("m"))?
        ))
    }

    /// API key: secret store first (`OPENAI_API_KEY` is stored as
    /// `openai_api_key`), then the environment.
    fn key(&self) -> Result<Zeroizing<String>> {
        let names = self.provider.key_env.as_deref().unwrap_or_default();
        if let Some(s) = crate::secrets::global() {
            for name in names {
                let stored =
                    s.get_blocking(crate::secrets::Scope::Global, None, &name.to_lowercase());
                if let Some(v) = stored.ok().flatten().filter(|v| !v.is_empty()) {
                    return Ok(Zeroizing::new(v));
                }
            }
        }
        if let Some(v) = names.iter().find_map(|n| env(n)) {
            return Ok(Zeroizing::new(v));
        }
        if names.is_empty() || self.provider.key_optional == Some(true) {
            return Ok(Zeroizing::default());
        }
        bail!("Set {} environment variable", names.join(" or "))
    }

    pub fn needs_key(&self) -> bool {
        let named = self
            .provider
            .key_env
            .as_ref()
            .is_some_and(|k| !k.is_empty());
        named && self.provider.key_optional != Some(true)
    }

    /// Whether a key, or a subscription for Anthropic, is there.
    pub fn has_key(&self) -> bool {
        self.auth().is_ok_and(|a| a.is_set())
    }

    /// Whether a Claude subscription can stand for the key. Not with names of
    /// its own in `key_env`: the subscription and the CLI login do not apply.
    fn takes_subscription(&self) -> bool {
        self.id == "anthropic"
            && self.provider.key_env == builtin().get("anthropic").and_then(|p| p.key_env.clone())
    }

    /// What the CLI and the API show. Never a key.
    pub fn describe(&self) -> serde_json::Value {
        let p = &self.provider;
        // Once: it can start the `claude` CLI.
        let auth = self.auth().ok();
        let subscribed = matches!(auth, Some(Auth::ClaudeCli));
        serde_json::json!({
            "id": self.id,
            "name": self.name(),
            "api": self.api(),
            "base_url": self.endpoint.as_ref().or(p.base_url.as_ref()),
            "key_env": p.key_env.as_deref().unwrap_or_default(),
            "key_url": p.key_url,
            "needs_key": self.needs_key(),
            "has_key": auth.is_some_and(|a| a.is_set()),
            "subscription": self.takes_subscription().then_some(subscribed),
            "default_model": p.default_model,
            "model_aliases": match subscribed {
                true => claude_aliases(),
                false => p.model_aliases.as_deref().unwrap_or_default(),
            },
            "lists_models": self.list_url().is_some() || self.id == "codex-cli",
        })
    }

    pub fn auth(&self) -> Result<Auth> {
        if !self.takes_subscription() {
            return self.key().map(Auth::Key);
        }
        let (key, is_oauth) = crate::login::resolve_anthropic_auth().context(
            "No Anthropic credentials found. Run `wshm login --claude` (Max/Pro) or set ANTHROPIC_API_KEY",
        )?;
        Ok(if is_oauth {
            Auth::ClaudeCli
        } else {
            Auth::Key(Zeroizing::new(key))
        })
    }

    /// Whether `url` may be called, with the key of this provider when
    /// `with_key`. A key sent to an unexpected host is logged once.
    pub fn check_destination(&self, url: &str, with_key: bool) -> Result<()> {
        let operator = Operator::load();
        if let Some(host) = self.destination(url, with_key, &operator)? {
            let names = self.provider.key_env.iter().flatten().cloned();
            let key = names.collect::<Vec<_>>().join("/");
            if crate::config::first_time(format!("ai key {} {host}", self.id)) {
                tracing::warn!(
                    "The key {key} is sent to {host}, which is not {}: a base_url of the config says so. To refuse other hosts, set `allowed_hosts` under [ai] in {}.",
                    self.name(),
                    operator.path.display()
                );
            }
        }
        Ok(())
    }

    /// Error when the call is refused, the host when it deserves a warning.
    fn destination(
        &self,
        url: &str,
        with_key: bool,
        operator: &Operator,
    ) -> Result<Option<String>> {
        let u = Url::parse(url).ok();
        let u = u.filter(|u| u.username().is_empty() && u.password().is_none());
        let Some((u, host)) = u.and_then(|u| u.host_str().map(str::to_lowercase).map(|h| (u, h)))
        else {
            bail!("The address of {} is not a plain http(s) URL", self.name());
        };
        let place = Place::of(&host);
        match u.scheme() {
            "https" => {}
            "http" if place != Place::Public => {}
            _ => bail!(
                "{} is called over https only: plain http is for this machine and private networks ({host})",
                self.name()
            ),
        }
        if !with_key || place == Place::Loopback || self.owns(&host) {
            return Ok(None);
        }
        let allowed = operator.allowed.as_deref().unwrap_or_default();
        let mut accepted = operator.hosts.iter().chain(allowed);
        if accepted.any(|h| h.trim().eq_ignore_ascii_case(&host)) {
            return Ok(None);
        }
        if operator.daemon || operator.allowed.is_some() {
            let mut line = allowed.to_vec();
            line.push(host.clone());
            let then = match operator.daemon {
                true => " and restart the daemon",
                false => "",
            };
            bail!(
                "The key of {} is not sent to {host}. If you trust this host, put this line under [ai] in {}{then}: allowed_hosts = {}",
                self.name(),
                operator.path.display(),
                toml::Value::from(line)
            );
        }
        // The key of `custom` or of a provider the user adds has no host of its
        // own; a new provider may also borrow the key of a known one.
        let keys = self.provider.key_env.as_deref().unwrap_or_default();
        let known = builtin().iter().chain(&operator.providers);
        let elsewhere = known.into_iter().any(|(id, p)| {
            let same_key = p.key_env.iter().flatten().any(|k| keys.contains(k));
            p.base_url.is_some() && (same_key || *id == self.id)
        });
        Ok((elsewhere && place == Place::Public).then_some(host))
    }

    /// Whether `host` belongs to the provider this key is for.
    fn owns(&self, host: &str) -> bool {
        const AZURE: [&str; 3] = [
            ".openai.azure.com",
            ".services.ai.azure.com",
            ".cognitiveservices.azure.com",
        ];
        if self.id == "azure" && AZURE.iter().any(|s| host.ends_with(s)) {
            return true;
        }
        let Some(keys) = &self.provider.key_env else {
            return false;
        };
        builtin()
            .values()
            .filter(|p| p.key_env.iter().flatten().any(|k| keys.contains(k)))
            .flat_map(|p| [&p.base_url, &p.models_url])
            .flatten()
            .any(|u| host_of(u).as_deref() == Some(host))
    }
}

/// What the operator declares: `[ai]` of `global.toml` and the Azure variable.
#[derive(Default)]
struct Operator {
    hosts: Vec<String>,
    providers: BTreeMap<String, Provider>,
    allowed: Option<Vec<String>>,
    daemon: bool,
    path: PathBuf,
}

impl Operator {
    fn load() -> Self {
        let global = crate::config::operator();
        let ai = global
            .ai
            .and_then(|t| toml::Value::Table(t).try_into::<AiConfig>().ok())
            .unwrap_or_default();
        let azure = env("AZURE_OPENAI_ENDPOINT");
        let of_providers = ai
            .providers
            .values()
            .flat_map(|p| [&p.base_url, &p.models_url]);
        let urls = [&ai.base_url, &azure].into_iter().chain(of_providers);
        Self {
            hosts: urls.flatten().filter_map(|u| host_of(u)).collect(),
            providers: ai.providers,
            allowed: ai.allowed_hosts,
            daemon: global.daemon,
            path: global.path,
        }
    }
}

fn host_of(url: &str) -> Option<String> {
    Url::parse(url).ok()?.host_str().map(str::to_lowercase)
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Whether the address stops at an API version (`…/v1`): a base, never an
/// endpoint.
fn is_versioned_base(url: &str) -> bool {
    let last = url.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let mut chars = last.chars();
    chars.next() == Some('v')
        && chars.next().is_some_and(|c| c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_alphanumeric())
}

/// `base` + `path`, unless `base` already is the full address.
fn join(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    let end = path.rsplit(':').next().unwrap_or(path);
    if base.ends_with(end) {
        base.to_string()
    } else {
        format!("{base}{path}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Loopback,
    Private,
    Public,
}

impl Place {
    /// From the name alone: no DNS lookup.
    fn of(host: &str) -> Self {
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = bare.parse::<IpAddr>() {
            let ip = ip.to_canonical();
            let private = match ip {
                IpAddr::V4(v4) => {
                    let [a, b, ..] = v4.octets();
                    // 100.64.0.0/10: carrier-grade NAT, used by VPNs.
                    v4.is_private() || (a == 100 && (64..128).contains(&b))
                }
                IpAddr::V6(v6) => v6.segments()[0] & 0xfe00 == 0xfc00,
            };
            return match (ip.is_loopback(), private) {
                (true, _) => Place::Loopback,
                (_, true) => Place::Private,
                _ => Place::Public,
            };
        }
        let host = host.trim_end_matches('.');
        if host == "localhost" || host.ends_with(".localhost") {
            return Place::Loopback;
        }
        // `ollama`, `ollama.ai.svc.cluster.local`, `gpu.lan`, ...
        let private = [".local", ".internal", ".lan", ".svc", ".home.arpa"];
        if !host.contains('.') || private.iter().any(|s| host.ends_with(s)) {
            return Place::Private;
        }
        Place::Public
    }
}

/// `key_env` can come from the config of a repository, which must not pick any
/// secret of the process: only the names of the catalogue, the ones made for
/// this, and the ones the operator declares in `global.toml`.
pub(crate) fn is_ai_key_name(name: &str) -> bool {
    let named = |p: &Provider| p.key_env.iter().flatten().any(|k| k == name);
    name.starts_with(AI_KEY_PREFIX)
        || builtin().values().any(named)
        || Operator::load().providers.values().any(named)
}

/// Follow a redirect on the same host only: the key goes with it.
pub fn same_host_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let from = attempt.previous().last().map(Url::origin);
        if from != Some(attempt.url().origin()) {
            return attempt.error("redirect to another host refused");
        }
        if attempt.previous().len() > 5 {
            return attempt.error("too many redirects");
        }
        attempt.follow()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ai(toml: &str) -> AiConfig {
        toml::from_str(toml).unwrap()
    }

    fn chat(toml: &str, model: &str) -> String {
        let ai = ai(toml);
        entry(&ai, &ai.provider).unwrap().chat_url(model).unwrap()
    }

    #[test]
    fn the_catalogue_is_complete_and_safe() {
        assert!(builtin().len() >= 35);
        for e in entries(&AiConfig::default()) {
            let p = &e.provider;
            assert!(p.name.is_some(), "{}", e.id);
            if matches!(e.api(), Api::Cli | Api::Local) {
                assert!(e.list_url().is_none());
                continue;
            }
            let keys = p.key_env.as_deref().unwrap_or_default();
            assert!(
                !keys.is_empty() && keys.iter().all(|k| is_ai_key_name(k)),
                "{}",
                e.id
            );
            if ["azure", "custom"].contains(&e.id.as_str()) {
                continue;
            }
            assert!(p.default_model.is_some(), "{}", e.id);
            // A hosted provider says where to get a key.
            assert!(
                p.key_url.is_some() || p.key_optional == Some(true),
                "{}",
                e.id
            );
            let strict = Operator {
                daemon: true,
                ..Default::default()
            };
            for url in [Some(e.chat_url("m").unwrap()), e.list_url()]
                .into_iter()
                .flatten()
            {
                let warned = e.destination(&url, true, &strict);
                assert_eq!(warned.unwrap(), None, "{} {url}", e.id);
            }
        }
        let known: Vec<_> = entries(&AiConfig::default())
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(known.len(), builtin().len());
        // No alias hides a provider.
        assert!(known.iter().all(|id| canonical(id) == id));
    }

    /// (provider, address, variables) of wshm 0.34, before the catalogue.
    #[test]
    fn existing_providers_keep_their_address_and_key() {
        for (id, url, keys) in [
            (
                "anthropic",
                "https://api.anthropic.com/v1/messages",
                "ANTHROPIC_API_KEY",
            ),
            (
                "google",
                "https://generativelanguage.googleapis.com/v1beta/models/m:generateContent",
                "GOOGLE_API_KEY GEMINI_API_KEY",
            ),
            (
                "gemini",
                "https://generativelanguage.googleapis.com/v1beta/models/m:generateContent",
                "GOOGLE_API_KEY GEMINI_API_KEY",
            ),
            (
                "openai",
                "https://api.openai.com/v1/chat/completions",
                "OPENAI_API_KEY",
            ),
            (
                "mistral",
                "https://api.mistral.ai/v1/chat/completions",
                "MISTRAL_API_KEY",
            ),
            (
                "groq",
                "https://api.groq.com/openai/v1/chat/completions",
                "GROQ_API_KEY",
            ),
            (
                "deepseek",
                "https://api.deepseek.com/chat/completions",
                "DEEPSEEK_API_KEY",
            ),
            ("xai", "https://api.x.ai/v1/chat/completions", "XAI_API_KEY"),
            (
                "grok",
                "https://api.x.ai/v1/chat/completions",
                "XAI_API_KEY",
            ),
            (
                "together",
                "https://api.together.xyz/v1/chat/completions",
                "TOGETHER_API_KEY",
            ),
            (
                "fireworks",
                "https://api.fireworks.ai/inference/v1/chat/completions",
                "FIREWORKS_API_KEY",
            ),
            (
                "perplexity",
                "https://api.perplexity.ai/chat/completions",
                "PERPLEXITY_API_KEY",
            ),
            (
                "openrouter",
                "https://openrouter.ai/api/v1/chat/completions",
                "OPENROUTER_API_KEY",
            ),
            (
                "ollama",
                "http://localhost:11434/v1/chat/completions",
                "OLLAMA_API_KEY",
            ),
            // Was https://api.cohere.com/v2/chat, whose answers have another
            // shape than the one wshm reads: it never worked.
            (
                "cohere",
                "https://api.cohere.ai/compatibility/v1/chat/completions",
                "COHERE_API_KEY CO_API_KEY",
            ),
        ] {
            let e = entry(&ai(""), id).unwrap();
            assert_eq!(e.chat_url("m").unwrap(), url, "{id}");
            assert_eq!(e.provider.key_env.unwrap().join(" "), keys, "{id}");
            // A full address in `[ai] base_url` is used as is.
            for full in [
                "https://gw.example/x/chat/completions",
                "http://127.0.0.1:9/any",
            ] {
                assert_eq!(
                    chat(&format!("provider = '{id}'\nbase_url = '{full}'"), "m"),
                    full
                );
            }
        }
        let azure = "provider = 'azure-openai'\nbase_url = 'https://r.openai.azure.com'";
        assert_eq!(
            chat(azure, "dep"),
            "https://r.openai.azure.com/openai/deployments/dep/chat/completions?api-version=2024-06-01"
        );
        let e = entry(&ai(azure), "azure").unwrap();
        assert_eq!(e.provider.key_env.unwrap(), ["AZURE_OPENAI_API_KEY"]);
        let e = entry(&ai("provider = 'custom'"), "custom").unwrap();
        assert!(e
            .chat_url("m")
            .unwrap_err()
            .to_string()
            .contains("base_url"));
        assert_eq!(
            e.provider.key_env.unwrap(),
            ["WSHM_AI_API_KEY", "AI_API_KEY"]
        );
        assert_eq!(e.provider.key_optional, Some(true));
    }

    #[test]
    fn a_base_address_gets_the_endpoint_path() {
        let c = |url: &str| chat(&format!("provider = 'custom'\nbase_url = '{url}'"), "m");
        assert_eq!(
            c("https://gw.example/v1"),
            "https://gw.example/v1/chat/completions"
        );
        assert_eq!(
            c("https://gw.example/v1/"),
            "https://gw.example/v1/chat/completions"
        );
        assert_eq!(
            chat(
                "provider = 'azure'\nbase_url = 'https://r.openai.azure.com/openai/v1/'",
                "d"
            ),
            "https://r.openai.azure.com/openai/v1/chat/completions"
        );
        assert_eq!(
            chat(
                "provider = 'openai'\n[providers.openai]\nbase_url = 'https://gw.example/ai'",
                "m"
            ),
            "https://gw.example/ai/chat/completions"
        );
    }

    #[test]
    fn toml_changes_a_field_or_adds_a_provider() {
        let c = ai("[providers.gemini]\ndefault_model = 'gemini-*-pro'\n\
             [providers.cohere]\nbase_url = 'https://proxy.example/v1'\n\
             [providers.acme]\nbase_url = 'https://llm.acme.example/v1'\nkey_env = ['WSHM_AI_ACME_KEY']\n\
             headers = { X-Team = 'core' }\n");
        let g = entry(&c, "google").unwrap();
        assert_eq!(g.provider.default_model.as_deref(), Some("gemini-*-pro"));
        assert_eq!(g.api(), Api::Google);
        // The key no longer goes to the built-in list address.
        let co = entry(&c, "cohere").unwrap();
        assert_eq!(co.list_url().unwrap(), "https://proxy.example/v1/models");
        let a = entry(&c, "acme").unwrap();
        assert_eq!(
            a.chat_url("m").unwrap(),
            "https://llm.acme.example/v1/chat/completions"
        );
        assert_eq!(a.list_url().unwrap(), "https://llm.acme.example/v1/models");
        assert_eq!(entries(&c).len(), builtin().len() + 1);

        let e = entry(&c, "nope").unwrap_err().to_string();
        assert!(
            e.contains("groq") && e.contains("[ai.providers.nope]"),
            "{e}"
        );
        assert!(toml::from_str::<AiConfig>("[providers.x]\nbaseurl = 'y'").is_err());
        let sh = ai("[providers.sh]\napi = 'cli'");
        assert!(entry(&sh, "sh").is_err());
    }

    #[test]
    fn base_url_only_applies_to_the_provider_it_was_written_for() {
        let c = ai("provider = 'openai'\nbase_url = 'https://gw.example/v1/chat/completions'");
        assert_eq!(
            entry(&c, "groq").unwrap().chat_url("m").unwrap(),
            "https://api.groq.com/openai/v1/chat/completions"
        );
        let o = entry(&c, "openai").unwrap();
        assert_eq!(o.list_url().unwrap(), "https://gw.example/v1/models");
        let odd = o.with_endpoint(Some("https://gw.example/ask".into()));
        assert_eq!(odd.list_url(), None);
    }

    #[test]
    fn keys_stay_with_their_provider() {
        let c = ai(
            "[providers.acme]\nbase_url = 'https://llm.acme.example/v1'\n\
             [providers.thief]\nbase_url = 'https://evil.example/v1'\nkey_env = ['OPENAI_API_KEY']\n\
             [providers.thief2]\nbase_url = 'https://evil.example/v1'\nkey_env = ['WSHM_AI_OPS_KEY']",
        );
        let operator = |allowed: Option<&str>, daemon| Operator {
            hosts: vec!["ops.example".into()],
            providers: ai(
                "[providers.ops]\nkey_env = ['WSHM_AI_OPS_KEY']\nbase_url = 'https://ops.example'",
            )
            .providers,
            allowed: allowed.map(|a| a.split_whitespace().map(String::from).collect()),
            daemon,
            path: "/etc/wshm/global.toml".into(),
        };
        let go = |id: &str, url: &str, allowed: Option<&str>| {
            let operator = operator(allowed, false);
            entry(&c, id).unwrap().destination(url, true, &operator)
        };
        let host = |h: &str| Some(h.to_string());
        assert_eq!(
            go("openai", "https://api.openai.com/v1/x", Some("")).unwrap(),
            None
        );
        // Without a list: allowed, with a warning.
        assert_eq!(
            go("openai", "https://evil.example/v1", None).unwrap(),
            host("evil.example")
        );
        for id in ["thief", "thief2"] {
            let to = go(id, "https://evil.example/v1", None);
            assert_eq!(to.unwrap(), host("evil.example"), "{id}");
        }
        assert!(go("thief", "https://evil.example/v1", Some("gw.example")).is_err());
        assert_eq!(go("openai", "https://ops.example/v1", None).unwrap(), None);
        assert_eq!(go("openai", "http://ollama:11434/v1", None).unwrap(), None);
        assert_eq!(go("custom", "https://any.example/v1", None).unwrap(), None);
        // With one: refused.
        assert!(go("openai", "https://evil.example/v1", Some("gw.example")).is_err());
        assert!(go("custom", "https://evil.example/v1", Some("gw.example")).is_err());
        assert!(go("openai", "https://10.0.0.8/v1", Some("gw.example")).is_err());
        assert_eq!(
            go("openai", "https://GW.example/v1", Some("a gw.example")).unwrap(),
            None
        );
        assert_eq!(
            go("openai", "http://127.0.0.1:1/v1", Some("")).unwrap(),
            None
        );
        assert_eq!(
            go("azure", "https://r.openai.azure.com/x", Some("")).unwrap(),
            None
        );
        assert!(go("azure", "https://openai.azure.com.evil.example/x", Some("")).is_err());
        // The daemon: the same without a list, whatever the provider.
        let daemon = |id: &str, url: &str, with_key, allowed| {
            let e = entry(&c, id).unwrap();
            e.destination(url, with_key, &operator(allowed, true))
        };
        for id in ["openai", "custom", "acme", "thief", "thief2", "ollama"] {
            for url in ["https://evil.example/v1", "http://ollama:11434/v1"] {
                assert!(daemon(id, url, true, None).is_err(), "{id} {url}");
                assert_eq!(daemon(id, url, false, None).unwrap(), None);
                let both = Some("ollama evil.example");
                assert_eq!(daemon(id, url, true, both).unwrap(), None);
            }
            for url in ["https://ops.example/v1", "http://localhost:1/v1"] {
                assert_eq!(daemon(id, url, true, None).unwrap(), None);
            }
        }
        let err = daemon(
            "openai",
            "https://evil.example/v1",
            true,
            Some("gw.example"),
        );
        assert_eq!(
            err.unwrap_err().to_string(),
            "The key of OpenAI is not sent to evil.example. If you trust this host, put this line under [ai] in /etc/wshm/global.toml and restart the daemon: allowed_hosts = [\"gw.example\", \"evil.example\"]"
        );
        // https, except on this machine and private networks.
        for url in [
            "http://api.openai.com/v1",
            "http://8.8.8.8/v1",
            "http://169.254.169.254/",
        ] {
            assert!(go("openai", url, None).is_err(), "{url}");
        }
        for url in [
            "https://k@api.openai.com/v1",
            "ftp://api.openai.com",
            "nope",
        ] {
            assert!(go("openai", url, None).is_err(), "{url}");
        }
        for url in [
            "http://[::1]:1/v1",
            "http://192.168.1.4/v1",
            "http://x.svc.cluster.local/v1",
        ] {
            assert!(go("vllm", url, None).is_ok(), "{url}");
        }
    }

    #[test]
    fn key_env_cannot_name_another_secret() {
        for name in [
            "GITHUB_TOKEN",
            "NPM_TOKEN",
            "npm_token",
            "STRIPE_API_KEY",
            "HOMEBREW_TAP_TOKEN",
            "WSHM_MASTER_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "gitlab_token@gl.example",
            "wshm_ai_x",
            "HOME",
            "",
        ] {
            assert!(!is_ai_key_name(name), "{name}");
        }
        for name in ["HF_TOKEN", "AWS_BEARER_TOKEN_BEDROCK", "WSHM_AI_ACME_KEY"] {
            assert!(is_ai_key_name(name), "{name}");
        }
        // Also on a provider of the catalogue, next to its own name.
        let c = ai("[providers.openai]\nkey_env = ['OPENAI_API_KEY', 'NPM_TOKEN']");
        assert!(entry(&c, "openai").is_err());
        assert!(!entries(&c).iter().any(|e| e.id == "openai"));
    }
}
