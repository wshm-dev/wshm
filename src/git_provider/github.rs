use std::collections::HashMap;

use anyhow::Result;
use async_trait::async_trait;

use crate::config::Config;
use crate::db::issues::Issue;
use crate::db::pulls::PullRequest;
use crate::github::Client;

use super::{Capability, CommentRef, GitProvider, MergedPr, Thread};

/// GitHub provider — a thin delegate over the octocrab-based [`Client`], so
/// GitHub behaviour (endpoints, retries, pagination, auth incl. GitHub App)
/// is exactly the historical one. Issues and PRs share GitHub's issue API
/// for labels, assignees and comments, hence the identical delegations.
pub struct GitHubProvider {
    client: Client,
    /// Token owner's login, resolved once (only used to recognise the bot's
    /// own tagged comments; not exposed as `self_username` so the
    /// slash-command self-guard keeps its historical GitHub behaviour).
    me: tokio::sync::OnceCell<String>,
    /// `[queue] strategy` is `rebase` (else a merge commit; squash is asked
    /// for by the caller).
    rebase: bool,
}

impl GitHubProvider {
    pub fn new(config: &Config) -> Result<Self> {
        Ok(Self {
            client: Client::new(config)?,
            me: tokio::sync::OnceCell::new(),
            rebase: config.queue.strategy.eq_ignore_ascii_case("rebase"),
        })
    }

    /// Client of repo `o/r` whose requests are answered by `octocrab`.
    #[cfg(test)]
    pub(crate) fn with_octocrab(config: &Config, octocrab: octocrab::Octocrab) -> Self {
        #[allow(deprecated)]
        rustls::crypto::ring::default_provider()
            .install_default()
            .ok();
        let mut provider = Self::new(config).expect("client");
        provider.client.octocrab = octocrab;
        provider.client.owner = "o".into();
        provider.client.repo = "r".into();
        provider.client.authenticated = true;
        provider
    }

    /// Provider whose API calls with a relative URL go to `base`.
    #[cfg(test)]
    pub(crate) fn for_tests(base: &str, strategy: &str) -> Self {
        let mut config = Config {
            repo_owner: "o".into(),
            repo_name: "r".into(),
            ..Config::default()
        };
        config.queue.strategy = strategy.into();
        #[allow(deprecated)]
        rustls::crypto::ring::default_provider()
            .install_default()
            .ok();
        let mut p = Self::new(&config).expect("client");
        p.client.redirect(base);
        p
    }

    async fn token_login(&self) -> Option<String> {
        if !self.client.authenticated {
            return None;
        }
        self.me
            .get_or_try_init(|| async {
                crate::retry::with_retry("github: token owner", || async {
                    Ok(self.client.octocrab.current().user().await?.login)
                })
                .await
            })
            .await
            .map_err(|e| tracing::warn!("github: cannot resolve the token owner: {e:#}"))
            .ok()
            .cloned()
    }

    /// Access the underlying client.
    pub fn client(&self) -> &Client {
        &self.client
    }
}

#[async_trait]
impl GitProvider for GitHubProvider {
    fn provider_name(&self) -> &str {
        "github"
    }

    fn repo_slug(&self) -> String {
        format!("{}/{}", self.client.owner, self.client.repo)
    }

    fn comment_marker(&self) -> &str {
        &self.client.comment_marker
    }

    fn is_authenticated(&self) -> bool {
        self.client.authenticated
    }

    fn supports(&self, cap: Capability) -> bool {
        // GitHub renders ```mermaid in issues, PRs and comments:
        // https://docs.github.com/en/get-started/writing-on-github/working-with-advanced-formatting/creating-diagrams
        match cap {
            Capability::Mermaid
            | Capability::ReviewDecisions
            | Capability::Reactions
            | Capability::CiStatus
            | Capability::CommitStatus
            | Capability::PrApprovals
            | Capability::Merge
            | Capability::Checks => true,
            // The poller uses the events API instead.
            Capability::CommentPolling => false,
        }
    }

    fn as_github(&self) -> Option<&Client> {
        Some(&self.client)
    }

    async fn fetch_issues(&self, since: Option<&str>) -> Result<Vec<Issue>> {
        self.client.fetch_issues(since).await
    }

    async fn fetch_all_issues(&self, since: Option<&str>) -> Result<Vec<Issue>> {
        self.client.fetch_all_issues(since).await
    }

    async fn fetch_issue_changes(&self, since: &str) -> Result<super::IssueChanges> {
        self.client.fetch_issue_changes(since).await
    }

    async fn fetch_issue(&self, number: u64) -> Result<Option<Issue>> {
        self.client.fetch_issue(number).await
    }

    async fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> Result<u64> {
        self.client.create_issue(title, body, labels).await
    }

    async fn close_issue(&self, number: u64) -> Result<()> {
        self.client.close_issue(number).await
    }

    async fn close_issue_not_planned(&self, number: u64) -> Result<()> {
        self.client.close_issue_not_planned(number).await
    }

    async fn label_issue(&self, number: u64, labels: &[String]) -> Result<()> {
        self.client.label_issue(number, labels).await
    }

