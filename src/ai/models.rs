//! Model lists of the providers, and patterns such as `claude-sonnet-*`.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use regex::Regex;
use serde::Serialize;
use serde_json::Value;

use super::catalog::{Api, Auth, Entry};

const CACHE_TTL: Duration = Duration::from_secs(3600);
/// A list that failed is not asked again before this.
const RETRY_AFTER: Duration = Duration::from_secs(60);
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest answer read: the longest public list is 1 MB.
const MAX_BYTES: usize = 8 << 20;
const MAX_PAGES: usize = 20;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Model {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Unix time. Unknown for some providers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
    /// The provider announces its end.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub deprecated: bool,
}

pub type Models = Arc<Vec<Model>>;

type Cached = (Instant, Result<Models, String>);
static CACHE: LazyLock<Mutex<HashMap<String, Cached>>> = LazyLock::new(Default::default);

fn cache_key(e: &Entry) -> String {
    let url = e.list_url().unwrap_or_default();
    let keys = e.provider.key_env.as_deref().unwrap_or_default();
    format!("{} {url} {}", e.id, keys.join(","))
}

/// The list in memory, if it is recent.
pub fn cached(e: &Entry) -> Option<Models> {
    let cache = CACHE.lock().ok()?;
    let (at, list) = cache.get(&cache_key(e))?;
    (at.elapsed() < CACHE_TTL)
        .then(|| list.clone().ok())
        .flatten()
}

/// Forget the list in memory, also a failure: the key may have changed.
pub fn forget(e: &Entry) {
    if let Ok(mut cache) = CACHE.lock() {
        cache.remove(&cache_key(e));
    }
}

/// The text models of a provider, newest first. Free: no model is called.
pub async fn list(e: &Entry) -> Result<Models> {
    let key = cache_key(e);
    let known = CACHE.lock().ok().and_then(|c| c.get(&key).cloned());
    if let Some((at, list)) = known {
        let ttl = if list.is_ok() { CACHE_TTL } else { RETRY_AFTER };
        if at.elapsed() < ttl {
            return list.map_err(anyhow::Error::msg);
        }
    }
    let list = tokio::time::timeout(LIST_TIMEOUT, fetch(e))
        .await
        .unwrap_or_else(|_| bail!("no answer after {}s", LIST_TIMEOUT.as_secs()))
        .map(Arc::new)
        .with_context(|| format!("model list of {}", e.name()))
        .map_err(|err| format!("{err:#}"));
    if let Ok(mut c) = CACHE.lock() {
        c.insert(key, (Instant::now(), list.clone()));
    }
    list.map_err(anyhow::Error::msg)
}

async fn fetch(e: &Entry) -> Result<Vec<Model>> {
    let mut models = if e.api() == Api::Cli {
        parse(&super::cli::list_models(&e.id).await?).0
    } else {
        match e.auth() {
            Ok(Auth::Key(key)) => pages(e, &key).await?,
            Ok(Auth::ClaudeCli) => bail!(
                "the list needs an API key; a Claude subscription takes: {}",
                super::catalog::claude_aliases().join(", ")
            ),
            // Some lists are public.
            Err(no_key) => pages(e, "").await.map_err(|_| no_key)?,
        }
    };
    if models.is_empty() {
        bail!("the provider returned no text model");
    }
    let dated = has_dates(&models);
    // Without dates, the order of the provider stands.
    models.sort_by_key(|m| std::cmp::Reverse(m.created.filter(|_| dated)));
    Ok(models)
}

async fn pages(e: &Entry, key: &str) -> Result<Vec<Model>> {
    let first = e
        .list_url()
        .context("this provider has no model list wshm can read: set the exact model")?;
    let http = reqwest::Client::builder()
        .timeout(LIST_TIMEOUT)
        .redirect(super::catalog::same_host_redirects())
        .build()?;
    let mut models: Vec<Model> = Vec::new();
    let mut url = first.clone();
    for _ in 0..MAX_PAGES {
        e.check_destination(&url, !key.is_empty())?;
        let mut req = http.get(&url);
        for (k, v) in e.provider.headers.iter().flatten() {
            req = req.header(k, v);
        }
        if !key.is_empty() {
            req = match e.api() {
                Api::Anthropic => req.header("x-api-key", key),
                Api::Google => req.header("x-goog-api-key", key),
                Api::Azure => req.header("api-key", key),
                _ => req.bearer_auth(key),
            };
        }
        if e.api() == Api::Anthropic {
            req = req.header("anthropic-version", super::client::ANTHROPIC_VERSION);
        }
        let (page, next) = parse(&read_json(req.send().await?, key).await?);
        let before = models.len();
        for m in page {
            if !models.iter().any(|x| x.id == m.id) {
                models.push(m);
            }
        }
        match next.and_then(|n| n.url(&first)) {
            Some(n) if models.len() > before => url = n,
            _ => break,
        }
    }
    Ok(models)
}

