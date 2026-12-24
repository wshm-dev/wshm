use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use anyhow::{Context, Result};
use octocrab::models::{AppId, InstallationId};
use octocrab::service::middleware::retry::RetryConfig;
use octocrab::Octocrab;
use tracing::debug;

use crate::config::Config;
use crate::git_provider::http::{header_u64, rate_limited};

pub struct Client {
    pub octocrab: Octocrab,
    pub owner: String,
    pub repo: String,
    /// HTML comment marker for idempotent comment updates (from branding.name).
    pub comment_marker: String,
    /// Shared HTTP client for raw requests (diff fetches, etc.)
    pub http: reqwest::Client,
    /// Whether the client was built with a personal token. When `false`,
    /// requests go to GitHub anonymously — public repo reads still work
    /// but the rate limit drops to 60 req/h and any mutating endpoint
    /// (post comment, post label, create PR) will fail with 403/401.
    /// Pipelines that mutate must check this flag and skip with a warning.
    pub authenticated: bool,
    /// Pages read from a list, from `[sync] max_items`.
    pub(crate) max_pages: u32,
    /// ETag of an empty list of changes. It is the hash of the answer, so a
    /// 304 says that nothing changed, whatever `since` is.
    pub(crate) no_change: Mutex<Option<String>>,
    /// ETag of the last events page the poller read.
    pub(crate) events: Mutex<Option<String>>,
    /// Reset time of the rate limit last reported as running low.
    low_until: AtomicU64,
}

/// GitHub's answer to a request that was not refused.
pub(crate) struct Answer {
    /// 2xx, 304, or 404 / 410 (no such item).
    pub status: http::StatusCode,
    pub body: String,
    /// `rel="next"` URL of the `Link` header.
    pub next: Option<String>,
    pub etag: Option<String>,
}

type Builder = octocrab::OctocrabBuilder<
    octocrab::NoSvc,
    octocrab::DefaultOctocrabBuilderConfig,
    octocrab::NoAuth,
    octocrab::NotLayerReady,
>;

/// octocrab without its own retry, which sends any request again at once
/// after a 5xx, a create included, and with the timeouts it has not.
/// [`crate::retry`] decides what is sent again.
pub(crate) fn builder(config: &Config) -> Builder {
    let timeout = config.sync.request_timeout();
    Octocrab::builder()
        .add_retry_config(RetryConfig::None)
        .set_connect_timeout(Some(timeout))
        .set_read_timeout(Some(timeout))
        .set_write_timeout(Some(timeout))
}

/// Build the `Octocrab` auth layer: GitHub App (self-refreshing installation
/// token, preferred for an unattended bot) if fully configured, else a
/// static personal/legacy token, else anonymous. Returns whether the
/// resulting client is authenticated.
fn build_octocrab(config: &Config) -> Result<(Octocrab, bool)> {
    if let Some(app_auth) = config.github_app_auth_optional() {
        let key = jsonwebtoken::EncodingKey::from_rsa_pem(app_auth.private_key_pem.as_bytes())
            .context(
                "Invalid GitHub App private key (expected a PEM-encoded RSA key, \
                 e.g. the .pem file GitHub gives you when you generate a private key \
                 for the App)",
            )?;
        let app_client = builder(config)
            .app(AppId(app_auth.app_id), key)
            .build()
            .context("Failed to create GitHub App client")?;
        let installation_client = app_client
            .installation(InstallationId(app_auth.installation_id))
            .context("Failed to scope GitHub App client to its installation")?;
        tracing::debug!(
            target: "wshm_core::github",
            app_id = app_auth.app_id,
            installation_id = app_auth.installation_id,
            "GitHub client authenticated as App installation (self-refreshing token)"
        );
        return Ok((installation_client, true));
    }

    let token = config.github_token_optional();
    let authenticated = token.is_some();
    let mut builder = builder(config);
    if let Some(t) = token {
        builder = builder.personal_token(t);
    }
    Ok((
        builder.build().context("Failed to create GitHub client")?,
        authenticated,
    ))
}

