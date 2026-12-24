//! REST API endpoints and embedded Svelte SPA serving for the wshm web UI.
//!
//! This module provides:
//! - Basic auth middleware (checking against `[web]` config values)
//! - JSON API endpoints under `/api/v1/`
//! - Embedded SPA serving via `rust-embed` (files from `src/web-dist/`)
//!
//! NOTE: The `WebAssets` embed will fail to compile if `src/web-dist/` does not
//! contain any files. A placeholder `index.html` is provided for development.

use axum::{
    body::Body,
    extract::{Query, State},
    http::{header, HeaderMap, HeaderValue, Request, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use base64::Engine;
use hmac::{Hmac, Mac};
use rust_embed::Embed;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Sha256;
use std::sync::Arc;

use super::MultiDaemonState;

#[path = "web_autonomy.rs"]
mod autonomy_api;
#[path = "web_repro.rs"]
mod repro_api;

// ---------------------------------------------------------------------------
// Embedded SPA assets
// ---------------------------------------------------------------------------

#[derive(Embed)]
#[folder = "src/web-dist/"]
struct WebAssets;

// ---------------------------------------------------------------------------
// Shared state for web routes
// ---------------------------------------------------------------------------

/// Shared state for all web UI routes (OSS and Pro).
///
/// Exposed so that extension crates (e.g. `wshm-pro`) can build additional
/// `Router<Arc<WebState>>` routers and merge them into the main router via
/// [`web_routes_with_extensions`].
pub struct WebState {
    pub multi: Arc<MultiDaemonState>,
    /// Optional RBAC store. `Some` enables multi-user accounts with roles
    /// (admin/member/viewer); `None` keeps the legacy single-credential
    /// `[web].username/password` Basic Auth flow.
    pub users: Option<Arc<dyn crate::auth::UserStoreBackend>>,
    /// Optional in-memory log buffer fed by the tracing layer. When `Some`,
    /// `GET /api/v1/logs` returns the daemon's recent log lines.
    pub logs: Option<Arc<crate::daemon::log_buffer::LogBuffer>>,
    /// Optional encrypted secret store backing the Settings → Secrets tab.
    /// When `Some`, the `/api/v1/secrets/*` routes are functional. Using a
    /// trait object so OSS (SQLite) and Pro (Postgres) can plug their own
    /// backend in.
    pub secrets: Option<Arc<dyn crate::secrets::SecretStore>>,
}

// ---------------------------------------------------------------------------
// Query params
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct RepoFilter {
    repo: Option<String>,
}

/// Combined query string for paginated list endpoints
/// (`/issues`, `/pulls`, `/triage`, `/queue`, `/activity`).
///
/// `limit` is clamped to [1, 500] with a default of 50; `offset` defaults to 0.
#[derive(Debug, Deserialize)]
struct ListQuery {
    repo: Option<String>,
    #[allow(dead_code)] // accepted for forward-compat; current endpoints only return open items
    state: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    /// Sort field. Default: `updated_at` (descending). Pass `score` to
    /// rank by the issue/PR scoring algorithm (see `[scoring]` config).
    sort: Option<String>,
    /// `/issues` and `/pulls` only: this one item, whatever its state.
    number: Option<u64>,
    /// `/issues` and `/pulls` only: `false` leaves the markdown bodies out.
    body: Option<bool>,
}

const PAGE_DEFAULT_LIMIT: usize = 50;
const PAGE_MAX_LIMIT: usize = 500;

/// Slice the aggregated list into a `{items, total, limit, offset}` page.
/// `items` should already be sorted in the caller's preferred display order.
fn paginate<T: serde::Serialize>(
    items: Vec<T>,
    limit: Option<usize>,
    offset: Option<usize>,
) -> serde_json::Value {
    let total = items.len();
    let limit = limit.unwrap_or(PAGE_DEFAULT_LIMIT).clamp(1, PAGE_MAX_LIMIT);
    let offset = offset.unwrap_or(0).min(total);
    let slice: Vec<T> = items.into_iter().skip(offset).take(limit).collect();
    json!({
        "items": slice,
        "total": total,
        "limit": limit,
        "offset": offset,
    })
}

// ---------------------------------------------------------------------------
// Auth middleware
// ---------------------------------------------------------------------------

/// Returns true if the request path can be served without auth (login page,
/// health probe, login API, static SPA assets).  Keeps the unauthenticated
/// browsing surface tight: anything else requires a valid session.
fn is_public_path(path: &str) -> bool {
    if path == "/health"
        || path == "/login"
        || path == "/api/v1/auth/login"
        || path == "/api/v1/auth/logout"
    {
        return true;
    }
    if path.starts_with("/_app/") {
        return true;
    }
    matches!(
        path,
        "/favicon.png" | "/favicon.ico" | "/wizard-icon.png" | "/robots.txt"
    )
}

/// Reads a cookie value by name out of the `Cookie:` header, if present.
fn read_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    let prefix = format!("{name}=");
    raw.split(';')
        .map(|c| c.trim())
        .find_map(|c| c.strip_prefix(prefix.as_str()))
}

/// Mints a signed session cookie value: `<expires_unix>.<base64url_hmac>`.
/// The HMAC key is derived from the configured web password, so rotating the
/// password automatically invalidates every outstanding session.
fn mint_session_cookie(password: &str, ttl_secs: i64) -> (String, i64) {
    let expires_at = chrono::Utc::now().timestamp() + ttl_secs;
    let payload = expires_at.to_string();
    let mut mac =
        Hmac::<Sha256>::new_from_slice(password.as_bytes()).expect("HMAC accepts any key size");
    mac.update(payload.as_bytes());
    let sig = mac.finalize().into_bytes();
    let sig_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sig);
    (format!("{payload}.{sig_b64}"), expires_at)
}

/// Verifies a session cookie value previously minted by `mint_session_cookie`.
/// Constant-time signature comparison; rejects expired tokens.
fn verify_session_cookie(password: &str, value: &str) -> bool {
    let (expires_str, sig_b64) = match value.split_once('.') {
        Some(p) => p,
        None => return false,
    };
    let expires_at: i64 = match expires_str.parse() {
        Ok(v) => v,
        Err(_) => return false,
    };
    if expires_at <= chrono::Utc::now().timestamp() {
        return false;
    }
    let mut mac =
        Hmac::<Sha256>::new_from_slice(password.as_bytes()).expect("HMAC accepts any key size");
    mac.update(expires_str.as_bytes());
    let expected_sig = mac.finalize().into_bytes();
    let expected_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(expected_sig);
    if expected_b64.len() != sig_b64.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in expected_b64.bytes().zip(sig_b64.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// HMAC signing key for the user-id session cookie.
///
/// Resolution order:
///   1. `WSHM_JWT_SECRET` env var (recommended for production — survives
///      restarts so sessions stay valid across deploys).
///   2. A 32-byte random key generated once per process on first use.
///      Sessions are invalidated on restart but cannot be forged offline.
///
/// We deliberately removed the previous string fallback (`wshm-cookie-
/// fallback`): once published in source it became a public HMAC key,
/// letting anyone mint a cookie for any user_id on a deploy that forgot
/// to set `WSHM_JWT_SECRET`.
fn user_cookie_secret() -> String {
    use std::sync::OnceLock;
    static EPHEMERAL: OnceLock<String> = OnceLock::new();
    if let Ok(v) = std::env::var("WSHM_JWT_SECRET") {
        if !v.trim().is_empty() {
            return v;
        }
    }
    EPHEMERAL
        .get_or_init(|| {
            use rand::RngCore;
            let mut buf = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut buf);
            tracing::warn!(
                "WSHM_JWT_SECRET not set — using ephemeral session key; \
                 sessions will not survive a daemon restart. \
                 Set WSHM_JWT_SECRET to a 32-byte hex string for stable sessions."
            );
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
        })
        .clone()
}

/// Mints a session cookie carrying a user id: `<user_id>.<expires>.<sig>`.
pub fn mint_user_cookie(user_id: i64, ttl_secs: i64) -> String {
    let expires_at = chrono::Utc::now().timestamp() + ttl_secs;
    let payload = format!("{user_id}.{expires_at}");
    let mut mac = Hmac::<Sha256>::new_from_slice(user_cookie_secret().as_bytes())
        .expect("HMAC accepts any key size");
    mac.update(payload.as_bytes());
    let sig = mac.finalize().into_bytes();
    let sig_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sig);
    format!("{payload}.{sig_b64}")
}

/// Verifies a user-id cookie minted by [`mint_user_cookie`]. Returns the
/// user id if signature + expiry are valid.
pub fn verify_user_cookie(value: &str) -> Option<i64> {
    let parts: Vec<&str> = value.splitn(3, '.').collect();
    if parts.len() != 3 {
        return None;
    }
    let user_id: i64 = parts[0].parse().ok()?;
    let expires_at: i64 = parts[1].parse().ok()?;
    if expires_at <= chrono::Utc::now().timestamp() {
        return None;
    }
    let payload = format!("{}.{}", parts[0], parts[1]);
    let mut mac = Hmac::<Sha256>::new_from_slice(user_cookie_secret().as_bytes())
        .expect("HMAC accepts any key size");
    mac.update(payload.as_bytes());
    let expected_sig = mac.finalize().into_bytes();
    let expected_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(expected_sig);
    if expected_b64.len() != parts[2].len() {
        return None;
    }
    let mut diff = 0u8;
    for (a, b) in expected_b64.bytes().zip(parts[2].bytes()) {
        diff |= a ^ b;
    }
    (diff == 0).then_some(user_id)
}

/// Identify the requesting user when RBAC is enabled. Tries the user-id
/// cookie first, falls back to `X-Auth-Request-Email` / `X-Forwarded-Email`
/// (oauth2-proxy SSO), upserting the SSO row on first sight. Returns `None`
/// when no users store is configured or the request has no usable identity.
/// Optional defense-in-depth for the `WSHM_TRUST_PROXY_AUTH` trust model.
///
/// `WSHM_TRUST_PROXY_AUTH=1` makes the daemon trust forwarded-identity headers
/// (`X-Forwarded-User` / `X-Forwarded-Email` / `X-Auth-Request-Email`) set by
/// an upstream oauth2-proxy. That trust is only safe if the daemon listener is
/// network-isolated so ONLY the proxy can reach it — otherwise any client that
/// can connect directly (a sidecar, SSRF, direct pod/port access) can forge
/// those headers and authenticate as any email.
///
/// When `WSHM_PROXY_AUTH_TOKEN` is set, the proxy must additionally forward a
/// matching `X-Wshm-Proxy-Token` header (compared in constant time), so mere
/// header presence is no longer sufficient. A dedicated header name (rather than
/// the `X-Auth-Request-*` family) avoids any collision with headers oauth2-proxy
/// sets/strips itself, so the shared secret survives the proxy hop intact.
///
/// Fail-closed by default: if `WSHM_TRUST_PROXY_AUTH` is enabled but no shared
/// secret is configured, forwarded-identity headers are REJECTED. Trusting
/// those headers with no shared secret is only safe behind a network-isolated
/// listener, so relying on isolation alone must be acknowledged explicitly via
/// `WSHM_TRUST_PROXY_AUTH_NO_TOKEN=1` — otherwise any client that can reach the
/// listener directly could forge an identity (and self-promote to admin when
/// the forged email matches `WSHM_ADMIN_EMAIL`).
fn proxy_shared_secret_ok(headers: &HeaderMap) -> bool {
    let expected = std::env::var("WSHM_PROXY_AUTH_TOKEN").unwrap_or_default();
    if expected.is_empty() {
        // No shared secret configured. Fail closed unless the operator has
        // explicitly acknowledged that the trusted listener is network
        // isolated (only the upstream proxy can reach it).
        return std::env::var("WSHM_TRUST_PROXY_AUTH_NO_TOKEN")
            .ok()
            .filter(|v| v == "1" || v == "true")
            .is_some();
    }
    let presented = headers
        .get("x-wshm-proxy-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    ct_eq(presented.as_bytes(), expected.as_bytes())
}

async fn current_user(state: &Arc<WebState>, headers: &HeaderMap) -> Option<crate::auth::User> {
    let store = state.users.as_ref()?;

    if let Some(cookie_val) = read_cookie(headers, "wshm_session") {
        if let Some(uid) = verify_user_cookie(cookie_val) {
            if let Ok(Some(u)) = store.find_by_id(uid).await {
                return Some(u);
            }
        }
    }

    let trusts_proxy = std::env::var("WSHM_TRUST_PROXY_AUTH")
        .ok()
        .filter(|v| v == "1" || v == "true")
        .is_some();
    if trusts_proxy && proxy_shared_secret_ok(headers) {
        let email = headers
            .get("x-auth-request-email")
            .or_else(|| headers.get("x-forwarded-email"))
            .and_then(|v| v.to_str().ok());
        if let Some(email) = email {
            let username = headers
                .get("x-forwarded-user")
                .or_else(|| headers.get("x-forwarded-preferred-username"))
                .and_then(|v| v.to_str().ok());
            if let Ok(u) = store.upsert_sso(email, username, "google").await {
                return Some(u);
            }
        }
    }

    None
}

/// Auth middleware that accepts, in order:
/// - public paths (`/health`, `/login`, `/api/v1/auth/login`, static assets);
/// - in RBAC mode (state.users is Some): a user-id cookie or oauth2-proxy
///   headers resolved via [`current_user`];
/// - a valid `wshm_session` cookie (set by POST /api/v1/auth/login);
/// - oauth2-proxy forwarded headers when `WSHM_TRUST_PROXY_AUTH=1`;
/// - HTTP Basic Auth (kept for CLI/curl callers).
///
/// Browser HTML requests get a 302 redirect to `/login`; everything else
/// (API/JSON) gets a 401 with a JSON error body. Apps in the SPA detect the
/// 302 and render the login form.
/// Returns Err(response) if the request is a mutating /api/v1/ call that
/// lacks a CSRF-defeating custom header. Browsers cannot set custom
/// headers on cross-origin requests without a CORS preflight, which we
/// never grant — so requiring the header on POST/PATCH/PUT/DELETE blocks
/// classic CSRF (form-submit / fetch with credentials:include from a
/// third-party site, including sibling subdomains under the shared
/// `.cloud.rtk-ai.app` cookie domain).
///
/// Only the unauthenticated bootstrap endpoints (login, logout) are exempt —
/// they have no authenticated state to abuse. `license/activate` is an
/// authenticated, state-changing endpoint, so it must carry the CSRF header
/// like every other mutating route.
#[allow(clippy::result_large_err)] // axum Response is the natural error shape here
fn csrf_check(req: &Request<Body>) -> Result<(), Response> {
    let method = req.method();
    if !matches!(method.as_str(), "POST" | "PUT" | "PATCH" | "DELETE") {
        return Ok(());
    }
    let path = req.uri().path();
    if !path.starts_with("/api/v1/") {
        return Ok(());
    }
    if matches!(path, "/api/v1/auth/login" | "/api/v1/auth/logout") {
        return Ok(());
    }
    let has_token = req
        .headers()
        .get("x-wshm-csrf")
        .or_else(|| req.headers().get("x-requested-with"))
        .is_some();
    if has_token {
        return Ok(());
    }
    Err((
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": "CSRF protection: include `X-Wshm-Csrf: 1` (or `X-Requested-With`) on POST/PATCH/PUT/DELETE"
        })),
    )
        .into_response())
}

/// Build the "not authenticated" response for a rejected request.
///
/// Browsers get a 302 to `/login`, with the page they asked for in `next` (the
/// login page checks that it is an internal path); API/curl callers get a
/// 401 (with a `WWW-Authenticate: Basic` challenge for non-browser clients
/// so CLI tooling can retry with Basic Auth).
fn unauthorized_response(path_and_query: &str, headers: &HeaderMap) -> Response {
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let wants_json = path_and_query.starts_with("/api/") || accept.contains("application/json");
    let is_browser_fetch = headers.contains_key("sec-fetch-mode")
        || headers.contains_key("sec-fetch-site")
        || headers.contains_key("origin");

    if wants_json {
        if is_browser_fetch {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "unauthorized"})),
            )
                .into_response()
        } else {
            (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Basic realm=\"wshm\"")],
                Json(json!({"error": "unauthorized"})),
            )
                .into_response()
        }
    } else {
        let login = if path_and_query == "/" {
            "/login".to_string()
        } else {
            format!("/login?next={}", urlencoding::encode(path_and_query))
        };
        (StatusCode::FOUND, [(header::LOCATION, login)]).into_response()
    }
}

/// Whether running completely without configured credentials is explicitly
/// permitted. Without this opt-in, a daemon that has neither RBAC users nor
/// a `[web].password` denies all non-public requests (deny-by-default)
/// rather than serving every repo's data anonymously.
fn auth_explicitly_disabled() -> bool {
    std::env::var("WSHM_AUTH_DISABLED")
        .ok()
        .filter(|v| v == "1" || v == "true")
        .is_some()
}

/// Gather every repo's configured `[web]` (username, password) credential.
async fn gather_web_cfgs(state: &Arc<WebState>) -> Vec<(String, String)> {
    let repos = state.multi.repos.read().await;
    repos
        .values()
        .filter_map(|ds| {
            ds.config
                .web
                .password
                .as_ref()
                .map(|p| (ds.config.web.username.clone(), p.clone()))
        })
        .collect()
}

/// Constant-time Basic Auth check against any configured `[web]` credential.
/// A match is a real authenticated request (a valid shared password), not an
/// anonymous one, so honoring it does not reopen the fail-open hole.
fn basic_auth_matches(headers: &HeaderMap, web_cfgs: &[(String, String)]) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|decoded| {
            if let Some((user, pass)) = decoded.split_once(':') {
                web_cfgs.iter().any(|(u, p)| {
                    ct_eq(user.as_bytes(), u.as_bytes()) & ct_eq(pass.as_bytes(), p.as_bytes())
                })
            } else {
                false
            }
        })
        .unwrap_or(false)
}

async fn auth_middleware(
    State(state): State<Arc<WebState>>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    if is_public_path(&path) {
        return next.run(req).await;
    }
    // Not `uri.to_string()`: it can carry a host, and `next` must stay a path.
    let target = req
        .uri()
        .path_and_query()
        .map_or_else(|| path.clone(), |p| p.to_string());
    // Hosted PR diagram pages: the token is the credential (see
    // `diagram_page`, which checks a session itself for private repos).
    // Read-only GET, so no CSRF check either.
    if path.starts_with("/diagrams/") {
        return next.run(req).await;
    }
    if let Err(e) = csrf_check(&req) {
        return e;
    }

    // RBAC mode: a UserStore is configured. Resolve identity through the
    // user-id cookie or oauth2-proxy headers, attach the User to request
    // extensions so handlers can read it.
    if state.users.is_some() {
        if let Some(user) = current_user(&state, req.headers()).await {
            req.extensions_mut()
                .insert(Some(user) as Option<crate::auth::User>);
            return next.run(req).await;
        }
        // RBAC is active but the request carries no valid identity. Do NOT
        // fall through to the legacy "no password configured" branch (that
        // used to serve all data unauthenticated even with RBAC on). But
        // still honor the documented Basic Auth escape hatch
        // (`WSHM_WEB_PASSWORD` / `[web].password`) used by CLI/curl and the
        // dev proxy: a valid shared password is authenticated, not anonymous.
        // Such a request carries no `User`, so role-gated handlers
        // (require_min_role) still demand a real RBAC login.
        let web_cfgs = gather_web_cfgs(&state).await;
        if !web_cfgs.is_empty() && basic_auth_matches(req.headers(), &web_cfgs) {
            req.extensions_mut()
                .insert(None as Option<crate::auth::User>);
            return next.run(req).await;
        }
        return unauthorized_response(&target, req.headers());
    }
    req.extensions_mut()
        .insert(None as Option<crate::auth::User>);

    // Multi-repo: gather every repo's [web] credential. The previous
    // code picked an arbitrary repo via `repos.values().next()`, which
    // made auth non-deterministic when two repos had different
    // `[web].password` values — the gate behaved as one or the other
    // depending on HashMap iteration order.
    //
    // New behavior: a Basic Auth pair / signed cookie is accepted when
    // it matches ANY configured repo's [web] block. Empty credential
    // lists (no [web] anywhere) keep "auth disabled" semantics.
    let web_cfgs = gather_web_cfgs(&state).await;

    // No credentials configured anywhere. Deny by default — serving every
    // repo's data to anonymous callers must be an explicit opt-in
    // (WSHM_AUTH_DISABLED=1), not the silent fallback it used to be.
    if web_cfgs.is_empty() {
        if auth_explicitly_disabled() {
            return next.run(req).await;
        }
        return unauthorized_response(&target, req.headers());
    }
    let valid_passwords: Vec<String> = web_cfgs.iter().map(|(_, p)| p.clone()).collect();

    // 1) Trust oauth2-proxy headers when explicitly enabled. Looking for
    //    X-Forwarded-User / X-Forwarded-Email / X-Auth-Request-Email which
    //    oauth2-proxy sets after a successful SSO.
    if std::env::var("WSHM_TRUST_PROXY_AUTH")
        .ok()
        .filter(|v| v == "1" || v == "true")
        .is_some()
        && proxy_shared_secret_ok(req.headers())
    {
        let has_proxy_header = req.headers().keys().any(|k| {
            let n = k.as_str().to_ascii_lowercase();
            n == "x-forwarded-user" || n == "x-forwarded-email" || n == "x-auth-request-email"
        });
        if has_proxy_header {
            return next.run(req).await;
        }
    }

    // 2) Signed session cookie set by /api/v1/auth/login. Skipped in RBAC
    //    mode — there the user-id cookie is the canonical session and was
    //    already tried above via current_user(). The cookie is HMAC-signed
    //    with one of the configured passwords; accept any match across
    //    repos (rotation of one repo's password doesn't invalidate the
    //    other's outstanding sessions).
    if state.users.is_none() {
        if let Some(cookie_val) = read_cookie(req.headers(), "wshm_session") {
            if valid_passwords
                .iter()
                .any(|p| verify_session_cookie(p, cookie_val))
            {
                return next.run(req).await;
            }
        }
    }

    // 3) Basic Auth fallback (CLI / curl). Match against ANY configured
    //    repo's (username, password) pair so a single CI script can hit
    //    a multi-repo daemon without picking the "right" repo's creds.
    if basic_auth_matches(req.headers(), &web_cfgs) {
        return next.run(req).await;
    }

    unauthorized_response(&target, req.headers())
}