/// JSON of a successful answer, of a bounded size.
async fn read_json(mut r: reqwest::Response, key: &str) -> Result<Value> {
    let status = r.status();
    let mut body = Vec::new();
    while let Some(chunk) = r.chunk().await? {
        if body.len() + chunk.len() > MAX_BYTES {
            bail!("answer larger than {} MB", MAX_BYTES >> 20);
        }
        body.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        let text = super::client::without_key(&String::from_utf8_lossy(&body), key);
        bail!("{status}: {}", super::client::truncate_error_body(&text));
    }
    serde_json::from_slice(&body).context("the answer is not JSON")
}

enum Next {
    /// Query parameter to add to the first address.
    Param(&'static str, String),
    Url(String),
}

impl Next {
    fn url(self, first: &str) -> Option<String> {
        let mut first = reqwest::Url::parse(first).ok()?;
        match self {
            Next::Param(name, value) => {
                first.query_pairs_mut().append_pair(name, &value);
                Some(first.into())
            }
            // The key goes with it: same server only.
            Next::Url(u) => {
                let u = first.join(&u).ok()?;
                (u.origin() == first.origin()).then(|| u.into())
            }
        }
    }
}

/// Models of one answer and where the next one is. The formats only differ
/// by the names of the fields, so one reader does for all of them:
/// OpenAI `{data: [{id, created}]}`, Anthropic (+ `has_more`, `last_id`),
/// Google `{models: [{name}], nextPageToken}`, Cohere `{models: [{name}],
/// next_page_token}`, Codex `{models: [{slug}]}`, or a bare array.
fn parse(v: &Value) -> (Vec<Model>, Option<Next>) {
    let items = v["data"]
        .as_array()
        .or_else(|| v["models"].as_array())
        .or_else(|| v.as_array());
    let models = items.into_iter().flatten().filter_map(model).collect();
    let text = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(String::from);
    let next = if v["has_more"] == true {
        text("last_id").map(|id| Next::Param("after_id", id))
    } else if let Some(t) = text("nextPageToken") {
        Some(Next::Param("pageToken", t))
    } else if let Some(t) = text("next_page_token") {
        Some(Next::Param("page_token", t))
    } else {
        v["links"]["next"].as_str().map(|u| Next::Url(u.into()))
    };
    (models, next)
}

fn model(m: &Value) -> Option<Model> {
    let str_of = |k: &str| m[k].as_str().filter(|s| !s.is_empty());
    let id = str_of("id").or(str_of("slug")).or(str_of("name"))?;
    if !is_text(m) || m["visibility"] == "hide" {
        return None;
    }
    let name = ["display_name", "displayName", "title", "name"]
        .into_iter()
        .find_map(str_of)
        .filter(|n| *n != id);
    let context = [
        "context_length",
        "context_window",
        "context_size",
        "max_context_length",
        "inputTokenLimit",
    ]
    .iter()
    .find_map(|k| m[*k].as_u64())
    .filter(|n| *n > 0);
    // Vercel puts the same `created` everywhere, and the real date here.
    let created = ["released", "created", "created_at"]
        .iter()
        .find_map(|k| date(&m[*k]));
    let state = m["lifecycle"]["state"].as_str().or(m["lifecycle"].as_str());
    let set = |v: &Value| !matches!(v, Value::Null | Value::Bool(false));
    Some(Model {
        id: id.strip_prefix("models/").unwrap_or(id).to_string(),
        name: name.map(String::from),
        created,
        context,
        deprecated: set(&m["deprecation"])
            || set(&m["is_deprecated"])
            || set(&m["expiration_date"])
            || matches!(state, Some("deprecated" | "retired")),
    })
}

/// Whether the model writes text, when the list tells; yes otherwise.
fn is_text(m: &Value) -> bool {
    let has = |v: &Value, wanted: &str| {
        v.as_array().map(|a| {
            a.iter()
                .any(|x| x.as_str().is_some_and(|x| x.contains(wanted)))
        })
    };
    let modalities = [
        &m["architecture"]["output_modalities"],
        &m["output_modalities"],
        &m["modalities"]["output"],
    ];
    let mut told = modalities
        .into_iter()
        .map(|v| has(v, "text"))
        .chain([
            has(&m["supportedGenerationMethods"], "generateContent"),
            // `chat` or `/api/v1/chat/completions`.
            has(&m["endpoints"], "chat"),
            has(&m["metadata"]["tags"], "chat"),
            m["max_completion_tokens"].as_u64().map(|n| n > 0),
            m["capabilities"]["completion_chat"].as_bool(),
            m["supports_chat"].as_bool(),
            ["type", "model_type"]
                .iter()
                .find_map(|k| m[*k].as_str())
                .filter(|t| *t != "model")
                .map(|t| ["chat", "language", "text", "llm", "vlm", "code"].contains(&t)),
        ])
        .flatten();
    told.all(|t| t)
}

fn date(v: &Value) -> Option<i64> {
    let t = match v {
        Value::String(s) => chrono::DateTime::parse_from_rfc3339(s).ok()?.timestamp(),
        _ => v.as_f64()? as i64,
    };
    let t = if t > 100_000_000_000 { t / 1000 } else { t };
    // Placeholders: 0, or the same day of 1993 for every model at NVIDIA.
    (t > 1_420_070_400).then_some(t)
}

/// Whether the dates of the list tell models apart.
fn has_dates(models: &[Model]) -> bool {
    let mut dates = models.iter().filter_map(|m| m.created);
    dates.next().is_some_and(|first| dates.any(|d| d != first))
}

pub fn is_pattern(model: &str) -> bool {
    model.contains('*')
}

/// The model a pattern stands for: the newest one, by date when the list has
/// dates, by version otherwise.
///
/// `*` first stands for a version (`5.6`, `4-7`, `5p3`), so `gpt-*` is not
/// `gpt-5-mini` nor `gpt-6-preview`. When that finds nothing it stands for
/// any text.
///
/// `excludes` (`[ai] pattern_excludes`): words of the models left out, unless
/// the pattern has them too.
pub fn pick<'a>(pattern: &str, models: &'a [Model], excludes: &[String]) -> Option<&'a Model> {
    let dated = has_dates(models);
    let asked = pattern.to_lowercase();
    let mut excludes: Vec<String> = excludes.iter().map(|w| w.to_lowercase()).collect();
    excludes.retain(|w| !w.is_empty() && !asked.contains(w.as_str()));
    let excluded = |id: &str| {
        let id = id.to_lowercase();
        excludes.iter().any(|w| id.contains(w.as_str()))
    };
    let newest = |star: &str| {
        let parts: Vec<String> = pattern.split('*').map(regex::escape).collect();
        let re = Regex::new(&format!("(?i)^{}$", parts.join(star))).ok()?;
        models
            .iter()
            .filter(|m| !m.deprecated && !excluded(&m.id))
            .filter_map(|m| {
                let found = re.captures(&m.id)?;
                let version = version(found.get(1).map_or("", |v| v.as_str()));
                let date = m.created.filter(|_| dated).unwrap_or(0);
                Some(((date, version), m))
            })
            .max_by(|(a, _), (b, _)| a.cmp(b))
            .map(|(_, m)| m)
    };
    newest(r"(\d+(?:[.\-_p]\d+)*)").or_else(|| newest("(.*)"))
}

