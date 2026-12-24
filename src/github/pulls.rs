use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::db::pulls::PullRequest;
use crate::git_provider::http::ci_bucket;
use crate::git_provider::OpenPullSignals;
use crate::git_provider::{CheckResult, CheckState, MergeOutcome};
use crate::github::Client;

/// A merged pull request with its merge date
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergedPullRequest {
    pub number: u64,
    pub title: String,
    pub body: Option<String>,
    pub author: Option<String>,
    pub labels: Vec<String>,
    pub merged_at: String,
    pub created_at: String,
}

/// Build a [`PullRequest`] from a GitHub API pull request JSON object.
fn parse_pull(pr: &serde_json::Value) -> PullRequest {
    let state = pr.get("state").and_then(|v| v.as_str()).unwrap_or("open");
    PullRequest {
        number: pr["number"].as_u64().unwrap_or(0),
        title: pr["title"].as_str().unwrap_or("").to_string(),
        body: pr.get("body").and_then(|v| v.as_str()).map(String::from),
        state: state.to_string(),
        labels: super::extract_labels(pr),
        author: super::extract_author(pr),
        head_sha: pr
            .get("head")
            .and_then(|h| h.get("sha"))
            .and_then(|v| v.as_str())
            .map(String::from),
        base_sha: pr
            .get("base")
            .and_then(|h| h.get("sha"))
            .and_then(|v| v.as_str())
            .map(String::from),
        head_ref: pr
            .get("head")
            .and_then(|h| h.get("ref"))
            .and_then(|v| v.as_str())
            .map(String::from),
        base_ref: pr
            .get("base")
            .and_then(|h| h.get("ref"))
            .and_then(|v| v.as_str())
            .map(String::from),
        mergeable: pr.get("mergeable").and_then(|v| v.as_bool()),
        ci_status: None,
        created_at: pr["created_at"].as_str().unwrap_or("").to_string(),
        updated_at: pr["updated_at"].as_str().unwrap_or("").to_string(),
        // Populated by the dedicated review-decision sync pass, not here.
        review_decision: None,
        review_decision_at: None,
        // GitHub's /pulls list carries no reactions — filled by the dedicated
        // fetch_pull_reactions / set_pull_reactions pass.
        reactions_plus1: 0,
    }
}

/// The merge box of every open PR. 2 points of the 5,000 an hour per 100 PRs.
const OPEN_PULLS: &str = "query($owner:String!,$name:String!,$cursor:String){\
    repository(owner:$owner,name:$name){pullRequests(states:OPEN,first:100,after:$cursor){\
    pageInfo{hasNextPage endCursor} \
    nodes{number mergeable reviewDecision reactions(content:THUMBS_UP){totalCount} \
    commits(last:1){nodes{commit{statusCheckRollup{state} status{state} \
    checkSuites(first:20){nodes{status conclusion}}}}}}}}}";

/// CI state of a GraphQL commit. The rollup can be null while the checks are
/// done (seen on wshm-dev/wshm): their suites and the commit statuses decide
/// then. A suite that stays queued says nothing.
fn ci_state(commit: &serde_json::Value) -> Option<&'static str> {
    if let Some(state) = commit["statusCheckRollup"]["state"].as_str() {
        return ci_bucket(state);
    }
    let suites = commit["checkSuites"]["nodes"].as_array();
    let states: Vec<_> = suites
        .into_iter()
        .flatten()
        .map(
            |suite| match (suite["status"].as_str()?, suite["conclusion"].as_str()) {
                ("IN_PROGRESS", _) => Some("pending"),
                (_, Some("SUCCESS")) => Some("success"),
                (_, Some("SKIPPED" | "NEUTRAL" | "STALE") | None) => None,
                _ => Some("failure"),
            },
        )
        .chain([commit["status"]["state"].as_str().and_then(ci_bucket)])
        .flatten()
        .collect();
    ["failure", "pending", "success"]
        .into_iter()
        .find(|state| states.contains(state))
}