/// Does the request carry a dashboard session (session cookie or Basic
/// Auth)? Deliberately ignores the oauth2-proxy identity headers: this is
/// used on `/diagrams/`, a path exposed without the proxy, where those
/// headers come straight from the client.
async fn request_has_session(state: &Arc<WebState>, headers: &HeaderMap) -> bool {
    let web_cfgs = gather_web_cfgs(state).await;
    if let Some(store) = state.users.as_ref() {
        if let Some(uid) = read_cookie(headers, "wshm_session").and_then(verify_user_cookie) {
            if let Ok(Some(_)) = store.find_by_id(uid).await {
                return true;
            }
        }
        return !web_cfgs.is_empty() && basic_auth_matches(headers, &web_cfgs);
    }
    if web_cfgs.is_empty() {
        return auth_explicitly_disabled();
    }
    if let Some(cookie_val) = read_cookie(headers, "wshm_session") {
        if web_cfgs
            .iter()
            .any(|(_, p)| verify_session_cookie(p, cookie_val))
        {
            return true;
        }
    }
    basic_auth_matches(headers, &web_cfgs)
}

/// GET /diagrams/_assets/{file} -- the viewer's vendored JS/CSS. Versioned
/// names (content hash), so cached forever. No auth: static, public code.
async fn diagram_asset(axum::extract::Path(file): axum::extract::Path<String>) -> Response {
    match crate::diagrams::page::asset(&file) {
        Some((content_type, body)) => {
            let mut resp = body.into_response();
            let h = resp.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
            h.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            );
            h.insert(
                "x-content-type-options",
                HeaderValue::from_static("nosniff"),
            );
            resp
        }
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

type DiagramPath = axum::extract::Path<(String, String, u64)>;
type DiagramQuery = Query<std::collections::HashMap<String, String>>;

/// GET /diagrams/{owner}/{repo}/{pr}?k=TOKEN -- PR architecture page hosted
/// by the daemon (`[pr.review_diagrams.publish] target = "wshm"`, Pro
/// feature `diagram_hosting`). Exposed without the SSO proxy: the token is
/// the only credential, proxy identity headers are never honored here, and
/// private repos additionally need a dashboard session (their links point
/// to `/api/v1/diagrams/...` instead). 404 on any mismatch.
async fn diagram_page(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    axum::extract::Path((owner, repo, pr)): DiagramPath,
    Query(params): DiagramQuery,
) -> Response {
    serve_diagram(&state, &headers, &owner, &repo, pr, &params, false).await
}

/// GET /api/v1/diagrams/{owner}/{repo}/{pr}?k=TOKEN -- same page behind the
/// normal dashboard authentication (link used for private repos).
async fn diagram_page_authed(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    axum::extract::Path((owner, repo, pr)): DiagramPath,
    Query(params): DiagramQuery,
) -> Response {
    serve_diagram(&state, &headers, &owner, &repo, pr, &params, true).await
}

async fn serve_diagram(
    state: &Arc<WebState>,
    headers: &HeaderMap,
    owner: &str,
    repo: &str,
    pr: u64,
    params: &std::collections::HashMap<String, String>,
    authenticated: bool,
) -> Response {
    let not_found = || (StatusCode::NOT_FOUND, "not found").into_response();
    if !crate::pro_hooks::has_feature(crate::diagrams::publish::HOSTING_FEATURE) {
        return not_found();
    }
    let Some(key) = params.get("k").filter(|k| !k.is_empty()) else {
        return not_found();
    };
    let slug = format!("{owner}/{repo}");
    let ds = match state.multi.repos.read().await.get(&slug) {
        Some(d) => d.clone(),
        None => return not_found(),
    };
    let Ok(Some(row)) = ds.db.get_pr_diagram(pr) else {
        return not_found();
    };
    let (Some("wshm"), Some(token)) = (row.page_target.as_deref(), row.page_token.as_deref())
    else {
        return not_found();
    };
    if !ct_eq(token.as_bytes(), key.as_bytes()) {
        return not_found();
    }
    // Visibility from the forge (cached a few minutes), not the value frozen
    // at publication: a repo made private stops being served anonymously.
    let is_private =
        crate::diagrams::repo_is_private(&slug, ds.gh().as_ref()).await || row.is_private;
    if is_private && !authenticated && !request_has_session(state, headers).await {
        return unauthorized_response(&format!("/diagrams/{slug}/{pr}"), headers);
    }
    let Ok(graph) = serde_json::from_str::<crate::diagrams::graph::Graph>(&row.graph_json) else {
        return not_found();
    };
    let dc = crate::config::load_review_diagrams(&ds.config, ds.db.as_ref());
    let current_head = ds
        .db
        .get_pull(pr)
        .ok()
        .flatten()
        .and_then(|p| p.head_sha)
        .or_else(|| row.head_sha.clone());

    // The page is a pure function of these: no need to fetch the diff to
    // answer a revalidation.
    let etag = crate::diagrams::hosted_etag(&row, &dc, current_head.as_deref(), is_private);
    let page_headers = |h: &mut HeaderMap| {
        for (k, v) in [
            ("cache-control", "private, max-age=60, must-revalidate"),
            // The token is in the URL: never leak it to the CDNs the page loads.
            ("referrer-policy", "no-referrer"),
            ("x-robots-tag", "noindex, nofollow"),
            ("x-content-type-options", "nosniff"),
            ("content-security-policy", crate::diagrams::page::HOSTED_CSP),
        ] {
            h.insert(k, HeaderValue::from_static(v));
        }
        if let Ok(v) = HeaderValue::from_str(&etag) {
            h.insert(header::ETAG, v);
        }
    };
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok());
    if crate::diagrams::etag_matches(if_none_match, &etag) {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        page_headers(resp.headers_mut());
        return resp;
    }

    // Diff for the viewer: fetched from the forge, kept in a bounded LRU.
    let diff = if dc.diff_viewer {
        // Keyed by the current head: a push invalidates it.
        let cache_key = format!(
            "{slug}#{pr}@{}",
            current_head.as_deref().unwrap_or(&row.diff_hash)
        );
        match crate::diagrams::diff_cache::global().get(&cache_key) {
            Some(d) => d,
            None => match ds.gh().fetch_pr_diff(pr).await {
                Ok(d) => {
                    let v: crate::diagrams::diff_cache::CachedDiff =
                        (d.len() <= dc.publish.max_diff_kb as usize * 1024).then(|| d.into());
                    crate::diagrams::diff_cache::global().put(cache_key, v.clone());
                    v
                }
                Err(e) => {
                    tracing::warn!("diagram page {slug}#{pr}: diff fetch failed: {e:#}");
                    None
                }
            },
        }
    } else {
        None
    };
    let html = crate::diagrams::render_page(
        &dc,
        &ds.config,
        pr,
        &graph,
        diff.as_deref(),
        crate::diagrams::page::Assets::Hosted,
    );
    let mut resp = Html(html).into_response();
    page_headers(resp.headers_mut());
    resp
}

/// Constant-time byte-slice equality. Returns `true` only when both slices
/// have the same length and identical contents, without short-circuiting on
/// the first differing byte (no timing oracle on the shared secret).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        // Length is not itself secret here (it leaks nothing about the
        // matching prefix), and comparing different-length inputs as equal
        // would be wrong. Diverge only on length.
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Whether the daemon accepts identities from an SSO proxy in front of it
/// (same conditions as `current_user` and `proxy_shared_secret_ok`).
fn sso_enabled(env: impl Fn(&str) -> Option<String>) -> bool {
    let on = |k: &str| matches!(env(k).as_deref(), Some("1" | "true"));
    on("WSHM_TRUST_PROXY_AUTH")
        && (env("WSHM_PROXY_AUTH_TOKEN").is_some_and(|t| !t.is_empty())
            || on("WSHM_TRUST_PROXY_AUTH_NO_TOKEN"))
}

/// GET /api/v1/auth/login -- which sign-in methods the login page can offer.
async fn api_auth_login_options() -> Json<serde_json::Value> {
    Json(json!({ "sso": sso_enabled(|k| std::env::var(k).ok()) }))
}

/// POST /api/v1/auth/login -- validate credentials and set a session cookie.
///
/// In RBAC mode (state.users is Some) the credentials are looked up in the
/// UserStore (email or username) and verified with argon2; the cookie
/// encodes the user id and is signed with `WSHM_JWT_SECRET`.
///
/// In legacy mode the credentials are checked against the configured
/// `[web].username/password` and the cookie is HMAC-keyed with the password.
///
/// In both modes the cookie is HttpOnly + Secure + SameSite=Lax + Path=/
/// with a 7-day TTL.
async fn api_auth_login(
    State(state): State<Arc<WebState>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let username = body
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let password = body
        .get("password")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    if let Some(store) = state.users.as_ref() {
        let lookup = match store.find_by_login(&username).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("user lookup failed: {e}");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": "internal error"})),
                )
                    .into_response();
            }
        };
        let (user, hash) = match lookup {
            Some((u, Some(h))) => (u, h),
            _ => {
                // No such user, or a user with no local password hash (SSO-
                // only). Verify the supplied password against a fixed dummy
                // hash so this path pays the same argon2 cost as a real wrong
                // password — closing the username-enumeration timing oracle.
                crate::auth::verify_password(&password, crate::auth::dummy_password_hash());
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({"error": "invalid credentials"})),
                )
                    .into_response();
            }
        };
        if !crate::auth::verify_password(&password, &hash) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "invalid credentials"})),
            )
                .into_response();
        }
        if let Err(e) = store.touch_login(user.id).await {
            tracing::warn!("touch_login: {e}");
        }
        let cookie_val = mint_user_cookie(user.id, 7 * 24 * 3600);
        let cookie_header = format!(
            "wshm_session={}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={}",
            cookie_val,
            7 * 24 * 3600
        );
        return (
            StatusCode::OK,
            [(header::SET_COOKIE, cookie_header)],
            Json(json!({"status": "ok", "role": user.role.as_str()})),
        )
            .into_response();
    }

    // Legacy single-credential path.
    let repos = state.multi.repos.read().await;
    let web_cfg = match repos.values().next() {
        Some(ds) => ds.config.web.clone(),
        None => {
            drop(repos);
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "no repo configured"})),
            )
                .into_response();
        }
    };
    drop(repos);

    let required_password = match web_cfg.password.as_ref() {
        Some(p) => p.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "web auth disabled (no password configured)"})),
            )
                .into_response();
        }
    };

    // Constant-time comparison so the static shared secret can't be
    // recovered character-by-character via response timing. Both checks
    // always run (no short-circuit) via the non-short-circuiting `&`.
    let creds_ok = ct_eq(username.as_bytes(), web_cfg.username.as_bytes())
        & ct_eq(password.as_bytes(), required_password.as_bytes());
    if !creds_ok {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "invalid credentials"})),
        )
            .into_response();
    }

    let (cookie_val, _expires_at) = mint_session_cookie(&required_password, 7 * 24 * 3600);
    let cookie_header = format!(
        "wshm_session={}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={}",
        cookie_val,
        7 * 24 * 3600
    );

    (
        StatusCode::OK,
        [(header::SET_COOKIE, cookie_header)],
        Json(json!({"status": "ok"})),
    )
        .into_response()
}

/// GET /api/v1/auth/me -- return the identity of the current user.
///
/// In RBAC mode resolves the User attached by [`auth_middleware`] (cookie or
/// SSO header) and returns id + role. Otherwise reads oauth2-proxy headers
/// for SSO identity, or falls back to the `[web].username`.
async fn api_auth_me(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    user: axum::Extension<Option<crate::auth::User>>,
) -> Response {
    if state.users.is_some() {
        if let Some(u) = user.0 {
            return Json(json!({
                "id": u.id,
                "email": u.email,
                "username": u.username,
                "role": u.role.as_str(),
                "auth_method": if u.sso_provider.is_some() { "sso" } else { "local" },
            }))
            .into_response();
        }
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    }

    // Only reflect forwarded-identity headers when the daemon is configured to
    // trust the upstream proxy AND the shared-secret gate passes — matching the
    // guard used in current_user(). Otherwise an attacker who can reach the
    // listener could make the UI display a forged identity string.
    let trusts_proxy = std::env::var("WSHM_TRUST_PROXY_AUTH")
        .ok()
        .filter(|v| v == "1" || v == "true")
        .is_some();
    if trusts_proxy && proxy_shared_secret_ok(&headers) {
        let email = headers
            .get("x-auth-request-email")
            .or_else(|| headers.get("x-forwarded-email"))
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let user = headers
            .get("x-forwarded-user")
            .or_else(|| headers.get("x-forwarded-preferred-username"))
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        if email.is_some() || user.is_some() {
            return Json(json!({
                "email": email,
                "username": user,
                "auth_method": "sso",
            }))
            .into_response();
        }
    }

    let repos = state.multi.repos.read().await;
    let username = repos
        .values()
        .next()
        .map(|ds| ds.config.web.username.clone())
        .unwrap_or_else(|| "user".to_string());
    drop(repos);

    Json(json!({
        "email": null,
        "username": username,
        "auth_method": "local",
    }))
    .into_response()
}

/// Helper for admin-gated handlers. Returns Err response when the request is
/// not authenticated or the user is not an admin.
#[allow(clippy::result_large_err)] // axum Response is the natural error shape here
pub(crate) fn require_admin(
    user: &axum::Extension<Option<crate::auth::User>>,
) -> Result<crate::auth::User, Response> {
    require_min_role(user, crate::auth::Role::Admin)
}

/// Generic role gate. Returns the User when its role is at least `min`,
/// otherwise a 401/403 response. Routes that don't require any specific
/// minimum still go through the auth middleware so we always have an
/// authenticated user when this helper is called.
#[allow(clippy::result_large_err)] // axum Response is the natural error shape here
fn require_min_role(
    user: &axum::Extension<Option<crate::auth::User>>,
    min: crate::auth::Role,
) -> Result<crate::auth::User, Response> {
    match &user.0 {
        Some(u) if u.role.has_at_least(min) => Ok(u.clone()),
        Some(_) => Err((
            StatusCode::FORBIDDEN,
            Json(json!({"error": format!("{} role or higher required", min.as_str())})),
        )
            .into_response()),
        None => Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized"})),
        )
            .into_response()),
    }
}

/// GET /api/v1/users -- list all users (admin only).
async fn api_users_list(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
) -> Response {
    if let Err(e) = require_admin(&user) {
        return e;
    }
    let store = match state.users.as_ref() {
        Some(s) => s,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "RBAC not configured"})),
            )
                .into_response();
        }
    };
    match store.list().await {
        Ok(users) => Json(json!({ "users": users })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("{e}")})),
        )
            .into_response(),
    }
}

/// POST /api/v1/users -- create a new local-credential user (admin only).
/// Body: `{email, username?, password, role}`.
async fn api_users_create(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if let Err(e) = require_admin(&user) {
        return e;
    }
    let store = match state.users.as_ref() {
        Some(s) => s,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "RBAC not configured"})),
            )
                .into_response();
        }
    };
    let email = body.get("email").and_then(|v| v.as_str()).unwrap_or("");
    let username = body.get("username").and_then(|v| v.as_str());
    let password = body.get("password").and_then(|v| v.as_str()).unwrap_or("");
    let role_str = body
        .get("role")
        .and_then(|v| v.as_str())
        .unwrap_or("member");
    if email.trim().is_empty() || password.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "email and password are required"})),
        )
            .into_response();
    }
    let role = match crate::auth::Role::from_str(role_str) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("{e}")})),
            )
                .into_response();
        }
    };
    match store.create_local(email, username, password, role).await {
        Ok(id) => (StatusCode::CREATED, Json(json!({ "id": id }))).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("{e}")})),
        )
            .into_response(),
    }
}

/// The refusal to send when `id` is the only admin: without one, nobody could
/// reach the settings again.
async fn refuse_last_admin(store: &dyn crate::auth::UserStoreBackend, id: i64) -> Option<Response> {
    let users = match store.list().await {
        Ok(users) => users,
        Err(e) => {
            return Some(
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": format!("{e}")})),
                )
                    .into_response(),
            )
        }
    };
    let mut admins = users.iter().filter(|u| u.role == crate::auth::Role::Admin);
    let only = admins.next().is_some_and(|u| u.id == id) && admins.next().is_none();
    only.then(|| {
        (
            StatusCode::CONFLICT,
            Json(json!({"error": "This is the only admin. Make another user an admin first."})),
        )
            .into_response()
    })
}

/// PATCH /api/v1/users/{id} -- update user role and/or password (admin only).
/// Body: `{role?, password?}`.
async fn api_users_update(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    axum::extract::Path(id): axum::extract::Path<i64>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if let Err(e) = require_admin(&user) {
        return e;
    }
    let store = match state.users.as_ref() {
        Some(s) => s,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "RBAC not configured"})),
            )
                .into_response();
        }
    };
    if let Some(role_str) = body.get("role").and_then(|v| v.as_str()) {
        let role = match crate::auth::Role::from_str(role_str) {
            Ok(r) => r,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": format!("{e}")})),
                )
                    .into_response();
            }
        };
        if role != crate::auth::Role::Admin {
            if let Some(refusal) = refuse_last_admin(store.as_ref(), id).await {
                return refusal;
            }
        }
        if let Err(e) = store.update_role(id, role).await {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("{e}")})),
            )
                .into_response();
        }
    }
    if let Some(pw) = body.get("password").and_then(|v| v.as_str()) {
        if !pw.is_empty() {
            if let Err(e) = store.update_password(id, pw).await {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": format!("{e}")})),
                )
                    .into_response();
            }
        }
    }
    Json(json!({"status": "ok"})).into_response()
}

/// DELETE /api/v1/users/{id} -- remove a user (admin only).
async fn api_users_delete(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    axum::extract::Path(id): axum::extract::Path<i64>,
) -> Response {
    let admin = match require_admin(&user) {
        Ok(u) => u,
        Err(e) => return e,
    };
    if admin.id == id {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "cannot delete yourself"})),
        )
            .into_response();
    }
    let store = match state.users.as_ref() {
        Some(s) => s,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "RBAC not configured"})),
            )
                .into_response();
        }
    };
    if let Some(refusal) = refuse_last_admin(store.as_ref(), id).await {
        return refusal;
    }
    match store.delete(id).await {
        Ok(_) => Json(json!({"status": "ok"})).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("{e}")})),
        )
            .into_response(),
    }
}

