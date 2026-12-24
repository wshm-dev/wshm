//! Which provider and model each task uses: the settings saved in the
//! database, then the TOML of the repo, then `[ai]` of `global.toml`, then
//! the catalogue.

use std::collections::BTreeMap;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use super::catalog::{self, Api, Auth, Entry};
use super::models::{self, is_pattern};
use crate::config::Config;
use crate::db::backend::DatabaseBackend;

/// App setting: [`Settings`] of the repo, as JSON.
pub const SETTINGS_KEY: &str = "ai";
/// A pattern is resolved again after this.

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Task {
    Triage,
    Analysis,
    Review,
    /// Auto-fix, done by the CLI of `[fix] tool` and not by a provider.
    Fix,
    #[serde(skip)]
    Other,
}

impl Task {
    pub const ALL: [Task; 4] = [Task::Triage, Task::Analysis, Task::Review, Task::Fix];

    /// Its model in the TOML, empty when unset.
    fn toml_model(self, config: &Config) -> &str {
        let of_task = match self {
            Task::Triage => &config.triage.model,
            Task::Analysis => &config.pr.model,
            Task::Review => &config.pr.review_model,
            Task::Fix => return config.fix.model.as_deref().unwrap_or(""),
            Task::Other => &None,
        };
        of_task.as_deref().unwrap_or(&config.ai.model)
    }
}

/// What the dashboard saves: every field is optional and wins over the TOML.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub tasks: BTreeMap<Task, String>,
}

impl Settings {
    /// Saved settings of the repo. Invalid ones are ignored, with a warning.
    pub fn load(db: &dyn DatabaseBackend) -> Self {
        let saved = db.get_app_setting(SETTINGS_KEY).unwrap_or_else(|e| {
            warn!("Could not read the AI settings: {e:#}");
            None
        });
        let Some(json) = saved.filter(|s| !s.is_empty()) else {
            return Self::default();
        };
        serde_json::from_str(&json).unwrap_or_else(|e| {
            warn!("Ignored the AI settings of the database: {e}");
            Self::default()
        })
    }

    /// Drop what is empty, and refuse what cannot work.
    pub fn checked(mut self, config: &Config) -> Result<Self> {
        let clean = |s: String| Some(s.trim().to_string()).filter(|s| !s.is_empty());
        self.provider = self.provider.and_then(clean);
        self.model = self.model.and_then(clean);
        self.tasks = std::mem::take(&mut self.tasks)
            .into_iter()
            .filter_map(|(t, m)| Some((t, clean(m)?)))
            .collect();
        for m in self.model.iter().chain(self.tasks.values()) {
            // It can end up as an argument of a CLI.
            let odd = |c: char| c.is_whitespace() || c.is_control();
            if m.len() > 200 || m.starts_with('-') || m.contains(odd) {
                bail!(
                    "\"{}\" is not a model name",
                    crate::pipelines::truncate(m, 60)
                );
            }
        }
        if let Some(p) = &self.provider {
            let id = catalog::entry(&config.ai, p)?.id;
            self.provider = Some(id);
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Database,
    Toml,
    Default,
}

/// Provider and model of a task, the model as written: exact, a pattern, or
/// empty for a CLI that uses its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub provider: String,
    pub model: String,
    pub source: Source,
}

pub fn current(config: &Config, db: &dyn DatabaseBackend, task: Task) -> Choice {
    choose(config, &Settings::load(db), task)
}

fn choose(config: &Config, saved: &Settings, task: Task) -> Choice {
    let toml_provider = match task {
        Task::Fix => fix_provider(&config.fix.tool),
        _ => catalog::canonical(&config.ai.provider),
    };
    let (provider, saved_model) = match task {
        Task::Fix => (toml_provider, None),
        _ => (
            saved.provider.as_deref().unwrap_or(toml_provider),
            saved.model.as_ref(),
        ),
    };
    // The models of the TOML are those of its provider.
    let toml_model = match provider == toml_provider {
        true => task.toml_model(config),
        false => "",
    };
    let (model, source) = match (saved.tasks.get(&task).or(saved_model), toml_model) {
        (Some(m), _) => (m.as_str(), Source::Database),
        (None, "") => ("", Source::Default),
        (None, m) => (m, Source::Toml),
    };
    let model = match model {
        "" => catalog::entry(&config.ai, provider)
            .ok()
            .and_then(|e| e.provider.default_model)
            .unwrap_or_default(),
        m => m.to_string(),
    };
    Choice {
        provider: provider.to_string(),
        model,
        source,
    }
}

/// Provider behind a `[fix] tool`.
fn fix_provider(tool: &str) -> &'static str {
    match tool {
        "codex" => "codex-cli",
        _ => "claude-cli",
    }
}