/// `422 Unprocessable Entity: message` from an API error answer.
fn api_error(status: http::StatusCode, body: &str) -> String {
    let message = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|j| j["message"].as_str().map(String::from))
        .unwrap_or_default();
    format!("{status}: {message}")
}

/// Check run → [`CheckResult`]. Only `success` is green; an unknown
/// conclusion counts as a failure.
fn parse_check_run(run: &serde_json::Value) -> CheckResult {
    let state = match (run["status"].as_str(), run["conclusion"].as_str()) {
        (Some("completed"), Some("success")) => CheckState::Success,
        (Some("completed"), Some("skipped" | "neutral")) => CheckState::Skipped,
        (Some("completed"), _) => CheckState::Failure,
        _ => CheckState::Pending,
    };
    CheckResult {
        name: run["name"].as_str().unwrap_or("").to_string(),
        state,
        // The check run of a GitHub Actions job has the id of the job.
        log_id: run["id"].as_u64().filter(|_| {
            run["app"]["slug"].as_str() == Some("github-actions")
                && matches!(run["conclusion"].as_str(), Some("failure" | "timed_out"))
        }),
    }
}

/// Commit status → [`CheckResult`].
fn parse_status(status: &serde_json::Value) -> CheckResult {
    CheckResult {
        name: status["context"].as_str().unwrap_or("").to_string(),
        state: match status["state"].as_str() {
            Some("success") => CheckState::Success,
            Some("pending") => CheckState::Pending,
            _ => CheckState::Failure,
        },
        log_id: None,
    }
}

impl Client {
    /// Fetch merged pull requests, optionally filtering to those merged since a given ISO date.
    pub async fn fetch_merged_pulls(&self, since: Option<&str>) -> Result<Vec<MergedPullRequest>> {
        let mut all = Vec::with_capacity(128);
        let mut url = format!(
            "https://api.github.com/repos/{}/{}/pulls?state=closed&sort=updated&direction=desc&per_page={pp}",
            self.owner, self.repo, pp = super::GITHUB_PER_PAGE
        );
        let mut page = 1u32;

        loop {
            let (body, next) = self.get_page(&url, "github: list closed PRs").await?;
            let items = super::parse_json_array(&body, "closed pulls")?;

            let mut stop = false;
            for pr in &items {
                // Sorted by update: only an old update ends the scan. A PR
                // merged long ago can come first when someone comments on it.
                let before_cutoff = |date: &str| since.is_some_and(|cutoff| date < cutoff);
                if pr["updated_at"].as_str().is_some_and(before_cutoff) {
                    stop = true;
                    break;
                }
                // Only include actually merged PRs
                let merged_at = match pr.get("merged_at").and_then(|v| v.as_str()) {
                    Some(date) if !before_cutoff(date) => date.to_string(),
                    _ => continue,
                };

                all.push(MergedPullRequest {
                    number: pr["number"].as_u64().unwrap_or(0),
                    title: pr["title"].as_str().unwrap_or("").to_string(),
                    body: pr.get("body").and_then(|v| v.as_str()).map(String::from),
                    author: super::extract_author(pr),
                    labels: super::extract_labels(pr),
                    merged_at,
                    created_at: pr["created_at"].as_str().unwrap_or("").to_string(),
                });
            }

            if stop {
                break;
            }
            match next {
                Some(next) if page < self.max_pages => url = next,
                Some(_) => {
                    super::warn_list_cut("github: list closed PRs");
                    break;
                }
                None => break,
            }
            page += 1;
        }

        Ok(all)
    }

    pub async fn fetch_pulls(&self) -> Result<Vec<PullRequest>> {
        self.fetch_pulls_by_state("all").await
    }