    async fn remove_label(&self, number: u64, label: &str) -> Result<()> {
        self.client.remove_label(number, label).await
    }

    async fn add_assignees(&self, number: u64, assignees: &[String]) -> Result<()> {
        self.client.add_assignees(number, assignees).await
    }

    async fn comment_issue(&self, number: u64, body: &str) -> Result<()> {
        self.client.comment_issue(number, body).await
    }

    async fn fetch_pulls(&self) -> Result<Vec<PullRequest>> {
        self.client.fetch_pulls().await
    }

    async fn fetch_pulls_incremental(
        &self,
        state: &str,
        since: Option<&str>,
    ) -> Result<Vec<PullRequest>> {
        self.client.fetch_pulls_incremental(state, since).await
    }

    async fn fetch_pull(&self, number: u64) -> Result<Option<PullRequest>> {
        self.client.fetch_pull(number).await
    }

    async fn fetch_pr_mergeable(&self, number: u64) -> Result<Option<bool>> {
        self.client.fetch_pr_mergeable(number).await
    }

    async fn fetch_pr_diff(&self, number: u64) -> Result<String> {
        self.client.fetch_pr_diff(number).await
    }

    async fn fetch_merged_pulls(&self, since: Option<&str>) -> Result<Vec<MergedPr>> {
        self.client.fetch_merged_pulls(since).await
    }

    async fn fetch_review_decisions(&self) -> Result<HashMap<u64, Option<String>>> {
        self.client.fetch_review_decisions().await
    }

    async fn fetch_pull_reactions(&self) -> Result<HashMap<u64, u32>> {
        self.client.fetch_pull_reactions().await
    }

    async fn fetch_ci_statuses(&self) -> Result<HashMap<u64, Option<String>>> {
        self.client.fetch_ci_statuses().await
    }

    async fn fetch_open_pull_signals(&self) -> Result<Option<super::OpenPullSignals>> {
        self.client.fetch_open_pull_signals().await
    }

    async fn fetch_checks(&self, sha: &str) -> Result<Vec<super::CheckResult>> {
        self.client.fetch_checks(sha).await
    }

    async fn fetch_check_log(&self, log_id: u64) -> Result<String> {
        self.client.fetch_job_log(log_id).await
    }

    async fn set_commit_status(&self, sha: &str, status: &super::CommitStatus) -> Result<()> {
        self.client.set_commit_status(sha, status).await
    }

    async fn fetch_pr_approvals(&self, number: u64) -> Result<Vec<super::PrApproval>> {
        self.client.fetch_pr_approvals(number).await
    }

    async fn merge_pr(
        &self,
        number: u64,
        sha: Option<&str>,
        squash: bool,
    ) -> Result<super::MergeOutcome> {
        let method = match (squash, self.rebase) {
            (true, _) => "squash",
            (false, true) => "rebase",
            (false, false) => "merge",
        };
        self.client.merge_pr(number, sha, method).await
    }

    async fn fetch_pr_approvers(&self, number: u64) -> Result<Vec<String>> {
        // Only approvals of the current head: GitHub keeps the older ones
        // unless the branch protection dismisses them on push.
        let head = self
            .client
            .fetch_pull(number)
            .await?
            .and_then(|pr| pr.head_sha)
            .filter(|s| !s.is_empty());
        Ok(self
            .client
            .fetch_pr_approvals(number)
            .await?
            .into_iter()
            .filter(|a| !a.bot && head.is_some() && a.commit_sha == head)
            .map(|a| a.login)
            .collect())
    }

    async fn label_pr(&self, number: u64, labels: &[String]) -> Result<()> {
        self.client.label_pr(number, labels).await
    }

    async fn remove_pr_label(&self, number: u64, label: &str) -> Result<()> {
        self.client.remove_label(number, label).await
    }

    async fn add_pr_assignees(&self, number: u64, assignees: &[String]) -> Result<()> {
        self.client.add_assignees(number, assignees).await
    }

    async fn comment_pr(&self, number: u64, body: &str) -> Result<()> {
        self.client.comment_pr(number, body).await
    }

    async fn submit_review(
        &self,
        pr_number: u64,
        body: &str,
        comments: &[(String, u64, String)],
    ) -> Result<()> {
        self.client.submit_review(pr_number, body, comments).await
    }

    async fn create_pr(
        &self,
        title: &str,
        body: &str,
        head: &str,
        base: &str,
        draft: bool,
    ) -> Result<u64> {
        if draft {
            self.client.create_draft_pr(title, body, head, base).await
        } else {
            self.client.create_pr(title, body, head, base).await
        }
    }

    async fn find_comment_with_marker(
        &self,
        thread: Thread,
        marker: &str,
    ) -> Result<Option<CommentRef>> {
        Ok(self
            .client
            .find_wshm_comment(thread.number(), marker)
            .await?
            .map(|id| CommentRef {
                thread,
                id,
                parent_id: None,
            }))
    }

    async fn update_comment(&self, comment: &CommentRef, body: &str) -> Result<()> {
        self.client.update_comment(comment.id, body).await
    }

