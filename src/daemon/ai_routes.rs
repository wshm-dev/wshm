//! `/api/v1/ai/*`: AI providers, their models, and which ones each repo uses.
//!
//! Merged into [`super::web::oss_api_routes`]: same login and CSRF checks as
//! the other routes. A key is never returned, only whether there is one.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::ai::choice::{self, Settings, Task};
use crate::ai::{catalog, models, AiBackend};
use crate::auth::User;
use crate::config::Config;
use crate::daemon::web::{require_admin, WebState};
use crate::daemon::DaemonState;

const TEST_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Default, Deserialize)]
struct RepoFilter {
    repo: Option<String>,
}

fn error(status: StatusCode, message: impl std::fmt::Display) -> Response {
    (status, Json(json!({"error": message.to_string()}))).into_response()
}

/// The repo asked for, or all of them, by name.
async fn targets(
    state: &WebState,
    filter: &RepoFilter,
) -> Result<BTreeMap<String, Arc<DaemonState>>, Response> {
    let repos = state.multi.repos.read().await;
    let Some(slug) = &filter.repo else {
        return Ok(repos.iter().map(|(k, v)| (k.clone(), v.clone())).collect());
    };
    match repos.get(slug) {
        Some(ds) => Ok([(slug.clone(), ds.clone())].into()),
        None => Err(error(
            StatusCode::NOT_FOUND,
            format!("repo '{slug}' not configured"),
        )),
    }
}

/// Config whose providers are shown: the repo asked for, else the first one,
/// else the defaults of the operator.
async fn config(state: &WebState, filter: &RepoFilter) -> Result<Arc<Config>, Response> {
    match targets(state, filter).await?.into_values().next() {
        Some(ds) => Ok(ds.config.clone()),
        None => Config::operator_default()
            .map(Arc::new)
            .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))),
    }
}

/// GET /api/v1/ai/providers[?repo=slug]
async fn api_providers(
    State(state): State<Arc<WebState>>,
    Query(filter): Query<RepoFilter>,
) -> Response {
    let config = match config(&state, &filter).await {
        Ok(c) => c,
        Err(e) => return e,
    };
    // Looking for the Claude login can start its CLI.
    let list = tokio::task::spawn_blocking(move || {
        let entries = catalog::entries(&config.ai);
        entries.iter().map(|e| e.describe()).collect::<Vec<_>>()
    });
    match list.await {
        Ok(providers) => Json(json!({ "providers": providers })).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// GET /api/v1/ai/providers/{id}/models[?repo=slug] -- free, kept
/// `[ai] model_list_cache_mins`.
async fn api_models(
    State(state): State<Arc<WebState>>,
    Path(id): Path<String>,
    Query(filter): Query<RepoFilter>,
) -> Response {
    let config = match config(&state, &filter).await {
        Ok(c) => c,
        Err(e) => return e,
    };
    let e = match catalog::entry(&config.ai, &id) {
        Ok(e) => e,
        Err(e) => return error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };
    match models::list(&e).await {
        Ok(list) => {
            let default = e.provider.default_model.as_deref();
            let resolved = default
                .filter(|d| models::is_pattern(d))
                .and_then(|d| e.pick(d, &list))
                .map(|m| m.id.as_str());
            Json(json!({
                "provider": e.id,
                "default_model": default,
                "default_resolved": resolved.or(default.filter(|d| !models::is_pattern(d))),
                "models": *list,
            }))
            .into_response()
        }
        Err(e) => error(StatusCode::BAD_GATEWAY, format!("{e:#}")),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TestBody {
    model: Option<String>,
}

/// POST /api/v1/ai/providers/{id}/test[?repo=slug] -- one tiny billed call.
/// Body: `{"model": "name or pattern"}`, or `{}` for the default model.
async fn api_test(
    State(state): State<Arc<WebState>>,
    user: Extension<Option<User>>,
    Path(id): Path<String>,
    Query(filter): Query<RepoFilter>,
    Json(body): Json<TestBody>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_admin(&user) {
            return e;
        }
    }
    let config = match config(&state, &filter).await {
        Ok(c) => c,
        Err(e) => return e,
    };
    let asked = Settings {
        provider: Some(id),
        model: body.model,
        ..Default::default()
    };
    let asked = match asked.checked(&config) {
        Ok(a) => a,
        Err(e) => return error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    };
    let start = Instant::now();
    let call = async {
        let e = catalog::entry(&config.ai, asked.provider.as_deref().unwrap_or_default())?;
        let model = choice::settle(&e, asked.model.as_deref().unwrap_or(""), None).await?;
        AiBackend::connect(&config, &e, model.clone())?
            .ping()
            .await?;
        anyhow::Ok(model)
    };
    let result = tokio::time::timeout(TEST_TIMEOUT, call)
        .await
        .unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "no answer after {}s",
                TEST_TIMEOUT.as_secs()
            ))
        });
    let ms = start.elapsed().as_millis() as u64;
    match result {
        Ok(model) => Json(json!({"ok": true, "model": model, "duration_ms": ms})),
        Err(e) => Json(json!({"ok": false, "error": format!("{e:#}"), "duration_ms": ms})),
    }
    .into_response()
}

