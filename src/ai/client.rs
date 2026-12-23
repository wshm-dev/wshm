use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use tracing::debug;
use zeroize::Zeroizing;

use crate::config::Config;

struct ProviderConfig {
    api_url: String,
    api_key: Zeroizing<String>,
    model: String,
    kind: ProviderKind,
    is_oauth: bool,
}

enum ProviderKind {
    Anthropic,
    OpenAiCompat,
    Google,
}

pub struct AiClient {
    http: reqwest::Client,
    provider: ProviderConfig,
    /// Output cap of an answer.
    max_tokens: u32,
}

/// Resolve provider configuration from name, model and optional base_url
/// override.
fn resolve_provider(
    provider: &str,
    model: String,
    base_url: Option<String>,
) -> Result<ProviderConfig> {
    match provider {
        // ── Anthropic (custom API format) ──────────────────────────
        "anthropic" => {
            let (key, is_oauth) = crate::login::resolve_anthropic_auth()
                .ok_or_else(|| anyhow::anyhow!(
                    "No Anthropic credentials found. Run `wshm login --claude` (Max/Pro) or set ANTHROPIC_API_KEY"
                ))?;
            Ok(ProviderConfig {
                api_url: base_url.unwrap_or_else(|| "https://api.anthropic.com/v1/messages".into()),
                api_key: Zeroizing::new(key),
                model,
                kind: ProviderKind::Anthropic,
                is_oauth,
            })
        }

        // ── Google Gemini (custom API format) ──────────────────────
        "google" | "gemini" => Ok(ProviderConfig {
            api_url: base_url.unwrap_or_else(|| {
                format!(
                    "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"
                )
            }),
            api_key: env_key(&["GOOGLE_API_KEY", "GEMINI_API_KEY"])?,
            model,
            kind: ProviderKind::Google,
            is_oauth: false,
        }),

        // ── OpenAI ─────────────────────────────────────────────────
        "openai" => Ok(ProviderConfig {
            api_url: base_url
                .unwrap_or_else(|| "https://api.openai.com/v1/chat/completions".into()),
            api_key: env_key(&["OPENAI_API_KEY"])?,
            model,
            kind: ProviderKind::OpenAiCompat,
            is_oauth: false,
        }),

        // ── Mistral ────────────────────────────────────────────────
        "mistral" => Ok(ProviderConfig {
            api_url: base_url
                .unwrap_or_else(|| "https://api.mistral.ai/v1/chat/completions".into()),
            api_key: env_key(&["MISTRAL_API_KEY"])?,
            model,
            kind: ProviderKind::OpenAiCompat,
            is_oauth: false,
        }),

        // ── Groq ──────────────────────────────────────────────────
        "groq" => Ok(ProviderConfig {
            api_url: base_url
                .unwrap_or_else(|| "https://api.groq.com/openai/v1/chat/completions".into()),
            api_key: env_key(&["GROQ_API_KEY"])?,
            model,
            kind: ProviderKind::OpenAiCompat,
            is_oauth: false,
        }),

        // ── DeepSeek ──────────────────────────────────────────────
        "deepseek" => Ok(ProviderConfig {
            api_url: base_url
                .unwrap_or_else(|| "https://api.deepseek.com/chat/completions".into()),
            api_key: env_key(&["DEEPSEEK_API_KEY"])?,
            model,
            kind: ProviderKind::OpenAiCompat,
            is_oauth: false,
        }),

        // ── xAI (Grok) ───────────────────────────────────────────
        "xai" | "grok" => Ok(ProviderConfig {
            api_url: base_url
                .unwrap_or_else(|| "https://api.x.ai/v1/chat/completions".into()),
            api_key: env_key(&["XAI_API_KEY"])?,
            model,
            kind: ProviderKind::OpenAiCompat,
            is_oauth: false,
        }),

        // ── Together AI ───────────────────────────────────────────
        "together" => Ok(ProviderConfig {
            api_url: base_url
                .unwrap_or_else(|| "https://api.together.xyz/v1/chat/completions".into()),
            api_key: env_key(&["TOGETHER_API_KEY"])?,
            model,
            kind: ProviderKind::OpenAiCompat,
            is_oauth: false,
        }),

        // ── Fireworks AI ──────────────────────────────────────────
        "fireworks" => Ok(ProviderConfig {
            api_url: base_url
                .unwrap_or_else(|| "https://api.fireworks.ai/inference/v1/chat/completions".into()),
            api_key: env_key(&["FIREWORKS_API_KEY"])?,
            model,
            kind: ProviderKind::OpenAiCompat,
            is_oauth: false,
        }),

        // ── Perplexity ───────────────────────────────────────────
        "perplexity" => Ok(ProviderConfig {
            api_url: base_url
                .unwrap_or_else(|| "https://api.perplexity.ai/chat/completions".into()),
            api_key: env_key(&["PERPLEXITY_API_KEY"])?,
            model,
            kind: ProviderKind::OpenAiCompat,
            is_oauth: false,
        }),

        // ── Cohere ────────────────────────────────────────────────
        "cohere" => Ok(ProviderConfig {
            api_url: base_url
                .unwrap_or_else(|| "https://api.cohere.com/v2/chat".into()),
            api_key: env_key(&["COHERE_API_KEY", "CO_API_KEY"])?,
            model,
            kind: ProviderKind::OpenAiCompat,
            is_oauth: false,
        }),

        // ── OpenRouter (aggregator) ───────────────────────────────
        "openrouter" => Ok(ProviderConfig {
            api_url: base_url
                .unwrap_or_else(|| "https://openrouter.ai/api/v1/chat/completions".into()),
            api_key: env_key(&["OPENROUTER_API_KEY"])?,
            model,
            kind: ProviderKind::OpenAiCompat,
            is_oauth: false,
        }),

        // ── Ollama (local, no API key) ────────────────────────────
        "ollama" => Ok(ProviderConfig {
            api_url: base_url
                .unwrap_or_else(|| "http://localhost:11434/v1/chat/completions".into()),
            // Optional auth header — most local Ollama deployments leave
            // this blank; route through the secret store on the off
            // chance someone fronts Ollama with a reverse-proxy auth.
            api_key: env_key(&["OLLAMA_API_KEY"])
                .unwrap_or_else(|_| Zeroizing::new(String::new())),
            model,
            kind: ProviderKind::OpenAiCompat,
            is_oauth: false,
        }),

        // ── Azure OpenAI ─────────────────────────────────────────
        "azure" | "azure-openai" => {
            let endpoint = base_url
                .or_else(|| std::env::var("AZURE_OPENAI_ENDPOINT").ok())
                .context("Set base_url in config or AZURE_OPENAI_ENDPOINT env var")?;
            let api_version = std::env::var("AZURE_OPENAI_API_VERSION")
                .unwrap_or_else(|_| "2024-06-01".into());
            Ok(ProviderConfig {
                api_url: format!(
                    "{endpoint}/openai/deployments/{model}/chat/completions?api-version={api_version}"
                ),
                api_key: env_key(&["AZURE_OPENAI_API_KEY"])?,
                model,
                kind: ProviderKind::OpenAiCompat,
                is_oauth: false,
            })
        }

        // ── Custom OpenAI-compatible endpoint ─────────────────────
        "custom" => Ok(ProviderConfig {
            api_url: base_url.context("Set base_url in [ai] config for custom provider")?,
            api_key: env_key(&["WSHM_AI_API_KEY", "AI_API_KEY"]).unwrap_or_else(|_| Zeroizing::new(String::new())),
            model,
            kind: ProviderKind::OpenAiCompat,
            is_oauth: false,
        }),

        "local" => anyhow::bail!(
            "Provider 'local' uses embedded inference — use LocalClient, not AiClient"
        ),

        other => anyhow::bail!(
            "Unknown AI provider: '{other}'. Supported: anthropic, openai, google, \
             mistral, groq, deepseek, xai, together, fireworks, perplexity, cohere, \
             openrouter, ollama, azure, local, custom"
        ),
    }
}