impl Client {
    pub fn new(config: &Config) -> Result<Self> {
        let (octocrab, authenticated) = build_octocrab(config)?;
        if !authenticated {
            tracing::warn!(
                target: "wshm_core::github",
                "GitHub client built without a token — anonymous mode (60 req/h, public repos read-only). \
                 Add a token in Settings → Git providers for full functionality."
            );
        }

        let http = reqwest::Client::builder()
            .user_agent("wshm")
            .timeout(config.sync.request_timeout())
            .build()
            .context("Failed to create HTTP client")?;

        Ok(Self {
            octocrab,
            owner: config.repo_owner.clone(),
            repo: config.repo_name.clone(),
            comment_marker: config.branding.comment_marker(),
            http,
            authenticated,
            max_pages: config.sync.max_items.div_ceil(super::GITHUB_PER_PAGE),
            no_change: Default::default(),
            events: Default::default(),
            low_until: Default::default(),
        })
    }

    /// Send the calls that use a relative URL to `base`.
    #[cfg(test)]
    pub(crate) fn redirect(&mut self, base: &str) {
        self.octocrab = builder(&Config::default())
            .base_uri(base)
            .expect("base uri")
            .personal_token("t".to_string())
            .build()
            .expect("octocrab");
        self.authenticated = true;
    }

    /// GET one page of a GitHub list endpoint, returning the body and the
    /// `rel="next"` URL from the `Link` response header (None on the last
    /// page). Callers paginate by following that URL — never by building
    /// `page=N` URLs, which GitHub rejects on large datasets in favor of
    /// cursor-based pagination (see [`super::parse_link_next`]).
    pub(crate) async fn get_page(
        &self,
        url: &str,
        label: &str,
    ) -> Result<(String, Option<String>)> {
        let answer = self.get(url, label).await?;
        Ok((answer.body, answer.next))
    }

    pub(crate) async fn get(&self, url: &str, label: &str) -> Result<Answer> {
        self.get_with(url, label, Default::default()).await
    }

    /// GET with more headers, retried.
    pub(crate) async fn get_with(
        &self,
        url: &str,
        label: &str,
        headers: http::HeaderMap,
    ) -> Result<Answer> {
        crate::retry::with_retry(label, || async {
            let resp = self
                .octocrab
                ._get_with_headers(url, Some(headers.clone()))
                .await
                .with_context(|| format!("{label}: request failed"))?;
            self.answer(label, resp).await
        })
        .await
    }

    /// GET, unless the answer is still the one `known` is the ETag of:
    /// `Ok(None)`, which does not count in the rate limit.
    pub(crate) async fn get_if_changed(
        &self,
        url: &str,
        label: &str,
        known: Option<String>,
    ) -> Result<Option<Answer>> {
        let etag = known.and_then(|etag| http::HeaderValue::from_str(&etag).ok());
        let headers = etag.map(|etag| (http::header::IF_NONE_MATCH, etag));
        let answer = self
            .get_with(url, label, headers.into_iter().collect())
            .await?;
        Ok(Some(answer).filter(|a| a.status != http::StatusCode::NOT_MODIFIED))
    }

    /// Say when few requests are left, once per reset (whether it did).
    /// Searches have their own limit, always low.
    fn watch_rate_limit(&self, headers: &http::HeaderMap) -> bool {
        const LOW: u64 = 100;
        let resource = headers.get("x-ratelimit-resource");
        let left = header_u64(headers, "x-ratelimit-remaining").unwrap_or(LOW);
        let reset = header_u64(headers, "x-ratelimit-reset").unwrap_or(0);
        if left >= LOW
            || resource.is_some_and(|r| r != "core")
            || self.low_until.swap(reset, Ordering::Relaxed) == reset
        {
            return false;
        }
        let now = chrono::Utc::now().timestamp().max(0) as u64;
        tracing::warn!(
            "GitHub rate limit running low: {left} requests remaining (resets in {}s). \
             Consider increasing poll_interval or [sync] interval_minutes.",
            reset.saturating_sub(now)
        );
        true
    }