    /// Fetch GitHub review decisions for every open PR via the Search API.
    ///
    /// Three bucket queries (`review:approved` / `review:changes-requested`
    /// / `review:required`) instead of one reviews call per PR, so the API
    /// cost stays bounded (3–30 requests) regardless of backlog size.
    /// Returns PR number → decision; open PRs absent from every bucket
    /// carry no decision (the DB layer clears them).
    pub async fn fetch_review_decisions(
        &self,
    ) -> Result<std::collections::HashMap<u64, Option<String>>> {
        let mut map = std::collections::HashMap::new();
        for (qualifier, decision) in [
            ("review:approved", "approved"),
            ("review:changes-requested", "changes_requested"),
            ("review:required", "review_required"),
        ] {
            for item in self.search_open_prs(qualifier).await? {
                if let Some(number) = item["number"].as_u64() {
                    map.insert(number, Some(decision.to_string()));
                }
            }
        }
        Ok(map)
    }

    /// Open PRs matching `qualifier`, from the Search API.
    async fn search_open_prs(&self, qualifier: &str) -> Result<Vec<serde_json::Value>> {
        let query = format!(
            "repo:{}/{} is:pr is:open {qualifier}",
            self.owner, self.repo
        );
        let mut found = Vec::new();
        // The Search API caps results at 1000 (10 pages of 100).
        for page in 1..=10u32 {
            let url = format!(
                "https://api.github.com/search/issues?q={}&per_page=100&page={page}",
                urlencoding::encode(query.trim_end())
            );
            let body = self.get(&url, "github: search open PRs").await?.body;
            let json: serde_json::Value =
                serde_json::from_str(&body).context("Failed to parse search response")?;
            let items = json["items"]
                .as_array()
                .context("GitHub search returned no items")?;
            found.extend(items.iter().cloned());
            if items.len() < 100 {
                break;
            }
        }
        Ok(found)
    }

    /// Fetch 👍 (+1) reaction counts for every open PR, number → count.
    ///
    /// GitHub's `/pulls` list endpoint carries no reactions, but the Search
    /// API returns a `reactions` object per item — so this mirrors
    /// `fetch_review_decisions` (same endpoint, retry, and 1000-result cap).
    /// Best-effort: callers treat a failure as "keep previous counts".
    pub async fn fetch_pull_reactions(&self) -> Result<std::collections::HashMap<u64, u32>> {
        let mut map = std::collections::HashMap::new();
        for item in self.search_open_prs("").await? {
            if let Some(number) = item["number"].as_u64() {
                let plus1 = item["reactions"]["+1"].as_u64().unwrap_or(0) as u32;
                map.insert(number, plus1);
            }
        }
        Ok(map)
    }

    /// Fetch combined CI status for every open PR, number → state.
    ///
    /// GitHub's `/pulls` list carries no CI info, and there's no per-PR
    /// combined-status endpoint worth calling N times over — mirrors
    /// `fetch_review_decisions`: three `status:*` Search API qualifiers,
    /// same endpoint/retry/1000-result cap, no extra request budget spent
    /// per PR. A PR matching none of the three (no commit statuses/check
    /// runs reported yet) is simply absent from the map.
    pub async fn fetch_ci_statuses(
        &self,
    ) -> Result<std::collections::HashMap<u64, Option<String>>> {
        let mut map = std::collections::HashMap::new();
        for (qualifier, state) in [
            ("status:success", "success"),
            ("status:failure", "failure"),
            ("status:pending", "pending"),
        ] {
            for item in self.search_open_prs(qualifier).await? {
                if let Some(number) = item["number"].as_u64() {
                    map.insert(number, Some(state.to_string()));
                }
            }
        }
        Ok(map)
    }