/// What a repo uses, and where it comes from. No network.
fn repo_json(slug: &str, ds: &DaemonState) -> Value {
    let c = &ds.config;
    let saved = Settings::load(ds.db.as_ref());
    let effective: BTreeMap<Task, _> = Task::ALL
        .into_iter()
        .map(|t| (t, choice::status(c, ds.db.as_ref(), t)))
        .collect();
    json!({
        "repo": slug,
        "override": (saved != Settings::default()).then_some(saved),
        "toml": {
            "provider": c.ai.provider,
            "model": c.ai.model,
            "tasks": {
                "triage": c.triage.model,
                "analysis": c.pr.model,
                "review": c.pr.review_model,
                "fix": c.fix.model,
            },
        },
        "effective": effective,
    })
}

async fn config_json(repos: BTreeMap<String, Arc<DaemonState>>) -> Response {
    let all = tokio::task::spawn_blocking(move || {
        let all: Vec<Value> = repos.iter().map(|(s, ds)| repo_json(s, ds)).collect();
        all
    });
    match all.await {
        Ok(repos) => Json(json!({ "repos": repos })).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// GET /api/v1/ai/config[?repo=slug] -- one repo, or all of them.
async fn api_config_get(
    State(state): State<Arc<WebState>>,
    Query(filter): Query<RepoFilter>,
) -> Response {
    match targets(&state, &filter).await {
        Ok(repos) => config_json(repos).await,
        Err(e) => e,
    }
}

/// PUT /api/v1/ai/config[?repo=slug] -- replace the settings of one repo, or
/// of all of them. Body: [`Settings`], or `null` to go back to the TOML. Kept
/// in the database, so every pod uses them on its next task.
async fn api_config_put(
    State(state): State<Arc<WebState>>,
    user: Extension<Option<User>>,
    Query(filter): Query<RepoFilter>,
    Json(body): Json<Option<Settings>>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_admin(&user) {
            return e;
        }
    }
    let repos = match targets(&state, &filter).await {
        Ok(r) => r,
        Err(e) => return e,
    };
    // All of them are checked before the first one is changed.
    let mut writes = Vec::new();
    for (slug, ds) in &repos {
        let saved = match body.clone().unwrap_or_default().checked(&ds.config) {
            Ok(s) if s == Settings::default() => String::new(),
            Ok(s) => json!(s).to_string(),
            Err(e) => return error(StatusCode::BAD_REQUEST, format!("{slug}: {e:#}")),
        };
        writes.push((ds, saved));
    }
    for (ds, saved) in writes {
        if let Err(e) = ds.db.set_app_setting(choice::SETTINGS_KEY, &saved) {
            return error(StatusCode::INTERNAL_SERVER_ERROR, e);
        }
    }
    config_json(repos).await
}

pub fn ai_api_routes() -> Router<Arc<WebState>> {
    Router::new()
        .route("/api/v1/ai/providers", get(api_providers))
        .route("/api/v1/ai/providers/{id}/models", get(api_models))
        .route("/api/v1/ai/providers/{id}/test", post(api_test))
        .route("/api/v1/ai/config", get(api_config_get).put(api_config_put))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Role;
    use crate::git_provider::mock::{MockServer, Reply};

    fn user(role: Role) -> Extension<Option<User>> {
        Extension(Some(User {
            id: 1,
            email: "u@example.test".into(),
            username: None,
            role,
            sso_provider: None,
            created_at: String::new(),
            last_login_at: None,
        }))
    }

    async fn body(r: Response) -> (StatusCode, Value) {
        let status = r.status();
        let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&b).unwrap_or_default())
    }

    /// Two repos whose provider is the server at `url`.
    fn state(url: &str) -> Arc<WebState> {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut repos = std::collections::HashMap::new();
        for name in ["a", "b"] {
            let mut config: Config = toml::from_str(&format!(
                "[ai]\nprovider = 'acme'\n[ai.providers.acme]\nbase_url = '{url}/v1'\n\
                 default_model = 'big-*'\n[triage]\nmodel = 'small-1'"
            ))
            .unwrap();
            config.web.password = Some("pw".into());
            config.repo_owner = "o".into();
            config.repo_name = name.into();
            let ds = DaemonState::new(
                Arc::new(crate::db::Database::open_memory().unwrap()),
                Arc::new(crate::git_provider::recording::RecordingForge::default()),
                Arc::new(config),
                false,
            );
            repos.insert(format!("o/{name}"), Arc::new(ds));
        }
        let dir = std::env::temp_dir().join(format!("wshm-users-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&dir).unwrap();
        let users = crate::auth::UserStore::open(&dir.join("users.db")).unwrap();
        Arc::new(WebState {
            multi: Arc::new(crate::daemon::MultiDaemonState::new(repos)),
            users: Some(Arc::new(users)),
            logs: None,
            secrets: None,
        })
    }

    fn repo(slug: Option<&str>) -> Query<RepoFilter> {
        Query(RepoFilter {
            repo: slug.map(String::from),
        })
    }

    #[tokio::test]
    async fn settings_are_admin_only_checked_and_saved_per_repo() {
        let st = state("http://127.0.0.1:9");
        let put = |role, slug, v: Value| {
            let v = serde_json::from_value(v).unwrap();
            api_config_put(State(st.clone()), user(role), repo(slug), Json(v))
        };
        for role in [Role::Viewer, Role::Operator] {
            let (s, _) = body(put(role, None, json!({"model": "x"})).await).await;
            assert_eq!(s, StatusCode::FORBIDDEN);
        }
        for bad in [
            json!({"provider": "nope"}),
            json!({"model": "--dangerous"}),
            json!({"tasks": {"fix": "a b"}}),
        ] {
            let (s, _) = body(put(Role::Admin, None, bad).await).await;
            assert_eq!(s, StatusCode::BAD_REQUEST);
        }
        let (s, _) = body(put(Role::Admin, Some("o/x"), json!(null)).await).await;
        assert_eq!(s, StatusCode::NOT_FOUND);

        let change = json!({"provider": "grok", "model": " grok-* ", "tasks": {"review": "grok-4", "triage": ""}});
        let (s, v) = body(put(Role::Admin, Some("o/a"), change).await).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(
            v["repos"][0]["override"],
            json!({"provider": "xai", "model": "grok-*", "tasks": {"review": "grok-4"}})
        );
        let (_, v) = body(api_config_get(State(st.clone()), repo(None)).await).await;
        let (a, b) = (&v["repos"][0], &v["repos"][1]);
        assert_eq!(a["effective"]["triage"]["model"], "grok-*");
        assert_eq!(a["effective"]["triage"]["source"], "database");
        assert_eq!(a["effective"]["review"]["resolved"], "grok-4");
        // Auto-fix keeps its own tool.
        assert_eq!(a["effective"]["fix"]["provider"], "claude-cli");
        assert_eq!(b["override"], Value::Null);
        assert_eq!(b["effective"]["triage"]["model"], "small-1");
        assert_eq!(b["effective"]["review"]["model"], "big-*");
        assert_eq!(b["effective"]["review"]["source"], "default");
        let (_, v) = body(put(Role::Admin, Some("o/a"), json!(null)).await).await;
        assert_eq!(v["repos"][0]["effective"]["triage"]["provider"], "acme");
    }

    #[tokio::test]
    async fn models_are_listed_and_a_test_is_one_small_call() {
        let ai = MockServer::start().await;
        ai.on(
            "GET",
            "/v1/models",
            Reply::json(json!({"data": [{"id": "big-1"}, {"id": "big-2"}, {"id": "small-2"}]})),
        );
        ai.on(
            "POST",
            "/v1/chat/completions",
            Reply::json(
                json!({"choices": [{"finish_reason": "length", "message": {"content": null}}]}),
            ),
        );
        let st = state(&ai.url());
        let id = || Path("acme".to_string());
        let (s, v) = body(api_models(State(st.clone()), id(), repo(None)).await).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["models"].as_array().unwrap().len(), 3);
        assert_eq!(v["default_resolved"], "big-2");
        // The list tells that the configured model is gone.
        let (_, v) = body(api_config_get(State(st.clone()), repo(Some("o/a"))).await).await;
        let triage = &v["repos"][0]["effective"]["triage"];
        assert!(triage["warning"].as_str().unwrap().contains("small-1"));
        assert_eq!(triage["replacements"], json!(["small-2", "big-2"]));

        let test = |role, b: Value| {
            let b = serde_json::from_value(b).unwrap();
            api_test(State(st.clone()), user(role), id(), repo(None), Json(b))
        };
        let (s, _) = body(test(Role::Operator, json!({})).await).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (_, v) = body(test(Role::Admin, json!({})).await).await;
        assert_eq!(
            (&v["ok"], &v["model"]),
            (&json!(true), &json!("big-2")),
            "{v}"
        );
        let (_, v) = body(api_providers(State(st), repo(None)).await).await;
        let acme = &v["providers"].as_array().unwrap()[0];
        assert_eq!(acme["id"], "acme");
        assert_eq!(acme["needs_key"], false);
        let calls = ai.requests().into_iter().filter(|r| r.method == "POST");
        let calls: Vec<_> = calls.collect();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].body.contains("\"max_tokens\":64"));
    }

    #[tokio::test]
    async fn routes_need_a_login_and_changes_the_csrf_header() {
        use axum::http::Request;
        use tower::ServiceExt;
        let st = state("http://127.0.0.1:9");
        let app = crate::daemon::web::web_routes(st.multi.clone());
        for (method, uri) in [
            ("GET", "/api/v1/ai/providers"),
            ("GET", "/api/v1/ai/providers/openai/models"),
            ("POST", "/api/v1/ai/providers/openai/test"),
            ("GET", "/api/v1/ai/config"),
            ("PUT", "/api/v1/ai/config"),
        ] {
            let call = |login: bool| {
                let mut req = Request::builder().method(method).uri(uri);
                if login {
                    req = req.header("authorization", "Basic YWRtaW46cHc=");
                }
                let req = req.header("content-type", "application/json");
                app.clone()
                    .oneshot(req.body(axum::body::Body::from("{}")).unwrap())
            };
            let status = call(false).await.unwrap().status();
            assert!(
                matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
                "{method} {uri}: {status}"
            );
            if method != "GET" {
                let (status, v) = body(call(true).await.unwrap()).await;
                assert_eq!(status, StatusCode::FORBIDDEN);
                assert!(v["error"].as_str().unwrap().contains("CSRF"));
            }
        }
    }
}