    /// Read an answer. A refusal is an error, never data: its body has no
    /// items, which would pass for an empty list.
    pub(crate) async fn answer<E>(
        &self,
        label: &str,
        resp: http::Response<http_body_util::combinators::BoxBody<axum::body::Bytes, E>>,
    ) -> Result<Answer>
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        use http_body_util::BodyExt;
        let (parts, body) = resp.into_parts();
        let status = parts.status;
        self.watch_rate_limit(&parts.headers);
        let body = body
            .collect()
            .await
            .with_context(|| format!("{label}: failed to read the answer"))?
            .to_bytes();
        let body = String::from_utf8(body.to_vec())
            .with_context(|| format!("{label}: the answer is not valid UTF-8"))?;
        if let Some(limited) = rate_limited(status, &parts.headers) {
            let hint = if self.authenticated {
                ""
            } else {
                ": anonymous mode (60 req/h), add a github_token in Settings → Git providers for 5000 req/h"
            };
            return Err(anyhow::Error::new(limited).context(format!("{label}: rate limit{hint}")));
        }
        let absent = matches!(status, http::StatusCode::NOT_FOUND | http::StatusCode::GONE);
        if !status.is_success() && status != http::StatusCode::NOT_MODIFIED && !absent {
            anyhow::bail!(
                "{label}: HTTP {status}: {}",
                crate::pipelines::truncate(&body, 200)
            );
        }
        let header = |name| parts.headers.get(name).and_then(|v| v.to_str().ok());
        Ok(Answer {
            status,
            body,
            next: header("link").and_then(super::parse_link_next),
            etag: header("etag").map(String::from),
        })
    }

    /// Returns Err with a descriptive message when the client is unauthenticated.
    /// Pipelines that mutate the repo (label, comment, create PR) call this
    /// at the top of their function so the daemon logs why an action was
    /// skipped.
    pub fn require_auth(&self, action: &str) -> Result<()> {
        if !self.authenticated {
            anyhow::bail!(
                "{action}: GitHub auth required. Add a github_token (or GitHub App \
                 credentials) in Settings → Secrets, or set GITHUB_TOKEN."
            );
        }
        Ok(())
    }

    /// Check if a user is a collaborator (write access or above) on the repo.
    pub async fn is_collaborator(&self, username: &str) -> Result<bool> {
        // Validate username to prevent URL path injection
        if !username
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
        {
            anyhow::bail!("Invalid GitHub username: {username}");
        }
        let url = format!(
            "/repos/{}/{}/collaborators/{}/permission",
            self.owner, self.repo, username
        );

        let answer = self.get(&url, "github: collaborator check").await?;
        // 404 = not a collaborator.
        let json: serde_json::Value = serde_json::from_str(&answer.body).unwrap_or_default();
        let permission = json["permission"].as_str().unwrap_or("none");
        debug!("User {username} permission: {permission}");
        Ok(matches!(permission, "admin" | "write" | "maintain"))
    }

    /// Create a draft pull request, returns the PR number.
    pub async fn create_draft_pr(
        &self,
        title: &str,
        body: &str,
        head: &str,
        base: &str,
    ) -> Result<u64> {
        let pr_body = serde_json::json!({
            "title": title,
            "body": body,
            "head": head,
            "base": base,
            "draft": true,
        });

        let url = format!("/repos/{}/{}/pulls", self.owner, self.repo);

        let response_body = crate::retry::with_retry_writes("github: create draft PR", || async {
            let response = self
                .octocrab
                ._post(url.as_str(), Some(&pr_body))
                .await
                .context("Failed to create draft pull request")?;
            Ok(self.answer("github: create draft PR", response).await?.body)
        })
        .await?;

        let pr_json: serde_json::Value =
            serde_json::from_str(&response_body).context("Failed to parse create PR response")?;

        let number = pr_json["number"]
            .as_u64()
            .context("Missing PR number in response")?;

        Ok(number)
    }

    /// Repo languages (GitHub `/languages`), e.g. `["Rust", "TypeScript"]`.
    /// A signal for domain discovery. Best-effort: empty on error.
    pub async fn fetch_languages(&self) -> Result<Vec<String>> {
        let url = format!(
            "https://api.github.com/repos/{}/{}/languages",
            self.owner, self.repo
        );
        let resp = self._get_json(&url, "github: languages").await?;
        Ok(resp
            .as_object()
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default())
    }

    /// Top-level entries of the repo (dirs suffixed with `/`, plus root files
    /// like `package.json`, `Cargo.toml`). A structural signal for domain
    /// discovery. Best-effort.
    pub async fn fetch_root_entries(&self) -> Result<Vec<String>> {
        let url = format!(
            "https://api.github.com/repos/{}/{}/contents",
            self.owner, self.repo
        );
        let json = self._get_json(&url, "github: root contents").await?;
        let mut out = Vec::new();
        if let Some(arr) = json.as_array() {
            for e in arr {
                let name = e.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                if e.get("type").and_then(|v| v.as_str()) == Some("dir") {
                    out.push(format!("{name}/"));
                } else {
                    out.push(name.to_string());
                }
            }
        }
        Ok(out)
    }

    /// Whether the repo is private. Errors (no access, network) are returned
    /// as is: callers that gate publication must treat them as "private".
    pub async fn fetch_repo_private(&self) -> Result<bool> {
        self.repo_metadata().await?["private"]
            .as_bool()
            .context("github: repo metadata has no 'private' field")
    }

    pub async fn fetch_default_branch(&self) -> Result<Option<String>> {
        let repo = self.repo_metadata().await?;
        Ok(repo["default_branch"].as_str().map(String::from))
    }

    async fn repo_metadata(&self) -> Result<serde_json::Value> {
        let route = format!("/repos/{}/{}", self.owner, self.repo);
        let answer = self.get(&route, "github: repo metadata").await?;
        if !answer.status.is_success() {
            anyhow::bail!("github: repo metadata: HTTP {}", answer.status);
        }
        Ok(serde_json::from_str(&answer.body)?)
    }

    /// Blob sha of `path` on `branch` of `repo_full` (`owner/name`), or None
    /// when the file does not exist.
    async fn content_sha(
        &self,
        repo_full: &str,
        branch: &str,
        path: &str,
    ) -> Result<Option<String>> {
        let route = format!("/repos/{repo_full}/contents/{path}?ref={branch}");
        let answer = self.get(&route, "github: get contents").await?;
        if answer.status == http::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let v: serde_json::Value = serde_json::from_str(&answer.body)?;
        Ok(v.get("sha").and_then(|s| s.as_str()).map(String::from))
    }

    /// Create or update a file through the contents API (one commit).
    pub async fn put_file_content(
        &self,
        repo_full: &str,
        branch: &str,
        path: &str,
        content: &[u8],
        message: &str,
    ) -> Result<()> {
        use base64::Engine as _;
        self.require_auth("publish file")?;
        let sha = self.content_sha(repo_full, branch, path).await?;
        let mut body = serde_json::json!({
            "message": message,
            "content": base64::engine::general_purpose::STANDARD.encode(content),
            "branch": branch,
        });
        if let Some(sha) = sha {
            body["sha"] = serde_json::Value::String(sha);
        }
        let route = format!("/repos/{repo_full}/contents/{path}");
        // The sha of the replaced file makes it safe to send again.
        crate::retry::with_retry("github: put contents", || async {
            let resp = self
                .octocrab
                ._put(route.as_str(), Some(&body))
                .await
                .context("github: put contents")?;
            let status = resp.status();
            if !status.is_success() {
                let detail = self.octocrab.body_to_string(resp).await.unwrap_or_default();
                anyhow::bail!(
                    "github: put {repo_full}/{path}@{branch}: HTTP {status}: {}",
                    crate::pipelines::truncate(&detail, 200)
                );
            }
            Ok(())
        })
        .await
    }

    /// Delete a file through the contents API. `Ok(false)` if it was absent.
    pub async fn delete_file_content(
        &self,
        repo_full: &str,
        branch: &str,
        path: &str,
        message: &str,
    ) -> Result<bool> {
        self.require_auth("delete file")?;
        let Some(sha) = self.content_sha(repo_full, branch, path).await? else {
            return Ok(false);
        };
        let body = serde_json::json!({ "message": message, "sha": sha, "branch": branch });
        let route = format!("/repos/{repo_full}/contents/{path}");
        crate::retry::with_retry("github: delete contents", || async {
            let resp = self
                .octocrab
                ._delete(route.as_str(), Some(&body))
                .await
                .context("github: delete contents")?;
            let status = resp.status();
            if !status.is_success() {
                anyhow::bail!("github: delete {repo_full}/{path}@{branch}: HTTP {status}");
            }
            Ok(true)
        })
        .await
    }

    /// Small helper: GET a URL and parse the JSON body (null when absent).
    async fn _get_json(&self, url: &str, what: &'static str) -> Result<serde_json::Value> {
        let answer = self.get(url, what).await?;
        if !answer.status.is_success() {
            return Ok(serde_json::Value::Null);
        }
        Ok(serde_json::from_str(&answer.body).unwrap_or(serde_json::Value::Null))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_provider::github::GitHubProvider;
    use crate::git_provider::mock::{MockServer, Reply};

    fn install_crypto() {
        #[allow(deprecated)]
        rustls::crypto::ring::default_provider()
            .install_default()
            .ok();
    }

    /// GitHub at `server`, given one second to answer.
    fn github(server: &MockServer) -> GitHubProvider {
        install_crypto();
        let mut config = Config::default();
        config.sync.request_timeout_secs = 1;
        let octocrab = builder(&config).base_uri(server.url()).unwrap().build();
        GitHubProvider::with_octocrab(&config, octocrab.unwrap())
    }

    fn sent(server: &MockServer, method: &str) -> usize {
        let requests = server.requests();
        requests.iter().filter(|r| r.method == method).count()
    }

    /// GitHub can answer 502, or nothing, after it did the work.
    #[tokio::test]
    async fn a_creation_is_sent_once() {
        let bad = Reply::json(serde_json::json!({"message": "Bad Gateway"})).status(502);
        for reply in [bad.clone(), bad.delay_ms(5_000)] {
            let server = MockServer::start().await;
            for path in ["issues", "pulls", "pulls/5/reviews", "issues/5/assignees"] {
                server.on("POST", &format!("/repos/o/r/{path}"), reply.clone());
            }
            let gh = github(&server);
            let gh = gh.client();
            gh.create_issue("t", "b", &[]).await.unwrap_err();
            gh.create_pr("t", "b", "h", "main").await.unwrap_err();
            gh.create_draft_pr("t", "b", "h", "main").await.unwrap_err();
            gh.submit_review(5, "b", &[]).await.unwrap_err();
            assert_eq!(sent(&server, "POST"), 4);
        }
    }

    #[tokio::test]
    async fn a_read_is_retried_by_one_layer_only() {
        for reply in [Reply::text("").status(503), Reply::text("").delay_ms(5_000)] {
            let server = MockServer::start().await;
            server.on("GET", "/repos/o/r/pulls/5", reply);
            github(&server).client().fetch_pull(5).await.unwrap_err();
            // [retry] max_attempts, which other tests may raise to 5.
            assert!((3..=5).contains(&sent(&server, "GET")));
        }
    }

    #[tokio::test]
    async fn a_low_rate_limit_is_reported_once_per_reset() {
        install_crypto();
        let client = Client::new(&Config::default()).unwrap();
        let reported = |resource: &str, left: &str, reset: &str| {
            let mut headers = http::HeaderMap::new();
            for (name, value) in [
                ("resource", resource),
                ("remaining", left),
                ("reset", reset),
            ] {
                let name = format!("x-ratelimit-{name}");
                let name = http::HeaderName::from_bytes(name.as_bytes()).unwrap();
                headers.insert(name, value.parse().unwrap());
            }
            client.watch_rate_limit(&headers)
        };
        assert!(!reported("core", "4000", "10"));
        assert!(!reported("search", "29", "10"));
        assert!(reported("core", "99", "10"));
        assert!(!reported("core", "98", "10"));
        assert!(reported("core", "99", "20"));
    }

    #[tokio::test]
    async fn a_long_rate_limit_is_an_error_at_once() {
        let server = MockServer::start().await;
        let limited = Reply::json(serde_json::json!({"message": "API rate limit exceeded"}))
            .status(403)
            .header("x-ratelimit-remaining", "0")
            .header("x-ratelimit-reset", "99999999999");
        server.on("GET", "/repos/o/r/pulls/5", limited);
        let gh = github(&server);
        let error = gh.client().fetch_pull(5).await.unwrap_err();
        assert!(format!("{error:#}").contains("rate limit: refused for"));
        assert_eq!(sent(&server, "GET"), 1);
    }
}