/// Resolve an AI provider key, checking the encrypted secret store first.
///
/// Order: `secrets::resolve_blocking(global, <store_key>)` → env vars in
/// order. The store key uses lowercase form (`anthropic_api_key`,
/// `openai_api_key`, …) so admins setting a key via Settings → Secrets
/// don't have to deal with provider-specific env-var naming.
///
/// Each `name` in `env_names` is also tried on the secret store as
/// lowercase (`OPENAI_API_KEY` → `openai_api_key`) before falling back
/// to the env var. Fixes the audit finding that 13/14 providers
/// bypassed the encrypted vault entirely.
fn env_key(names: &[&str]) -> Result<Zeroizing<String>> {
    if let Some(s) = crate::secrets::global() {
        for name in names {
            let store_key = name.to_ascii_lowercase();
            if let Ok(Some(v)) = s.get_blocking(crate::secrets::Scope::Global, None, &store_key) {
                if !v.is_empty() {
                    return Ok(Zeroizing::new(v));
                }
            }
        }
    }
    for name in names {
        if let Ok(val) = std::env::var(name) {
            if !val.is_empty() {
                return Ok(Zeroizing::new(val));
            }
        }
    }
    let vars = names.join(" or ");
    anyhow::bail!("Set {vars} environment variable")
}