    /// Mergeable state, review decision, 👍 and CI of every open PR: one
    /// GraphQL request per 100 PRs. `Ok(None)` without a token, which GraphQL
    /// requires.
    pub async fn fetch_open_pull_signals(&self) -> Result<Option<OpenPullSignals>> {
        const WHAT: &str = "github: state of the open PRs";
        if !self.authenticated {
            return Ok(None);
        }
        let mut signals = OpenPullSignals::default();
        let mut ci = Some(std::collections::HashMap::new());
        let mut cursor: Option<String> = None;
        loop {
            let request = serde_json::json!({
                "query": OPEN_PULLS,
                "variables": {"owner": self.owner, "name": self.repo, "cursor": cursor},
            });
            let answer = crate::retry::with_retry(WHAT, || async {
                let resp = self.octocrab._post("/graphql", Some(&request)).await?;
                self.answer(WHAT, resp).await
            })
            .await?;
            let json: serde_json::Value = serde_json::from_str(&answer.body)?;
            for error in json["errors"].as_array().into_iter().flatten() {
                // A field the token may not read is null, with an error.
                let mut path = error["path"].as_array().into_iter().flatten();
                let ci_only = path.any(|field| {
                    let ci_fields = ["statusCheckRollup", "status", "checkSuites"];
                    field.as_str().is_some_and(|f| ci_fields.contains(&f))
                });
                let message = error["message"].as_str().unwrap_or("error");
                anyhow::ensure!(ci_only, "{WHAT}: {message}");
                ci = None;
            }
            let page = &json["data"]["repository"]["pullRequests"];
            let pulls = page["nodes"]
                .as_array()
                .with_context(|| format!("{WHAT}: no list in the answer"))?;
            for pr in pulls {
                let Some(number) = pr["number"].as_u64() else {
                    continue;
                };
                match pr["mergeable"].as_str() {
                    Some("MERGEABLE") => signals.mergeable.insert(number, true),
                    Some("CONFLICTING") => signals.mergeable.insert(number, false),
                    _ => None,
                };
                let decision = pr["reviewDecision"].as_str().map(str::to_ascii_lowercase);
                signals.review_decisions.insert(number, decision);
                let plus1 = pr["reactions"]["totalCount"].as_u64().unwrap_or(0);
                signals.reactions.insert(number, plus1 as u32);
                if let Some(ci) = &mut ci {
                    let state = ci_state(&pr["commits"]["nodes"][0]["commit"]);
                    ci.insert(number, state.map(String::from));
                }
            }
            cursor = page["pageInfo"]["endCursor"].as_str().map(String::from);
            if cursor.is_none() || page["pageInfo"]["hasNextPage"] != true {
                signals.ci_statuses = ci;
                return Ok(Some(signals));
            }
        }
    }

    /// Fetch pull requests filtered by state ("open", "closed", or "all").
    /// Used by incremental sync to fetch only open PRs (saves bandwidth).
    pub async fn fetch_pulls_by_state(&self, state: &str) -> Result<Vec<PullRequest>> {
        self.fetch_pulls_incremental(state, None).await
    }

    /// Incremental fetch: stops paginating once we hit PRs older than `since`.
    /// Combined with sort=updated direction=desc, this means we only download
    /// PRs that changed since the last sync. Forever incremental — no full re-fetch.
    ///
    /// `since` is an RFC3339 timestamp (e.g. "2026-04-01T00:00:00Z").
    /// If None, fetches all PRs (used for first-time sync).
    pub async fn fetch_pulls_incremental(
        &self,
        state: &str,
        since: Option<&str>,
    ) -> Result<Vec<PullRequest>> {
        let mut all_pulls = Vec::with_capacity(64);
        // sort=updated direction=desc → newest first → we can break early
        let mut url = format!(
            "https://api.github.com/repos/{}/{}/pulls?state={state}&sort=updated&direction=desc&per_page={pp}",
            self.owner, self.repo, pp = super::GITHUB_PER_PAGE
        );
        let mut page = 1u32;

        loop {
            let (body, next) = self.get_page(&url, "github: list PRs").await?;
            let items = super::parse_json_array(&body, "pulls")?;

            let mut should_stop = false;

            for pr in &items {
                // Forever-incremental: stop if this PR is older than `since`
                if let Some(since_ts) = since {
                    let updated_at = pr["updated_at"].as_str().unwrap_or("");
                    if updated_at < since_ts {
                        should_stop = true;
                        break;
                    }
                }

                all_pulls.push(parse_pull(pr));
            }

            if should_stop {
                break; // Hit a PR older than since
            }
            match next {
                Some(next) if page < self.max_pages => url = next,
                Some(_) => {
                    super::warn_list_cut("github: list PRs");
                    break;
                }
                None => break,
            }
            page += 1;
        }

        Ok(all_pulls)
    }