/// Order of two versions: numbers, then the date some names end with
/// (`4-20250514`, `4.1-1214`, `05-2026`).
fn version(s: &str) -> (Vec<u64>, u64) {
    let mut numbers = Vec::new();
    let mut parts = s
        .split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .peekable();
    while let Some(p) = parts.next() {
        let n = p.parse().unwrap_or(0);
        // Month before a year.
        let year = parts.peek().and_then(|y| y.parse::<u64>().ok());
        if let (true, Some(y @ 2000..=2999)) = (p.len() == 2 && n <= 12, year) {
            return (numbers, y * 100 + n);
        }
        if p.len() >= 4 {
            return (numbers, n);
        }
        numbers.push(n);
    }
    (numbers, 0)
}

static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d+(?:[.\-_p]\d+)*").expect("valid"));

/// The pattern that follows the versions of a model: `claude-sonnet-*` for
/// `claude-sonnet-4-5-20250929`. `None` when its name has no version.
fn family(model: &str) -> Option<String> {
    static DAY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"-(\d{8}|\d{4}-\d{2}-\d{2})$").expect("valid"));
    let model = &model[..DAY.find(model).map_or(model.len(), |d| d.start())];
    let start = model.rfind('/').map_or(0, |i| i + 1);
    let (vendor, name) = model.split_at(start);
    VERSION.find_iter(name).find_map(|m| {
        let mut version = m.as_str();
        let (before, after) = (&name[..m.start()], &name[m.start()..]);
        // `27b`, `4o`: a size or a kind, not a version.
        if name[m.end()..].starts_with(|c: char| c.is_ascii_alphabetic()) {
            version = version
                .trim_end_matches(|c: char| c.is_ascii_digit())
                .trim_end_matches(['.', '-', '_', 'p']);
        }
        (!version.is_empty()).then(|| format!("{vendor}{before}*{}", &after[version.len()..]))
    })
}