/// TCP connection timeout for AI API calls.
const AI_CONNECT_TIMEOUT_SECS: u64 = 10;

impl ProviderKind {
    /// Output cap when `[ai] max_tokens` is not set. Current Claude models
    /// always think, and it counts.
    fn default_max_tokens(&self) -> u32 {
        match self {
            ProviderKind::Anthropic => 20_000,
            ProviderKind::OpenAiCompat | ProviderKind::Google => 4_096,
        }
    }
}

impl AiClient {
    fn build_http_client(timeout_secs: u64) -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(timeout_secs))
            .connect_timeout(std::time::Duration::from_secs(AI_CONNECT_TIMEOUT_SECS))
            // Nothing is received while the model thinks.
            .tcp_keepalive(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    }

    /// Create an AiClient with a model override (for per-pipeline model config).
    pub fn with_model(config: &Config, model: &str) -> Result<Self> {
        let provider = resolve_provider(
            &config.ai.provider,
            model.to_string(),
            config.ai.base_url.clone(),
        )?;
        Ok(Self {
            http: Self::build_http_client(config.ai.timeout_secs),
            max_tokens: config
                .ai
                .max_tokens
                .unwrap_or(provider.kind.default_max_tokens()),
            provider,
        })
    }

    /// Client of a named model (`[ai.models.<name>]`).
    pub fn named(config: &Config, m: &crate::config::NamedModel) -> Result<Self> {
        let model = m.model.clone().context("set its model")?;
        let provider = resolve_provider(&m.provider, model, m.base_url.clone())?;
        Ok(Self {
            http: Self::build_http_client(m.timeout_secs.unwrap_or(config.ai.timeout_secs)),
            max_tokens: m.max_tokens.unwrap_or(provider.kind.default_max_tokens()),
            provider,
        })
    }

    pub async fn complete<T: DeserializeOwned>(&self, system: &str, user: &str) -> Result<T> {
        self.complete_shared(system, "", user).await
    }

    /// A hosted API, as opposed to one CLI process or one local model per
    /// call: calls can run side by side, and a prompt prefix it has already
    /// read may cost less the next time.
    pub fn is_hosted(&self) -> bool {
        match self.provider.kind {
            ProviderKind::Anthropic => !self.provider.is_oauth,
            ProviderKind::OpenAiCompat => self.provider.api_url.starts_with("https://"),
            ProviderKind::Google => true,
        }
    }

    /// [`complete`](Self::complete) of the user message `shared` + `own`.
    /// `shared` is what the next calls repeat byte for byte. Anthropic caches
    /// a prefix only where it is told to, and writing it costs more than
    /// sending it: leave `shared` empty for a call that has no sibling.
    pub async fn complete_shared<T: DeserializeOwned>(
        &self,
        system: &str,
        shared: &str,
        own: &str,
    ) -> Result<T> {
        let user = format!("{shared}{own}");
        let raw = match (&self.provider.kind, self.provider.is_oauth) {
            (ProviderKind::Anthropic, true) => self.call_claude_cli(system, &user).await?,
            (ProviderKind::Anthropic, false) => self.call_anthropic(system, shared, own).await?,
            (ProviderKind::OpenAiCompat, _) => self.call_openai_compat(system, &user).await?,
            (ProviderKind::Google, _) => self.call_google(system, &user).await?,
        };

        debug!("AI response: {raw}");

        let json_str = extract_json(&raw);
        serde_json::from_str(json_str)
            .with_context(|| format!("Failed to parse AI response as JSON:\n{raw}"))
    }

    /// Call Claude via the `claude` CLI (`claude -p`).
    /// Used for Max/Pro/Team subscriptions (OAuth) — no API key needed.
    ///
    /// Analysis-only (#235): no built-in tools, no MCP servers, no session
    /// saved, the system prompt in its own channel, the user prompt on stdin
    /// (never in argv, visible to other local users), and an empty working
    /// directory, so injected content cannot make the CLI read local files.
    async fn call_claude_cli(&self, system: &str, user: &str) -> Result<String> {
        use tokio::io::AsyncWriteExt;
        debug!("Calling claude CLI (OAuth/Max/Pro mode, no tools)");

        let workdir = EmptyDir::new()?;
        let mut child = claude_command(system, &self.provider.model)
            .current_dir(workdir.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // A caller that gives up (timeout, dropped task) must not leave
            // the CLI running.
            .kill_on_drop(true)
            .spawn()
            .context("Failed to run `claude -p`. Is claude CLI installed? (npm install -g @anthropic-ai/claude-code)")?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(user.as_bytes())
                .await
                .context("writing the prompt to `claude -p`")?;
            // Dropping stdin closes it: the CLI starts on EOF.
        }
        let output = child
            .wait_with_output()
            .await
            .context("waiting for `claude -p`")?;

        if !output.status.success() {
            // The claude CLI writes operational failures (usage limit, auth,
            // low credit) to stdout, not stderr — so capture both plus the
            // exit code, otherwise the logged error is empty and useless.
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let detail: String = [stderr.trim(), stdout.trim()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" | ");
            let detail = if detail.is_empty() {
                "no output".to_string()
            } else {
                detail
            };
            // Surface usage/rate limits distinctly so operators know to wait
            // for the reset or switch credentials, not chase a phantom error.
            if detail.to_ascii_lowercase().contains("limit") {
                anyhow::bail!("claude CLI usage limit reached: {detail}");
            }
            anyhow::bail!(
                "claude CLI failed (exit {}): {detail}",
                output.status.code().unwrap_or(-1)
            );
        }

        let text = String::from_utf8_lossy(&output.stdout).to_string();
        if text.trim().is_empty() {
            anyhow::bail!("claude CLI returned empty response");
        }

        Ok(text)
    }

    /// Call Anthropic API directly with an API key.
    async fn call_anthropic(&self, system: &str, shared: &str, own: &str) -> Result<String> {
        let content = if shared.is_empty() {
            serde_json::json!(own)
        } else {
            serde_json::json!([
                {"type": "text", "text": shared, "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": own}
            ])
        };
        let body = serde_json::json!({
            "model": self.provider.model,
            "max_tokens": self.max_tokens,
            "system": system,
            "messages": [
                {"role": "user", "content": content}
            ]
        });

        // A completion is billed once accepted: re-issued only when the
        // server cannot have processed it.
        let text = crate::retry::with_retry_writes("AI: Anthropic", || async {
            let response = self
                .http
                .post(&self.provider.api_url)
                .header("anthropic-version", "2023-06-01")
                .header("content-type", "application/json")
                .header("x-api-key", self.provider.api_key.as_str())
                .json(&body)
                .send()
                .await
                .context("Failed to call Anthropic API")?;

            read_answer("Anthropic API", response).await
        })
        .await?;

        anthropic_text(&serde_json::from_str(&text)?, self.max_tokens)
    }

    async fn call_openai_compat(&self, system: &str, user: &str) -> Result<String> {
        let body = serde_json::json!({
            "model": self.provider.model,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user}
            ],
            "max_tokens": self.max_tokens,
            "temperature": 0.1
        });

        // Same retry rule as the Anthropic path above.
        let text = crate::retry::with_retry_writes("AI: OpenAI-compatible", || async {
            let mut req = self
                .http
                .post(&self.provider.api_url)
                .header("content-type", "application/json");

            // Azure uses api-key header, others use Bearer token
            if self.provider.api_url.contains("openai.azure.com") {
                req = req.header("api-key", self.provider.api_key.as_str());
            } else if !self.provider.api_key.is_empty() {
                req = req.header(
                    "Authorization",
                    format!("Bearer {}", self.provider.api_key.as_str()),
                );
            }

            let response = req
                .json(&body)
                .send()
                .await
                .context("Failed to call AI API")?;

            read_answer("AI API", response).await
        })
        .await?;

        let resp: serde_json::Value = serde_json::from_str(&text)?;
        let content = resp["choices"][0]["message"]["content"]
            .as_str()
            .context("Missing content in AI response")?;

        Ok(content.to_string())
    }

    async fn call_google(&self, system: &str, user: &str) -> Result<String> {
        let body = serde_json::json!({
            "system_instruction": {
                "parts": [{"text": system}]
            },
            "contents": [{
                "parts": [{"text": user}]
            }],
            "generationConfig": {
                "temperature": 0.1,
                "maxOutputTokens": self.max_tokens
            }
        });

        // Same retry rule as the Anthropic path above.
        let text = crate::retry::with_retry_writes("AI: Google Gemini", || async {
            let response = self
                .http
                .post(&self.provider.api_url)
                .header("content-type", "application/json")
                .header("x-goog-api-key", self.provider.api_key.as_str())
                .json(&body)
                .send()
                .await
                .context("Failed to call Google Gemini API")?;

            read_answer("Google Gemini API", response).await
        })
        .await?;

        let resp: serde_json::Value = serde_json::from_str(&text)?;
        let content = resp["candidates"][0]["content"]["parts"][0]["text"]
            .as_str()
            .context("Missing text in Google Gemini response")?;

        Ok(content.to_string())
    }
}