/// `--model` of the auto-fix tool: what the caller asked, or the settings.
/// `None` leaves the choice to the tool.
pub async fn fix_model(
    config: &Config,
    db: &dyn DatabaseBackend,
    args: &crate::cli::FixArgs,
) -> Result<Option<String>> {
    let c = current(config, db, Task::Fix);
    let provider = args.tool.as_deref().map(fix_provider);
    let model = match (&args.model, provider) {
        (Some(m), _) => m.clone(),
        // Another tool than the one the model was chosen for.
        (None, Some(p)) if p != c.provider => String::new(),
        _ => c.model,
    };
    let e = catalog::entry(&config.ai, provider.unwrap_or(&c.provider))?;
    settle(&e, &model, Some(db)).await
}

/// A pattern resolved for a provider, shared by the pods.
#[derive(Debug, Deserialize, Serialize)]
struct Resolved {
    model: String,
    at: i64,
    /// The list it was read from.
    from: String,
}

fn resolved_key(e: &Entry, pattern: &str) -> String {
    format!("ai_model/{}/{pattern}", e.id)
}

fn stored(e: &Entry, pattern: &str, db: &dyn DatabaseBackend) -> Option<Resolved> {
    let json = db.get_app_setting(&resolved_key(e, pattern)).ok()??;
    let r: Resolved = serde_json::from_str(&json).ok()?;
    (r.from == e.list_url().unwrap_or_default()).then_some(r)
}

/// `Some` when no list is needed: an exact name, the CLI's own model, or an
/// alias of the `claude` CLI, which already means "the latest one".
fn without_list(e: &Entry, model: &str) -> Result<Option<Option<String>>> {
    let model = match model {
        "" => e.provider.default_model.as_deref().unwrap_or(""),
        m => m,
    };
    if model.is_empty() {
        return match e.api() {
            Api::Cli | Api::Local => Ok(Some(None)),
            _ => bail!("Set the model: {} has no default one", e.name()),
        };
    }
    if !is_pattern(model) {
        return Ok(Some(Some(model.to_string())));
    }
    let claude_cli =
        e.id == "claude-cli" || (e.id == "anthropic" && matches!(e.auth(), Ok(Auth::ClaudeCli)));
    if claude_cli {
        let family = model
            .strip_prefix("claude-")
            .and_then(|m| m.strip_suffix("-*"))
            .filter(|f| f.chars().all(|c| c.is_ascii_lowercase()))
            .with_context(|| {
                format!("The claude CLI cannot resolve \"{model}\": use `claude-sonnet-*`, `sonnet` or an exact name")
            })?;
        return Ok(Some(Some(family.to_string())));
    }
    Ok(None)
}

/// The exact model for `model`, without network. `None`: the CLI's own.
pub(super) fn settled(e: &Entry, model: &str) -> Result<Option<String>> {
    if let Some(done) = without_list(e, model)? {
        return Ok(done);
    }
    let pattern = pattern(e, model);
    let list = models::cached(e);
    list.as_deref()
        .and_then(|l| e.pick(pattern, l))
        .map(|m| Some(m.id.clone()))
        .or_else(|| fallback(pattern).map(Some))
        .with_context(|| format!("The model \"{pattern}\" is not resolved yet"))
}