    /// Fetch mergeable status for a single PR (requires individual API call)
    pub async fn fetch_pr_mergeable(&self, number: u64) -> Result<Option<bool>> {
        Ok(self.fetch_pull(number).await?.and_then(|pr| pr.mergeable))
    }

    /// Fetch a single pull request by number from the canonical (strongly
    /// consistent) `/pulls/{number}` endpoint.
    ///
    /// Mirrors [`Client::fetch_issue`]: the list endpoint is served from a
    /// replicated index that lags PR creation by a few seconds, so a sync
    /// triggered right after a `pull_request.opened` webhook can miss the
    /// brand-new PR and surface "PR #N not found in cache" at analysis time.
    /// The single-PR endpoint always reflects the latest state.
    ///
    /// Returns `Ok(None)` when the PR was deleted/transferred (404).
    pub async fn fetch_pull(&self, number: u64) -> Result<Option<PullRequest>> {
        let url = format!("/repos/{}/{}/pulls/{number}", self.owner, self.repo);

        let answer = self.get(&url, "github: fetch PR").await?;
        if !answer.status.is_success() {
            return Ok(None);
        }
        let item: serde_json::Value =
            serde_json::from_str(&answer.body).context("Failed to parse PR JSON")?;
        Ok(Some(parse_pull(&item)))
    }

    pub async fn fetch_pr_diff(&self, number: u64) -> Result<String> {
        // Use the raw diff endpoint for actual unified diff content
        self.fetch_pr_diff_raw(number).await
    }

    /// Fetch the raw unified diff for a PR.
    ///
    /// Goes through the authenticated `api.github.com` REST endpoint (content
    /// negotiation via the diff media type), not the public
    /// `github.com/.../pull/N.diff` URL — that URL lives on GitHub's main web
    /// domain rather than its API, which some network paths (this app's own
    /// production cluster included) reach far less reliably than
    /// `api.github.com`, and it also bypasses whatever auth/rate-limit
    /// headroom the GitHub App installation token gives us.
    pub async fn fetch_pr_diff_raw(&self, number: u64) -> Result<String> {
        let route = format!("/repos/{}/{}/pulls/{number}", self.owner, self.repo);
        let mut headers = http::header::HeaderMap::new();
        headers.insert(
            http::header::ACCEPT,
            http::header::HeaderValue::from_static("application/vnd.github.v3.diff"),
        );
        let answer = self
            .get_with(&route, "github: fetch PR diff", headers)
            .await?;
        if !answer.status.is_success() {
            anyhow::bail!(
                "Failed to fetch diff for PR #{number}: HTTP {}",
                answer.status
            );
        }
        Ok(answer.body)
    }