/// `20251001`, `2026-03-05`, `2512`.
fn is_date(s: &str) -> bool {
    s.chars().all(|c| c.is_ascii_digit() || c == '-')
        && s.split('-').next().unwrap_or("").len() >= 4
}

/// Whether the provider still serves `model`, whose name may be an alias or
/// carry a variant (`model:free`).
pub fn is_listed(model: &str, models: &[Model]) -> bool {
    let base = model.split(':').next().unwrap_or(model);
    model.ends_with("latest")
        || models.iter().any(|m| {
            let snapshot = m.id.strip_prefix(model).and_then(|r| r.strip_prefix('-'));
            m.id.eq_ignore_ascii_case(model)
                || m.id == base
                || m.id.split(':').next() == Some(model)
                || snapshot.is_some_and(is_date)
        })
}

impl Entry {
    /// [`pick`], with the words this config leaves out.
    pub fn pick<'a>(&self, pattern: &str, models: &'a [Model]) -> Option<&'a Model> {
        pick(pattern, models, &self.excludes)
    }

    /// How to always use the newest version of `model`: the pattern, and the
    /// model it stands for now.
    pub fn latest<'a>(&self, model: &str, models: &'a [Model]) -> Option<(String, &'a Model)> {
        let pattern = family(model)?;
        let found = self.pick(&pattern, models)?;
        // `*` can also stand for any text: that is another family.
        let same = family(&found.id).is_some_and(|f| f.eq_ignore_ascii_case(&pattern));
        same.then_some((pattern, found))
    }

    /// What to use instead of a model that is gone: the newest one of its
    /// family, then the default one.
    pub fn replacements(&self, model: &str, models: &[Model]) -> Vec<String> {
        let family = VERSION.replace(model, "*");
        let default = self.provider.default_model.as_deref();
        let mut out: Vec<String> = Vec::new();
        for p in [Some(family.as_ref()), default].into_iter().flatten() {
            let found = if is_pattern(p) {
                self.pick(p, models)
            } else {
                models.iter().find(|m| m.id == p)
            };
            if let Some(m) = found.filter(|m| !out.contains(&m.id)) {
                out.push(m.id.clone());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AiConfig;
    use serde_json::json;

    fn models(list: Value) -> Vec<Model> {
        parse(&list).0
    }

    fn picked(pattern: &str, list: &[(&str, &str)]) -> String {
        let data: Vec<Value> = list
            .iter()
            .map(|(id, day)| match *day {
                "" => json!({"id": id}),
                d => json!({"id": id, "created_at": format!("{d}T00:00:00Z")}),
            })
            .collect();
        acme("http://x")
            .pick(pattern, &models(json!(data)))
            .map_or("none".into(), |m| m.id.clone())
    }

    #[test]
    fn a_star_is_the_newest_version() {
        let claude = [
            ("claude-opus-5", "2026-03-01"),
            ("claude-sonnet-4-5-20250929", "2025-09-29"),
            ("claude-sonnet-5-2", "2026-06-01"),
            ("claude-sonnet-5", "2026-02-01"),
            ("claude-sonnet-6-preview", "2026-07-01"),
        ];
        assert_eq!(picked("claude-sonnet-*", &claude), "claude-sonnet-5-2");
        assert_eq!(
            picked("claude-sonnet-4-5-*", &claude),
            "claude-sonnet-4-5-20250929"
        );
        assert_eq!(
            picked("claude-sonnet-*-preview", &claude),
            "claude-sonnet-6-preview"
        );
        assert_eq!(picked("claude-haiku-*", &claude), "none");
        // By date: 4.20 came before 4.7.
        let grok = [
            ("grok-4.20", "2026-01-01"),
            ("grok-4.7", "2026-06-01"),
            ("grok-4.7-fast", "2026-07-01"),
        ];
        assert_eq!(picked("grok-*", &grok), "grok-4.7");
    }

    #[test]
    fn the_latest_version_of_a_model_keeps_its_family() {
        for (model, pattern) in [
            ("claude-sonnet-4-5-20250929", Some("claude-sonnet-*")),
            ("gpt-5.6-sol-2026-03-01", Some("gpt-*-sol")),
            ("z-ai/glm-5.2:free", Some("z-ai/glm-*:free")),
            ("01-ai/yi-large", None),
            ("gemma-3-27b-it", Some("gemma-*-27b-it")),
            ("Llama-3.3-70B-Instruct", Some("Llama-*-70B-Instruct")),
            ("gpt-oss-120b", None),
            ("gpt-4o", None),
            ("mistral-large-latest", None),
        ] {
            assert_eq!(family(model).as_deref(), pattern, "{model}");
        }
        let list = models(json!([
            {"id": "claude-sonnet-4-5"}, {"id": "claude-sonnet-5"},
            {"id": "claude-opus-5"}, {"id": "claude-2.1", "deprecation": "2026-01-01"},
        ]));
        let latest = |m: &str| {
            let (pattern, found) = acme("http://x").latest(m, &list)?;
            Some((pattern, found.id.clone()))
        };
        let sonnet = ("claude-sonnet-*".to_string(), "claude-sonnet-5".to_string());
        assert_eq!(latest("claude-sonnet-4-5"), Some(sonnet));
        // The others of the list are not newer versions of this one.
        assert_eq!(latest("claude-2.1"), None);
    }

    #[test]
    fn without_dates_versions_decide() {
        for (pattern, best, others) in [
            (
                "gemini-*-flash",
                "gemini-3.10-flash",
                vec!["gemini-3.9-flash", "gemini-4-flash-lite", "gemini-4-pro"],
            ),
            (
                "a/glm-*",
                "a/glm-5p3",
                vec!["a/glm-5p2", "a/glm-4p10", "a/glm-6-flash"],
            ),
            (
                "command-a-*",
                "command-a-03-2026",
                vec!["command-a-08-2025", "command-a-plus-05-2026"],
            ),
            (
                "ds-v*",
                "ds-v4.1-1214",
                vec!["ds-v4.1-0731", "ds-v4.1", "ds-v4-1231"],
            ),
        ] {
            let mut list = vec![(best, "")];
            list.extend(others.iter().map(|o| (*o, "")));
            assert_eq!(picked(pattern, &list), best, "{pattern}");
            // The same date for all says nothing.
            let same: Vec<_> = list.iter().map(|(id, _)| (*id, "2026-01-01")).collect();
            assert_eq!(picked(pattern, &same), best, "{pattern}");
        }
    }

    #[test]
    fn a_star_is_any_text_when_no_version_fits() {
        let l = [
            ("llama3.1:8b", "2026-01-01"),
            ("nomic-embed-text", "2026-03-01"),
            ("qwen3-beta", "2026-02-01"),
        ];
        assert_eq!(picked("*", &l), "llama3.1:8b");
        assert_eq!(picked("*-beta", &l), "qwen3-beta");
        assert_eq!(picked("nomic*", &l), "none");
        // The words come from the config.
        let list = models(json!([{"id": "a-1"}, {"id": "a-2-beta"}, {"id": "a-3-nano"}]));
        let best = |toml: &str| {
            let ai: AiConfig = toml::from_str(toml).unwrap();
            let e = super::super::catalog::entry(&ai, "custom").unwrap();
            e.pick("a*", &list).unwrap().id.clone()
        };
        assert_eq!(best(""), "a-3-nano");
        assert_eq!(best("pattern_excludes = ['Nano', '-3']"), "a-2-beta");
    }

    #[test]
    fn every_list_format_is_read() {
        let (m, next) = parse(&json!({"data": [
            {"type": "model", "id": "claude-a", "display_name": "Claude A", "created_at": "2026-02-19T00:00:00Z",
             "lifecycle": {"state": "deprecated"}}], "has_more": true, "last_id": "claude-a"}));
        assert_eq!(m[0].name.as_deref(), Some("Claude A"));
        assert_eq!(m[0].created, Some(1_771_459_200));
        assert!(m[0].deprecated);
        assert_eq!(
            next.unwrap().url("https://h/v1/models?limit=9").unwrap(),
            "https://h/v1/models?limit=9&after_id=claude-a"
        );
        let (m, next) = parse(&json!({"models": [
            {"name": "models/gemini-9-flash", "displayName": "G", "inputTokenLimit": 5, "supportedGenerationMethods": ["generateContent"]},
            {"name": "models/embed-9", "supportedGenerationMethods": ["embedContent"]}], "nextPageToken": "t&"}));
        assert_eq!(
            (m.len(), m[0].id.as_str(), m[0].context),
            (1, "gemini-9-flash", Some(5))
        );
        assert!(next
            .unwrap()
            .url("https://h/models")
            .unwrap()
            .ends_with("?pageToken=t%26"));
        let (m, next) = parse(
            &json!({"models": [{"name": "command-x", "endpoints": ["chat"], "is_deprecated": false},
            {"name": "embed-x", "endpoints": ["embed"]}], "next_page_token": "n"}),
        );
        assert_eq!((m.len(), m[0].deprecated), (1, false));
        assert!(next
            .unwrap()
            .url("https://h/m?endpoint=chat")
            .unwrap()
            .ends_with("&page_token=n"));
        // Bare array, codex, and the fields that tell a model does not chat.
        let m = models(
            json!([{"id": "a", "type": "chat", "endpoints": ["/api/v1/chat/completions"]}, {"id": "b", "type": "image"},
            {"id": "c", "architecture": {"output_modalities": ["image"]}},
            {"id": "d", "modalities": {"output": ["text"]}, "released": 1_780_000_000, "created": 1_700_000_000},
            {"id": "e", "capabilities": {"completion_chat": false}},
            {"id": "e", "metadata": {"tags": ["embed"]}}, {"id": "e", "max_completion_tokens": 0}, {"id": "f", "created": 735790403},
            {"slug": "g", "visibility": "hide"}, {"slug": "h", "visibility": "list"}, {"x": 1}]),
        );
        let ids: Vec<_> = m.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["a", "d", "f", "h"]);
        assert_eq!((m[1].created, m[2].created), (Some(1_780_000_000), None));
        // The next page of another server is not followed.
        let (_, next) = parse(&json!({"data": [], "links": {"next": "https://evil.example/2"}}));
        assert_eq!(next.unwrap().url("https://h/models"), None);
    }

    #[test]
    fn a_retired_model_gets_replacements() {
        let list = models(
            json!([{"id": "claude-sonnet-5-2"}, {"id": "claude-haiku-4-5-20251001"}, {"id": "gpt-x"}]),
        );
        let mut e = acme("http://x");
        e.provider.default_model = Some("claude-sonnet-*".into());
        assert!(!is_listed("claude-haiku-4", &list));
        for ok in [
            "claude-sonnet-5-2",
            "claude-haiku-4-5",
            "gpt-x:free",
            "gpt-x-latest",
        ] {
            assert!(is_listed(ok, &list), "{ok}");
        }
        assert_eq!(
            e.replacements("claude-haiku-4", &list),
            ["claude-haiku-4-5-20251001", "claude-sonnet-5-2"]
        );
        e.provider.default_model = None;
        assert!(e.replacements("nope", &list).is_empty());
    }

    /// Serves `reply(path and query, headers)`.
    async fn server<F>(reply: F) -> String
    where
        F: Fn(String, axum::http::HeaderMap) -> (u16, Vec<(&'static str, String)>, String)
            + Clone
            + Send
            + Sync
            + 'static,
    {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let app =
            axum::Router::new().fallback(move |uri: axum::http::Uri, h: axum::http::HeaderMap| {
                let (status, headers, body) = reply(uri.to_string(), h);
                async move {
                    let mut r = axum::response::Response::builder().status(status);
                    for (k, v) in headers {
                        r = r.header(k, v);
                    }
                    r.body(axum::body::Body::from(body)).unwrap()
                }
            });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", l.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(l, app).await;
        });
        url
    }

    fn acme(url: &str) -> Entry {
        let ai: AiConfig =
            toml::from_str(&format!("[providers.acme]\nbase_url = '{url}'")).unwrap();
        super::super::catalog::entry(&ai, "acme").unwrap()
    }

    #[tokio::test]
    async fn pages_are_followed_and_the_list_is_kept() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&calls);
        let url = server(move |uri, _| {
            log.lock().unwrap().push(uri.clone());
            let page = match uri.split("after_id=").nth(1) {
                None => json!({"data": [{"id": "a-1", "created": 1_700_000_000}], "has_more": true, "last_id": "a-1"}),
                Some("a-1") => json!({"data": [{"id": "a-2", "created": 1_800_000_000}], "has_more": true, "last_id": "a-2"}),
                // A server that repeats itself does not loop.
                Some(_) => json!({"data": [{"id": "a-2"}], "has_more": true, "last_id": "a-2"}),
            };
            (200, vec![], page.to_string())
        })
        .await;
        let e = acme(&url);
        assert!(cached(&e).is_none());
        let l = list(&e).await.unwrap();
        let ids: Vec<_> = l.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["a-2", "a-1"]);
        list(&e).await.unwrap();
        assert_eq!(calls.lock().unwrap().len(), 3);
        assert_eq!(cached(&e).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn bad_answers_are_short_errors() {
        for (status, body, expected) in [
            (500, "x".repeat(5000), "truncated"),
            (401, "bad key".into(), "401"),
            (200, "<html>".into(), "not JSON"),
            (200, "{\"data\": []}".into(), "no text model"),
            (200, " ".repeat(MAX_BYTES + 10), "larger than 8 MB"),
        ] {
            let calls = Arc::new(Mutex::new(0));
            let n = Arc::clone(&calls);
            let url = server(move |_, _| {
                *n.lock().unwrap() += 1;
                (status, vec![], body.clone())
            })
            .await;
            let e = acme(&url);
            for _ in 0..2 {
                let err = format!("{:#}", list(&e).await.unwrap_err());
                assert!(err.contains(expected) && err.len() < 400, "{err}");
            }
            // The failure is remembered for a while.
            assert_eq!(*calls.lock().unwrap(), 1);
        }
    }

    #[tokio::test]
    async fn the_key_goes_in_a_header_and_never_in_an_error() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let other = server(move |_, h| {
            log.lock().unwrap().push(h);
            (200, vec![], json!({"data": [{"id": "x"}]}).to_string())
        })
        .await;
        let to = other.clone();
        let url = server(move |_, h| {
            assert_eq!(h["authorization"], "Bearer sk-secret-0042");
            assert_eq!(h["x-team"], "core");
            (302, vec![("location", to.clone())], String::new())
        })
        .await;
        std::env::set_var("WSHM_AI_TEST_LIST_KEY", "sk-secret-0042");
        let ai: AiConfig = toml::from_str(&format!(
            "[providers.acme]\nbase_url = '{url}'\nkey_env = ['WSHM_AI_TEST_LIST_KEY']\nheaders = {{ X-Team = 'core' }}"
        ))
        .unwrap();
        let e = super::super::catalog::entry(&ai, "acme").unwrap();
        let err = list(&e).await.unwrap_err();
        assert!(!format!("{err:#} {err:?} {e:?}").contains("secret-0042"));
        // Another port is another host: the redirect is not followed.
        assert!(seen.lock().unwrap().is_empty());

        let echo = server(|_, _| (401, vec![], format!("{}sk-secret-0042", " .".repeat(97)))).await;
        let mut e = e;
        e.provider.models_url = Some(format!("{echo}/models"));
        let err = format!("{:#}", list(&e).await.unwrap_err());
        assert!(err.contains("401") && !err.contains("sk-"), "{err}");
    }

    #[tokio::test]
    async fn a_public_list_needs_no_key() {
        let body = json!({"data": [{"id": "x"}]}).to_string();
        for (status, ok) in [(200, true), (401, false)] {
            let body = body.clone();
            let url = server(move |_, h| {
                assert!(h.get("authorization").is_none());
                (status, vec![], body.clone())
            })
            .await;
            let mut e = acme(&url);
            e.provider.key_env = Some(vec!["WSHM_AI_TEST_UNSET_KEY".into()]);
            e.provider.key_optional = None;
            match list(&e).await {
                Ok(l) => assert!(ok && l.len() == 1),
                Err(err) => {
                    assert!(!ok && format!("{err:#}").contains("Set WSHM_AI_TEST_UNSET_KEY"))
                }
            }
        }
    }
}