fn pattern<'a>(e: &'a Entry, model: &'a str) -> &'a str {
    match model {
        "" => e.provider.default_model.as_deref().unwrap_or(""),
        m => m,
    }
}

/// "Any model" of a server that has no list: most take any name then.
fn fallback(pattern: &str) -> Option<String> {
    (pattern == "*").then(|| "default".to_string())
}

/// The exact model for `model`. A pattern is resolved from the list of the
/// provider every `[ai] model_refresh_hours`; the last answer is used when the
/// list fails.
pub async fn settle(
    e: &Entry,
    model: &str,
    db: Option<&dyn DatabaseBackend>,
) -> Result<Option<String>> {
    if let Some(done) = without_list(e, model)? {
        return Ok(done);
    }
    let pattern = pattern(e, model);
    let now = chrono::Utc::now().timestamp();
    let refresh = i64::from(e.refresh_hours) * 3600;
    let old = db.and_then(|db| stored(e, pattern, db));
    if let Some(r) = old.as_ref().filter(|r| now - r.at < refresh) {
        return Ok(Some(r.model.clone()));
    }
    let found = models::list(e).await.and_then(|list| {
        e.pick(pattern, &list)
            .map(|m| m.id.clone())
            .with_context(|| format!("{} has no model like \"{pattern}\"", e.name()))
    });
    let new = match (found, old) {
        (Ok(new), old) => {
            match old.map(|r| r.model) {
                Some(old) if old != new => {
                    info!("{}: \"{pattern}\" is now {new} (was {old})", e.name())
                }
                None => info!("{}: \"{pattern}\" is {new}", e.name()),
                _ => {}
            }
            new
        }
        (Err(err), Some(old)) => {
            warn!("{err:#}. Still using {} for \"{pattern}\"", old.model);
            return Ok(Some(old.model));
        }
        (Err(err), None) => {
            let any = fallback(pattern);
            return any.map(Some).ok_or_else(|| {
                err.context(format!(
                    "Cannot tell which model \"{pattern}\" is: set an exact model"
                ))
            });
        }
    };
    if let Some(db) = db {
        let r = Resolved {
            model: new.clone(),
            at: now,
            from: e.list_url().unwrap_or_default(),
        };
        let saved = serde_json::to_string(&r)
            .map_err(Into::into)
            .and_then(|json| db.set_app_setting(&resolved_key(e, pattern), &json));
        if let Err(err) = saved {
            warn!("Could not save the model of \"{pattern}\": {err:#}");
        }
    }
    Ok(Some(new))
}

/// State of a task, from what is already known: no network.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub provider: String,
    pub model: String,
    pub source: Source,
    /// Exact name behind a pattern, once known.
    pub resolved: Option<String>,
    pub warning: Option<String>,
    pub replacements: Vec<String>,
}

pub fn status(config: &Config, db: &dyn DatabaseBackend, task: Task) -> Status {
    describe(config, db, current(config, db, task))
}