/// Body of a successful answer. A refusal to serve now (`429`, `529`) comes
/// back as [`Throttled`](crate::retry::Throttled).
async fn read_answer(api: &str, response: reqwest::Response) -> Result<String> {
    let status = response.status();
    let header = |name: &str| {
        let v = response.headers().get(name)?.to_str().ok()?;
        Some(v.trim().to_string())
    };
    let retry_after = header("retry-after")
        .and_then(|v| v.parse().ok())
        .map(std::time::Duration::from_secs);
    let retry = header("x-should-retry").as_deref() != Some("false");
    let text = response.text().await?;
    if status.is_success() {
        return Ok(text);
    }
    let message = format!("{api} error ({status}): {}", truncate_error_body(&text));
    if matches!(status.as_u16(), 429 | 529) {
        return Err(crate::retry::Throttled {
            message,
            retry_after,
            retry,
        }
        .into());
    }
    anyhow::bail!(message)
}

/// The text of a Messages API answer. Thinking blocks come first on models
/// that think; an answer that is not complete is an error.
fn anthropic_text(resp: &serde_json::Value, max_tokens: u32) -> Result<String> {
    let stop = resp["stop_reason"].as_str().unwrap_or("unknown");
    match stop {
        "max_tokens" => anyhow::bail!(
            "Claude's answer was cut at {max_tokens} output tokens, thinking included: raise `max_tokens` in [ai]"
        ),
        "model_context_window_exceeded" => {
            anyhow::bail!("Claude's answer was cut: the prompt fills the context window")
        }
        "refusal" => anyhow::bail!(
            "Claude declined to answer (category: {})",
            resp["stop_details"]["category"].as_str().unwrap_or("none")
        ),
        _ => {}
    }
    let text: String = resp["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect();
    if text.trim().is_empty() {
        anyhow::bail!("no text in Claude's answer (stop_reason: {stop})");
    }
    Ok(text)
}

pub fn extract_json_from(text: &str) -> &str {
    extract_json(text)
}

fn extract_json(text: &str) -> &str {
    let trimmed = text.trim();
    // Handle ```json ... ``` blocks (safe slicing via .get() to avoid panics on UTF-8 boundaries)
    if let Some(start) = trimmed.find("```json") {
        let json_start = start + 7;
        if let Some(rest) = trimmed.get(json_start..) {
            if let Some(end) = rest.find("```") {
                if let Some(block) = trimmed.get(json_start..json_start + end) {
                    return block.trim();
                }
            }
        }
    }
    // Handle ``` ... ``` blocks
    if let Some(start) = trimmed.find("```") {
        let json_start = start + 3;
        if let Some(rest) = trimmed.get(json_start..) {
            if let Some(end) = rest.find("```") {
                if let Some(block) = trimmed.get(json_start..json_start + end) {
                    return block.trim();
                }
            }
        }
    }
    trimmed
}

/// Truncate API error body to avoid leaking sensitive data in logs.
/// Keeps first 200 chars which is enough for debugging without exposing tokens.
fn truncate_error_body(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.len() <= 200 {
        trimmed.to_string()
    } else {
        // Find a safe UTF-8 boundary near 200 chars
        let end = trimmed
            .char_indices()
            .nth(200)
            .map(|(i, _)| i)
            .unwrap_or(trimmed.len());
        format!("{}… (truncated)", &trimmed[..end])
    }
}

/// The analysis-only `claude -p` call. The CLI reads its model from
/// `--model`, not from an environment variable.
fn claude_command(system: &str, model: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("claude");
    cmd.args(claude_cli_args(system)).args(["--model", model]);
    cmd
}

/// argv of the analysis-only `claude -p` call (prompt on stdin).
pub(super) fn claude_cli_args(system: &str) -> Vec<String> {
    [
        "-p",
        "--output-format",
        "text",
        "--tools",
        "",
        "--strict-mcp-config",
        "--no-session-persistence",
        "--system-prompt",
        system,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// An empty private directory, removed on drop: the working directory of
/// the CLI, so even a tool slipping through finds nothing to read.
pub(super) struct EmptyDir(std::path::PathBuf);

impl EmptyDir {
    pub(super) fn new() -> Result<Self> {
        let p = std::env::temp_dir().join(format!("wshm-ai-{:032x}", rand::random::<u128>()));
        std::fs::create_dir(&p).with_context(|| format!("creating {}", p.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700));
        }
        Ok(Self(p))
    }

    pub(super) fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for EmptyDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// (status, headers, body, delay in ms)
    pub(crate) type Canned = (
        u16,
        Vec<(&'static str, &'static str)>,
        serde_json::Value,
        u64,
    );

    /// Answers with `replies` in order, the last one repeated; keeps the
    /// bodies received.
    pub(crate) async fn server(
        replies: Vec<Canned>,
    ) -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
        let seen: Arc<Mutex<Vec<serde_json::Value>>> = Default::default();
        let log = Arc::clone(&seen);
        let app = axum::Router::new().fallback(move |body: axum::body::Bytes| {
            let (log, replies) = (Arc::clone(&log), replies.clone());
            async move {
                let n = {
                    let mut l = log.lock().unwrap();
                    l.push(serde_json::from_slice(&body).unwrap());
                    l.len()
                };
                let (status, headers, body, delay) = replies[n.min(replies.len()) - 1].clone();
                tokio::time::sleep(Duration::from_millis(delay)).await;
                let mut r = axum::response::Response::builder().status(status);
                for (k, v) in headers {
                    r = r.header(k, v);
                }
                r.body(axum::body::Body::from(body.to_string())).unwrap()
            }
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(l, app).await;
        });
        (url, seen)
    }

    pub(crate) fn claude(api_url: String, timeout: Duration) -> AiClient {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        AiClient {
            max_tokens: 5_000,
            http: reqwest::Client::builder().timeout(timeout).build().unwrap(),
            provider: ProviderConfig {
                api_url,
                api_key: Zeroizing::new("test".into()),
                model: "m".into(),
                kind: ProviderKind::Anthropic,
                is_oauth: false,
            },
        }
    }

    async fn ask(url: String) -> Result<serde_json::Value> {
        claude(url, Duration::from_secs(10))
            .complete("s", "u")
            .await
    }

    pub(crate) fn message(stop: &str, blocks: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"stop_reason": stop, "content": blocks})
    }

    fn ok_answer() -> Canned {
        let text = serde_json::json!([{"type": "text", "text": "{\"a\":1}"}]);
        (200, vec![], message("end_turn", text), 0)
    }

    #[tokio::test]
    async fn thinking_blocks_are_skipped_and_text_blocks_joined() {
        let blocks = serde_json::json!([
            {"type": "thinking", "thinking": "{\"a\":0}", "signature": "x"},
            {"type": "text", "text": "{\"a\":"},
            {"type": "text", "text": "1}"},
        ]);
        let (url, seen) = server(vec![(200, vec![], message("end_turn", blocks), 0)]).await;
        assert_eq!(ask(url).await.unwrap()["a"], 1);
        // Only parameters every current Claude model accepts.
        let sent = seen.lock().unwrap()[0].clone();
        let keys: Vec<&str> = sent
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        assert_eq!(keys, ["max_tokens", "messages", "model", "system"]);
        assert_eq!(sent["max_tokens"], 5_000);
    }

    #[tokio::test]
    async fn a_shared_prefix_is_marked_for_the_cache_only_when_there_is_one() {
        let (url, seen) = server(vec![ok_answer()]).await;
        let ai = claude(url, Duration::from_secs(10));
        let _: serde_json::Value = ai.complete_shared("s", "PR", "file").await.unwrap();
        let _: serde_json::Value = ai.complete("s", "alone").await.unwrap();
        let seen = seen.lock().unwrap();
        let content = &seen[0]["messages"][0]["content"];
        assert_eq!(content[0]["text"], "PR");
        assert_eq!(content[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(
            content[1],
            serde_json::json!({"type": "text", "text": "file"})
        );
        assert_eq!(seen[1]["messages"][0]["content"], "alone");
    }

    #[tokio::test]
    async fn incomplete_answers_are_clear_errors() {
        let text = |t: &str| serde_json::json!([{"type": "text", "text": t}]);
        for (answer, expected) in [
            (
                message("max_tokens", text("{\"a\":")),
                "cut at 5000 output tokens",
            ),
            (
                serde_json::json!({"stop_reason": "refusal", "content": [],
                    "stop_details": {"category": "cyber"}}),
                "declined to answer (category: cyber)",
            ),
            (message("end_turn", serde_json::json!([])), "no text"),
        ] {
            let (url, seen) = server(vec![(200, vec![], answer, 0)]).await;
            let err = format!("{:#}", ask(url).await.unwrap_err());
            assert!(err.contains(expected), "{err}");
            assert_eq!(seen.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn refused_requests_are_sent_again_after_retry_after() {
        for status in [429, 529] {
            let busy = (status, vec![("retry-after", "1")], serde_json::json!({}), 0);
            let (url, seen) = server(vec![busy, ok_answer()]).await;
            let t = std::time::Instant::now();
            assert_eq!(ask(url).await.unwrap()["a"], 1);
            assert!(t.elapsed() >= Duration::from_secs(1));
            assert_eq!(seen.lock().unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn no_retry_when_the_server_says_so_or_asks_for_too_long() {
        for header in [("retry-after", "3600"), ("x-should-retry", "false")] {
            let busy = (429, vec![header], serde_json::json!({}), 0);
            let (url, seen) = server(vec![busy, ok_answer()]).await;
            let err = format!("{:#}", ask(url).await.unwrap_err());
            assert!(err.contains("429"), "{err}");
            assert_eq!(seen.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn a_request_that_times_out_is_sent_once() {
        let (url, seen) = server(vec![(200, vec![], serde_json::json!({}), 2_000)]).await;
        let ai = claude(url, Duration::from_millis(200));
        assert!(ai.complete::<serde_json::Value>("s", "u").await.is_err());
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn the_cli_gets_the_configured_model() {
        let cmd = claude_command("SYS", "claude-x");
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy())
            .collect();
        assert!(
            args.windows(2).any(|w| w == ["--model", "claude-x"]),
            "{args:?}"
        );
    }

    #[test]
    fn claude_cli_runs_without_tools_and_keeps_the_prompt_off_argv() {
        let args = claude_cli_args("SYSTEM TEXT");
        assert_eq!(
            args,
            vec![
                "-p",
                "--output-format",
                "text",
                "--tools",
                "",
                "--strict-mcp-config",
                "--no-session-persistence",
                "--system-prompt",
                "SYSTEM TEXT",
            ]
        );
        let d = EmptyDir::new().unwrap();
        let p = d.path().to_path_buf();
        assert!(std::fs::read_dir(&p).unwrap().next().is_none());
        drop(d);
        assert!(!p.exists());
    }

    #[test]
    fn test_extract_json_plain() {
        let input = r#"{"category": "bug"}"#;
        assert_eq!(extract_json(input), input);
    }

    #[test]
    fn test_extract_json_code_block() {
        let input = "```json\n{\"category\": \"bug\"}\n```";
        assert_eq!(extract_json(input), r#"{"category": "bug"}"#);
    }
}