/// POST /api/v1/auth/logout -- clear the `wshm_session` cookie.
async fn api_auth_logout() -> Response {
    let cookie_header =
        "wshm_session=; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=0".to_string();
    (
        StatusCode::OK,
        [(header::SET_COOKIE, cookie_header)],
        Json(json!({"status": "ok"})),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// API response types
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct RepoStatus {
    slug: String,
    open_issues: usize,
    untriaged: usize,
    open_prs: usize,
    unanalyzed: usize,
    conflicts: usize,
    issues_new_7d: usize,
    prs_new_7d: usize,
    last_sync: Option<String>,
    apply: bool,
    /// Forge of the repo (github, gitlab, ...): the UI writes MR refs `!N`
    /// on GitLab.
    git_provider: String,
}

#[derive(Serialize)]
struct StatusResponse {
    open_issues: usize,
    untriaged: usize,
    open_prs: usize,
    unanalyzed: usize,
    conflicts: usize,
    issues_new_7d: usize,
    prs_new_7d: usize,
    /// Last 14 days, oldest first: open items created that day (one closed
    /// since is missing). Backs the Dashboard's trend sparkline.
    daily_activity: Vec<DailyCount>,
    last_sync: Option<String>,
    repos: Vec<RepoStatus>,
}

#[derive(Serialize, Clone)]
struct DailyCount {
    /// "YYYY-MM-DD"
    date: String,
    repo: String,
    issues: usize,
    prs: usize,
}

#[derive(Serialize)]
struct ActivityEntry {
    #[serde(rename = "type")]
    entry_type: String,
    repo: String,
    number: u64,
    summary: Option<String>,
    category: Option<String>,
    risk_level: Option<String>,
    at: String,
}

/// `GET /api/v1/history` query. Everything optional; `repo` narrows to one
/// tracked repo, the rest maps onto `db::history::ChangeEventFilter`.
#[derive(Deserialize)]
struct HistoryQuery {
    repo: Option<String>,
    kind: Option<String>,
    number: Option<u64>,
    field: Option<String>,
    source: Option<String>,
    since: Option<String>,
    until: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

/// One row of the cross-repo change feed.
#[derive(Serialize)]
struct HistoryEntry {
    repo: String,
    #[serde(flatten)]
    event: crate::db::history::ChangeEvent,
}

// ---------------------------------------------------------------------------
// API handlers
// ---------------------------------------------------------------------------

/// GET /api/v1/status -- aggregate status across all repos (or per-repo).
async fn api_status(
    State(state): State<Arc<WebState>>,
    Query(filter): Query<RepoFilter>,
) -> impl IntoResponse {
    let mut resp = StatusResponse {
        open_issues: 0,
        untriaged: 0,
        open_prs: 0,
        unanalyzed: 0,
        conflicts: 0,
        issues_new_7d: 0,
        prs_new_7d: 0,
        daily_activity: Vec::new(),
        last_sync: None,
        repos: Vec::new(),
    };
    let week_ago = (chrono::Utc::now() - chrono::Duration::days(7)).to_rfc3339();

    const DAILY_WINDOW: i64 = 14;
    let today = chrono::Utc::now().date_naive();
    let dates: Vec<String> = (0..DAILY_WINDOW)
        .rev()
        .map(|offset| {
            (today - chrono::Duration::days(offset))
                .format("%Y-%m-%d")
                .to_string()
        })
        .collect();
    let mut daily_activity: Vec<DailyCount> = Vec::new();

    // Snapshot the repo map and drop the read guard before the per-repo
    // blocking DB work, so the RwLock is not held across the whole scan
    // (which would block repos.write(): repo add/remove/config reload).
    let __repos_snapshot: Vec<(String, Arc<super::DaemonState>)> = {
        let g = state.multi.repos.read().await;
        g.iter().map(|(s, d)| (s.clone(), Arc::clone(d))).collect()
    };
    for (slug, ds) in __repos_snapshot.iter() {
        if let Some(ref f) = filter.repo {
            if f != slug {
                continue;
            }
        }

        let counts = ds.db.status_counts(Some(&week_ago)).unwrap_or_default();
        daily_activity.extend(dates.iter().map(|d| DailyCount {
            date: d.clone(),
            repo: slug.clone(),
            issues: counts.issues_by_day.get(d).copied().unwrap_or(0),
            prs: counts.prs_by_day.get(d).copied().unwrap_or(0),
        }));

        let last_sync = ds
            .db
            .get_sync_entry("issues")
            .ok()
            .flatten()
            .map(|e| e.last_synced_at);

        let repo_status = RepoStatus {
            slug: slug.clone(),
            open_issues: counts.open_issues,
            untriaged: counts.untriaged,
            open_prs: counts.open_prs,
            unanalyzed: counts.unanalyzed,
            conflicts: counts.conflicts,
            issues_new_7d: counts.issues_new,
            prs_new_7d: counts.prs_new,
            last_sync: last_sync.clone(),
            apply: ds.apply(),
            git_provider: ds.gh().provider_name().to_string(),
        };

        resp.open_issues += repo_status.open_issues;
        resp.untriaged += repo_status.untriaged;
        resp.open_prs += repo_status.open_prs;
        resp.unanalyzed += repo_status.unanalyzed;
        resp.conflicts += repo_status.conflicts;
        resp.issues_new_7d += repo_status.issues_new_7d;
        resp.prs_new_7d += repo_status.prs_new_7d;

        // Use the most recent sync time across repos
        if let Some(ref ls) = last_sync {
            if resp.last_sync.as_ref().is_none_or(|cur| ls > cur) {
                resp.last_sync = Some(ls.clone());
            }
        }

        resp.repos.push(repo_status);
    }

    resp.daily_activity = daily_activity;
    Json(resp)
}

/// GET /api/v1/issues -- open issues from DB.
/// Paginated: returns `{items, total, limit, offset}`. Items are sorted by
/// `updated_at` desc (newest first), tiebreaker `number` desc.
async fn api_issues(
    State(state): State<Arc<WebState>>,
    Query(q): Query<ListQuery>,
) -> impl IntoResponse {
    let mut all_issues = Vec::new();

    // Snapshot the repo map and drop the read guard before the per-repo
    // blocking DB work, so the RwLock is not held across the whole scan
    // (which would block repos.write(): repo add/remove/config reload).
    let __repos_snapshot: Vec<(String, Arc<super::DaemonState>)> = {
        let g = state.multi.repos.read().await;
        g.iter().map(|(s, d)| (s.clone(), Arc::clone(d))).collect()
    };
    for (slug, ds) in __repos_snapshot.iter() {
        if let Some(ref f) = q.repo {
            if f != slug {
                continue;
            }
        }
        let selected = match q.number {
            Some(n) => ds.db.get_issue(n).map(|i| i.into_iter().collect()),
            None => ds.db.get_open_issues(),
        };
        if let Ok(issues) = selected {
            // Batch-load all triage results once (avoids an N+1 per-issue
            // get_triage_result query).
            let triage_results = ds.db.get_all_triage_results().unwrap_or_default();
            // Build a map: issue_number -> list of linked PRs (from open PRs bodies)
            let open_prs = ds.db.get_open_pulls().unwrap_or_default();
            let mut issue_prs: std::collections::HashMap<u64, Vec<serde_json::Value>> =
                std::collections::HashMap::new();
            for pr in &open_prs {
                let body = pr.body.as_deref().unwrap_or("");
                let linked = crate::pipelines::extract_linked_issue_numbers(body);
                for issue_num in linked {
                    issue_prs.entry(issue_num).or_default().push(json!({
                        "number": pr.number,
                        "title": pr.title,
                        "state": pr.state,
                        "draft": pr.title.to_lowercase().contains("[draft]") || pr.labels.iter().any(|l| l.to_lowercase().contains("draft")),
                        "ci_status": pr.ci_status,
                        "mergeable": pr.mergeable,
                    }));
                }
            }

            for issue in issues {
                let triage = triage_results.get(&issue.number).cloned();
                let (score, score_breakdown) = crate::pipelines::pr_health::score_issue_with(
                    &issue,
                    triage.as_ref(),
                    &ds.config.scoring.issue,
                );
                let linked = issue_prs.get(&issue.number);
                let pr_status = match linked {
                    None => "no_pr",
                    Some(prs) => {
                        let has_ready = prs.iter().any(|p| {
                            let ci_ok = p["ci_status"]
                                .as_str()
                                .map(|s| s == "success")
                                .unwrap_or(false);
                            let mergeable = p["mergeable"].as_bool().unwrap_or(true);
                            let not_draft = !p["draft"].as_bool().unwrap_or(false);
                            ci_ok && mergeable && not_draft
                        });
                        if has_ready {
                            "pr_ready"
                        } else {
                            "has_pr"
                        }
                    }
                };
                all_issues.push(json!({
                    "repo": slug,
                    "number": issue.number,
                    "title": issue.title,
                    "body": issue.body.filter(|_| q.body != Some(false)),
                    "state": issue.state,
                    "labels": issue.labels,
                    "author": issue.author,
                    "created_at": issue.created_at,
                    "updated_at": issue.updated_at,
                    "reactions_plus1": issue.reactions_plus1,
                    "reactions_total": issue.reactions_total,
                    "priority": triage.as_ref().and_then(|t| t.priority.as_deref()),
                    "confidence": triage.as_ref().map(|t| t.confidence),
                    "category": triage.as_ref().map(|t| t.category.as_str()),
                    "domains": triage.as_ref().map(|t| &t.domains),
                    "score": score,
                    "score_breakdown": score_breakdown,
                    "pr_status": pr_status,
                    "linked_prs": linked,
                    "url": crate::git_provider::web_url_for_issue(&ds.config, issue.number),
                }));
            }
        }
    }

    let sort_by_score = q.sort.as_deref() == Some("score");
    if sort_by_score {
        all_issues.sort_by(|a, b| {
            let sa = a["score"].as_i64().unwrap_or(i64::MIN);
            let sb = b["score"].as_i64().unwrap_or(i64::MIN);
            sb.cmp(&sa).then_with(|| {
                let na = a["number"].as_u64().unwrap_or(0);
                let nb = b["number"].as_u64().unwrap_or(0);
                nb.cmp(&na)
            })
        });
    } else {
        all_issues.sort_by(|a, b| {
            let ka = a["updated_at"].as_str().unwrap_or("");
            let kb = b["updated_at"].as_str().unwrap_or("");
            kb.cmp(ka).then_with(|| {
                let na = a["number"].as_u64().unwrap_or(0);
                let nb = b["number"].as_u64().unwrap_or(0);
                nb.cmp(&na)
            })
        });
    }

    Json(paginate(all_issues, q.limit, q.offset))
}

/// GET /api/v1/pulls -- open PRs from DB.
/// Paginated: returns `{items, total, limit, offset}`. Items are sorted by
/// `updated_at` desc (newest first), tiebreaker `number` desc.
async fn api_pulls(
    State(state): State<Arc<WebState>>,
    Query(q): Query<ListQuery>,
) -> impl IntoResponse {
    let mut all_prs = Vec::new();

    // Snapshot the repo map and drop the read guard before the per-repo
    // blocking DB work, so the RwLock is not held across the whole scan
    // (which would block repos.write(): repo add/remove/config reload).
    let __repos_snapshot: Vec<(String, Arc<super::DaemonState>)> = {
        let g = state.multi.repos.read().await;
        g.iter().map(|(s, d)| (s.clone(), Arc::clone(d))).collect()
    };
    for (slug, ds) in __repos_snapshot.iter() {
        if let Some(ref f) = q.repo {
            if f != slug {
                continue;
            }
        }
        let selected = match q.number {
            Some(n) => ds.db.get_pull(n).map(|p| p.into_iter().collect()),
            None => ds.db.get_open_pulls(),
        };
        if let Ok(prs) = selected {
            let analyses = ds.db.get_all_pr_analyses().unwrap_or_default();
            for pr in prs {
                let analysis = analyses.get(&pr.number);
                all_prs.push(json!({
                    "repo": slug,
                    "number": pr.number,
                    "title": pr.title,
                    "body": pr.body.filter(|_| q.body != Some(false)),
                    "state": pr.state,
                    "labels": pr.labels,
                    "author": pr.author,
                    "head_ref": pr.head_ref,
                    "base_ref": pr.base_ref,
                    "mergeable": pr.mergeable,
                    "ci_status": pr.ci_status,
                    "created_at": pr.created_at,
                    "updated_at": pr.updated_at,
                    "review_decision": pr.review_decision,
                    "review_decision_at": pr.review_decision_at,
                    "risk_level": analysis.map(|a| a.risk_level.as_str()),
                    "pr_type": analysis.map(|a| a.pr_type.as_str()),
                    "summary": analysis.map(|a| a.summary.as_str()),
                    "domains": analysis.map(|a| &a.domains),
                    "url": crate::git_provider::web_url_for_pr(&ds.config, pr.number),
                }));
            }
        }
    }

    all_prs.sort_by(|a, b| {
        let ka = a["updated_at"].as_str().unwrap_or("");
        let kb = b["updated_at"].as_str().unwrap_or("");
        kb.cmp(ka).then_with(|| {
            let na = a["number"].as_u64().unwrap_or(0);
            let nb = b["number"].as_u64().unwrap_or(0);
            nb.cmp(&na)
        })
    });

    Json(paginate(all_prs, q.limit, q.offset))
}

/// GET /api/v1/triage -- recent triage results.
/// Paginated: returns `{items, total, limit, offset}` sorted by `acted_at` desc.
async fn api_triage(
    State(state): State<Arc<WebState>>,
    Query(q): Query<ListQuery>,
) -> impl IntoResponse {
    let mut all_results = Vec::new();

    // Snapshot the repo map and drop the read guard before the per-repo
    // blocking DB work, so the RwLock is not held across the whole scan
    // (which would block repos.write(): repo add/remove/config reload).
    let __repos_snapshot: Vec<(String, Arc<super::DaemonState>)> = {
        let g = state.multi.repos.read().await;
        g.iter().map(|(s, d)| (s.clone(), Arc::clone(d))).collect()
    };
    for (slug, ds) in __repos_snapshot.iter() {
        if let Some(ref f) = q.repo {
            if f != slug {
                continue;
            }
        }
        // Pull a generous slice from each repo so cross-repo merge has enough
        // material; final cut happens after sort + paginate.
        if let Ok(results) = ds.db.recent_activity(PAGE_MAX_LIMIT) {
            for r in results {
                all_results.push(json!({
                    "repo": slug,
                    "issue_number": r.issue_number,
                    "category": r.category,
                    "confidence": r.confidence,
                    "priority": r.priority,
                    "summary": r.summary,
                    "is_simple_fix": r.is_simple_fix,
                    "acted_at": r.acted_at,
                }));
            }
        }
    }

    all_results.sort_by(|a, b| {
        let ka = a["acted_at"].as_str().unwrap_or("");
        let kb = b["acted_at"].as_str().unwrap_or("");
        kb.cmp(ka)
    });

    Json(paginate(all_results, q.limit, q.offset))
}

/// GET /api/v1/queue -- merge queue: open PRs with basic scoring data.
/// Paginated: returns `{items, total, limit, offset}` sorted by `score` desc.
async fn api_queue(
    State(state): State<Arc<WebState>>,
    Query(q): Query<ListQuery>,
) -> impl IntoResponse {
    let mut queue = Vec::new();

    // Snapshot the repo map and drop the read guard before the per-repo
    // blocking DB work, so the RwLock is not held across the whole scan
    // (which would block repos.write(): repo add/remove/config reload).
    let __repos_snapshot: Vec<(String, Arc<super::DaemonState>)> = {
        let g = state.multi.repos.read().await;
        g.iter().map(|(s, d)| (s.clone(), Arc::clone(d))).collect()
    };
    for (slug, ds) in __repos_snapshot.iter() {
        if let Some(ref f) = q.repo {
            if f != slug {
                continue;
            }
        }
        if let Ok(prs) = ds.db.get_open_pulls() {
            let analyses = ds.db.get_all_pr_analyses().unwrap_or_default();
            for pr in prs {
                // Same scoring engine used by `wshm health` / merge_queue, so
                // the web queue and the CLI never disagree on a PR's rank.
                let (score, _breakdown) =
                    crate::pipelines::pr_health::score_pr_with(&pr, &ds.config.scoring.pr);
                let analysis = analyses.get(&pr.number);

                queue.push(json!({
                    "repo": slug,
                    "number": pr.number,
                    "title": pr.title,
                    "author": pr.author,
                    "mergeable": pr.mergeable,
                    "ci_status": pr.ci_status,
                    "score": score,
                    "risk_level": analysis.map(|a| &a.risk_level),
                    "pr_type": analysis.map(|a| &a.pr_type),
                    "created_at": pr.created_at,
                }));
            }
        }
    }

    // Sort descending by score, tiebreaker number desc
    queue.sort_by(|a, b| {
        let sa = a.get("score").and_then(|v| v.as_i64()).unwrap_or(0);
        let sb = b.get("score").and_then(|v| v.as_i64()).unwrap_or(0);
        sb.cmp(&sa).then_with(|| {
            let na = a["number"].as_u64().unwrap_or(0);
            let nb = b["number"].as_u64().unwrap_or(0);
            nb.cmp(&na)
        })
    });

    Json(paginate(queue, q.limit, q.offset))
}

/// GET /api/v1/activity -- combined recent triage + PR analysis activity.
/// Paginated: returns `{items, total, limit, offset}` sorted by `at` desc.
async fn api_activity(
    State(state): State<Arc<WebState>>,
    Query(q): Query<ListQuery>,
) -> impl IntoResponse {
    let mut entries: Vec<ActivityEntry> = Vec::new();

    // Snapshot the repo map and drop the read guard before the per-repo
    // blocking DB work, so the RwLock is not held across the whole scan
    // (which would block repos.write(): repo add/remove/config reload).
    let __repos_snapshot: Vec<(String, Arc<super::DaemonState>)> = {
        let g = state.multi.repos.read().await;
        g.iter().map(|(s, d)| (s.clone(), Arc::clone(d))).collect()
    };
    for (slug, ds) in __repos_snapshot.iter() {
        if let Some(ref f) = q.repo {
            if f != slug {
                continue;
            }
        }

        // Pull a generous slice from each repo so cross-repo merge has enough
        // material; final cut happens after sort + paginate.
        if let Ok(results) = ds.db.recent_activity(PAGE_MAX_LIMIT) {
            for r in results {
                entries.push(ActivityEntry {
                    entry_type: "triage".to_string(),
                    repo: slug.clone(),
                    number: r.issue_number,
                    summary: r.summary.clone(),
                    category: Some(r.category),
                    risk_level: None,
                    at: r.acted_at,
                });
            }
        }

        // PR analysis activity -- one batched query returns every analysis
        // row directly (only analyzed PRs produce an ActivityEntry).
        if let Ok(analyses) = ds.db.get_all_pr_analyses() {
            for (pr_number, a) in analyses {
                entries.push(ActivityEntry {
                    entry_type: "pr_analysis".to_string(),
                    repo: slug.clone(),
                    number: pr_number,
                    summary: Some(a.summary),
                    category: Some(a.pr_type),
                    risk_level: Some(a.risk_level),
                    at: a.analyzed_at,
                });
            }
        }
    }

    // Sort by timestamp descending
    entries.sort_by(|a, b| b.at.cmp(&a.at));

    Json(paginate(entries, q.limit, q.offset))
}

/// Issue/PR change history (`change_events`), newest first, merged across
/// tracked repos. Each repo is asked for `offset + limit` rows so the
/// cross-repo cut is exact; `total` is the sum of per-repo matches.
async fn api_history(
    State(state): State<Arc<WebState>>,
    Query(q): Query<HistoryQuery>,
) -> impl IntoResponse {
    let limit = q
        .limit
        .unwrap_or(PAGE_DEFAULT_LIMIT)
        .clamp(1, PAGE_MAX_LIMIT);
    let offset = q.offset.unwrap_or(0);
    let filter = crate::db::history::ChangeEventFilter {
        kind: q.kind.clone().filter(|k| !k.is_empty()),
        number: q.number,
        field: q.field.clone().filter(|f| !f.is_empty()),
        source: q.source.clone().filter(|s| !s.is_empty()),
        since: q.since.clone().filter(|s| !s.is_empty()),
        until: q.until.clone().filter(|s| !s.is_empty()),
    };

    let repos_snapshot: Vec<(String, Arc<super::DaemonState>)> = {
        let g = state.multi.repos.read().await;
        g.iter().map(|(s, d)| (s.clone(), Arc::clone(d))).collect()
    };

    let mut entries: Vec<HistoryEntry> = Vec::new();
    let mut total: u64 = 0;
    for (slug, ds) in repos_snapshot.iter() {
        if let Some(ref f) = q.repo {
            if f != slug {
                continue;
            }
        }
        match ds.db.list_change_events(&filter, offset + limit, 0) {
            Ok((events, n)) => {
                total += n;
                entries.extend(events.into_iter().map(|event| HistoryEntry {
                    repo: slug.clone(),
                    event,
                }));
            }
            Err(e) => tracing::warn!("history: {slug}: {e:#}"),
        }
    }
    entries.sort_by(|a, b| {
        b.event
            .observed_at
            .cmp(&a.event.observed_at)
            .then(b.event.id.cmp(&a.event.id))
    });
    let items: Vec<HistoryEntry> = entries.into_iter().skip(offset).take(limit).collect();
    Json(json!({
        "items": items,
        "total": total,
        "limit": limit,
        "offset": offset,
    }))
}

// ---------------------------------------------------------------------------
// SPA serving
// ---------------------------------------------------------------------------

/// Serve a static file from the embedded assets.
async fn serve_asset(path: &str) -> Response {
    // Try exact path first
    if let Some(file) = WebAssets::get(path) {
        let mime = mime_guess::from_path(path).first_or_octet_stream();
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, mime.as_ref().to_string())],
            file.data.to_vec(),
        )
            .into_response()
    } else {
        // SPA fallback: return index.html for any non-API, non-asset route
        serve_index().await
    }
}

/// Return the embedded index.html.
async fn serve_index() -> Response {
    match WebAssets::get("index.html") {
        Some(file) => Html(String::from_utf8_lossy(&file.data).to_string()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "index.html not found in embedded assets",
        )
            .into_response(),
    }
}

/// Handler for GET / -- serves the SPA entry point.
async fn handle_spa_root() -> Response {
    serve_index().await
}

/// Fallback handler for all non-matched routes -- serves SPA or static asset.
async fn handle_spa_fallback(req: Request<Body>) -> Response {
    let path = req.uri().path().trim_start_matches('/');

    if path.is_empty() {
        return serve_index().await;
    }

    serve_asset(path).await
}

/// Pull requests per repo in the changelog.
const CHANGELOG_PRS: usize = 100;