    async fn delete_comment(&self, comment: &CommentRef) -> Result<()> {
        self.client.delete_comment(comment.id).await
    }

    async fn upsert_tagged_comment(&self, number: u64, tag: &str, body: &str) -> Result<()> {
        let me = self.token_login().await;
        self.client
            .upsert_tagged_comment(number, tag, body, me.as_deref())
            .await
    }

    async fn is_collaborator(&self, username: &str) -> Result<bool> {
        self.client.is_collaborator(username).await
    }

    async fn fetch_repo_private(&self) -> Result<bool> {
        self.client.fetch_repo_private().await
    }

    async fn fetch_default_branch(&self) -> Result<Option<String>> {
        self.client.fetch_default_branch().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_provider::mock::{MockServer, Reply};

    /// GitHub updates a PR a moment after its merge: the merge is before the
    /// update the last pass stopped at, and still has to be found.
    #[tokio::test]
    async fn a_merge_just_before_the_cutoff_is_found() {
        let github = std::sync::Arc::new(crate::github::fake::FakeGitHub::new(0, 1, 0));
        let updated = github.items.lock().unwrap()[0].updated;
        let since = updated.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let found = github
            .forge()
            .fetch_merged_pulls(Some(&since))
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert!(found[0].merged_at < since);
    }

    /// GitHub redirects to a signed URL on another host: the token must not
    /// follow. Only a job that ran and failed has a log to read.
    #[tokio::test]
    async fn job_logs_are_read_without_sending_the_token_elsewhere() {
        let (api, blob) = (MockServer::start().await, MockServer::start().await);
        let there = format!("{}/log.txt", blob.url());
        api.on(
            "GET",
            "/repos/o/r/actions/jobs/42/logs",
            Reply::text("").status(302).header("location", &there),
        );
        blob.on("GET", "/log.txt", Reply::text("##[error]boom"));
        let run = |id: u64, app: &str, conclusion: &str| {
            serde_json::json!({"id": id, "name": format!("job {id}"), "status": "completed",
                   "conclusion": conclusion, "app": {"slug": app}})
        };
        api.on(
            "GET",
            "/repos/o/r/commits/abc/check-runs",
            Reply::json(serde_json::json!({"total_count": 4, "check_runs": [
                run(42, "github-actions", "failure"),
                run(43, "github-actions", "cancelled"),
                run(44, "some-app", "failure"),
                run(45, "github-actions", "success"),
            ]})),
        );
        api.on(
            "GET",
            "/repos/o/r/commits/abc/status",
            Reply::json(serde_json::json!({"total_count": 0, "statuses": []})),
        );
        let gh = GitHubProvider::for_tests(&api.url(), "rebase");
        let ids: Vec<_> = gh
            .fetch_checks("abc")
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.log_id)
            .collect();
        assert_eq!(ids, [Some(42), None, None, None]);
        assert_eq!(gh.fetch_check_log(42).await.unwrap(), "##[error]boom");
        assert!(api.requests()[2].header("authorization").is_some());
        assert_eq!(blob.requests().len(), 1);
        assert_eq!(blob.requests()[0].header("authorization"), None);
        // A job that never got a machine has no log. A refusal is an error.
        assert_eq!(gh.fetch_check_log(404).await.unwrap(), "");
        let refused = Reply::text("").status(403);
        api.on("GET", "/repos/o/r/actions/jobs/43/logs", refused);
        assert!(gh.fetch_check_log(43).await.is_err());
    }

    /// GitHub can answer 502 after it created the comment, issue or PR.
    #[tokio::test]
    async fn creates_are_sent_once_after_a_5xx() {
        let server = MockServer::start().await;
        let bad = || Reply::json(serde_json::json!({"message": "Bad Gateway"})).status(502);
        for path in ["issues", "pulls", "pulls/5/reviews", "issues/5/comments"] {
            server.on("POST", &format!("/repos/o/r/{path}"), bad());
        }
        server.on(
            "GET",
            "/repos/o/r/issues/5/comments",
            Reply::json(serde_json::json!([])),
        );
        let gh = GitHubProvider::for_tests(&server.url(), "merge");
        gh.create_issue("t", "b", &[]).await.unwrap_err();
        gh.create_pr("t", "b", "h", "main", false)
            .await
            .unwrap_err();
        gh.create_pr("t", "b", "h", "main", true).await.unwrap_err();
        gh.submit_review(5, "b", &[]).await.unwrap_err();
        gh.client()
            .upsert_tagged_comment(5, "<!-- wshm:x -->", "b", None)
            .await
            .unwrap_err();
        let sent: Vec<String> = server
            .requests()
            .into_iter()
            .filter(|r| r.method == "POST")
            .map(|r| r.path)
            .collect();
        assert_eq!(
            sent,
            [
                "/repos/o/r/issues",
                "/repos/o/r/pulls",
                "/repos/o/r/pulls",
                "/repos/o/r/pulls/5/reviews",
                "/repos/o/r/issues/5/comments",
            ]
        );
    }
}