fn describe(config: &Config, db: &dyn DatabaseBackend, c: Choice) -> Status {
    let mut s = Status {
        provider: c.provider,
        model: c.model,
        source: c.source,
        resolved: None,
        warning: None,
        replacements: Vec::new(),
    };
    let e = match catalog::entry(&config.ai, &s.provider) {
        Ok(e) => e,
        Err(err) => {
            s.warning = Some(format!("{err:#}"));
            return s;
        }
    };
    let list = models::cached(&e);
    match without_list(&e, &s.model) {
        Ok(Some(model)) => s.resolved = model,
        Ok(None) => {
            s.resolved = stored(&e, &s.model, db).map(|r| r.model).or_else(|| {
                let m = e.pick(&s.model, list.as_deref()?)?;
                Some(m.id.clone())
            });
        }
        Err(err) => s.warning = Some(format!("{err:#}")),
    }
    // The CLIs also take aliases that are in no list.
    let exact = !is_pattern(&s.model) && !s.model.is_empty() && e.api() != Api::Cli;
    if let (true, Some(list)) = (exact, list) {
        let gone = !models::is_listed(&s.model, &list);
        let ending = list.iter().any(|m| m.id == s.model && m.deprecated);
        if gone || ending {
            s.replacements = e.replacements(&s.model, &list);
            s.replacements.retain(|m| *m != s.model);
            let what = match gone {
                true => "is not in the model list of",
                false => "will be retired by",
            };
            let instead = match s.replacements.as_slice() {
                [] => "see `wshm models`".to_string(),
                r => format!("possible replacements: {}", r.join(", ")),
            };
            s.warning = Some(format!("\"{}\" {what} {}; {instead}", s.model, e.name()));
        }
    }
    s
}