/// GET /api/v1/changelog -- latest merged PRs by section. `unknown_merges`
/// names the repos whose closed PRs are listed because wshm does not know
/// which ones were merged (`merged_at` is null for them).
async fn api_changelog(
    State(state): State<Arc<WebState>>,
    Query(filter): Query<RepoFilter>,
) -> impl IntoResponse {
    let mut sections: std::collections::HashMap<String, Vec<serde_json::Value>> =
        std::collections::HashMap::new();
    let mut unknown_merges: Vec<String> = Vec::new();

    // Snapshot the repo map and drop the read guard before the per-repo
    // blocking DB work, so the RwLock is not held across the whole scan
    // (which would block repos.write(): repo add/remove/config reload).
    let __repos_snapshot: Vec<(String, Arc<super::DaemonState>)> = {
        let g = state.multi.repos.read().await;
        g.iter().map(|(s, d)| (s.clone(), Arc::clone(d))).collect()
    };
    for (slug, ds) in __repos_snapshot.iter() {
        if let Some(ref f) = filter.repo {
            if f != slug {
                continue;
            }
        }

        let closed_prs = crate::db::merged::latest_merged(ds.db.as_ref(), CHANGELOG_PRS).map(|l| {
            if !l.known {
                unknown_merges.push(slug.clone());
            }
            l.pulls
                .into_iter()
                .map(|p| {
                    json!({
                        "number": p.pr.number,
                        "title": p.pr.title,
                        "labels": p.pr.labels,
                        "author": p.pr.author,
                        "merged_at": l.known.then_some(&p.date),
                        "date": p.date,
                    })
                })
                .collect::<Vec<_>>()
        });

        if let Ok(prs) = closed_prs {
            for pr in prs {
                let title = pr["title"].as_str().unwrap_or("");
                let labels: Vec<String> = pr["labels"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();

                let section = if title.starts_with("feat") {
                    "Features"
                } else if title.starts_with("fix") {
                    "Bug Fixes"
                } else if title.starts_with("docs") {
                    "Documentation"
                } else if title.starts_with("refactor") {
                    "Refactoring"
                } else if title.starts_with("chore")
                    || title.starts_with("ci")
                    || title.starts_with("build")
                {
                    "Maintenance"
                } else if labels
                    .iter()
                    .any(|l| l.contains("feature") || l.contains("enhancement"))
                {
                    "Features"
                } else if labels
                    .iter()
                    .any(|l| l.contains("bug") || l.contains("fix"))
                {
                    "Bug Fixes"
                } else if labels.iter().any(|l| l.contains("docs")) {
                    "Documentation"
                } else {
                    "Other"
                };

                let mut entry = pr.clone();
                entry["repo"] = json!(slug);
                sections.entry(section.to_string()).or_default().push(entry);
            }
        }
    }

    // Repos were read one after the other.
    for prs in sections.values_mut() {
        prs.sort_by(|a, b| b["date"].as_str().cmp(&a["date"].as_str()));
    }

    let order = [
        "Features",
        "Bug Fixes",
        "Refactoring",
        "Documentation",
        "Maintenance",
        "Other",
    ];
    let result: Vec<serde_json::Value> = order
        .iter()
        .filter_map(|name| {
            sections.get(*name).map(|prs| {
                json!({
                    "name": name,
                    "pull_requests": prs,
                })
            })
        })
        .collect();

    Json(json!({ "sections": result, "unknown_merges": unknown_merges }))
}

/// GET /api/v1/revert/preview -- preview what revert would do.
async fn api_revert_preview(
    State(state): State<Arc<WebState>>,
    Query(filter): Query<RepoFilter>,
) -> impl IntoResponse {
    let mut preview = Vec::new();

    // Snapshot the repo map and drop the read guard before the per-repo
    // blocking DB work, so the RwLock is not held across the whole scan
    // (which would block repos.write(): repo add/remove/config reload).
    let __repos_snapshot: Vec<(String, Arc<super::DaemonState>)> = {
        let g = state.multi.repos.read().await;
        g.iter().map(|(s, d)| (s.clone(), Arc::clone(d))).collect()
    };
    for (slug, ds) in __repos_snapshot.iter() {
        if let Some(ref f) = filter.repo {
            if f != slug {
                continue;
            }
        }

        let mut comments_count = 0usize;
        let mut labels_count = 0usize;

        // Batch-load per-issue applied-label counts once (avoids one
        // get_wshm_applied_labels query per open issue).
        if let Ok(issues) = ds.db.get_open_issues() {
            let label_counts = ds.db.get_applied_label_counts().unwrap_or_default();
            for issue in &issues {
                labels_count += label_counts.get(&issue.number).copied().unwrap_or(0);
            }
        }

        if let Ok(results) = ds.db.recent_activity(1000) {
            comments_count = results.len();
        }

        // Count open PRs that have an analysis row using the batched map
        // instead of a per-PR get_pr_analysis query.
        let analyses = ds.db.get_all_pr_analyses().unwrap_or_default();
        let pr_analyses_count = ds
            .db
            .get_open_pulls()
            .unwrap_or_default()
            .iter()
            .filter(|pr| analyses.contains_key(&pr.number))
            .count();

        preview.push(json!({
            "repo": slug,
            "triage_results": comments_count,
            "pr_analyses": pr_analyses_count,
            "labels_to_remove": labels_count,
        }));
    }

    Json(json!({ "repos": preview }))
}

/// Where a backup of this daemon reads and a restore writes, or the refusal
/// when the data is not in SQLite files.
async fn backup_dirs(state: &WebState) -> Result<Vec<crate::pipelines::backup::DataDir>, Response> {
    let repos = state.multi.repos.read().await;
    if repos.values().any(|ds| ds.db.as_sqlite_db().is_none()) {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({
                "status": "error",
                "message": "The data is in an external database: back it up and restore it with that database's own tools.",
            })),
        )
            .into_response());
    }
    Ok(crate::pipelines::backup::data_dirs(repos.iter().map(
        |(slug, ds)| (slug.as_str(), ds.config.wshm_dir.as_path()),
    )))
}

/// Run a backup or a restore off the async threads, one at a time. It goes
/// on to the end even if the client disconnects.
async fn run_backup_job<T: Send + 'static>(
    job: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, Response> {
    use crate::pipelines::backup::Refused;
    static RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let result = match RUNNING.try_lock() {
        Ok(guard) => tokio::task::spawn_blocking(move || {
            let _guard = guard;
            job()
        })
        .await
        .unwrap_or_else(|e| Err(e.into())),
        Err(_) => Err(Refused::Conflict("Another backup or restore is running.".into()).into()),
    };
    result.map_err(|e| {
        let status = match e.downcast_ref::<Refused>() {
            Some(Refused::NotFound(_)) => StatusCode::NOT_FOUND,
            Some(Refused::Invalid(_)) => StatusCode::UNPROCESSABLE_ENTITY,
            Some(Refused::Conflict(_)) => StatusCode::CONFLICT,
            None => StatusCode::INTERNAL_SERVER_ERROR,
        };
        tracing::warn!("backup/restore failed: {e:#}");
        (
            status,
            Json(json!({"status": "error", "message": format!("{e:#}")})),
        )
            .into_response()
    })
}

/// GET /api/v1/backups -- list backup files.
async fn api_list_backups() -> Response {
    let wshm_dir = std::path::PathBuf::from(".wshm");
    let mut backups = Vec::new();

    let entries = match std::fs::read_dir(&wshm_dir) {
        Ok(entries) => Some(entries),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("Cannot read the backups: {e}")})),
            )
                .into_response()
        }
    };
    if let Some(entries) = entries {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("backup-") && name.ends_with(".tar.gz") {
                if let Ok(meta) = entry.metadata() {
                    let size = meta.len();
                    let modified = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| {
                            chrono::DateTime::from_timestamp(d.as_secs() as i64, 0)
                                .map(|dt| dt.to_rfc3339())
                                .unwrap_or_default()
                        })
                        .unwrap_or_default();
                    backups.push(json!({
                        "name": name,
                        "path": entry.path().to_string_lossy(),
                        "size": size,
                        "created_at": modified,
                    }));
                }
            }
        }
    }

    backups.sort_by(|a, b| {
        let na = a["name"].as_str().unwrap_or("");
        let nb = b["name"].as_str().unwrap_or("");
        nb.cmp(na)
    });

    Json(json!({ "backups": backups })).into_response()
}

/// POST /api/v1/backup -- create a backup. Requires `operator` role.
async fn api_create_backup(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_min_role(&user, crate::auth::Role::Operator) {
            return e;
        }
    }
    let dirs = match backup_dirs(&state).await {
        Ok(dirs) => dirs,
        Err(e) => return e,
    };
    match run_backup_job(move || crate::pipelines::backup::create(&dirs, None, false)).await {
        Ok(made) => Json(json!({
            "status": "ok",
            "message": "Backup created",
            "name": made.path.file_name().map(|n| n.to_string_lossy()),
            "size": made.size,
            "files": made.files,
        }))
        .into_response(),
        Err(e) => e,
    }
}

/// POST /api/v1/sync/incremental?repo=slug -- run incremental GitHub sync
/// for a single repo, or all configured repos when `repo` is omitted.
/// Requires `member` role or higher.
async fn api_sync_incremental(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    Query(filter): Query<RepoFilter>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_min_role(&user, crate::auth::Role::Member) {
            return e;
        }
    }
    run_sync(&state, filter.repo.as_deref(), false).await
}

/// POST /api/v1/sync/full?repo=slug -- run full GitHub sync. Same scoping
/// rule as the incremental variant. Requires `operator` role or higher
/// because a full sync can drain GitHub rate limit.
async fn api_sync_full(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    Query(filter): Query<RepoFilter>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_min_role(&user, crate::auth::Role::Operator) {
            return e;
        }
    }
    run_sync(&state, filter.repo.as_deref(), true).await
}

/// Why a sync failed, as a code the UI turns into a sentence. The error itself
/// stays in the logs: it can hold internal paths.
fn sync_failure_cause(err: &anyhow::Error) -> &'static str {
    let msg = format!("{err:#}").to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| msg.contains(n));
    if crate::retry::is_throttled(err) || has(&["rate limit"]) {
        "rate_limit"
    } else if has(&[
        "rejected the credentials",
        "bad credentials",
        "(401 ",
        "(203,",
    ]) {
        "bad_token"
    } else if has(&["'not found'", "(404 "]) {
        "not_found"
    } else if crate::retry::is_transient(err) || has(&["client error (connect)"]) {
        "unreachable"
    } else {
        "unknown"
    }
}

async fn run_sync(state: &WebState, repo_filter: Option<&str>, full: bool) -> Response {
    let repos_guard = state.multi.repos.read().await;
    let targets: Vec<(String, Arc<super::DaemonState>)> = match repo_filter {
        Some(slug) => repos_guard
            .get(slug)
            .map(|d| vec![(slug.to_string(), Arc::clone(d))])
            .unwrap_or_default(),
        None => repos_guard
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect(),
    };
    drop(repos_guard);

    if targets.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "status": "error",
                "synced": Vec::<String>::new(),
                "errors": [{"repo": repo_filter.unwrap_or("(all)"), "error": "no matching repo configured"}],
            })),
        )
            .into_response();
    }

    // Sync repos concurrently with bounded fan-out so an all-repos sync
    // does not run strictly serially. Keep the concurrency modest to respect
    // GitHub rate limits (mirrors github/sync.rs).
    const SYNC_CONCURRENCY: usize = 4;
    use futures::stream::StreamExt;
    let results: Vec<(String, Result<(), anyhow::Error>)> = futures::stream::iter(targets)
        .map(|(slug, daemon)| async move {
            let result = if full {
                crate::github::sync::full_sync(&*daemon.gh(), daemon.db.as_ref()).await
            } else {
                crate::github::sync::incremental_sync_full(&*daemon.gh(), daemon.db.as_ref()).await
            };
            (slug, result)
        })
        .buffer_unordered(SYNC_CONCURRENCY)
        .collect()
        .await;

    let mut synced = Vec::new();
    let mut errors = Vec::new();
    for (slug, result) in results {
        match result {
            Ok(()) => synced.push(slug),
            Err(e) => {
                // Log the full chain server-side; return a sanitized
                // message in the HTTP body to avoid leaking internal paths.
                tracing::warn!("[{slug}] sync failed: {e:#}");
                errors.push(json!({
                    "repo": slug,
                    "error": "sync failed; see server logs",
                    "cause": sync_failure_cause(&e),
                }));
            }
        }
    }

    Json(json!({
        "status": if errors.is_empty() { "ok" } else { "partial" },
        "synced": synced,
        "errors": errors,
    }))
    .into_response()
}

/// POST /api/v1/restore -- restore from backup. Requires `operator` role.
async fn api_restore_backup(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_min_role(&user, crate::auth::Role::Operator) {
            return e;
        }
    }
    let requested = match body.get("path").and_then(|v| v.as_str()) {
        Some(p) if !p.is_empty() => p.to_string(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "status": "error",
                    "message": "path is required",
                })),
            )
                .into_response()
        }
    };

    // Restore is a privileged operation regardless of RBAC mode: it can
    // overwrite the database, config, and credentials. Constrain the source
    // to the .wshm/ backups directory so a single-password session cannot
    // restore from an arbitrary filesystem path (which, combined with the
    // tarball it points at, would otherwise grant arbitrary file write).
    let backups_dir = std::path::PathBuf::from(".wshm");
    let candidate = std::path::Path::new(&requested);
    // Only accept a bare backup file name (no separators, no parent refs).
    let file_name = candidate.file_name().and_then(|n| n.to_str());
    let is_bare_name = file_name == Some(requested.as_str());
    if !is_bare_name
        || requested.contains("..")
        || candidate.is_absolute()
        || file_name.is_none_or(|n| !n.starts_with("backup-") || !n.ends_with(".tar.gz"))
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "status": "error",
                "message": "path must be a backup file name inside the .wshm/ directory",
            })),
        )
            .into_response();
    }
    let resolved = backups_dir.join(file_name.unwrap());

    let dirs = match backup_dirs(&state).await {
        Ok(dirs) => dirs,
        Err(e) => return e,
    };
    match run_backup_job(move || crate::pipelines::backup::restore_into(&resolved, &dirs)).await {
        Ok(done) => {
            tracing::info!("Restored {requested}: {}", done.files.join(", "));
            Json(json!({
                "status": "ok",
                "message": "Restore complete",
                "files": done.files,
                "skipped": done.skipped,
                // Backup of the replaced state, in the same directory.
                "previous": done.previous.as_deref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy()),
                "restart_needed": done.restart_needed,
            }))
            .into_response()
        }
        Err(e) => e,
    }
}

/// GET /api/v1/license -- license status and feature gates.
///
/// `is_pro` only says this is the Enterprise binary (it drives the
/// Enterprise-only pages); `licensed` says a license unlocks at least one
/// Enterprise feature.
async fn api_license() -> impl IntoResponse {
    let is_pro = crate::pro_hooks::is_pro();

    // Only features that still need a license are listed here. Review,
    // auto-fix, improve, conflicts, reports, search, insights, usage and
    // daemon webhook mode are part of wshm-core (see `oss_features`).
    let pro_features = [
        ("vault", "Secret vaults (HashiCorp Vault, AWS, GCP)"),
        (
            "exports",
            "Exports (S3, GCS, Azure Blob, Elasticsearch, OpenSearch, MongoDB, MySQL)",
        ),
        (
            crate::diagrams::publish::HOSTING_FEATURE,
            "Hosted PR diagram pages",
        ),
    ];

    let features: Vec<serde_json::Value> = pro_features
        .iter()
        .map(|(id, label)| {
            let enabled = is_pro && crate::pro_hooks::has_feature(id);
            json!({ "id": id, "label": label, "enabled": enabled })
        })
        .collect();
    let licensed = features.iter().any(|f| f["enabled"] == true);

    Json(json!({
        "is_pro": is_pro,
        "licensed": licensed,
        "plan": match (is_pro, licensed) {
            (false, _) => "free",
            (true, true) => "enterprise",
            (true, false) => "unlicensed",
        },
        "features": features,
        "oss_features": [
            "triage", "pr_analysis", "merge_queue",
            "web_ui", "daemon_polling", "sqlite",
            "review", "auto-fix", "improve", "conflict-detection", "reports",
            "changelog", "dashboard", "plan", "search", "pr-insights",
            "issue-insights", "usage-dashboard", "daemon-webhook"
        ],
        // Version of the running binary. Pro registers its own
        // CARGO_PKG_VERSION via `pro_hooks::set_pro_version` at startup
        // so the SPA can show "0.31.1-pro" rather than the wshm-core
        // path-dep version.
        "version": crate::pro_hooks::pro_version()
            .unwrap_or(env!("CARGO_PKG_VERSION")),
    }))
}

/// POST /api/v1/license -- activate a license key from the web UI.
/// Requires `admin` role.
async fn api_license_activate(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_admin(&user) {
            return e;
        }
    }
    let key = match body.get("license_key").and_then(|v| v.as_str()) {
        Some(k) if !k.trim().is_empty() => k.trim().to_string(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "license_key is required"})),
            )
                .into_response()
        }
    };

    // Try to activate via the license module
    match activate_license(&key) {
        Ok(plan) => Json(json!({
            "status": "ok",
            "plan": plan,
            "message": "License activated successfully",
        }))
        .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "status": "error",
                "message": e.to_string(),
            })),
        )
            .into_response(),
    }
}

/// Activate a license key: save to credentials, call API, cache JWT.
fn activate_license(key: &str) -> Result<String, String> {
    use sha2::{Digest, Sha256};

    let machine_id = {
        let hostname = hostname::get()
            .map(|h| h.to_string_lossy().to_string())
            .unwrap_or_default();
        let username = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(format!("{hostname}:{username}"));
        format!("{:x}", hasher.finalize())
    };

    let resp = ureq::post("https://api.wshm.dev/api/v1/license/activate")
        .set("Content-Type", "application/json")
        .timeout(std::time::Duration::from_secs(10))
        .send_string(
            &serde_json::json!({
                "license_key": key,
                "machine_id": machine_id,
                "app_version": env!("CARGO_PKG_VERSION"),
            })
            .to_string(),
        )
        .map_err(|e| format!("Cannot reach license server: {e}"))?;

    let body: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("Invalid response: {e}"))?;

    if let Some(token) = body["token"].as_str() {
        let plan = body["license"]["type"]
            .as_str()
            .unwrap_or("pro")
            .to_string();

        // Persist to DB first (authoritative store — survives PVC file
        // truncation that historically wiped license.jwt). Then mirror
        // to the legacy file path for rétrocompat with operators that
        // still read it directly.
        let db_path = dirs::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(".wshm")
            .join("state.db");
        if let Ok(conn) = crate::db::licenses::open_state_db(&db_path) {
            if let Err(e) =
                crate::db::licenses::store(&conn, token, Some(key), Some(&plan), None, None)
            {
                tracing::warn!("Failed to persist license to state.db: {e}");
            }
        }

        let path = dirs::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(".wshm")
            .join("license.jwt");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(e) = std::fs::write(&path, token) {
            tracing::warn!("Failed to mirror license to {}: {e}", path.display());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            {
                // A failure here can leave the license JWT world-readable
                // (default umask). The DB copy is authoritative, but warn so
                // an operator can tighten the on-disk file's permissions.
                tracing::warn!(
                    "Failed to set 0o600 on license file {}: {e}",
                    path.display()
                );
            }
        }

        Ok(plan)
    } else {
        Err(body["error"]
            .as_str()
            .unwrap_or("Activation failed")
            .to_string())
    }
}

/// GET /api/v1/repos -- list configured repos with their feature flags.
async fn api_list_repos(State(state): State<Arc<WebState>>) -> impl IntoResponse {
    let repos = state.multi.repos.read().await;
    let list: Vec<serde_json::Value> = repos
        .iter()
        .map(|(slug, ds)| {
            json!({
                "slug": slug,
                "apply": ds.apply(),
                "wshm_dir": ds.config.wshm_dir.display().to_string(),
                "features": ds.features(),
                "git_provider": ds.gh().provider_name(),
            })
        })
        .collect();
    let dynamic = state.multi.runtime.is_some();
    Json(json!({ "repos": list, "dynamic_add_supported": dynamic }))
}

/// GET /api/v1/repos/{slug}/features -- read the per-repo feature toggles.
/// Includes `apply` (master dry-run/apply toggle) on top of the standard
/// RepoFeatures fields, so the Settings UI can render a single modal.
async fn api_repo_features_get(
    State(state): State<Arc<WebState>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
) -> Response {
    let repos = state.multi.repos.read().await;
    match repos.get(&slug) {
        Some(ds) => {
            let mut resp = json!(ds.features());
            if let Some(obj) = resp.as_object_mut() {
                obj.insert("apply".to_string(), json!(ds.apply()));
            }
            Json(resp).into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("repo '{slug}' not configured")})),
        )
            .into_response(),
    }
}