    /// Set a commit status (`POST /repos/{o}/{r}/statuses/{sha}`).
    pub async fn set_commit_status(
        &self,
        sha: &str,
        status: &crate::git_provider::CommitStatus,
    ) -> Result<()> {
        let url = format!(
            "https://api.github.com/repos/{}/{}/statuses/{sha}",
            self.owner, self.repo
        );
        let body = serde_json::json!({
            "state": status.state.as_str(),
            "context": status.context,
            "description": crate::git_provider::status_description(&status.description),
        });
        // Idempotent per (sha, context): a retry replaces the same status.
        crate::retry::with_retry("github: set commit status", || async {
            let response = self
                .octocrab
                ._post(&url, Some(&body))
                .await
                .with_context(|| format!("Failed to set commit status on {sha}"))?;
            let status = response.status();
            if !status.is_success() {
                let body = self.octocrab.body_to_string(response).await?;
                anyhow::bail!("Failed to set commit status on {sha}: {status} {body}");
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
    }

    /// GET a JSON document, any answer other than 2xx being an error.
    async fn get_ok(&self, url: &str, what: &str) -> Result<serde_json::Value> {
        let body = crate::retry::with_retry(&format!("github: {what}"), || async {
            let resp = self
                .octocrab
                ._get(url)
                .await
                .with_context(|| format!("Failed to read the {what}"))?;
            let status = resp.status();
            let body = self
                .octocrab
                .body_to_string(resp)
                .await
                .with_context(|| format!("Failed to read the {what} response body"))?;
            if !status.is_success() {
                anyhow::bail!("Failed to read the {what}: {}", api_error(status, &body));
            }
            Ok::<_, anyhow::Error>(body)
        })
        .await?;
        serde_json::from_str(&body).with_context(|| format!("Failed to parse the {what}"))
    }

    /// Check runs (GitHub Actions, apps) and commit statuses of `sha`.
    pub async fn fetch_checks(&self, sha: &str) -> Result<Vec<CheckResult>> {
        let mut out = Vec::new();
        for (path, list, what, parse) in [
            (
                "check-runs",
                "check_runs",
                "check runs",
                parse_check_run as fn(&serde_json::Value) -> CheckResult,
            ),
            ("status", "statuses", "commit statuses", parse_status),
        ] {
            let mut seen = 0;
            // 10 pages of 100 is the most GitHub returns for check runs.
            for page in 1..=10u32 {
                let url = format!(
                    "/repos/{}/{}/commits/{sha}/{path}?per_page=100&page={page}",
                    self.owner, self.repo
                );
                let json = self.get_ok(&url, what).await?;
                let items = json[list]
                    .as_array()
                    .with_context(|| format!("GitHub returned no list of {what}"))?;
                seen += items.len() as u64;
                out.extend(items.iter().map(parse));
                let total = json["total_count"].as_u64().unwrap_or(0);
                if seen >= total {
                    break;
                }
                // A check that was not read must not pass for a green one.
                if items.is_empty() || page == 10 {
                    anyhow::bail!("GitHub returned {seen} of {total} {what}");
                }
            }
        }
        Ok(out)
    }

    /// Log of a GitHub Actions job, empty when there is none. GitHub answers with a redirect to a
    /// signed URL on another host, where the token is not sent.
    pub async fn fetch_job_log(&self, job: u64) -> Result<String> {
        use http_body_util::BodyExt;
        let url = format!(
            "/repos/{}/{}/actions/jobs/{job}/logs",
            self.owner, self.repo
        );
        crate::retry::with_retry("github: job log", || async {
            let resp = self.octocrab._get(url.as_str()).await?;
            let resp = self.octocrab.follow_location_to_data(resp).await?;
            let status = resp.status();
            let body = resp.into_body().collect().await?.to_bytes();
            let text = String::from_utf8_lossy(&body).into_owned();
            match status.as_u16() {
                // The job never got a machine, or its log has expired.
                404 | 410 => Ok(String::new()),
                _ if status.is_success() => Ok(text),
                _ => anyhow::bail!("{}", api_error(status, &text)),
            }
        })
        .await
        .with_context(|| format!("Failed to read the log of job {job}"))
    }

    /// Merge a PR (`PUT /repos/{o}/{r}/pulls/{n}/merge`), pinned to `sha`:
    /// GitHub answers 409 when the head moved. `method` is `merge`,
    /// `squash` or `rebase`.
    pub async fn merge_pr(
        &self,
        number: u64,
        sha: Option<&str>,
        method: &str,
    ) -> Result<MergeOutcome> {
        self.require_auth("merge")?;
        let sha = sha
            .filter(|s| !s.is_empty())
            .with_context(|| format!("PR #{number}: merge refused, no scored head"))?;
        let url = format!("/repos/{}/{}/pulls/{number}/merge", self.owner, self.repo);
        let body = serde_json::json!({ "sha": sha, "merge_method": method });
        // Not re-issued after a failure: the merge may have happened anyway.
        // The PR then says what really happened.
        match self.put_merge(&url, &body).await {
            Ok(true) => Ok(MergeOutcome::Merged),
            Ok(false) => Ok(MergeOutcome::NotMerged),
            Err(e) => {
                if self.is_merged(&url).await {
                    tracing::warn!(
                        "github: merge of PR #{number} answered an error but the PR is merged: {e:#}"
                    );
                    return Ok(MergeOutcome::Merged);
                }
                Err(e).with_context(|| format!("GitHub: merging PR #{number} (not merged)"))
            }
        }
    }

    async fn put_merge(&self, url: &str, body: &serde_json::Value) -> Result<bool> {
        let resp = self.octocrab._put(url, Some(body)).await?;
        let status = resp.status();
        let text = self.octocrab.body_to_string(resp).await?;
        if !status.is_success() {
            anyhow::bail!("{}", api_error(status, &text));
        }
        let json: serde_json::Value = serde_json::from_str(&text)?;
        Ok(json["merged"].as_bool() == Some(true))
    }

    /// `GET .../merge` answers 204 for a merged PR and 404 otherwise.
    async fn is_merged(&self, url: &str) -> bool {
        matches!(self.get(url, "github: is it merged").await, Ok(a) if a.status.as_u16() == 204)
    }

    /// Approving reviews of a PR (latest review per reviewer).
    pub async fn fetch_pr_approvals(
        &self,
        number: u64,
    ) -> Result<Vec<crate::git_provider::PrApproval>> {
        let mut reviews: Vec<serde_json::Value> = Vec::new();
        // 10 pages of 100 reviews is far beyond any real PR.
        for page in 1..=10u32 {
            let url = format!(
                "/repos/{}/{}/pulls/{number}/reviews?per_page=100&page={page}",
                self.owner, self.repo
            );
            let body = self.get(&url, "github: list PR reviews").await?.body;
            let items = super::parse_json_array(&body, "PR reviews")?;
            let n = items.len();
            reviews.extend(items);
            if n < 100 {
                break;
            }
        }
        Ok(crate::git_provider::approvals_from_reviews(&reviews))
    }

    /// Submit a review with inline comments on a PR
    pub async fn submit_review(
        &self,
        number: u64,
        body: &str,
        comments: &[(String, u64, String)], // (path, line, body)
    ) -> Result<()> {
        let review_comments: Vec<serde_json::Value> = comments
            .iter()
            .map(|(path, line, comment_body)| {
                serde_json::json!({
                    "path": path,
                    "line": line,
                    "body": comment_body,
                })
            })
            .collect();

        let event = "COMMENT";

        let review_body = serde_json::json!({
            "body": body,
            "event": event,
            "comments": review_comments,
        });

        let url = format!("/repos/{}/{}/pulls/{number}/reviews", self.owner, self.repo);

        let answer = crate::retry::with_retry_writes("github: submit review", || async {
            let response = self
                .octocrab
                ._post(url.as_str(), Some(&review_body))
                .await
                .with_context(|| format!("Failed to submit review on PR #{number}"))?;
            self.answer("github: submit review", response).await
        })
        .await?;
        if !answer.status.is_success() {
            anyhow::bail!("Failed to submit review: PR #{number} not found");
        }
        Ok(())
    }

    /// Create a new pull request, returns the PR number
    pub async fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> Result<u64> {
        let pr_body = serde_json::json!({
            "title": title,
            "body": body,
            "head": head,
            "base": base,
        });

        let url = format!("/repos/{}/{}/pulls", self.owner, self.repo);

        let response_body = crate::retry::with_retry_writes("github: create PR", || async {
            let response = self
                .octocrab
                ._post(url.as_str(), Some(&pr_body))
                .await
                .context("Failed to create pull request")?;
            Ok(self.answer("github: create PR", response).await?.body)
        })
        .await?;

        let pr_json: serde_json::Value =
            serde_json::from_str(&response_body).context("Failed to parse create PR response")?;

        let number = pr_json["number"]
            .as_u64()
            .context("Missing PR number in response")?;

        Ok(number)
    }

    pub async fn label_pr(&self, number: u64, labels: &[String]) -> Result<()> {
        crate::retry::with_retry("github: label PR", || async {
            self.octocrab
                .issues(&self.owner, &self.repo)
                .add_labels(number, labels)
                .await
                .with_context(|| format!("Failed to label PR #{number}"))?;
            Ok::<_, anyhow::Error>(())
        })
        .await
    }

    /// Post or update a wshm comment on a PR.
    /// Delegates to comment_issue since GitHub uses the same API for both.
    pub async fn comment_pr(&self, number: u64, body: &str) -> Result<()> {
        self.comment_issue(number, body).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers read on wshm-dev/wshm.
    #[test]
    fn ci_state_reads_real_commits() {
        let state = |v: serde_json::Value| ci_state(&v);
        let suite = |status: &str, conclusion: Option<&str>| {
            serde_json::json!({"statusCheckRollup": null, "status": null, "checkSuites":
                {"nodes": [{"status": status, "conclusion": conclusion}]}})
        };
        let rollup = |s: &str| serde_json::json!({"statusCheckRollup": {"state": s}});
        assert_eq!(state(rollup("SUCCESS")), Some("success"));
        assert_eq!(state(rollup("PENDING")), Some("pending"));
        // One cancelled check, four green ones.
        assert_eq!(state(rollup("FAILURE")), Some("failure"));
        // No rollup, five green checks over REST.
        assert_eq!(state(suite("COMPLETED", Some("SUCCESS"))), Some("success"));
        assert_eq!(
            state(suite("COMPLETED", Some("CANCELLED"))),
            Some("failure")
        );
        assert_eq!(state(suite("IN_PROGRESS", None)), Some("pending"));
        // An app whose checks never start.
        assert_eq!(state(suite("QUEUED", None)), None);
        let status = serde_json::json!({"status": {"state": "ERROR"}});
        assert_eq!(state(status), Some("failure"));
    }

    #[test]
    fn test_parse_pull_builds_pull_request() {
        let item = serde_json::json!({
            "number": 42,
            "title": "Add feature",
            "body": "description",
            "state": "open",
            "labels": [{ "name": "enhancement" }],
            "user": { "login": "octocat" },
            "head": { "sha": "abc123", "ref": "feature" },
            "base": { "sha": "def456", "ref": "main" },
            "mergeable": true,
            "created_at": "2026-05-01T00:00:00Z",
            "updated_at": "2026-05-02T00:00:00Z",
        });
        let pr = parse_pull(&item);
        assert_eq!(pr.number, 42);
        assert_eq!(pr.title, "Add feature");
        assert_eq!(pr.state, "open");
        assert_eq!(pr.labels, vec!["enhancement".to_string()]);
        assert_eq!(pr.author.as_deref(), Some("octocat"));
        assert_eq!(pr.head_sha.as_deref(), Some("abc123"));
        assert_eq!(pr.base_ref.as_deref(), Some("main"));
        assert_eq!(pr.mergeable, Some(true));
    }

    #[test]
    fn test_parse_pull_handles_missing_optionals() {
        // A freshly opened PR may have null mergeable and no body.
        let item = serde_json::json!({
            "number": 43,
            "title": "Draft",
            "state": "open",
            "head": { "sha": "aaa", "ref": "wip" },
            "base": { "sha": "bbb", "ref": "develop" },
            "created_at": "2026-05-01T00:00:00Z",
            "updated_at": "2026-05-01T00:00:00Z",
        });
        let pr = parse_pull(&item);
        assert_eq!(pr.number, 43);
        assert_eq!(pr.body, None);
        assert_eq!(pr.mergeable, None);
        assert!(pr.labels.is_empty());
    }
}