/// Refresh the patterns of a repo and log the models that are gone. Reads
/// free lists only, and never fails.
pub async fn check(config: &Config, db: &dyn DatabaseBackend) {
    let mut choices: Vec<(String, Choice)> = Task::ALL
        .map(|t| (format!("{t:?}").to_lowercase(), current(config, db, t)))
        .to_vec();
    choices.extend(config.ai.models.iter().map(|(name, m)| {
        let choice = Choice {
            provider: m.provider.clone(),
            model: m.model.clone().unwrap_or_default(),
            source: Source::Toml,
        };
        (format!("[ai.models.{name}]"), choice)
    }));
    for (what, c) in choices {
        let Ok(e) = catalog::entry(&config.ai, &c.provider) else {
            continue;
        };
        // Without a key there is nothing to ask; the task itself will say so.
        if e.auth().is_err() {
            continue;
        }
        if let Err(err) = settle(&e, &c.model, Some(db)).await {
            warn!("[{}] {what}: {err:#}", config.repo_slug());
            continue;
        }
        if e.list_url().is_some() {
            if let Err(err) = models::list(&e).await {
                debug!("{err:#}");
            }
        }
        if let Some(w) = describe(config, db, c).warning {
            warn!("[{}] {what}: {w}", config.repo_slug());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::AiBackend;
    use crate::db::Database;
    use crate::git_provider::mock::{MockServer, Reply};
    use serde_json::json;

    fn config(toml: &str) -> Config {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        toml::from_str(toml).unwrap()
    }

    fn settings(json: serde_json::Value) -> Settings {
        serde_json::from_value(json).unwrap()
    }

    fn acme(url: &str) -> Config {
        config(&format!(
            "[ai]\nprovider = 'acme'\n[ai.providers.acme]\nbase_url = '{url}/v1'\ndefault_model = 'big-*'"
        ))
    }

    fn list(ids: &[&str]) -> Reply {
        let data: Vec<_> = ids.iter().map(|id| json!({ "id": id })).collect();
        Reply::json(json!({ "data": data }))
    }

    #[test]
    fn database_then_toml_then_catalogue() {
        let c = config(
            "[ai]\nprovider = 'openai'\nmodel = 'gpt-a'\n[triage]\nmodel = 'gpt-b'\n\
             [pr]\nreview_model = 'gpt-c'\n[fix]\nmodel = 'claude-opus-*'",
        );
        let of = |s: &Settings, t| {
            let c = choose(&c, s, t);
            (c.provider, c.model, c.source)
        };
        let is = |p: &str, m: &str, s| (p.to_string(), m.to_string(), s);
        let none = Settings::default();
        assert_eq!(of(&none, Task::Triage), is("openai", "gpt-b", Source::Toml));
        assert_eq!(
            of(&none, Task::Analysis),
            is("openai", "gpt-a", Source::Toml)
        );
        assert_eq!(of(&none, Task::Review), is("openai", "gpt-c", Source::Toml));
        assert_eq!(of(&none, Task::Other), is("openai", "gpt-a", Source::Toml));
        assert_eq!(
            of(&none, Task::Fix),
            is("claude-cli", "claude-opus-*", Source::Toml)
        );

        let s = settings(json!({"model": "gpt-d", "tasks": {"review": "gpt-e", "fix": "opus"}}));
        assert_eq!(
            of(&s, Task::Triage),
            is("openai", "gpt-d", Source::Database)
        );
        assert_eq!(
            of(&s, Task::Review),
            is("openai", "gpt-e", Source::Database)
        );
        assert_eq!(
            of(&s, Task::Fix),
            is("claude-cli", "opus", Source::Database)
        );
        // Another provider: the models of the TOML are not its own.
        let s = settings(json!({"provider": "xai"}));
        assert_eq!(of(&s, Task::Triage), is("xai", "grok-*", Source::Default));
        assert_eq!(
            of(&s, Task::Fix),
            is("claude-cli", "claude-opus-*", Source::Toml)
        );

        let empty = config("");
        let c = choose(&empty, &none, Task::Triage);
        assert_eq!(
            (c.provider.as_str(), c.model.as_str()),
            ("anthropic", "claude-sonnet-*")
        );
        assert_eq!(choose(&empty, &none, Task::Fix).model, "");
    }

    #[test]
    fn invalid_saved_settings_are_ignored() {
        let db = Database::open_memory().unwrap();
        for bad in ["", "{", "{\"modle\": \"x\"}", "[]"] {
            db.set_app_setting(SETTINGS_KEY, bad).unwrap();
            assert_eq!(Settings::load(&db), Settings::default(), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_pattern_is_kept_for_a_day_and_survives_a_broken_list() {
        let ai = MockServer::start().await;
        ai.on(
            "GET",
            "/v1/models",
            list(&["big-1", "big-2", "big-3-preview"]),
        );
        let c = acme(&ai.url());
        let db = Database::open_memory().unwrap();
        let e = catalog::entry(&c.ai, "acme").unwrap();
        let key = resolved_key(&e, "big-*");

        assert_eq!(
            settle(&e, "", Some(&db)).await.unwrap().as_deref(),
            Some("big-2")
        );
        let saved = db.get_app_setting(&key).unwrap().unwrap();
        assert!(saved.contains("\"model\":\"big-2\""), "{saved}");

        // Saved by another pod, recent: no list is read.
        let save = |model: &str, at: i64, from: &str| {
            let r = json!({"model": model, "at": at, "from": from});
            db.set_app_setting(&key, &r.to_string()).unwrap();
        };
        let now = chrono::Utc::now().timestamp();
        let from = e.list_url().unwrap();
        save("big-9", now - 60, &from);
        assert_eq!(
            settle(&e, "", Some(&db)).await.unwrap().as_deref(),
            Some("big-9")
        );
        // Too old, or read from another address: asked again.
        save("big-9", now - 24 * 3600 - 1, &from);
        assert_eq!(
            settle(&e, "", Some(&db)).await.unwrap().as_deref(),
            Some("big-2")
        );
        save("big-9", now, "https://elsewhere.example/models");
        assert_eq!(
            settle(&e, "", Some(&db)).await.unwrap().as_deref(),
            Some("big-2")
        );

        // `[ai] model_refresh_hours`.
        let mut often = acme(&ai.url());
        often.ai.model_refresh_hours = 1;
        let e1 = catalog::entry(&often.ai, "acme").unwrap();
        save("big-9", now - 3601, &from);
        let model = settle(&e, "", Some(&db)).await.unwrap();
        assert_eq!(model.as_deref(), Some("big-9"));
        let model = settle(&e1, "", Some(&db)).await.unwrap();
        assert_eq!(model.as_deref(), Some("big-2"));

        // Nobody answers: the last known one, or a clear error.
        let gone = acme("http://127.0.0.1:9");
        let e = catalog::entry(&gone.ai, "acme").unwrap();
        save("big-9", now - 240 * 3600, &e.list_url().unwrap());
        assert_eq!(
            settle(&e, "", Some(&db)).await.unwrap().as_deref(),
            Some("big-9")
        );
        let err = format!("{:#}", settle(&e, "small-*", Some(&db)).await.unwrap_err());
        assert!(
            err.contains("set an exact model") && err.contains("small-*"),
            "{err}"
        );
        assert_eq!(
            settle(&e, "small-1", None).await.unwrap().as_deref(),
            Some("small-1")
        );
        // Any model of a server without a list.
        assert_eq!(
            settle(&e, "*", None).await.unwrap().as_deref(),
            Some("default")
        );
    }

    #[tokio::test]
    async fn a_task_calls_the_resolved_model() {
        let ai = MockServer::start().await;
        ai.on("GET", "/v1/models", list(&["big-1", "big-2"]));
        let answer = json!({"choices": [{"message": {"content": "{\"a\": 1}"}}]});
        ai.on("POST", "/v1/chat/completions", Reply::json(answer));
        let c = acme(&ai.url());
        let db = Database::open_memory().unwrap();
        // Without network the pattern is unknown, then known.
        assert!(AiBackend::from_config(&c, "").is_err());
        let task = AiBackend::for_task(&c, &db, Task::Triage).await.unwrap();
        let _: serde_json::Value = task.complete("s", "u").await.unwrap();
        assert!(AiBackend::from_config(&c, "").is_ok());
        let sent = ai.requests().pop().unwrap().json();
        assert_eq!(sent["model"], "big-2");
        // A provider that says nothing about it gets no temperature.
        assert!(sent.get("temperature").is_none());
    }

    #[tokio::test]
    async fn the_daily_check_only_reads_the_list() {
        let ai = MockServer::start().await;
        ai.on("GET", "/v1/models", list(&["big-1", "big-2"]));
        let mut c = acme(&ai.url());
        c.triage.model = Some("big-0".into());
        let db = Database::open_memory().unwrap();
        assert!(status(&c, &db, Task::Triage).warning.is_none());
        check(&c, &db).await;
        let s = status(&c, &db, Task::Triage);
        assert_eq!(s.replacements, ["big-2"]);
        assert!(s.warning.unwrap().contains("not in the model list of acme"));
        let s = status(&c, &db, Task::Review);
        assert_eq!((s.resolved.as_deref(), s.warning), (Some("big-2"), None));
        assert_eq!(ai.requests().len(), 1);
        // A server that does not answer stops nothing.
        check(&acme("http://127.0.0.1:9"), &db).await;
    }

    #[tokio::test]
    async fn the_fix_tool_gets_a_name_its_cli_knows() {
        let db = Database::open_memory().unwrap();
        let ask = |toml: &str, tool: Option<&str>, model: Option<&str>| {
            let args = crate::cli::FixArgs {
                issue: 1,
                tool: tool.map(String::from),
                model: model.map(String::from),
                docker: false,
                image: None,
                apply: false,
                force: false,
            };
            (config(toml), args)
        };
        for (toml, tool, model, expected) in [
            ("", None, None, None),
            ("[fix]\nmodel = 'claude-opus-*'", None, None, Some("opus")),
            ("[fix]\nmodel = 'claude-opus-*'", None, Some("m"), Some("m")),
            // The model was chosen for the other tool.
            ("[fix]\nmodel = 'opus'", Some("codex"), None, None),
        ] {
            let (c, args) = ask(toml, tool, model);
            let got = fix_model(&c, &db, &args).await.unwrap();
            assert_eq!(got.as_deref(), expected, "{toml} {tool:?} {model:?}");
        }
        let (c, args) = ask("[fix]\nmodel = 'claude-*-x'", None, None);
        assert!(fix_model(&c, &db, &args).await.is_err());
    }
}