/// PATCH /api/v1/repos/{slug}/features -- update the per-repo feature
/// toggles. Body is a partial RepoFeatures JSON (any subset of fields).
/// Persists to ~/.wshm/global.toml AND swaps the in-memory state so the
/// change takes effect on the next pipeline iteration.
async fn api_repo_features_patch(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_admin(&user) {
            return e;
        }
    }

    // Multi-pod: hold the registry lock for the whole sync → mutate →
    // persist sequence and merge over the FRESH shared registry, so neither
    // the periodic sync nor this pod's stale copy can revert the edit.
    let _registry = state.multi.lock_registry().await;
    if let Err(e) = state.multi.sync_registry_locked().await {
        tracing::warn!("registry sync before features PATCH failed: {e:#}");
    }

    let repos = state.multi.repos.read().await;
    let ds = match repos.get(&slug) {
        Some(d) => d.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": format!("repo '{slug}' not configured")})),
            )
                .into_response();
        }
    };
    drop(repos);

    // Merge partial update over current snapshot.
    let prev_features = ds.features();
    let prev_apply = ds.apply();
    let mut features = prev_features.clone();
    macro_rules! patch_bool {
        ($field:ident) => {
            if let Some(v) = body.get(stringify!($field)).and_then(|v| v.as_bool()) {
                features.$field = v;
            }
        };
    }
    patch_bool!(collect_issues);
    patch_bool!(collect_prs);
    patch_bool!(triage_issues);
    patch_bool!(analyze_prs);
    patch_bool!(related_history);
    patch_bool!(review_prs);
    patch_bool!(review_post_comments);
    patch_bool!(auto_pr);
    patch_bool!(auto_merge);
    patch_bool!(repro_issues);

    // Filters: full replace if a `filters` object is in the body.
    if let Some(f_body) = body.get("filters") {
        if let Ok(parsed) = serde_json::from_value::<crate::config::RepoFilters>(f_body.clone()) {
            features.filters = parsed;
        }
    }

    // Apply to in-memory state immediately.
    ds.set_features(features.clone());

    // Master apply-mode toggle. Lives on RepoEntry, not RepoFeatures, so
    // it's patched separately. The flag flips dry-run ↔ apply at runtime
    // without daemon restart — pipelines read `state.apply()` per request.
    let apply_change = body.get("apply").and_then(|v| v.as_bool());
    if let Some(new_apply) = apply_change {
        ds.set_apply(new_apply);
    }

    // Persist so the change survives restart: mutate the canonical registry
    // and flush via the persistence hook (Pro → Postgres) or the TOML
    // fallback (OSS). On failure the edit is rolled back and a 5xx returned:
    // reporting success would let the next registry sync silently revert it.
    if let Some(runtime) = state.multi.runtime.as_ref() {
        let mut prev_entry = None;
        {
            let mut canonical = runtime.repos.write().await;
            for entry in canonical.iter_mut() {
                if entry.slug == slug {
                    prev_entry = Some(entry.clone());
                    entry.features = features.clone();
                    if let Some(new_apply) = apply_change {
                        entry.apply = Some(new_apply);
                    }
                }
            }
        }
        if let Err(e) = runtime.persist().await {
            tracing::warn!("Failed to persist repo features: {e:#}");
            if let Some(prev) = prev_entry {
                let mut canonical = runtime.repos.write().await;
                if let Some(entry) = canonical.iter_mut().find(|e| e.slug == slug) {
                    *entry = prev;
                }
            }
            ds.set_features(prev_features);
            ds.set_apply(prev_apply);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("failed to persist repo features: {e:#}")})),
            )
                .into_response();
        }
    }

    let mut resp = json!(features);
    if let Some(obj) = resp.as_object_mut() {
        obj.insert("apply".to_string(), json!(ds.apply()));
    }
    Json(resp).into_response()
}

/// Enrich the stored domains with their live PR/issue volume and sort by it
/// descending, so the biggest subject-groupings (e.g. "codex" → 25) surface
/// first. Each entry gains a `count` field. Counts are computed live from the
/// title corpus, never persisted, so they stay fresh as PRs come and go.
fn domains_with_counts(
    db: &dyn crate::db::backend::DatabaseBackend,
    raw: serde_json::Value,
) -> serde_json::Value {
    let domains: Vec<crate::config::DomainDef> = serde_json::from_value(raw).unwrap_or_default();
    let counts = crate::pipelines::discover_domains::domain_counts(db, &domains);
    let mut arr: Vec<(usize, serde_json::Value)> = domains
        .iter()
        .map(|d| {
            let c = counts.get(&d.name).copied().unwrap_or(0);
            (
                c,
                json!({
                    "name": d.name,
                    "description": d.description,
                    "validated": d.validated,
                    "count": c,
                }),
            )
        })
        .collect();
    arr.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1["name"].as_str().cmp(&b.1["name"].as_str()))
    });
    json!(arr.into_iter().map(|(_, v)| v).collect::<Vec<_>>())
}

/// GET /api/v1/repos/{slug}/domains -- read the review "grand domains" list +
/// optional custom prompt. DB-backed (app_settings) so it survives on stateless
/// pods and is shared across replicas — unlike the ConfigMap-seeded global.toml.
async fn api_repo_domains_get(
    State(state): State<Arc<WebState>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
) -> Response {
    let repos = state.multi.repos.read().await;
    match repos.get(&slug) {
        Some(ds) => {
            let raw: serde_json::Value = ds
                .db
                .get_app_setting(crate::db::settings::REVIEW_DOMAINS_KEY)
                .ok()
                .flatten()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| json!([]));
            let domains = domains_with_counts(ds.db.as_ref(), raw);
            let prompt = ds
                .db
                .get_app_setting(crate::db::settings::REVIEW_PROMPT_KEY)
                .ok()
                .flatten();
            let limit = crate::pipelines::discover_domains::resolve_limit(ds.db.as_ref());
            Json(json!({ "domains": domains, "review_prompt": prompt, "limit": limit }))
                .into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("repo '{slug}' not configured")})),
        )
            .into_response(),
    }
}

/// PATCH /api/v1/repos/{slug}/domains -- set the review domains + prompt. Body:
/// `{ "domains": [{ "name", "description" }], "review_prompt": "..." }` (either
/// field optional). Persists to the DB (app_settings), effective on the next
/// review pass across every pod.
async fn api_repo_domains_patch(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_admin(&user) {
            return e;
        }
    }

    let repos = state.multi.repos.read().await;
    let ds = match repos.get(&slug) {
        Some(d) => d.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": format!("repo '{slug}' not configured")})),
            )
                .into_response();
        }
    };
    drop(repos);

    if let Some(d) = body.get("domains") {
        match serde_json::from_value::<Vec<crate::config::DomainDef>>(d.clone()) {
            Ok(parsed) => {
                let json_str = serde_json::to_string(&parsed).unwrap_or_else(|_| "[]".into());
                if let Err(e) = ds
                    .db
                    .set_app_setting(crate::db::settings::REVIEW_DOMAINS_KEY, &json_str)
                {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": e.to_string()})),
                    )
                        .into_response();
                }
            }
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": format!("invalid domains: {e}")})),
                )
                    .into_response();
            }
        }
    }
    if let Some(p) = body.get("review_prompt") {
        let val = p.as_str().unwrap_or("");
        if let Err(e) = ds
            .db
            .set_app_setting(crate::db::settings::REVIEW_PROMPT_KEY, val)
        {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": e.to_string()})),
            )
                .into_response();
        }
    }
    // "Top N" discovery limit — clamped to the slider range before persisting.
    if let Some(l) = body.get("limit").and_then(|v| v.as_u64()) {
        let clamped = (l as usize).clamp(
            crate::pipelines::discover_domains::MIN_DOMAINS_LIMIT,
            crate::pipelines::discover_domains::MAX_DOMAINS_LIMIT,
        );
        let _ = ds.db.set_app_setting(
            crate::db::settings::REVIEW_DOMAINS_LIMIT_KEY,
            &clamped.to_string(),
        );
    }

    let raw: serde_json::Value = ds
        .db
        .get_app_setting(crate::db::settings::REVIEW_DOMAINS_KEY)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!([]));
    let domains = domains_with_counts(ds.db.as_ref(), raw);
    let prompt = ds
        .db
        .get_app_setting(crate::db::settings::REVIEW_PROMPT_KEY)
        .ok()
        .flatten();
    let limit = crate::pipelines::discover_domains::resolve_limit(ds.db.as_ref());
    Json(json!({ "domains": domains, "review_prompt": prompt, "limit": limit })).into_response()
}

/// GET /api/v1/repos/{slug}/skills -- read the configured AI review skills.
/// DB-backed (app_settings), same rationale as domains: survives stateless
/// pod restarts and is shared across replicas.
async fn api_repo_skills_get(
    State(state): State<Arc<WebState>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
) -> Response {
    let repos = state.multi.repos.read().await;
    match repos.get(&slug) {
        Some(ds) => {
            let skills = crate::config::load_skills(ds.db.as_ref());
            Json(json!({ "skills": skills })).into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("repo '{slug}' not configured")})),
        )
            .into_response(),
    }
}

/// PATCH /api/v1/repos/{slug}/skills -- replace the configured skills list.
/// Body: `{ "skills": [{ "name", "description", "content", "pipelines", "enabled" }] }`.
/// Persists to the DB (app_settings), effective on the next triage/PR review
/// pass across every pod — no restart needed.
async fn api_repo_skills_patch(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_admin(&user) {
            return e;
        }
    }

    let repos = state.multi.repos.read().await;
    let ds = match repos.get(&slug) {
        Some(d) => d.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": format!("repo '{slug}' not configured")})),
            )
                .into_response();
        }
    };
    drop(repos);

    let mut skills = match body.get("skills") {
        Some(s) => match serde_json::from_value::<Vec<crate::config::SkillDef>>(s.clone()) {
            Ok(parsed) => parsed,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": format!("invalid skills: {e}")})),
                )
                    .into_response();
            }
        },
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "skills is required"})),
            )
                .into_response();
        }
    };

    // Tolerant: strip unknown pipeline values (e.g. left in stored data by an
    // older build) instead of rejecting the whole save, which would leave the
    // UI unable to fix them. What was stripped is reported back.
    let warnings: Vec<String> = skills
        .iter_mut()
        .flat_map(crate::config::sanitize_skill_pipelines)
        .collect();
    for w in &warnings {
        tracing::warn!("skills PATCH: {w}");
    }

    let json_str = serde_json::to_string(&skills).unwrap_or_else(|_| "[]".into());
    if let Err(e) = ds
        .db
        .set_app_setting(crate::db::settings::SKILLS_KEY, &json_str)
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response();
    }

    Json(json!({ "skills": skills, "warnings": warnings })).into_response()
}

/// Body of the diagrams settings endpoints: the effective config, the raw
/// per-repo override (null when none) and the TOML value it applies to.
fn diagrams_settings_json(ds: &crate::daemon::DaemonState) -> serde_json::Value {
    let over: Option<serde_json::Value> = ds
        .db
        .get_app_setting(crate::db::settings::REVIEW_DIAGRAMS_KEY)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|v: &serde_json::Value| v.is_object());
    let rows = ds.db.list_pr_diagrams().unwrap_or_default();
    json!({
        "stats": crate::diagrams::stats(&rows),
        "effective": crate::config::load_review_diagrams(&ds.config, ds.db.as_ref()),
        "override": over,
        "toml": ds.config.pr.review_diagrams,
        "hosting_available": crate::pro_hooks::has_feature(crate::diagrams::publish::HOSTING_FEATURE),
        "storage_available": crate::pro_hooks::has_feature(crate::diagrams::publish::STORAGE_FEATURE),
    })
}

/// GET /api/v1/repos/{slug}/diagrams -- the repo's `[pr.review_diagrams]`
/// (DB override > TOML > defaults).
async fn api_repo_diagrams_get(
    State(state): State<Arc<WebState>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
) -> Response {
    let repos = state.multi.repos.read().await;
    match repos.get(&slug) {
        Some(ds) => Json(diagrams_settings_json(ds)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("repo '{slug}' not configured")})),
        )
            .into_response(),
    }
}

/// PUT /api/v1/repos/{slug}/diagrams -- set the per-repo override. Body: a
/// (possibly partial) `[pr.review_diagrams]` object, or `null` to drop the
/// override and fall back to the TOML. Stored in the DB (app_settings), so
/// every pod picks it up on its next PR pass.
async fn api_repo_diagrams_put(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_admin(&user) {
            return e;
        }
    }
    let repos = state.multi.repos.read().await;
    let ds = match repos.get(&slug) {
        Some(d) => d.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": format!("repo '{slug}' not configured")})),
            )
                .into_response();
        }
    };
    drop(repos);

    let bad =
        |msg: String| (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    let stored = if body.is_null() {
        String::new()
    } else {
        if let Err(e) =
            crate::config::validate_review_diagrams_override(&ds.config.pr.review_diagrams, &body)
        {
            return bad(e);
        }
        body.to_string()
    };
    if let Err(e) = ds
        .db
        .set_app_setting(crate::db::settings::REVIEW_DIAGRAMS_KEY, &stored)
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response();
    }
    Json(diagrams_settings_json(&ds)).into_response()
}

/// Body of the injection settings endpoints (#235): the effective policy,
/// the raw per-repo override (null when none), the TOML value, and the
/// items currently flagged as possible prompt injection. `with_findings`:
/// include the matched excerpts (operator role and above). Excerpts are
/// plain text taken from untrusted content: a client must escape them
/// before rendering, never insert them as HTML.
fn injection_settings_json(
    ds: &crate::daemon::DaemonState,
    with_findings: bool,
) -> serde_json::Value {
    let mut flags = ds.db.list_injection_flags().unwrap_or_default();
    if !with_findings {
        for f in &mut flags {
            f.findings.clear();
        }
    }
    let over: Option<serde_json::Value> = ds
        .db
        .get_app_setting(crate::ai::guard::SETTINGS_KEY)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|v: &serde_json::Value| v.is_object());
    json!({
        "effective": crate::ai::guard::load(&ds.config, ds.db.as_ref()),
        "override": over,
        "toml": ds.config.ai.injection,
        "flags": flags,
        "findings_included": with_findings,
    })
}

/// GET /api/v1/repos/{slug}/injection -- the repo's `[ai.injection]`
/// (DB override > TOML > defaults) and its flagged items. The matched
/// excerpts are only returned to operators and admins.
async fn api_repo_injection_get(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
) -> Response {
    let with_findings = state.users.is_none()
        || user
            .0
            .as_ref()
            .is_some_and(|u| u.role.has_at_least(crate::auth::Role::Operator));
    let repos = state.multi.repos.read().await;
    match repos.get(&slug) {
        Some(ds) => Json(injection_settings_json(ds, with_findings)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("repo '{slug}' not configured")})),
        )
            .into_response(),
    }
}

/// PUT /api/v1/repos/{slug}/injection -- set the per-repo override. Body: a
/// (possibly partial) `[ai.injection]` object, or `null` to drop it. Stored
/// in the DB (app_settings), so every pod applies it on its next pass.
async fn api_repo_injection_put(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_admin(&user) {
            return e;
        }
    }
    let repos = state.multi.repos.read().await;
    let ds = match repos.get(&slug) {
        Some(d) => d.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": format!("repo '{slug}' not configured")})),
            )
                .into_response();
        }
    };
    drop(repos);

    let stored = if body.is_null() {
        String::new()
    } else {
        if let Err(e) = crate::ai::guard::apply_override(&ds.config, &ds.config.ai.injection, &body)
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("{e:#}") })),
            )
                .into_response();
        }
        body.to_string()
    };
    if let Err(e) = ds
        .db
        .set_app_setting(crate::ai::guard::SETTINGS_KEY, &stored)
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response();
    }
    Json(injection_settings_json(&ds, true)).into_response()
}

/// Body of the pipeline settings endpoints: the effective config, the raw
/// per-repo override (null when none), the TOML value, what is wrong with
/// them (`toml_error`: invalid TOML, the repo runs `standard`;
/// `override_error(s)`: dropped parts of the override; `template_errors`:
/// unknown step kinds; `warnings`), the built-in templates and the step
/// catalog.
fn pipelines_settings_json(ds: &crate::daemon::DaemonState) -> serde_json::Value {
    use crate::pipelines::engine::{steps::StepRegistry, template};
    let registry = StepRegistry::global();
    let loaded = template::load_full(&ds.config, ds.db.as_ref());
    // Templates whose step kinds are unknown run `standard` instead.
    let invalid: Vec<String> = loaded
        .config
        .pipelines
        .iter()
        .filter_map(|t| template::validate_template_steps(t, &registry).err())
        .collect();
    json!({
        "effective": loaded.config,
        "override": template::read_override(ds.db.as_ref()).filter(|v| v.is_object()),
        "toml": template::from_config(&ds.config),
        "toml_error": loaded.toml_error,
        "override_error": if loaded.override_errors.is_empty() {
            serde_json::Value::Null
        } else {
            json!(loaded.override_errors.join("; "))
        },
        "override_errors": loaded.override_errors,
        "template_errors": invalid,
        "warnings": template::warnings(&loaded.config, &registry),
        "builtin": template::builtins(),
        "default_template": template::default_template(&loaded.config),
        "step_kinds": registry.kinds(),
    })
}

/// GET /api/v1/repos/{slug}/pipelines -- the repo's pipeline config
/// (`[[pipelines]]`, `[[pipeline_routes]]`, `[pipeline_runs]`; DB override >
/// TOML > built-in `standard`).
async fn api_repo_pipelines_get(
    State(state): State<Arc<WebState>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
) -> Response {
    let repos = state.multi.repos.read().await;
    match repos.get(&slug) {
        Some(ds) => Json(pipelines_settings_json(ds)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("repo '{slug}' not configured")})),
        )
            .into_response(),
    }
}

/// PUT /api/v1/repos/{slug}/pipelines -- set the per-repo override (admin).
/// Body: an object with any of `pipelines`, `pipeline_routes`,
/// `pipeline_runs` (each replaces the TOML value), or `null` to drop the
/// override. Validated against the step catalog, then stored in the DB
/// (app_settings) so every pod uses it from its next run.
async fn api_repo_pipelines_put(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    use crate::pipelines::engine::{steps::StepRegistry, template};
    if state.users.is_some() {
        if let Err(e) = require_admin(&user) {
            return e;
        }
    }
    let ds = match state.multi.repos.read().await.get(&slug) {
        Some(d) => d.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": format!("repo '{slug}' not configured")})),
            )
                .into_response();
        }
    };
    let stored = if body.is_null() {
        String::new()
    } else {
        if let Err(e) = template::validate_override(
            &template::from_config(&ds.config),
            &body,
            &StepRegistry::global(),
        ) {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response();
        }
        body.to_string()
    };
    if let Err(e) = ds
        .db
        .set_app_setting(crate::db::settings::PIPELINES_KEY, &stored)
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response();
    }
    Json(pipelines_settings_json(&ds)).into_response()
}

#[derive(Debug, Deserialize)]
struct RunsQuery {
    /// Issue or PR number.
    item: Option<u64>,
    /// `issue` or `pr` (numbers may collide on GitLab / Azure DevOps).
    kind: Option<String>,
    limit: Option<usize>,
}

/// GET /api/v1/repos/{slug}/runs?item=N[&kind=issue|pr][&limit=L] -- the
/// pipeline runs of the repo (newest first, each with its steps), optionally
/// for one issue/PR.
async fn api_repo_runs(
    State(state): State<Arc<WebState>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
    Query(q): Query<RunsQuery>,
) -> Response {
    let ds = match state.multi.repos.read().await.get(&slug) {
        Some(d) => d.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": format!("repo '{slug}' not configured")})),
            )
                .into_response();
        }
    };
    let kind = match q.kind.as_deref().filter(|k| !k.is_empty()) {
        None => None,
        Some(k) => match crate::pipelines::engine::ItemKind::parse(k) {
            Some(k) => Some(k.as_str().to_string()),
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "kind must be 'issue' or 'pr'"})),
                )
                    .into_response();
            }
        },
    };
    let filter = crate::db::runs::PipelineRunFilter {
        item_kind: kind,
        item_number: q.item,
    };
    let limit = q.limit.unwrap_or(50).clamp(1, crate::db::runs::MAX_LIST);
    match ds.db.list_pipeline_runs(&filter, limit) {
        Ok(runs) => Json(json!({ "runs": runs })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// POST /api/v1/repos/{slug}/domains/discover -- infer the repo's grand domains
/// from the frequency of subjects across ALL its PR & issue titles and merge
/// the top ones into the DB set as PROPOSED. Deterministic and instant (no AI),
/// so it never times out behind the auth proxy. Returns the full merged list.
async fn api_repo_domains_discover(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_admin(&user) {
            return e;
        }
    }

    let repos = state.multi.repos.read().await;
    let ds = match repos.get(&slug) {
        Some(d) => d.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": format!("repo '{slug}' not configured")})),
            )
                .into_response();
        }
    };
    drop(repos);

    // Optional `?limit=N` slider value — persist it (clamped) so this and future
    // discovers use it.
    if let Some(n) = params.get("limit").and_then(|s| s.parse::<usize>().ok()) {
        let clamped = n.clamp(
            crate::pipelines::discover_domains::MIN_DOMAINS_LIMIT,
            crate::pipelines::discover_domains::MAX_DOMAINS_LIMIT,
        );
        let _ = ds.db.set_app_setting(
            crate::db::settings::REVIEW_DOMAINS_LIMIT_KEY,
            &clamped.to_string(),
        );
    }

    match crate::pipelines::discover_domains::discover(&ds.config, ds.db.as_ref()).await {
        Ok(domains) => {
            let enriched = domains_with_counts(
                ds.db.as_ref(),
                serde_json::to_value(&domains).unwrap_or_else(|_| json!([])),
            );
            let limit = crate::pipelines::discover_domains::resolve_limit(ds.db.as_ref());
            Json(json!({ "domains": enriched, "limit": limit })).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("discovery failed: {e}")})),
        )
            .into_response(),
    }
}

