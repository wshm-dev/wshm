use anyhow::{Context, Result};
use octocrab::models::{AppId, InstallationId};
use octocrab::service::middleware::retry::RetryConfig;
use octocrab::Octocrab;
use tracing::debug;

use crate::config::Config;

pub struct Client {
    pub octocrab: Octocrab,
    /// Same client without octocrab's own retry, which sends any request
    /// again after a 5xx, a create included. For the calls that must not
    /// run twice: creates and merges.
    pub(crate) once: Octocrab,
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
}

/// Build the `Octocrab` auth layer: GitHub App (self-refreshing installation
/// token, preferred for an unattended bot) if fully configured, else a
/// static personal/legacy token, else anonymous. Returns whether the
/// resulting client is authenticated. `retry` is octocrab's own retry, under
/// the one of `crate::retry`.
fn build_octocrab(config: &Config, retry: RetryConfig) -> Result<(Octocrab, bool)> {
    if let Some(app_auth) = config.github_app_auth_optional() {
        let key = jsonwebtoken::EncodingKey::from_rsa_pem(app_auth.private_key_pem.as_bytes())
            .context(
                "Invalid GitHub App private key (expected a PEM-encoded RSA key, \
                 e.g. the .pem file GitHub gives you when you generate a private key \
                 for the App)",
            )?;
        let app_client = Octocrab::builder()
            .app(AppId(app_auth.app_id), key)
            .add_retry_config(retry)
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
    let mut builder = Octocrab::builder().add_retry_config(retry);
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
        let (octocrab, authenticated) = build_octocrab(config, RetryConfig::Simple(3))?;
        let (once, _) = build_octocrab(config, RetryConfig::None)?;
        if !authenticated {
            tracing::warn!(
                target: "wshm_core::github",
                "GitHub client built without a token — anonymous mode (60 req/h, public repos read-only). \
                 Add a token in Settings → Secrets for full functionality."
            );
        }

        let http = reqwest::Client::builder()
            .user_agent("wshm")
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .context("Failed to create HTTP client")?;

        Ok(Self {
            octocrab,
            once,
            owner: config.repo_owner.clone(),
            repo: config.repo_name.clone(),
            comment_marker: config.branding.comment_marker(),
            http,
            authenticated,
        })
    }

    /// Send the calls that use a relative URL to `base`.
    #[cfg(test)]
    pub(crate) fn redirect(&mut self, base: &str) {
        let build = |retry| {
            Octocrab::builder()
                .add_retry_config(retry)
                .base_uri(base)
                .expect("base uri")
                .personal_token("t".to_string())
                .build()
                .expect("octocrab")
        };
        self.octocrab = build(RetryConfig::Simple(3));
        self.once = build(RetryConfig::None);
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
        crate::retry::with_retry(label, || async {
            let response = self
                .octocrab
                ._get(url)
                .await
                .with_context(|| format!("Failed to fetch {label}"))?;
            let next = response
                .headers()
                .get("link")
                .and_then(|v| v.to_str().ok())
                .and_then(super::parse_link_next);
            let body = self
                .octocrab
                .body_to_string(response)
                .await
                .with_context(|| format!("Failed to read {label} response body"))?;
            Ok((body, next))
        })
        .await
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

        // Retry transient transport failures; a 404 (not a collaborator)
        // is classified as permanent and falls through to the match below.
        let response = crate::retry::with_retry("github: collaborator check", || async {
            let resp = self.octocrab._get(&url).await?;
            let body = self.octocrab.body_to_string(resp).await?;
            Ok::<_, anyhow::Error>(body)
        })
        .await;

        match response {
            Ok(body) => {
                let json: serde_json::Value = serde_json::from_str(&body).unwrap_or_else(|e| {
                    tracing::warn!("Failed to parse collaborator JSON: {e}");
                    serde_json::Value::default()
                });
                let permission = json["permission"].as_str().unwrap_or("none");
                debug!("User {username} permission: {permission}");
                Ok(matches!(permission, "admin" | "write" | "maintain"))
            }
            Err(e) => {
                let err_str = format!("{e}");
                if err_str.contains("404") {
                    // 404 = not a collaborator
                    Ok(false)
                } else {
                    tracing::warn!("Failed to check collaborator status for {username}: {e}");
                    Err(anyhow::anyhow!(
                        "Failed to check collaborator status for {username}: {e}"
                    ))
                }
            }
        }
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

        // Connect-only retry: re-issuing after a post-send EOF would create
        // a duplicate draft PR.
        let response_body =
            crate::retry::with_retry_connect_only("github: create draft PR", || async {
                let response = self
                    .once
                    ._post(url.as_str(), Some(&pr_body))
                    .await
                    .context("Failed to create draft pull request")?;
                self.octocrab
                    .body_to_string(response)
                    .await
                    .context("Failed to read create PR response")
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
        let route = format!("/repos/{}/{}", self.owner, self.repo);
        let resp = self
            .octocrab
            ._get(route.as_str())
            .await
            .context("github: repo metadata")?;
        let status = resp.status();
        let body = self.octocrab.body_to_string(resp).await?;
        if !status.is_success() {
            anyhow::bail!("github: repo metadata: HTTP {status}");
        }
        let v: serde_json::Value = serde_json::from_str(&body)?;
        v.get("private")
            .and_then(|p| p.as_bool())
            .context("github: repo metadata has no 'private' field")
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
        let resp = self
            .octocrab
            ._get(route.as_str())
            .await
            .context("github: get contents")?;
        let status = resp.status();
        let body = self.octocrab.body_to_string(resp).await?;
        if status == http::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            anyhow::bail!("github: get {repo_full}/{path}@{branch}: HTTP {status}");
        }
        let v: serde_json::Value = serde_json::from_str(&body)?;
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
    }

    /// Small helper: GET a URL and parse the JSON body.
    async fn _get_json(&self, url: &str, what: &'static str) -> Result<serde_json::Value> {
        let body = crate::retry::with_retry(what, || async {
            let resp = self
                .octocrab
                ._get(url)
                .await
                .with_context(|| format!("{what}: request failed"))?;
            self.octocrab
                .body_to_string(resp)
                .await
                .with_context(|| format!("{what}: read body"))
        })
        .await?;
        Ok(serde_json::from_str(&body).unwrap_or(serde_json::Value::Null))
    }
}