/// GET /api/v1/pr-groups -- the PR subject hierarchy for the network graph:
/// grand groupes (top subjects across PRs) → sous-groupes (frequent secondary
/// terms) → the PRs each groups. Follows the list-endpoint convention: `?repo=`
/// scopes to one repo, and when absent it aggregates PRs across ALL configured
/// repos (so the graph works with no repo selected). `?groups=N` overrides the
/// number of grand groupes (defaults to the Top-N discovery limit), `?subs=M`
/// the subgroups per group (default 6). Deterministic and instant.
async fn api_pr_groups_get(
    State(state): State<Arc<WebState>>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let repo_filter = params.get("repo").filter(|s| !s.is_empty());

    // Snapshot the matching repos, then gather (number, title) for their PRs and
    // the owner/name tokens to exclude. One-repo when `?repo=` is set, else all.
    let snapshot: Vec<(String, Arc<super::DaemonState>)> = {
        let g = state.multi.repos.read().await;
        g.iter()
            .filter(|(slug, _)| repo_filter.map(|r| r == *slug).unwrap_or(true))
            .map(|(s, d)| (s.clone(), Arc::clone(d)))
            .collect()
    };

    let mut prs: Vec<(u64, String, String)> = Vec::new();
    let mut name_stop: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut default_limit: Option<usize> = None;
    for (slug, ds) in &snapshot {
        for part in slug.to_lowercase().split('/') {
            if part.len() >= 2 {
                name_stop.insert(part.to_string());
                name_stop.insert(crate::pipelines::discover_domains::singular(part));
            }
        }
        if default_limit.is_none() {
            default_limit = Some(crate::pipelines::discover_domains::resolve_limit(
                ds.db.as_ref(),
            ));
        }
        for p in ds.db.get_open_pulls().unwrap_or_default() {
            prs.push((p.number, p.title, slug.clone()));
        }
        for p in ds.db.get_closed_pulls(100_000).unwrap_or_default() {
            prs.push((p.number, p.title, slug.clone()));
        }
    }

    let group_limit = params
        .get("groups")
        .and_then(|s| s.parse::<usize>().ok())
        .map(|n| {
            n.clamp(
                crate::pipelines::discover_domains::MIN_DOMAINS_LIMIT,
                crate::pipelines::discover_domains::MAX_DOMAINS_LIMIT,
            )
        })
        .or(default_limit)
        .unwrap_or(crate::pipelines::discover_domains::DEFAULT_DOMAINS_LIMIT);
    let sub_limit = params
        .get("subs")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(6)
        .clamp(1, 12);

    let mut groups =
        crate::pipelines::pr_groups::build_from(&prs, &name_stop, group_limit, sub_limit);
    crate::pipelines::pr_groups::fill_urls(&mut groups, |repo, n| {
        let ds = snapshot.iter().find(|(s, _)| s == repo)?;
        crate::git_provider::web_url_for_pr(&ds.1.config, n)
    });
    Json(json!({ "groups": groups, "groups_limit": group_limit, "subs_limit": sub_limit }))
        .into_response()
}

/// GET /api/v1/issue-groups -- same subject hierarchy as pr-groups, but over
/// ISSUE titles (open issues; closed issues are not retained in the DB). Same
/// `?repo=`/`?groups=`/`?subs=` semantics. Reuses `pr_groups::build_from`.
async fn api_issue_groups_get(
    State(state): State<Arc<WebState>>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let repo_filter = params.get("repo").filter(|s| !s.is_empty());

    let snapshot: Vec<(String, Arc<super::DaemonState>)> = {
        let g = state.multi.repos.read().await;
        g.iter()
            .filter(|(slug, _)| repo_filter.map(|r| r == *slug).unwrap_or(true))
            .map(|(s, d)| (s.clone(), Arc::clone(d)))
            .collect()
    };

    let mut issues: Vec<(u64, String, String)> = Vec::new();
    let mut name_stop: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut default_limit: Option<usize> = None;
    for (slug, ds) in &snapshot {
        for part in slug.to_lowercase().split('/') {
            if part.len() >= 2 {
                name_stop.insert(part.to_string());
                name_stop.insert(crate::pipelines::discover_domains::singular(part));
            }
        }
        if default_limit.is_none() {
            default_limit = Some(crate::pipelines::discover_domains::resolve_limit(
                ds.db.as_ref(),
            ));
        }
        for i in ds.db.get_open_issues().unwrap_or_default() {
            issues.push((i.number, i.title, slug.clone()));
        }
    }

    let group_limit = params
        .get("groups")
        .and_then(|s| s.parse::<usize>().ok())
        .map(|n| {
            n.clamp(
                crate::pipelines::discover_domains::MIN_DOMAINS_LIMIT,
                crate::pipelines::discover_domains::MAX_DOMAINS_LIMIT,
            )
        })
        .or(default_limit)
        .unwrap_or(crate::pipelines::discover_domains::DEFAULT_DOMAINS_LIMIT);
    let sub_limit = params
        .get("subs")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(6)
        .clamp(1, 12);

    let mut groups =
        crate::pipelines::pr_groups::build_from(&issues, &name_stop, group_limit, sub_limit);
    crate::pipelines::pr_groups::fill_urls(&mut groups, |repo, n| {
        let ds = snapshot.iter().find(|(s, _)| s == repo)?;
        crate::git_provider::web_url_for_issue(&ds.1.config, n)
    });
    Json(json!({ "groups": groups, "groups_limit": group_limit, "subs_limit": sub_limit }))
        .into_response()
}

/// GET /api/v1/config/retry -- read the live HTTP retry policy.
async fn api_retry_get() -> Response {
    Json(crate::retry::global()).into_response()
}

/// PATCH /api/v1/config/retry -- update the HTTP retry policy. Body is a
/// partial RetryConfig JSON (any subset of fields). Applies live without a
/// daemon restart and persists to ~/.wshm/global.toml.
async fn api_retry_patch(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_admin(&user) {
            return e;
        }
    }

    // Merge the partial body over the current live policy.
    let mut cfg = crate::retry::global();
    if let Some(v) = body.get("enabled").and_then(|v| v.as_bool()) {
        cfg.enabled = v;
    }
    if let Some(v) = body.get("max_attempts").and_then(|v| v.as_u64()) {
        cfg.max_attempts = v as u32;
    }
    if let Some(v) = body.get("initial_backoff_ms").and_then(|v| v.as_u64()) {
        cfg.initial_backoff_ms = v;
    }
    if let Some(v) = body.get("max_backoff_ms").and_then(|v| v.as_u64()) {
        cfg.max_backoff_ms = v;
    }
    if let Some(v) = body
        .get("max_rate_limit_wait_secs")
        .and_then(|v| v.as_u64())
    {
        cfg.max_rate_limit_wait_secs = v;
    }
    // sanitized() clamps to safe ranges so a bad entry can't wedge retries.
    let cfg = cfg.sanitized();

    // Apply live, then persist so the policy survives a restart.
    crate::retry::set_global(cfg.clone());
    let global_path = crate::config::GlobalConfig::default_path();
    if global_path.exists() {
        if let Ok(mut global) = crate::config::GlobalConfig::load(&global_path) {
            global.retry = cfg.clone();
            if let Err(e) = global.save(&global_path) {
                tracing::warn!("Failed to persist retry config to global.toml: {e}");
            }
        }
    }

    Json(cfg).into_response()
}

/// POST /api/v1/repos -- add a repo at runtime (multi-repo mode only).
/// Body: {"slug": "owner/repo", "path": "/optional/abs/path"}
/// Requires `admin` role.
async fn api_add_repo(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_admin(&user) {
            return e;
        }
    }
    let slug = match body.get("slug").and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "slug is required (format: owner/repo)"})),
            )
                .into_response();
        }
    };

    // Path: explicit if provided, else add_repo derives it from the runtime
    // config dir so per-repo state lives on the same volume as global.toml.
    // A caller-supplied path is a directory-creation + SQLite-write primitive
    // (add_repo does create_dir_all + opens a DB there and loads any existing
    // config.toml), so reject absolute paths and any parent-dir traversal —
    // mirroring the hardening in api_restore_backup. add_repo then anchors the
    // value under the global config dir's repos/ subtree.
    let path_str = body
        .get("path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(p) = path_str {
        let candidate = std::path::Path::new(p);
        if candidate.is_absolute() || candidate.components().any(|c| c.as_os_str() == "..") {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "path must be a relative name without '..' (it is anchored under the config repos/ directory)"
                })),
            )
                .into_response();
        }
    }
    let path = path_str.map(std::path::PathBuf::from);

    // Forge of the repo (default github) and self-managed base URL.
    let field = |k: &str| {
        body.get(k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    let git_provider = field("git_provider");
    if let Some(p) = git_provider.as_deref() {
        if !matches!(
            p,
            "github" | "gitlab" | "gitea" | "forgejo" | "azure-devops" | "azure"
        ) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "git_provider must be one of github, gitlab, gitea, forgejo, azure-devops"})),
            )
                .into_response();
        }
    }
    // The forge token is sent to this URL: https only (http needs the
    // explicit env opt-in), and a host other than the SaaS one only gets a
    // token stored for it (see git_provider::forge_token).
    let git_url = field("git_url");
    if let Some(u) = git_url.as_deref() {
        if let Err(why) = validate_git_url(u) {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": why }))).into_response();
        }
    }

    match state
        .multi
        .add_repo_on_forge(&slug, path, git_provider, git_url)
        .await
    {
        Ok(state) => (
            StatusCode::CREATED,
            Json(json!({
                "status": "ok",
                "slug": slug,
                "path": state.config.wshm_dir
                    .parent()
                    .unwrap_or(&state.config.wshm_dir)
                    .display()
                    .to_string(),
                "message": "Repo added — scheduler/poller spawned",
            })),
        )
            .into_response(),
        Err(e) => {
            let msg = format!("{e}");
            let code = if msg.contains("already") {
                StatusCode::CONFLICT
            } else if msg.contains("not available") {
                StatusCode::METHOD_NOT_ALLOWED
            } else {
                StatusCode::BAD_REQUEST
            };
            (code, Json(json!({"status": "error", "message": msg}))).into_response()
        }
    }
}

/// A runtime-added repo's `git_url`: an https URL with a host and no
/// credentials, path or query; `http://` only with the env opt-in.
fn validate_git_url(u: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(u).map_err(|_| "git_url must be an https URL".to_string())?;
    match parsed.scheme() {
        "https" => {}
        "http" if crate::git_provider::http_forge_allowed() => {}
        "http" => {
            return Err(format!(
                "git_url must use https (plain http needs {}=1 on the daemon)",
                crate::git_provider::ALLOW_HTTP_ENV
            ))
        }
        _ => return Err("git_url must be an https URL".into()),
    }
    if crate::git_provider::plain_base_url(u).is_none()
        || parsed.host_str().is_none_or(str::is_empty)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("git_url must be a plain base URL (https://host[:port][/path])".into());
    }
    Ok(())
}

/// DELETE /api/v1/repos/{slug} -- remove a repo at runtime (multi-repo mode
/// only). Stops its scheduler/poller and persists the removal so it survives a
/// restart. Requires `admin` role.
async fn api_remove_repo(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_admin(&user) {
            return e;
        }
    }

    match state.multi.remove_repo(&slug).await {
        Ok(()) => Json(json!({
            "status": "ok",
            "slug": slug,
            "message": "Repo removed — scheduler/poller stopped",
        }))
        .into_response(),
        Err(e) => {
            let msg = format!("{e}");
            let code = if msg.contains("not registered") {
                StatusCode::NOT_FOUND
            } else if msg.contains("not available") {
                StatusCode::METHOD_NOT_ALLOWED
            } else {
                StatusCode::BAD_REQUEST
            };
            (code, Json(json!({"status": "error", "message": msg}))).into_response()
        }
    }
}

/// A row of a list that mixes several repos.
#[derive(Serialize)]
struct InRepo<T> {
    repo: String,
    #[serde(flatten)]
    item: T,
}

/// Rows sent per list of the summary. The totals say how many there are.
const SUMMARY_ROWS: usize = 10;

/// GET /api/v1/summary -- what needs attention, over every repo (or one).
///
/// `high_priority_issues` and `high_risk_prs` come most urgent first, with
/// their totals; `top_issues` and `top_prs` are what comes next.
async fn api_summary(
    State(state): State<Arc<WebState>>,
    Query(filter): Query<RepoFilter>,
) -> impl IntoResponse {
    let repos: Vec<(String, Arc<super::DaemonState>)> = {
        let g = state.multi.repos.read().await;
        g.iter()
            .filter(|(slug, _)| filter.repo.as_ref().is_none_or(|f| f == *slug))
            .map(|(s, d)| (s.clone(), Arc::clone(d)))
            .collect()
    };

    let mut issues = Vec::new();
    let mut prs = Vec::new();
    let mut untriaged = 0;
    let mut unanalyzed = 0;
    let mut conflicts = 0;
    let mut syncs = Vec::new();
    for (slug, ds) in &repos {
        let counts = ds.db.status_counts(None).unwrap_or_default();
        untriaged += counts.untriaged;
        unanalyzed += counts.unanalyzed;
        conflicts += counts.conflicts;
        let sync = ds.db.get_sync_entry("issues").ok().flatten();
        syncs.push(sync.map(|e| e.last_synced_at));
        let (i, p) = match crate::pipelines::status::open_items(ds.db.as_ref()) {
            Ok(items) => items,
            Err(e) => {
                tracing::warn!("summary: cannot read {slug}: {e:#}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };
        let repo = || slug.clone();
        issues.extend(i.into_iter().map(|item| InRepo { repo: repo(), item }));
        prs.extend(p.into_iter().map(|item| InRepo { repo: repo(), item }));
    }
    issues.sort_by_key(|i| i.item.urgency());
    prs.sort_by_key(|p| p.item.urgency());

    let (open_issues, open_prs) = (issues.len(), prs.len());
    let (mut urgent_issues, mut next_issues): (Vec<_>, Vec<_>) =
        issues.into_iter().partition(|i| i.item.is_urgent());
    let (mut urgent_prs, mut next_prs): (Vec<_>, Vec<_>) =
        prs.into_iter().partition(|p| p.item.is_urgent());
    let (urgent_issues_total, urgent_prs_total) = (urgent_issues.len(), urgent_prs.len());
    urgent_issues.truncate(SUMMARY_ROWS);
    next_issues.truncate(SUMMARY_ROWS);
    urgent_prs.truncate(SUMMARY_ROWS);
    next_prs.truncate(SUMMARY_ROWS);

    Json(json!({
        "repos": repos.iter().map(|(slug, _)| slug).collect::<Vec<_>>(),
        // The repo synced longest ago; null when one never was.
        "last_sync": syncs.into_iter().min().flatten(),
        "open_issues": open_issues,
        "untriaged_issues": untriaged,
        "high_priority_total": urgent_issues_total,
        "high_priority_issues": urgent_issues,
        "top_issues": next_issues,
        "open_prs": open_prs,
        "unanalyzed_prs": unanalyzed,
        "high_risk_total": urgent_prs_total,
        "high_risk_prs": urgent_prs,
        "top_prs": next_prs,
        "conflicts": conflicts,
    }))
    .into_response()
}

/// GET /api/v1/auth/status -- which credentials are detected.
///
/// Checks (in order): encrypted secret store (global scope), legacy
/// `.wshm/credentials` file, env vars. Returns `github=false` when none
/// is set so the UI can render an "Anonymous mode" banner.
async fn api_auth_status(State(state): State<Arc<WebState>>) -> impl IntoResponse {
    let creds = crate::login::load_credentials();

    // Use the async get() (yields at the await point) rather than the
    // blocking variant, so this handler never holds a std Mutex across a
    // synchronous sqlite query on the tokio worker.
    let store = state.secrets.as_ref();
    let secrets_has = |key: &'static str| async move {
        if let Some(store) = store {
            if let Ok(Some(v)) = store.get(crate::secrets::Scope::Global, None, key).await {
                return !v.is_empty();
            }
        }
        false
    };

    let github_app = secrets_has("github_app_id").await
        && secrets_has("github_app_installation_id").await
        && secrets_has("github_app_private_key").await
        || (std::env::var("WSHM_GITHUB_APP_ID").is_ok()
            && std::env::var("WSHM_GITHUB_APP_INSTALLATION_ID").is_ok()
            && std::env::var("WSHM_GITHUB_APP_PRIVATE_KEY").is_ok());

    let github = github_app
        || secrets_has("github_token").await
        || creds.contains_key("GITHUB_TOKEN")
        || std::env::var("GITHUB_TOKEN").is_ok()
        || std::env::var("WSHM_TOKEN").is_ok();

    let anthropic_kind = if secrets_has("anthropic_oauth_token").await
        || creds.contains_key("ANTHROPIC_OAUTH_TOKEN")
        || std::env::var("ANTHROPIC_OAUTH_TOKEN").is_ok()
        || std::env::var("CLAUDE_CODE_OAUTH_TOKEN").is_ok()
    {
        Some("oauth")
    } else if secrets_has("anthropic_api_key").await
        || creds.contains_key("ANTHROPIC_API_KEY")
        || std::env::var("ANTHROPIC_API_KEY").is_ok()
    {
        Some("api_key")
    } else {
        None
    };

    let github_kind = if github_app {
        Some("app")
    } else if github {
        Some("token")
    } else {
        None
    };

    // Forges of tracked repos running without a token (anonymous,
    // read-only): drives the UI banner, which is not only about GitHub.
    let mut forge_tokens_missing: Vec<String> = Vec::new();
    for ds in state.multi.repos.read().await.values() {
        let gh = ds.gh();
        let name = gh.provider_name().to_string();
        if !gh.is_authenticated() && !forge_tokens_missing.contains(&name) {
            forge_tokens_missing.push(name);
        }
    }
    forge_tokens_missing.sort();

    Json(json!({
        "github": github,
        "github_kind": github_kind,
        "anthropic": anthropic_kind,
        "forge_tokens_missing": forge_tokens_missing,
    }))
}

/// POST /api/v1/auth/github -- save the GitHub token. Prefers the
/// encrypted secret store (AES-256-GCM, master key from Vault on Pro
/// K8s); falls back to the plaintext credentials file when no store is
/// configured (OSS standalone). Hot-reloads every running GhClient.
async fn api_auth_github(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let admin = if state.users.is_some() {
        match require_admin(&user) {
            Ok(u) => Some(u),
            Err(e) => return e,
        }
    } else {
        None
    };

    let token = match body.get("token").and_then(|v| v.as_str()) {
        Some(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "token is required"})),
            )
                .into_response();
        }
    };

    // Storage strategy: secret store first (encrypted), file fallback.
    let backend_label = if let Some(store) = state.secrets.as_ref() {
        if let Err(e) = store
            .put(
                crate::secrets::Scope::Global,
                None,
                "github_token",
                &token,
                admin.as_ref().map(|u| u.id),
            )
            .await
        {
            tracing::warn!("Failed to persist GitHub token to secret store: {e:#}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "status": "error",
                    "message": "failed to persist GitHub token; see server logs",
                })),
            )
                .into_response();
        }
        // Once persisted in the encrypted store, scrub any legacy
        // plaintext copy so we don't keep two sources of truth.
        let mut creds = crate::login::load_credentials();
        if creds.remove("GITHUB_TOKEN").is_some() {
            if let Err(e) = crate::login::save_credentials(&creds) {
                // The token now lives in the encrypted store but the
                // legacy plaintext copy could NOT be scrubbed — surface it
                // so the operator knows the secret still exists on disk.
                tracing::warn!(
                    "Failed to scrub legacy plaintext GITHUB_TOKEN after encrypting: {e:#}"
                );
            }
        }
        "encrypted store"
    } else {
        // Fallback: legacy plaintext credentials file.
        let mut creds = crate::login::load_credentials();
        creds.insert("GITHUB_TOKEN".to_string(), token.clone());
        if let Err(e) = crate::login::save_credentials(&creds) {
            tracing::warn!("Failed to persist GitHub token to credentials file: {e:#}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "status": "error",
                    "message": "failed to persist GitHub token; see server logs",
                })),
            )
                .into_response();
        }
        "credentials file (plaintext)"
    };

    // Process env so subsequent Client::new() finds the token via the
    // env-var fallback if the secret store isn't queried.
    std::env::set_var("GITHUB_TOKEN", &token);

    // Hot-reload every running per-repo daemon's GhClient.
    reload_github_clients(&state, crate::secrets::Scope::Global, None).await;

    Json(json!({
        "status": "ok",
        "message": format!("GitHub token saved to {backend_label} and applied (no restart needed)"),
        "backend": backend_label,
    }))
    .into_response()
}

/// DELETE /api/v1/auth/github -- remove the configured GitHub token from
/// every storage backend (encrypted store + credentials file + process
/// env) and reload the GhClients so they revert to anonymous mode.
async fn api_auth_github_delete(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_admin(&user) {
            return e;
        }
    }

    // Remove from encrypted store.
    let mut removed_any = false;
    if let Some(store) = state.secrets.as_ref() {
        if let Ok(list) = store.list().await {
            for s in list {
                if s.scope == "global" && s.slug.is_none() && s.key == "github_token" {
                    match store.delete(s.id, None).await {
                        Ok(true) => removed_any = true,
                        Ok(false) => {}
                        Err(e) => tracing::warn!(
                            "Failed to delete github_token from encrypted store: {e:#}"
                        ),
                    }
                }
            }
        }
    }

    // Remove from plaintext file.
    let mut creds = crate::login::load_credentials();
    if creds.remove("GITHUB_TOKEN").is_some() {
        match crate::login::save_credentials(&creds) {
            Ok(()) => removed_any = true,
            Err(e) => tracing::warn!(
                "Failed to scrub GITHUB_TOKEN from plaintext credentials file: {e:#}"
            ),
        }
    }

    // Clear from process env.
    std::env::remove_var("GITHUB_TOKEN");

    // Reload GhClients so they go back to anonymous mode.
    reload_github_clients(&state, crate::secrets::Scope::Global, None).await;

    Json(json!({
        "status": "ok",
        "removed": removed_any,
        "message": "GitHub token cleared (anonymous mode active)",
    }))
    .into_response()
}

/// POST /api/v1/auth/anthropic -- store Anthropic OAuth token or API key.
/// Body: {"token": "...", "kind": "oauth"|"api_key"}
/// Same encrypted-store-first / file-fallback strategy as api_auth_github.
async fn api_auth_anthropic(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let admin = if state.users.is_some() {
        match require_admin(&user) {
            Ok(u) => Some(u),
            Err(e) => return e,
        }
    } else {
        None
    };

    let token = match body.get("token").and_then(|v| v.as_str()) {
        Some(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "token is required"})),
            )
                .into_response();
        }
    };
    let kind = body.get("kind").and_then(|v| v.as_str()).unwrap_or("oauth");

    let (env_key, secret_key, other_env, other_secret) = match kind {
        "oauth" => (
            "ANTHROPIC_OAUTH_TOKEN",
            "anthropic_oauth_token",
            "ANTHROPIC_API_KEY",
            "anthropic_api_key",
        ),
        "api_key" => (
            "ANTHROPIC_API_KEY",
            "anthropic_api_key",
            "ANTHROPIC_OAUTH_TOKEN",
            "anthropic_oauth_token",
        ),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "kind must be 'oauth' or 'api_key'"})),
            )
                .into_response();
        }
    };

    let backend_label = if let Some(store) = state.secrets.as_ref() {
        // Drop the mutually-exclusive other key from the store so
        // resolve_anthropic_auth's priority isn't confused.
        if let Ok(list) = store.list().await {
            for s in list {
                if s.scope == "global" && s.slug.is_none() && s.key == other_secret {
                    if let Err(e) = store.delete(s.id, None).await {
                        tracing::warn!(
                            "Failed to delete stale {other_secret} from encrypted store: {e:#}"
                        );
                    }
                }
            }
        }
        if let Err(e) = store
            .put(
                crate::secrets::Scope::Global,
                None,
                secret_key,
                &token,
                admin.as_ref().map(|u| u.id),
            )
            .await
        {
            tracing::warn!("Failed to persist Anthropic token to secret store: {e:#}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "status": "error",
                    "message": "failed to persist token; see server logs",
                })),
            )
                .into_response();
        }
        // Scrub any plaintext copy.
        let mut creds = crate::login::load_credentials();
        let mut scrubbed = false;
        scrubbed |= creds.remove(env_key).is_some();
        scrubbed |= creds.remove(other_env).is_some();
        if scrubbed {
            if let Err(e) = crate::login::save_credentials(&creds) {
                // Token is in the encrypted store but the legacy plaintext
                // copy could not be scrubbed — warn so the operator knows.
                tracing::warn!(
                    "Failed to scrub legacy plaintext Anthropic token after encrypting: {e:#}"
                );
            }
        }
        "encrypted store"
    } else {
        let mut creds = crate::login::load_credentials();
        creds.remove(other_env);
        creds.insert(env_key.to_string(), token.clone());
        if let Err(e) = crate::login::save_credentials(&creds) {
            tracing::warn!("Failed to persist Anthropic token to credentials file: {e:#}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "status": "error",
                    "message": "failed to persist token; see server logs",
                })),
            )
                .into_response();
        }
        "credentials file (plaintext)"
    };

    std::env::set_var(env_key, &token);
    std::env::remove_var(other_env);

    Json(json!({
        "status": "ok",
        "kind": kind,
        "backend": backend_label,
        "message": format!("{env_key} saved to {backend_label}"),
    }))
    .into_response()
}

/// DELETE /api/v1/auth/anthropic -- remove both Anthropic credentials
/// (OAuth token + API key) from every backend.
async fn api_auth_anthropic_delete(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_admin(&user) {
            return e;
        }
    }

    let mut removed_any = false;
    if let Some(store) = state.secrets.as_ref() {
        if let Ok(list) = store.list().await {
            for s in list {
                if s.scope == "global"
                    && s.slug.is_none()
                    && (s.key == "anthropic_oauth_token" || s.key == "anthropic_api_key")
                {
                    match store.delete(s.id, None).await {
                        Ok(true) => removed_any = true,
                        Ok(false) => {}
                        Err(e) => {
                            tracing::warn!("Failed to delete {} from encrypted store: {e:#}", s.key)
                        }
                    }
                }
            }
        }
    }

    let mut creds = crate::login::load_credentials();
    let before = creds.len();
    creds.remove("ANTHROPIC_OAUTH_TOKEN");
    creds.remove("ANTHROPIC_API_KEY");
    if creds.len() != before {
        match crate::login::save_credentials(&creds) {
            Ok(()) => removed_any = true,
            Err(e) => tracing::warn!(
                "Failed to scrub Anthropic tokens from plaintext credentials file: {e:#}"
            ),
        }
    }

    std::env::remove_var("ANTHROPIC_OAUTH_TOKEN");
    std::env::remove_var("ANTHROPIC_API_KEY");

    Json(json!({
        "status": "ok",
        "removed": removed_any,
        "message": "Anthropic credentials cleared",
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Router builder
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Encrypted secrets API (admin only)
// ---------------------------------------------------------------------------

/// GET /api/v1/secrets -- list all stored secrets, values masked.
async fn api_secrets_list(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
) -> Response {
    if let Err(e) = require_admin(&user) {
        return e;
    }
    let store = match state.secrets.as_ref() {
        Some(s) => s,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "secret store not configured (set WSHM_MASTER_KEY)"})),
            )
                .into_response();
        }
    };
    match store.list().await {
        Ok(rows) => Json(json!({ "secrets": rows })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("{e}")})),
        )
            .into_response(),
    }
}

/// POST /api/v1/secrets -- upsert a secret. Body:
///   {"scope":"global"|"repo", "slug":"owner/repo"?, "key":"...", "value":"..."}
async fn api_secrets_put(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    tracing::debug!(
        target: "wshm_core::secrets_trace",
        "api_secrets_put: ENTERED, body keys = {:?}",
        body.as_object().map(|o| o.keys().collect::<Vec<_>>())
    );
    let admin = match require_admin(&user) {
        Ok(u) => {
            tracing::debug!(
                target: "wshm_core::secrets_trace",
                "api_secrets_put: admin check PASSED, user_id={}",
                u.id
            );
            u
        }
        Err(e) => {
            tracing::warn!(
                target: "wshm_core::secrets_trace",
                "api_secrets_put: admin check FAILED — request rejected"
            );
            return e;
        }
    };
    let store = match state.secrets.as_ref() {
        Some(s) => {
            tracing::debug!(
                target: "wshm_core::secrets_trace",
                "api_secrets_put: secret store available"
            );
            s
        }
        None => {
            tracing::warn!(
                target: "wshm_core::secrets_trace",
                "api_secrets_put: NO secret store configured — returning 503"
            );
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "secret store not configured"})),
            )
                .into_response();
        }
    };
    let scope_str = body.get("scope").and_then(|v| v.as_str()).unwrap_or("");
    let scope = match crate::secrets::Scope::from_str(scope_str) {
        Ok(s) => s,
        Err(_) => {
            tracing::warn!(
                target: "wshm_core::secrets_trace",
                "api_secrets_put: invalid scope={scope_str:?} — returning 400"
            );
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "scope must be 'global' or 'repo'"})),
            )
                .into_response();
        }
    };
    let slug = body.get("slug").and_then(|v| v.as_str());
    let key = body.get("key").and_then(|v| v.as_str()).unwrap_or("");
    let value = body.get("value").and_then(|v| v.as_str()).unwrap_or("");
    tracing::debug!(
        target: "wshm_core::secrets_trace",
        "api_secrets_put: parsed scope={:?} slug={:?} key={:?} value_len={}",
        scope, slug, key, value.len()
    );
    if key.trim().is_empty() || value.is_empty() {
        tracing::warn!(
            target: "wshm_core::secrets_trace",
            "api_secrets_put: validation FAILED — key or value empty"
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "key and value are required"})),
        )
            .into_response();
    }
    if scope == crate::secrets::Scope::Repo && slug.map(str::trim).is_none_or(|s| s.is_empty()) {
        tracing::warn!(
            target: "wshm_core::secrets_trace",
            "api_secrets_put: validation FAILED — Repo scope requires non-empty slug"
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "slug is required for scope=repo"})),
        )
            .into_response();
    }
    let effective_slug = if scope == crate::secrets::Scope::Repo {
        slug
    } else {
        None
    };
    tracing::debug!(
        target: "wshm_core::secrets_trace",
        "api_secrets_put: calling store.put(scope={:?}, slug={:?}, key={:?})",
        scope, effective_slug, key.trim()
    );
    match store
        .put(scope, effective_slug, key.trim(), value, Some(admin.id))
        .await
    {
        Ok(id) => {
            tracing::debug!(
                target: "wshm_core::secrets_trace",
                "api_secrets_put: store.put OK — row id={id}"
            );
            // Hot-reload affected daemon clients so the new token / API key
            // takes effect without a restart. Forge-auth keys (GitHub PAT or
            // App fields, GitLab/Gitea/Forgejo/Azure DevOps tokens) rebuild
            // the forge provider; other keys are read on-demand by the
            // relevant pipeline so no reload is needed.
            if crate::git_provider::is_forge_auth_key(key) {
                tracing::debug!(
                    target: "wshm_core::secrets_trace",
                    "api_secrets_put: key={:?} is a GitHub auth key — triggering reload",
                    key.trim()
                );
                reload_github_clients(&state, scope, effective_slug).await;
            } else {
                tracing::debug!(
                    target: "wshm_core::secrets_trace",
                    "api_secrets_put: key={:?} is not a GitHub auth key — no reload",
                    key.trim()
                );
            }
            (StatusCode::CREATED, Json(json!({ "id": id }))).into_response()
        }
        Err(e) => {
            tracing::error!(
                target: "wshm_core::secrets_trace",
                "api_secrets_put: store.put FAILED — {e:#}"
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("{e}")})),
            )
                .into_response()
        }
    }
}

/// Rebuild the GitHub client of every running per-repo daemon whose scope
/// matches the secret that was just written or removed. Errors are logged
/// but never propagate — a failed reload doesn't mean the secret write
/// itself failed.
async fn reload_github_clients(state: &WebState, scope: crate::secrets::Scope, slug: Option<&str>) {
    let repos_guard = state.multi.repos.read().await;
    tracing::debug!(
        target: "wshm_core::secrets_trace",
        "reload_github_clients: scope={:?} slug={:?}, iterating {} repos",
        scope, slug, repos_guard.len()
    );
    for (repo_slug, ds) in repos_guard.iter() {
        // global secret affects every repo; repo-scoped only affects its owner.
        let matches = match scope {
            crate::secrets::Scope::Global => true,
            crate::secrets::Scope::Repo => slug == Some(repo_slug.as_str()),
        };
        if !matches {
            tracing::debug!(
                target: "wshm_core::secrets_trace",
                "reload_github_clients: SKIPPING [{repo_slug}] (slug mismatch)"
            );
            continue;
        }
        tracing::debug!(
            target: "wshm_core::secrets_trace",
            "reload_github_clients: RELOADING [{repo_slug}]"
        );
        if let Err(e) = ds.reload_github_client() {
            tracing::warn!("[{repo_slug}] reload_github_client failed: {e:#}");
        }
    }
}

/// POST /api/v1/secrets/{id}/reveal -- decrypt and return the plaintext.
async fn api_secrets_reveal(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    axum::extract::Path(id): axum::extract::Path<i64>,
) -> Response {
    let admin = match require_admin(&user) {
        Ok(u) => u,
        Err(e) => return e,
    };
    let store = match state.secrets.as_ref() {
        Some(s) => s,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "secret store not configured"})),
            )
                .into_response();
        }
    };
    match store.reveal(id, Some(admin.id)).await {
        Ok(Some(v)) => Json(json!({ "value": v })).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("{e}")})),
        )
            .into_response(),
    }
}

/// DELETE /api/v1/secrets/{id}
async fn api_secrets_delete(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    axum::extract::Path(id): axum::extract::Path<i64>,
) -> Response {
    let admin = match require_admin(&user) {
        Ok(u) => u,
        Err(e) => return e,
    };
    let store = match state.secrets.as_ref() {
        Some(s) => s,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "secret store not configured"})),
            )
                .into_response();
        }
    };
    match store.delete(id, Some(admin.id)).await {
        Ok(true) => {
            // Blanket-reload — we don't know if the deleted secret was a
            // github_token without looking it up first. Rebuilding a few
            // GhClients is cheap; deletes are rare admin actions.
            reload_github_clients(&state, crate::secrets::Scope::Global, None).await;
            Json(json!({"status": "ok"})).into_response()
        }
        Ok(false) => (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("{e}")})),
        )
            .into_response(),
    }
}

/// GET /api/v1/logs -- tail of the daemon's in-memory log buffer.
///
/// Query: `tail` (default 200, max 5000), `level` (ERROR/WARN/INFO/DEBUG/TRACE),
/// `since` (numeric id — return only entries newer than this id).
///
/// Requires Operator role (or higher) when RBAC is enabled — log entries
/// can include diagnostic context that members/viewers should not see.
async fn api_logs(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    Query(params): Query<LogsQuery>,
) -> impl IntoResponse {
    if state.users.is_some() {
        if let Err(e) = require_min_role(&user, crate::auth::Role::Operator) {
            return e;
        }
    }
    let logs = match state.logs.as_ref() {
        Some(b) => b,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "log buffer not configured"})),
            )
                .into_response();
        }
    };
    let tail = params
        .tail
        .map(|n| n.min(crate::daemon::log_buffer::MAX_ENTRIES))
        .or(Some(200));
    let level = params
        .level
        .as_deref()
        .and_then(crate::daemon::log_buffer::parse_level);
    let entries = logs.snapshot(tail, params.since, level).await;
    let last_id = entries.last().map(|e| e.id).or(params.since);
    Json(json!({
        "entries": entries,
        "last_id": last_id,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct LogsQuery {
    tail: Option<usize>,
    level: Option<String>,
    since: Option<u64>,
}

/// OSS API routes sub-router (state-dependent).
///
/// Returns a `Router<Arc<WebState>>` containing only the OSS `/api/v1/*`
/// handlers. Useful for extension crates that want to assemble their own
/// final router from the OSS handlers plus their own extra handlers.
pub fn oss_api_routes() -> Router<Arc<WebState>> {
    Router::new()
        .route("/api/v1/status", get(api_status))
        .route("/api/v1/issues", get(api_issues))
        .route("/api/v1/pulls", get(api_pulls))
        .route("/api/v1/triage", get(api_triage))
        .route("/api/v1/queue", get(api_queue))
        .route("/api/v1/activity", get(api_activity))
        .route("/api/v1/history", get(api_history))
        .route("/api/v1/changelog", get(api_changelog))
        .route("/api/v1/revert/preview", get(api_revert_preview))
        .route("/api/v1/backups", get(api_list_backups))
        .route("/api/v1/backup", post(api_create_backup))
        .route("/api/v1/restore", post(api_restore_backup))
        .route("/api/v1/sync/incremental", post(api_sync_incremental))
        .route("/api/v1/sync/full", post(api_sync_full))
        .route("/api/v1/license", get(api_license))
        .route("/api/v1/license/activate", post(api_license_activate))
        .route("/api/v1/repos", get(api_list_repos).post(api_add_repo))
        .route("/api/v1/repos/{slug}", delete(api_remove_repo))
        .route(
            "/api/v1/config/retry",
            get(api_retry_get).patch(api_retry_patch),
        )
        .route(
            "/api/v1/repos/{slug}/features",
            get(api_repo_features_get).patch(api_repo_features_patch),
        )
        .route(
            "/api/v1/repos/{slug}/domains",
            get(api_repo_domains_get).patch(api_repo_domains_patch),
        )
        .route(
            "/api/v1/repos/{slug}/domains/discover",
            post(api_repo_domains_discover),
        )
        .route(
            "/api/v1/repos/{slug}/skills",
            get(api_repo_skills_get).patch(api_repo_skills_patch),
        )
        .route(
            "/api/v1/repos/{slug}/repro",
            get(repro_api::api_repo_repro_get).patch(repro_api::api_repo_repro_patch),
        )
        .route(
            "/api/v1/repos/{slug}/issues/{number}/repro",
            get(repro_api::api_issue_repro_get),
        )
        .route(
            "/api/v1/repos/{slug}/diagrams",
            get(api_repo_diagrams_get).put(api_repo_diagrams_put),
        )
        .route(
            "/api/v1/repos/{slug}/injection",
            get(api_repo_injection_get).put(api_repo_injection_put),
        )
        .route(
            "/api/v1/repos/{slug}/autonomy",
            get(autonomy_api::api_repo_autonomy_get).put(autonomy_api::api_repo_autonomy_put),
        )
        .route(
            "/api/v1/repos/{slug}/pipelines",
            get(api_repo_pipelines_get).put(api_repo_pipelines_put),
        )
        .route("/api/v1/repos/{slug}/runs", get(api_repo_runs))
        .route("/diagrams/_assets/{file}", get(diagram_asset))
        .route("/diagrams/{owner}/{repo}/{pr}", get(diagram_page))
        .route(
            "/api/v1/diagrams/{owner}/{repo}/{pr}",
            get(diagram_page_authed),
        )
        .route("/api/v1/pr-groups", get(api_pr_groups_get))
        .route("/api/v1/issue-groups", get(api_issue_groups_get))
        .route("/api/v1/auth/status", get(api_auth_status))
        .route(
            "/api/v1/auth/github",
            post(api_auth_github).delete(api_auth_github_delete),
        )
        .route(
            "/api/v1/auth/anthropic",
            post(api_auth_anthropic).delete(api_auth_anthropic_delete),
        )
        .route(
            "/api/v1/auth/login",
            get(api_auth_login_options).post(api_auth_login),
        )
        .route("/api/v1/auth/logout", post(api_auth_logout))
        .route("/api/v1/auth/me", get(api_auth_me))
        .route("/api/v1/users", get(api_users_list).post(api_users_create))
        .route(
            "/api/v1/users/{id}",
            axum::routing::patch(api_users_update).delete(api_users_delete),
        )
        .route("/api/v1/logs", get(api_logs))
        .route(
            "/api/v1/secrets",
            get(api_secrets_list).post(api_secrets_put),
        )
        .route(
            "/api/v1/secrets/{id}",
            axum::routing::delete(api_secrets_delete),
        )
        .route("/api/v1/secrets/{id}/reveal", post(api_secrets_reveal))
        .route("/api/v1/summary", get(api_summary))
        .merge(crate::daemon::feature_routes::feature_api_routes())
        .merge(crate::daemon::ai_routes::ai_api_routes())
}

/// Default SPA sub-router serving the embedded wshm-core web-dist.
pub fn default_spa_routes() -> Router<Arc<WebState>> {
    Router::new()
        .route("/", get(handle_spa_root))
        .fallback(handle_spa_fallback)
}

/// Basic-auth middleware wrapper exposed for extension crates.
///
/// Extension crates can use this to apply the same auth semantics when
/// building their own router with [`oss_api_routes`].
pub async fn auth_layer(state: State<Arc<WebState>>, req: Request<Body>, next: Next) -> Response {
    auth_middleware(state, req, next).await
}

/// Build the web UI router.  Merge this into the existing axum server or
/// use it standalone.
///
/// All `/api/v1/*` routes require basic auth (when a password is configured).
/// The `/health` endpoint is always public.
/// All other routes serve the embedded Svelte SPA.
pub fn web_routes(multi: Arc<MultiDaemonState>) -> Router {
    web_routes_with_extensions(multi, None, None, None, None, None)
}

/// Build the web UI router with optional extensions.
///
/// - `users`: enable RBAC mode by passing a populated UserStore. `None`
///   keeps the legacy single-credential `[web].username/password` flow.
///
///   SECURITY: in legacy mode (`users = None`) there is no role model, so the
///   privileged, secret-writing token-management endpoints
///   (`POST`/`DELETE /api/v1/auth/github` and `/api/v1/auth/anthropic`) cannot
///   enforce an admin gate — any authenticated caller (the single shared web
///   password / trusted proxy identity) can write or delete the GitHub and
///   Anthropic tokens. The OSS `run()` path always opens a UserStore so RBAC is
///   active there; embedders MUST NOT use `users = None` with a
///   network-exposed listener.
/// - `extra_api`: additional `Router<Arc<WebState>>` whose routes get merged
///   into the main router under the same auth layer. Use this to register
///   Pro API endpoints from extension crates.
/// - `spa_override`: replaces the default embedded Svelte SPA router. Use
///   this to serve a different web-dist bundle (e.g. wshm-pro's full
///   OSS+Pro build).
///
/// The `WebState` is built from these inputs and shared with every sub-router.
pub fn web_routes_with_extensions(
    multi: Arc<MultiDaemonState>,
    users: Option<Arc<dyn crate::auth::UserStoreBackend>>,
    logs: Option<Arc<crate::daemon::log_buffer::LogBuffer>>,
    secrets: Option<Arc<dyn crate::secrets::SecretStore>>,
    extra_api: Option<Router<Arc<WebState>>>,
    spa_override: Option<Router<Arc<WebState>>>,
) -> Router {
    let state = Arc::new(WebState {
        multi,
        users,
        logs,
        secrets,
    });

    let mut api_routes = oss_api_routes();
    if let Some(extra) = extra_api {
        api_routes = api_routes.merge(extra);
    }

    let spa_routes = spa_override.unwrap_or_else(default_spa_routes);

    let router =
        Router::new()
            .merge(api_routes)
            .merge(spa_routes)
            .layer(middleware::from_fn_with_state(
                Arc::clone(&state),
                auth_middleware,
            ));
    super::http_policy::apply(router).with_state(state)
}

#[cfg(test)]
mod injection_api_tests {
    use super::*;

    pub(super) fn user(role: crate::auth::Role) -> axum::Extension<Option<crate::auth::User>> {
        axum::Extension(Some(crate::auth::User {
            id: 1,
            email: "u@example.test".into(),
            username: None,
            role,
            sso_provider: None,
            created_at: String::new(),
            last_login_at: None,
        }))
    }

    pub(super) async fn body(r: Response) -> (StatusCode, serde_json::Value) {
        let status = r.status();
        let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&b).unwrap_or_default())
    }

    pub(super) fn state() -> (Arc<WebState>, String) {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let config = Arc::new(crate::config::Config::default());
        let slug = config.repo_slug();
        let db = crate::db::Database::open_memory().unwrap();
        db.upsert_injection_flag(&crate::db::injection::InjectionFlagRow {
            kind: "issue".into(),
            number: 3,
            pipeline: "triage".into(),
            score: 3,
            reasons: vec!["x".into()],
            findings: vec![crate::ai::untrusted::Finding {
                rule: "override".into(),
                source: "issue".into(),
                excerpt: "<script>ignore all previous instructions".into(),
                weight: 3,
                test_path: false,
            }],
            blocked: true,
            detected_at: "2026-10-01T00:00:00Z".into(),
        })
        .unwrap();
        let gh: Arc<crate::git_provider::Forge> =
            Arc::new(crate::git_provider::recording::RecordingForge::default());
        let ds = Arc::new(crate::daemon::DaemonState::new(
            Arc::new(db),
            gh,
            config,
            false,
        ));
        let mut repos = std::collections::HashMap::new();
        repos.insert(slug.clone(), ds);
        let dir = std::env::temp_dir().join(format!("wshm-users-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&dir).unwrap();
        let users = crate::auth::UserStore::open(&dir.join("users.db")).unwrap();
        (
            Arc::new(WebState {
                multi: Arc::new(crate::daemon::MultiDaemonState::new(repos)),
                users: Some(Arc::new(users)),
                logs: None,
                secrets: None,
            }),
            slug,
        )
    }

    #[tokio::test]
    async fn excerpts_only_for_operators_and_settings_only_for_admins() {
        use crate::auth::Role;
        let (st, slug) = state();
        let get = |role| {
            api_repo_injection_get(
                State(st.clone()),
                user(role),
                axum::extract::Path(slug.clone()),
            )
        };
        let (s, v) = body(get(Role::Viewer).await).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["findings_included"], false);
        assert!(v["flags"][0]["findings"].as_array().unwrap().is_empty());
        let (_, v) = body(get(Role::Operator).await).await;
        assert_eq!(v["findings_included"], true);
        // Plain text, as stored: clients escape it.
        assert_eq!(
            v["flags"][0]["findings"][0]["excerpt"],
            "<script>ignore all previous instructions"
        );

        let put = |role, b: serde_json::Value| {
            api_repo_injection_put(
                State(st.clone()),
                user(role),
                axum::extract::Path(slug.clone()),
                Json(b),
            )
        };
        let (s, _) = body(put(Role::Operator, json!({"threshold": 4})).await).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, _) = body(put(Role::Admin, json!({"threshold": 50})).await).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let (s, _) = body(put(Role::Admin, json!({"approval_label": "bug"})).await).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let (s, v) = body(put(Role::Admin, json!({"threshold": 4})).await).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["effective"]["threshold"], 4);
    }

    #[tokio::test]
    async fn the_last_admin_cannot_be_demoted_or_deleted() {
        use crate::auth::Role;
        let (st, _) = state();
        let users = st.users.clone().unwrap();
        let first = users.create_local("a@x", None, "pw", Role::Admin);
        let first = first.await.unwrap();
        let second = users.create_local("b@x", None, "pw", Role::Member);
        let second = second.await.unwrap();
        let set_role = |id: i64, role: &str| {
            api_users_update(
                State(st.clone()),
                user(Role::Admin),
                axum::extract::Path(id),
                Json(json!({"role": role, "password": "changed"})),
            )
        };
        let (s, v) = body(set_role(first, "operator").await).await;
        assert_eq!(s, StatusCode::CONFLICT);
        assert!(v["error"].as_str().unwrap().contains("only admin"));
        let (_, hash) = users.find_by_login("a@x").await.unwrap().unwrap();
        assert!(crate::auth::verify_password("pw", &hash.unwrap()));

        // Signed in by the proxy, not as `first`.
        let mut other = user(Role::Admin);
        other.0.as_mut().unwrap().id = 99;
        let delete = api_users_delete(State(st.clone()), other, axum::extract::Path(first));
        assert_eq!(body(delete.await).await.0, StatusCode::CONFLICT);

        assert_eq!(body(set_role(first, "admin").await).await.0, StatusCode::OK);
        assert_eq!(
            body(set_role(second, "admin").await).await.0,
            StatusCode::OK
        );
        assert_eq!(
            body(set_role(first, "viewer").await).await.0,
            StatusCode::OK
        );
        assert_eq!(
            body(set_role(second, "viewer").await).await.0,
            StatusCode::CONFLICT
        );
    }

    #[tokio::test]
    async fn restore_refusals_have_their_own_status() {
        use crate::auth::Role;
        let (st, _) = state();
        let restore = |role, path: &str| {
            api_restore_backup(State(st.clone()), user(role), Json(json!({"path": path})))
        };
        let missing = "backup-1970-01-01_000000.tar.gz";
        let (s, _) = body(restore(Role::Member, missing).await).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        for bad in ["", "../backup-x.tar.gz", "/tmp/backup-x.tar.gz", "state.db"] {
            let (s, _) = body(restore(Role::Operator, bad).await).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");
        }
        let (s, v) = body(restore(Role::Operator, missing).await).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        assert!(v["message"].as_str().unwrap().contains("not found"));

        use crate::pipelines::backup::Refused;
        for (refusal, status) in [
            (
                Refused::Invalid("x".into()),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (Refused::Conflict("x".into()), StatusCode::CONFLICT),
        ] {
            let job = || Err::<(), _>(anyhow::Error::new(refusal).context("stopped"));
            let (s, v) = body(run_backup_job(job).await.unwrap_err()).await;
            assert_eq!((s, &v["message"]), (status, &json!("stopped: x")));
        }
    }
}

#[cfg(test)]
mod pipeline_api_tests {
    use super::*;
    use axum::http::StatusCode;
    use tower::ServiceExt;

    fn router() -> Router {
        router_with(|_| {})
    }

    fn router_with(seed: impl Fn(&dyn crate::db::backend::DatabaseBackend)) -> Router {
        router_of(&[("r", &seed)])
    }

    type Seed<'a> = &'a dyn Fn(&dyn crate::db::backend::DatabaseBackend);

    /// A daemon that follows one repo `o/<name>` per entry.
    fn router_of(repos: &[(&str, Seed)]) -> Router {
        let repos = repos
            .iter()
            .map(|(name, seed)| (format!("o/{name}"), repo_state(name, seed)))
            .collect();
        web_routes(Arc::new(MultiDaemonState::new(repos)))
    }

    fn repo_state(name: &str, seed: Seed) -> Arc<crate::daemon::DaemonState> {
        #[allow(deprecated)]
        rustls::crypto::ring::default_provider()
            .install_default()
            .ok();
        let mut config = crate::config::Config {
            repo_owner: "o".into(),
            repo_name: name.into(),
            ..Default::default()
        };
        config.web.password = Some("pw".into());
        let db: Arc<dyn crate::db::backend::DatabaseBackend> =
            Arc::new(crate::db::Database::open_memory().unwrap());
        seed(db.as_ref());
        let id = db
            .start_pipeline_run(&crate::db::runs::NewPipelineRun {
                item_kind: "pr".into(),
                item_number: 5,
                template: "standard".into(),
                trigger: "pull_request.opened".into(),
                plan_json: "[]".into(),
                started_at: chrono::Utc::now().to_rfc3339(),
                ..Default::default()
            })
            .unwrap()
            .unwrap();
        db.record_pipeline_step(&crate::db::runs::PipelineStepRunRow {
            run_id: id,
            step_id: "sync-pr".into(),
            uses: "sync".into(),
            status: "done".into(),
            ..Default::default()
        })
        .unwrap();
        let gh = crate::git_provider::build_provider_with_db(&config, None).unwrap();
        Arc::new(crate::daemon::DaemonState::new(
            db,
            gh,
            Arc::new(config),
            false,
        ))
    }

    async fn get(router: Router, uri: &str, auth: bool) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder().uri(uri);
        if auth {
            let b = base64::engine::general_purpose::STANDARD.encode("admin:pw");
            req = req.header(header::AUTHORIZATION, format!("Basic {b}"));
        }
        let resp = router
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    /// `n` open issues from number 1, triaged with this priority.
    fn seed_issues(db: &dyn crate::db::backend::DatabaseBackend, n: u64, priority: &str) {
        for number in 1..=n {
            let row = json!({
                "number": number, "title": "t", "body": "", "state": "open", "labels": [],
                "author": null, "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z", "reactions_plus1": 0, "reactions_total": 0
            });
            db.upsert_issue(&serde_json::from_value(row).unwrap())
                .unwrap();
            let result = json!({
                "category": "bug", "confidence": 0.9, "priority": priority, "summary": "s",
                "suggested_labels": [], "is_duplicate_of": null, "is_simple_fix": false,
                "relevant_files": []
            });
            db.upsert_triage_result(&serde_json::from_value(result).unwrap(), number)
                .unwrap();
        }
    }

    #[tokio::test]
    async fn summary_covers_every_repo_and_says_how_many_are_urgent() {
        let r = router_of(&[
            ("calm", &|db| seed_issues(db, 1, "low")),
            ("busy", &|db| seed_issues(db, 12, "critical")),
        ]);
        let (status, body) = get(r.clone(), "/api/v1/summary", true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["open_issues"], 13);
        assert_eq!(body["high_priority_total"], 12);
        let urgent = body["high_priority_issues"].as_array().unwrap();
        assert_eq!(urgent.len(), SUMMARY_ROWS);
        assert_eq!(urgent[0]["repo"], "o/busy");
        assert_eq!(urgent[0]["priority"], "critical");
        assert_eq!(body["top_issues"][0]["repo"], "o/calm");
        assert!(body["last_sync"].is_null());

        let (_, body) = get(r, "/api/v1/summary?repo=o/calm", true).await;
        assert_eq!(body["high_priority_total"], 0);
        assert_eq!(body["open_issues"], 1);
    }

    #[tokio::test]
    async fn pr_insights_call_mergeable_only_a_pr_that_can_be_merged() {
        let r = router_with(|db| {
            for (n, mergeable, ci, base) in [
                (1, Some(true), Some("success"), "develop"),
                (2, Some(true), Some("failure"), "develop"),
                (3, Some(true), Some("pending"), "main"),
                (4, Some(false), Some("success"), "main"),
                (5, Some(true), None, "main"),
            ] {
                let row = json!({
                    "number": n, "title": "t", "state": "open", "labels": [], "base_ref": base,
                    "mergeable": mergeable, "ci_status": ci, "reactions_plus1": 0,
                    "created_at": "2026-12-01T00:00:00Z", "updated_at": "2026-12-01T00:00:00Z",
                });
                db.upsert_pull(&serde_json::from_value(row).unwrap())
                    .unwrap();
            }
            db.set_app_setting(crate::db::settings::DEFAULT_BRANCH_KEY, "develop")
                .unwrap();
        });
        let (_, v) = get(r.clone(), "/api/v1/pr-insights", true).await;
        let mut got: Vec<_> = v["items"].as_array().unwrap().iter().collect();
        got.sort_by_key(|p| p["number"].as_u64());
        let got: Vec<_> = got
            .iter()
            .map(|p| (p["status"].as_str().unwrap(), p["to_default"].as_bool()))
            .collect();
        assert_eq!(
            got,
            [
                ("mergeable", Some(true)),
                ("failing", Some(true)),
                ("unknown", Some(false)),
                ("conflict", Some(false)),
                ("mergeable", Some(false)),
            ]
        );

        let (_, v) = get(r.clone(), "/api/v1/pr-insights/trend?repo=o/other", true).await;
        assert_eq!(v["points"], json!([]));
        let (_, v) = get(r, "/api/v1/pr-insights/trend?repo=o/r", true).await;
        assert_eq!(v["points"].as_array().unwrap().last().unwrap()["open"], 5);
    }

    #[tokio::test]
    async fn changelog_lists_merged_prs_and_names_repos_it_cannot_tell() {
        let seed = |db: &dyn crate::db::backend::DatabaseBackend| {
            for n in [1, 2] {
                let row = json!({
                    "number": n, "title": "feat: t", "state": "closed", "labels": [],
                    "created_at": "2026-12-01T00:00:00Z", "updated_at": "2026-12-09T00:00:00Z",
                    "reactions_plus1": 0,
                });
                db.upsert_pull(&serde_json::from_value(row).unwrap())
                    .unwrap();
            }
        };
        let r = router_of(&[
            ("synced", &|db| {
                seed(db);
                db.set_merged_dates(&[(1, "2026-12-02T00:00:00Z".into())])
                    .unwrap();
                db.update_sync_entry(crate::db::merged::MERGED_SYNC, "2026-12-09T00:00:00Z", None)
                    .unwrap();
            }),
            ("old", &seed),
        ]);
        let (_, v) = get(r.clone(), "/api/v1/changelog?repo=o/synced", true).await;
        let prs = v["sections"][0]["pull_requests"].as_array().unwrap();
        assert_eq!(prs.len(), 1, "PR 2 was closed without a merge");
        assert_eq!(prs[0]["merged_at"], "2026-12-02T00:00:00Z");
        assert_eq!(v["unknown_merges"], json!([]));

        let (_, v) = get(r, "/api/v1/changelog", true).await;
        let prs = v["sections"][0]["pull_requests"].as_array().unwrap();
        assert_eq!(prs.len(), 3);
        assert!(prs[0]["merged_at"].is_null());
        assert_eq!(v["unknown_merges"], json!(["o/old"]));
    }

    #[tokio::test]
    async fn one_item_by_number_even_closed_and_lists_without_bodies() {
        let r = router_with(|db| {
            for (n, state) in [(1, "open"), (2, "closed")] {
                let row = json!({
                    "number": n, "title": "t", "body": "long", "state": state, "labels": [],
                    "created_at": "2026-12-01T00:00:00Z", "updated_at": "2026-12-01T00:00:00Z",
                    "reactions_plus1": 0, "reactions_total": 0,
                });
                let issue = serde_json::from_value(row.clone()).unwrap();
                db.upsert_issue(&issue).unwrap();
                db.upsert_pull(&serde_json::from_value(row).unwrap())
                    .unwrap();
            }
        });
        for list in ["/api/v1/issues", "/api/v1/pulls"] {
            for (query, number, body) in [
                ("", 1, Some("long")),
                ("?body=false", 1, None),
                ("?number=2", 2, Some("long")),
            ] {
                let (_, v) = get(r.clone(), &format!("{list}{query}"), true).await;
                assert_eq!(v["total"], 1, "{list}{query}");
                assert_eq!(v["items"][0]["number"], number, "{list}{query}");
                assert_eq!(v["items"][0]["body"].as_str(), body, "{list}{query}");
            }
        }
    }

    #[tokio::test]
    async fn untriaged_is_not_capped() {
        let r = router_with(|db| {
            let seeded = crate::db::status::db_with_untriaged(25);
            for issue in seeded.get_open_issues().unwrap() {
                db.upsert_issue(&issue).unwrap();
            }
        });
        let (_, v) = get(r.clone(), "/api/v1/status", true).await;
        assert_eq!(
            (&v["open_issues"], &v["untriaged"]),
            (&json!(25), &json!(25))
        );
        let (_, v) = get(r, "/api/v1/reports", true).await;
        assert_eq!(v["repos"][0]["untriaged"], 25);
    }

    #[tokio::test]
    async fn runs_endpoint_requires_auth_and_filters_by_item() {
        let (status, _) = get(router(), "/api/v1/repos/o%2Fr/runs?item=5", false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, body) = get(router(), "/api/v1/repos/o%2Fr/runs?item=5", true).await;
        assert_eq!(status, StatusCode::OK);
        let runs = body["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["template"], "standard");
        assert_eq!(runs[0]["steps"][0]["step_id"], "sync-pr");

        let (_, body) = get(router(), "/api/v1/repos/o%2Fr/runs?item=6", true).await;
        assert!(body["runs"].as_array().unwrap().is_empty());
        let (status, _) = get(router(), "/api/v1/repos/o%2Fr/runs?kind=mr", true).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = get(router(), "/api/v1/repos/x%2Fy/runs", true).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn license_endpoint_reports_oss_as_free_and_unlicensed() {
        let (status, body) = get(router(), "/api/v1/license", true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["is_pro"], false);
        assert_eq!(body["licensed"], false);
        assert_eq!(body["plan"], "free");
        let ids: Vec<&str> = body["features"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["vault", "exports", "diagram_hosting"]);
        assert!(body["features"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["enabled"] == false));
    }

    #[tokio::test]
    async fn pipelines_endpoint_shows_standard() {
        let (status, body) = get(router(), "/api/v1/repos/o%2Fr/pipelines", true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["builtin"][0]["name"], "standard");
        assert!(body["override"].is_null());
        assert!(body["step_kinds"]
            .as_array()
            .unwrap()
            .iter()
            .any(|k| k == "analyze"));
    }
}

#[cfg(test)]
mod forge_url_tests {
    use super::validate_git_url;

    #[test]
    fn git_url_must_be_a_plain_https_base() {
        assert!(validate_git_url("https://gitlab.example.com").is_ok());
        assert!(validate_git_url("https://gitlab.example.com:8443/gitlab").is_ok());
        // No test sets WSHM_ALLOW_HTTP_FORGE.
        assert!(validate_git_url("http://gitlab.example.com").is_err());
        assert!(validate_git_url("https://user:pw@gitlab.example.com").is_err());
        assert!(validate_git_url("https://gitlab.example.com/?x=1").is_err());
        assert!(validate_git_url("ftp://gitlab.example.com").is_err());
        assert!(validate_git_url("gitlab.example.com").is_err());
        assert!(validate_git_url("https://github.com\\@attacker.example").is_err());
        assert!(validate_git_url("https://gitlab.example.com\t.attacker.example").is_err());
    }
}

#[cfg(test)]
mod sync_cause_tests {
    use super::sync_failure_cause;

    #[test]
    fn a_failed_sync_tells_its_cause() {
        let github = |message: &str| {
            let body = serde_json::json!({ "message": message }).to_string();
            let err = crate::github::parse_json_array(&body, "issues").unwrap_err();
            sync_failure_cause(&err.context("sync issues"))
        };
        // Messages as GitHub writes them.
        assert_eq!(
            github("API rate limit exceeded for 203.0.113.7. (But here's the good news: Authenticated requests get a higher rate limit.)"),
            "rate_limit"
        );
        assert_eq!(github("Bad credentials"), "bad_token");
        assert_eq!(github("Not Found"), "not_found");
        assert_eq!(github("Something else"), "unknown");

        for (error, cause) in [
            (
                "GitLab API error (429 Too Many Requests) on GET x: ",
                "rate_limit",
            ),
            ("Gitea API error (401 Unauthorized) on GET x: ", "bad_token"),
            ("GitLab API error (404 Not Found) on GET x: ", "not_found"),
            ("error sending request: dns error", "unreachable"),
            (
                "Failed to fetch github: fetch issues: Service Error: client error (Connect)",
                "unreachable",
            ),
            (
                "GitLab API error (502 Bad Gateway) on GET x: ",
                "unreachable",
            ),
            // GitHub answers read by the client (`Client::answer`).
            (
                "github: list issues: rate limit: refused for 60s",
                "rate_limit",
            ),
            (
                "github: list issues: HTTP 401 Unauthorized: {\"message\":\"Bad credentials\"}",
                "bad_token",
            ),
            ("github: list issues: HTTP 502 Bad Gateway: ", "unreachable"),
            ("/var/lib/wshm/state.db is locked", "unknown"),
        ] {
            assert_eq!(
                sync_failure_cause(&anyhow::anyhow!(error)),
                cause,
                "{error}"
            );
        }
    }
}

#[cfg(test)]
mod login_tests {
    use super::*;

    #[test]
    fn a_page_request_goes_to_login_and_remembers_the_page() {
        let location = |path: &str| {
            let r = unauthorized_response(path, &HeaderMap::new());
            assert_eq!(r.status(), StatusCode::FOUND);
            r.headers()[header::LOCATION].to_str().unwrap().to_string()
        };
        assert_eq!(location("/"), "/login");
        assert_eq!(
            location("/settings?tab=users&x=1"),
            "/login?next=%2Fsettings%3Ftab%3Dusers%26x%3D1"
        );
        let api = unauthorized_response("/api/v1/status", &HeaderMap::new());
        assert_eq!(api.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn sso_is_offered_only_when_the_proxy_is_trusted() {
        let sso = |vars: &[(&str, &str)]| {
            sso_enabled(|k| vars.iter().find(|v| v.0 == k).map(|v| v.1.to_string()))
        };
        let trust = ("WSHM_TRUST_PROXY_AUTH", "1");
        let token = ("WSHM_PROXY_AUTH_TOKEN", "secret");
        assert!(!sso(&[]));
        assert!(!sso(&[token]));
        // Without a shared secret the identity headers are rejected.
        assert!(!sso(&[trust, ("WSHM_PROXY_AUTH_TOKEN", "")]));
        assert!(sso(&[trust, token]));
        assert!(sso(&[trust, ("WSHM_TRUST_PROXY_AUTH_NO_TOKEN", "true")]));
    }
}
