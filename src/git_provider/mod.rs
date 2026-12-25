//! Forge abstraction: every pipeline, the sync layer and the daemon talk to
//! the hosting platform through [`GitProvider`], built once from config by
//! [`build_provider`]. GitHub wraps the historical octocrab [`Client`]
//! (behaviour unchanged); GitLab, Gitea/Forgejo and Azure DevOps speak their
//! own REST APIs.
//!
//! [`Client`]: crate::github::Client

pub mod azure_devops;
pub mod gitea;
pub mod github;
pub mod gitlab;
pub(crate) mod http;
#[cfg(test)]
pub(crate) mod mock;
#[cfg(test)]
pub(crate) mod recording;

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use tracing::warn;

use crate::db::issues::Issue;
use crate::db::pulls::PullRequest;

/// A merged pull request with its merge date (same shape as the GitHub
/// client's type so JSON output stays identical).
pub type MergedPr = crate::github::pulls::MergedPullRequest;

/// The forge a pipeline talks to. Pipelines take `&Forge`; long-lived owners
/// (daemon state) hold a [`SharedForge`].
pub type Forge = dyn GitProvider;

/// Shared, thread-safe handle on the configured forge.
pub type SharedForge = Arc<dyn GitProvider>;

/// Optional platform features. Pipelines check these instead of matching on
/// the provider name, and a provider that lacks one must say so here rather
/// than silently pretending to succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    /// ```mermaid fenced blocks render as diagrams in PR/issue comments.
    Mermaid,
    /// [`GitProvider::fetch_review_decisions`] is implemented.
    ReviewDecisions,
    /// [`GitProvider::fetch_pull_reactions`] is implemented.
    Reactions,
    /// [`GitProvider::fetch_ci_statuses`] is implemented.
    CiStatus,
    /// [`GitProvider::fetch_comments_since`] is implemented (slash commands
    /// in polling mode without webhooks).
    CommentPolling,
    /// [`GitProvider::set_commit_status`] is implemented (a status the
    /// branch protection can require: the `status_check` pipeline step).
    CommitStatus,
    /// [`GitProvider::fetch_pr_approvals`] is implemented (the `approval`
    /// pipeline step counts human approvals).
    PrApprovals,
    /// [`GitProvider::merge_pr`] is implemented (merge queue `--apply`).
    Merge,
    /// [`GitProvider::fetch_checks`] is implemented (the merge queue reads
    /// each CI check by name, see `[queue] required_checks`).
    Checks,
}

/// State of a commit status set by [`GitProvider::set_commit_status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitState {
    Pending,
    Success,
    Failure,
}

impl CommitState {
    /// GitHub / Gitea spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            CommitState::Pending => "pending",
            CommitState::Success => "success",
            CommitState::Failure => "failure",
        }
    }
}

/// State of one CI check on a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckState {
    Success,
    Pending,
    Failure,
    /// Did not run (skipped by a condition or a path filter) or has no
    /// opinion (neutral).
    Skipped,
}

/// One CI check of a commit, as returned by [`GitProvider::fetch_checks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    /// Name shown by the forge (e.g. `Windows (CPU)`).
    pub name: String,
    pub state: CheckState,
    /// Set when the check ran and failed, and its log can be read with
    /// [`GitProvider::fetch_check_log`]. Not set for a job that was cancelled
    /// or never got a machine.
    pub log_id: Option<u64>,
}

/// A commit status: `context` names the check (e.g. `wshm/review`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitStatus {
    pub state: CommitState,
    pub context: String,
    /// Short text shown next to the check (forges cap it, ~140 chars).
    pub description: String,
}

/// An approving review of a pull request, as returned by
/// [`GitProvider::fetch_pr_approvals`] (the latest review of each
/// reviewer, kept only when it approves).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrApproval {
    pub login: String,
    /// Commit the approval was given on, when the forge says.
    pub commit_sha: Option<String>,
    /// The reviewer is a bot / app account (never counts as a human).
    pub bot: bool,
    /// The forge says the reviewer has write access: GitHub
    /// `author_association` OWNER / MEMBER / COLLABORATOR, Gitea
    /// `official`. Unknown = false (not counted).
    pub write_access: bool,
}

/// What [`GitProvider::merge_pr`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeOutcome {
    /// The pull request is merged.
    Merged,
    /// The forge answered but the pull request is still not merged.
    NotMerged,
}

/// The conversation a comment belongs to. GitHub and Gitea share one number
/// space and one comment API for issues and PRs; GitLab and Azure DevOps do
/// not, so comment operations always say which one they target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Thread {
    Issue(u64),
    Pull(u64),
}

impl Thread {
    pub fn number(&self) -> u64 {
        match self {
            Thread::Issue(n) | Thread::Pull(n) => *n,
        }
    }
}

/// Handle on an existing comment, as returned by
/// [`GitProvider::find_comment_with_marker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentRef {
    pub thread: Thread,
    /// Comment / note id.
    pub id: u64,
    /// Azure DevOps PR comments live inside a thread: this is the thread id.
    pub parent_id: Option<u64>,
}

impl std::fmt::Display for CommentRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.id)
    }
}

/// A comment seen by [`GitProvider::fetch_comments_since`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolledComment {
    pub id: u64,
    pub number: u64,
    pub is_pr: bool,
    pub author: String,
    pub body: String,
    pub created_at: String,
}

/// Prefix of feature-specific comment tags (`<!-- wshm:repro -->`). A comment
/// carrying one is never the generic wshm comment that `comment_issue`
/// updates, so a tagged comment cannot be clobbered by triage.
pub const TAGGED_COMMENT_PREFIX: &str = "<!-- wshm:";

/// Whether an existing comment is the target of a tagged upsert: it carries
/// `tag` and, when the bot identity is known, was written by the bot (a
/// third party pasting the tag must not be able to capture the comment).
pub fn tagged_comment_matches(body: &str, author: &str, tag: &str, me: Option<&str>) -> bool {
    body.contains(tag) && me.is_none_or(|m| author.eq_ignore_ascii_case(m))
}

/// Outcome of looking for the bot's tagged comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaggedTarget {
    Update(u64),
    Create,
    /// A tagged comment exists but the bot identity is unknown, so it cannot
    /// be told apart from a forged one: refuse instead of guessing.
    Refuse,
}

pub fn tagged_target(found: Option<u64>, me: Option<&str>) -> TaggedTarget {
    match (found, me) {
        (Some(id), Some(_)) => TaggedTarget::Update(id),
        (Some(_), None) => TaggedTarget::Refuse,
        (None, _) => TaggedTarget::Create,
    }
}

/// Error for an operation the platform has no equivalent for.
pub fn unsupported(provider: &str, what: &str) -> anyhow::Error {
    anyhow::anyhow!("{what} is not supported on {provider}")
}

/// What changed on a repo since a date.
#[derive(Debug, Default)]
pub struct IssueChanges {
    pub issues: Vec<Issue>,
    /// A pull request changed too, or the forge cannot tell.
    pub pulls_changed: bool,
}

/// State of every open PR that its `updated_at` does not cover.
#[derive(Debug, Default)]
pub struct OpenPullSignals {
    /// Absent: not computed yet.
    pub mergeable: HashMap<u64, bool>,
    /// As [`GitProvider::fetch_review_decisions`].
    pub review_decisions: HashMap<u64, Option<String>>,
    /// As [`GitProvider::fetch_pull_reactions`].
    pub reactions: HashMap<u64, u32>,
    /// As [`GitProvider::fetch_ci_statuses`]. `None`: the token may not read
    /// the checks.
    pub ci_statuses: Option<HashMap<u64, Option<String>>>,
}

/// Unified trait for all git hosting providers (GitHub, GitLab, Gitea/Forgejo,
/// Azure DevOps). "Issue" and "pull request" numbers are the per-repo numbers
/// users see (GitLab `iid`, Azure work item / PR id).
#[async_trait]
pub trait GitProvider: Send + Sync {
    /// Provider name (for logging): github, gitlab, gitea, azure-devops.
    fn provider_name(&self) -> &str;

    /// Repository slug as configured (owner/repo).
    fn repo_slug(&self) -> String;

    /// Hidden HTML marker used to find wshm's own comments.
    fn comment_marker(&self) -> &str;

    /// Whether requests carry credentials. Mutating calls fail without.
    fn is_authenticated(&self) -> bool;

    /// Whether the platform supports an optional feature.
    fn supports(&self, cap: Capability) -> bool;

    /// Whether Mermaid diagrams render in PR/issue comments on this platform.
    fn supports_mermaid(&self) -> bool {
        self.supports(Capability::Mermaid)
    }

    /// Login of the account the token authenticates as, resolved once.
    /// Comments by this account are never treated as commands (loop and
    /// prompt-injection guard). `None` when unknown (GitHub relies on the
    /// marker check, unchanged).
    async fn self_username(&self) -> Option<String> {
        None
    }

    /// Whether the repository is private. Used to keep PR diagram pages of
    /// private repos off public targets; callers treat an error as private.
    async fn fetch_repo_private(&self) -> Result<bool> {
        Err(unsupported(self.provider_name(), "repository visibility"))
    }

    /// Default branch of the repository; `None` when the provider does not
    /// tell it.
    async fn fetch_default_branch(&self) -> Result<Option<String>> {
        Ok(None)
    }

    /// GitHub-only escape hatch (events API poller, GitHub App flows).
    fn as_github(&self) -> Option<&crate::github::Client> {
        None
    }

    // ── Issues ──────────────────────────────────────────────────────────

    /// Open issues, optionally only those updated since an RFC 3339 date.
    async fn fetch_issues(&self, since: Option<&str>) -> Result<Vec<Issue>>;

    /// Issues in any state, optionally only those updated since a date.
    async fn fetch_all_issues(&self, since: Option<&str>) -> Result<Vec<Issue>>;

    /// Issues updated since `since`, and whether a PR was too.
    async fn fetch_issue_changes(&self, since: &str) -> Result<IssueChanges> {
        Ok(IssueChanges {
            issues: self.fetch_all_issues(Some(since)).await?,
            pulls_changed: true,
        })
    }

    /// One issue from the canonical endpoint. `Ok(None)` when it does not
    /// exist (or is a pull request).
    async fn fetch_issue(&self, number: u64) -> Result<Option<Issue>>;

    /// Create a new issue. Returns its number.
    async fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> Result<u64>;

    /// Close an issue.
    async fn close_issue(&self, number: u64) -> Result<()>;

    /// Close an issue as "not planned" (duplicates). Platforms without a
    /// close reason simply close it.
    async fn close_issue_not_planned(&self, number: u64) -> Result<()> {
        self.close_issue(number).await
    }

    /// Add labels to an issue (additive).
    async fn label_issue(&self, number: u64, labels: &[String]) -> Result<()>;

    /// Remove one label from an issue. Missing label is not an error.
    async fn remove_label(&self, number: u64, label: &str) -> Result<()>;

    /// Assign users to an issue.
    async fn add_assignees(&self, number: u64, assignees: &[String]) -> Result<()>;

    /// Post or update (idempotent, by [`Self::comment_marker`]) wshm's
    /// comment on an issue.
    async fn comment_issue(&self, number: u64, body: &str) -> Result<()>;

    // ── Pull / merge requests ───────────────────────────────────────────

    /// Pull requests in every state.
    async fn fetch_pulls(&self) -> Result<Vec<PullRequest>>;

    /// Pull requests in `state` ("open", "closed", "all"), most recently
    /// updated first, stopping at those updated before `since`.
    async fn fetch_pulls_incremental(
        &self,
        state: &str,
        since: Option<&str>,
    ) -> Result<Vec<PullRequest>>;

    /// One pull request from the canonical endpoint. `Ok(None)` if absent.
    async fn fetch_pull(&self, number: u64) -> Result<Option<PullRequest>>;

    /// Mergeable status (None = not computed yet).
    async fn fetch_pr_mergeable(&self, number: u64) -> Result<Option<bool>>;

    /// Unified diff of the pull request.
    async fn fetch_pr_diff(&self, number: u64) -> Result<String>;

    /// Merged pull requests updated since `since`, latest update first. A merge
    /// updates its PR a moment later, and so does a comment on an old one: the
    /// merge date can be before `since`.
    async fn fetch_merged_pulls(&self, since: Option<&str>) -> Result<Vec<MergedPr>>;

    /// Review decision per open PR ("approved" / "changes_requested" /
    /// "review_required"). Requires [`Capability::ReviewDecisions`].
    async fn fetch_review_decisions(&self) -> Result<HashMap<u64, Option<String>>> {
        Err(unsupported(self.provider_name(), "review decisions"))
    }

    /// 👍 count per open PR. Requires [`Capability::Reactions`].
    async fn fetch_pull_reactions(&self) -> Result<HashMap<u64, u32>> {
        Err(unsupported(self.provider_name(), "PR reactions"))
    }

    /// CI state per open PR ("success" / "failure" / "pending"). Requires
    /// [`Capability::CiStatus`].
    async fn fetch_ci_statuses(&self) -> Result<HashMap<u64, Option<String>>> {
        Err(unsupported(self.provider_name(), "CI statuses"))
    }

    /// The state of every open PR in one pass. `Ok(None)`: the forge has no
    /// such call, the ones above are used.
    async fn fetch_open_pull_signals(&self) -> Result<Option<OpenPullSignals>> {
        Ok(None)
    }

    /// Every CI check reported on `sha`. The same name can come back more
    /// than once (a workflow run on both push and pull request). Requires
    /// [`Capability::Checks`].
    async fn fetch_checks(&self, sha: &str) -> Result<Vec<CheckResult>> {
        let _ = sha;
        Err(unsupported(self.provider_name(), "CI checks"))
    }

    /// Log of a failed check, by its [`CheckResult::log_id`].
    async fn fetch_check_log(&self, log_id: u64) -> Result<String> {
        let _ = log_id;
        Err(unsupported(self.provider_name(), "CI logs"))
    }

    /// Set a commit status on `sha` (created, or replaced for the same
    /// `context`). Requires [`Capability::CommitStatus`].
    async fn set_commit_status(&self, sha: &str, status: &CommitStatus) -> Result<()> {
        let _ = (sha, status);
        Err(unsupported(self.provider_name(), "commit statuses"))
    }

    /// Approving reviews of a pull request (latest review per reviewer).
    /// Requires [`Capability::PrApprovals`].
    async fn fetch_pr_approvals(&self, number: u64) -> Result<Vec<PrApproval>> {
        let _ = number;
        Err(unsupported(self.provider_name(), "PR approvals"))
    }

    /// Add labels to a pull request (additive).
    async fn label_pr(&self, number: u64, labels: &[String]) -> Result<()>;

    /// Remove one label from a pull request.
    async fn remove_pr_label(&self, number: u64, label: &str) -> Result<()>;

    /// Assign users to a pull request.
    async fn add_pr_assignees(&self, number: u64, assignees: &[String]) -> Result<()>;

    /// Post or update (idempotent) wshm's comment on a pull request.
    async fn comment_pr(&self, number: u64, body: &str) -> Result<()>;

    /// Submit a review: a summary plus inline comments `(path, line, body)`
    /// anchored on the new side of the diff.
    async fn submit_review(
        &self,
        pr_number: u64,
        body: &str,
        comments: &[(String, u64, String)],
    ) -> Result<()>;

    /// Create a pull request. Returns its number.
    async fn create_pr(
        &self,
        title: &str,
        body: &str,
        head: &str,
        base: &str,
        draft: bool,
    ) -> Result<u64>;

    /// Merge a pull request now. `sha` is the head the caller evaluated:
    /// the merge is refused when the branch moved since. Never scheduled
    /// on CI. Callers go through the merge-queue policy
    /// (`pipelines::merge_queue`), which checks CI, approvals, conflicts
    /// and the injection guard first. Requires [`Capability::Merge`].
    async fn merge_pr(&self, number: u64, sha: Option<&str>, squash: bool) -> Result<MergeOutcome> {
        let _ = (number, sha, squash);
        Err(unsupported(self.provider_name(), "merging pull requests"))
    }

    /// Logins that approved the pull request, bot accounts left out where
    /// the forge says so. Used by the merge-queue approval gate (which
    /// also checks each approver's access). Required with
    /// [`Capability::Merge`].
    async fn fetch_pr_approvers(&self, number: u64) -> Result<Vec<String>> {
        let _ = number;
        Err(unsupported(self.provider_name(), "PR approvals"))
    }

    // ── Comments ────────────────────────────────────────────────────────

    /// First comment containing `marker` (or the legacy `<!-- wshm -->`).
    async fn find_comment_with_marker(
        &self,
        thread: Thread,
        marker: &str,
    ) -> Result<Option<CommentRef>>;

    /// Every comment wshm wrote on the thread (`wshm revert`), including
    /// those [`Self::find_comment_with_marker`] leaves out on purpose
    /// (GitLab review notes and inline discussions).
    async fn find_wshm_comments(&self, thread: Thread, marker: &str) -> Result<Vec<CommentRef>> {
        Ok(self
            .find_comment_with_marker(thread, marker)
            .await?
            .into_iter()
            .collect())
    }

    /// Replace a comment's body.
    async fn update_comment(&self, comment: &CommentRef, body: &str) -> Result<()>;

    /// One comment read back from the platform (author and text as the
    /// platform has them, never as a webhook payload claims). `Ok(None)`
    /// when it does not exist or was deleted.
    async fn fetch_comment(&self, comment: &CommentRef) -> Result<Option<PolledComment>> {
        let _ = comment;
        Err(unsupported(self.provider_name(), "reading one comment"))
    }

    /// Delete a comment. Already-deleted is not an error.
    async fn delete_comment(&self, comment: &CommentRef) -> Result<()>;

    /// Create or update the issue comment whose body contains `tag`. Unlike
    /// [`Self::comment_issue`] (one generic wshm comment per thread), the
    /// match is strict, so a feature (issue reproduction) keeps its own
    /// comment next to the triage one. `body` is posted verbatim and must
    /// already carry `tag` and the wshm marker.
    async fn upsert_tagged_comment(&self, number: u64, tag: &str, body: &str) -> Result<()> {
        let _ = (number, tag, body);
        Err(unsupported(self.provider_name(), "tagged comments"))
    }

    /// Comments created after `since` (RFC 3339) on any issue/PR of the
    /// repo. Requires [`Capability::CommentPolling`].
    async fn fetch_comments_since(&self, since: &str) -> Result<Vec<PolledComment>> {
        let _ = since;
        Err(unsupported(self.provider_name(), "comment polling"))
    }

    // ── Access ──────────────────────────────────────────────────────────

    /// Whether `username` has write access (or above) on the repository.
    /// Must return `Ok(false)` or an error when this cannot be established:
    /// it gates slash commands.
    async fn is_collaborator(&self, username: &str) -> Result<bool>;
}

/// Description of a commit status, capped to what forges accept.
pub fn status_description(s: &str) -> String {
    if s.chars().count() <= 140 {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(139).collect();
        t.push('…');
        t
    }
}

/// Approvals from a chronological list of PR reviews in the GitHub / Gitea
/// shape (`user.login`, `user.type`, `state`, `commit_id`, GitHub
/// `author_association`, Gitea `official`): the latest
/// deciding review of each reviewer (comments do not change a decision),
/// kept when it approves and was not dismissed.
pub(crate) fn approvals_from_reviews(reviews: &[serde_json::Value]) -> Vec<PrApproval> {
    let mut latest: Vec<(String, Option<PrApproval>)> = Vec::new();
    for r in reviews {
        let Some(login) = r["user"]["login"].as_str().filter(|l| !l.is_empty()) else {
            continue;
        };
        let state = r["state"].as_str().unwrap_or("").to_ascii_uppercase();
        let decision = match state.as_str() {
            "APPROVED" if !r["dismissed"].as_bool().unwrap_or(false) => Some(PrApproval {
                login: login.to_string(),
                commit_sha: r["commit_id"].as_str().map(str::to_string),
                bot: r["user"]["type"].as_str() == Some("Bot") || login.ends_with("[bot]"),
                write_access: matches!(
                    r["author_association"].as_str(),
                    Some("OWNER" | "MEMBER" | "COLLABORATOR")
                ) || r["official"].as_bool() == Some(true),
            }),
            "APPROVED" | "CHANGES_REQUESTED" | "REQUEST_CHANGES" | "DISMISSED" => None,
            _ => continue,
        };
        match latest
            .iter_mut()
            .find(|(l, _)| l.eq_ignore_ascii_case(login))
        {
            Some(slot) => slot.1 = decision,
            None => latest.push((login.to_string(), decision)),
        }
    }
    latest.into_iter().filter_map(|(_, a)| a).collect()
}

/// Normalized provider id from config (`None` → "github").
pub fn provider_id(config: &crate::config::Config) -> &str {
    match config
        .git_provider
        .as_deref()
        .map(str::trim)
        .unwrap_or("github")
    {
        "" => "github",
        p => p,
    }
}

/// Build the git provider selected by `config.git_provider`.
pub fn build_provider(config: &crate::config::Config) -> Result<SharedForge> {
    build_provider_with_db(config, None)
}

/// Like [`build_provider`], with the repo DB for runtime (multi-pod)
/// overrides of provider settings stored as app settings.
pub fn build_provider_with_db(
    config: &crate::config::Config,
    db: Option<Arc<dyn crate::db::backend::DatabaseBackend>>,
) -> Result<SharedForge> {
    let custom = config
        .git_url
        .as_deref()
        .map(|u| u.trim().trim_end_matches('/'))
        .filter(|u| !u.is_empty());
    let base_url = match custom {
        Some(raw) => match plain_base_url(raw) {
            Some(u) => Some(u.as_str().trim_end_matches('/').to_string()),
            None => anyhow::bail!(
                "git_url must be a plain base URL (https://host[:port][/path]), got {raw:?}"
            ),
        },
        None => None,
    };
    let base_url = base_url.as_deref();

    Ok(match provider_id(config) {
        "github" => Arc::new(github::GitHubProvider::new(config)?),
        "gitlab" => Arc::new(gitlab::GitLabProvider::new(config, base_url)?),
        "gitea" => Arc::new(gitea::GiteaProvider::new(config, base_url, "gitea")?),
        "forgejo" => Arc::new(gitea::GiteaProvider::new(config, base_url, "forgejo")?),
        "azure-devops" | "azure" => Arc::new(azure_devops::AzureDevOpsProvider::new(
            config, base_url, db,
        )?),
        other => anyhow::bail!(
            "Unknown git provider: {other}. Supported: github, gitlab, gitea, forgejo, azure-devops"
        ),
    })
}

/// Resolve the API token for a non-GitHub forge: encrypted secret store
/// (per-repo → global) under `<provider>_token`, then the provider env
/// vars. Never read from config files, and never `WSHM_TOKEN` /
/// `GITHUB_TOKEN`: those are GitHub credentials and must not be sent to
/// another host.
///
/// The token is bound to the forge host: a token stored as
/// `<provider>_token@<host>` is sent to that host only; the provider-wide
/// token / env var only to the SaaS host or a host listed in
/// [`FORGE_HOSTS_ENV`]. A plain `http://` URL gets no token unless
/// [`ALLOW_HTTP_ENV`] is set. So a `git_url` pointing elsewhere never
/// receives the credentials.
pub fn forge_token(config: &crate::config::Config, provider: &str) -> Option<String> {
    let base = forge_base_url(config, provider);
    let hosts = std::env::var(FORGE_HOSTS_ENV).unwrap_or_default();
    let binding = token_binding(provider, &base, &hosts, http_forge_allowed());
    let host = match binding {
        TokenBinding::Denied(why) => {
            warn!("{provider}: no token sent to {base}: {why}");
            return None;
        }
        TokenBinding::PerHostOnly(ref h) | TokenBinding::Any(ref h) => h.clone(),
    };
    let (key, env_names): (&str, &[&str]) = match provider {
        "gitlab" => ("gitlab_token", &["GITLAB_TOKEN"]),
        "gitea" => ("gitea_token", &["GITEA_TOKEN"]),
        "forgejo" => ("forgejo_token", &["FORGEJO_TOKEN", "GITEA_TOKEN"]),
        "azure-devops" | "azure" => (
            "azure_devops_token",
            &["AZURE_DEVOPS_TOKEN", "AZURE_DEVOPS_EXT_PAT"],
        ),
        _ => return None,
    };
    let store = crate::secrets::global();
    let slug = config.repo_slug();
    let per_host = format!("{key}@{host}");
    if let Some(t) = crate::secrets::resolve(store.as_ref(), Some(&slug), &per_host, "")
        .filter(|t| !t.trim().is_empty())
    {
        return Some(t);
    }
    if let TokenBinding::PerHostOnly(_) = binding {
        warn!(
            "{provider}: {host} is not {} nor listed in {FORGE_HOSTS_ENV}: store its token as \
             `{per_host}` (the {key} / env token is not sent to it)",
            saas_host(provider)
        );
        return None;
    }
    let mut found = crate::secrets::resolve(store.as_ref(), Some(&slug), key, env_names[0]);
    // A forgejo install may have stored its token as gitea_token.
    if found.is_none() && provider == "forgejo" {
        found = crate::secrets::resolve(store.as_ref(), Some(&slug), "gitea_token", "");
    }
    found
        .or_else(|| env_names[1..].iter().find_map(|n| std::env::var(n).ok()))
        .filter(|t| !t.trim().is_empty())
}

/// Whether git may send the GitHub token to `base`: github.com, or a host
/// listed in [`FORGE_HOSTS_ENV`], over https.
pub(crate) fn github_token_goes_to(base: &str, allowed_hosts: &str, allow_http: bool) -> bool {
    matches!(
        token_binding("github", base, allowed_hosts, allow_http),
        TokenBinding::Any(_)
    )
}

/// GitHub token for git talking to the repo's clone URL directly (the REST
/// client only ever talks to api.github.com). Bound to the host like
/// [`forge_token`]: a `git_url` pointing elsewhere gets none.
pub fn github_git_token(config: &crate::config::Config) -> Option<String> {
    let base = forge_base_url(config, "github");
    let hosts = std::env::var(FORGE_HOSTS_ENV).unwrap_or_default();
    if !github_token_goes_to(&base, &hosts, http_forge_allowed()) {
        warn!(
            "github: no token sent to {base}: not https://github.com nor a host listed in \
             {FORGE_HOSTS_ENV}"
        );
        return None;
    }
    config.github_token_optional()
}

/// Env opt-in for a forge base URL over plain `http://` (the token would
/// travel in clear).
pub const ALLOW_HTTP_ENV: &str = "WSHM_ALLOW_HTTP_FORGE";

/// Comma-separated forge hosts (e.g. `gitlab.example.com`) allowed to
/// receive the provider-wide token, besides the SaaS host.
pub const FORGE_HOSTS_ENV: &str = "WSHM_FORGE_HOSTS";

/// Whether [`ALLOW_HTTP_ENV`] is set.
pub fn http_forge_allowed() -> bool {
    std::env::var(ALLOW_HTTP_ENV).is_ok_and(|v| v == "1" || v == "true")
}

/// SaaS host of a provider (the host its provider-wide token is for).
pub fn saas_host(provider: &str) -> &'static str {
    match provider {
        "github" => "github.com",
        "gitlab" => "gitlab.com",
        "gitea" => "gitea.com",
        "forgejo" => "codeberg.org",
        "azure-devops" | "azure" => "dev.azure.com",
        _ => "",
    }
}

/// A forge base URL, when it is a plain `http(s)://host[:port][/path]`.
///
/// URL parsers do not agree on everything: for `https://github.com\@evil`
/// the parser used here answers `github.com`, while git (curl) connects to
/// `evil`. So anything they could read differently is not a base URL at
/// all: backslash, whitespace, control characters, user info, query,
/// fragment. Callers must then use the parsed URL, never the raw string.
pub(crate) fn plain_base_url(raw: &str) -> Option<reqwest::Url> {
    if raw
        .chars()
        .any(|c| c == '\\' || c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let u = reqwest::Url::parse(raw).ok()?;
    let plain = matches!(u.scheme(), "https" | "http")
        && u.host_str().is_some_and(|h| !h.is_empty())
        && u.username().is_empty()
        && u.password().is_none()
        && u.query().is_none()
        && u.fragment().is_none();
    plain.then_some(u)
}

/// Lowercased host of a plain http(s) base URL (see [`plain_base_url`]).
pub fn url_host(url: &str) -> Option<String> {
    plain_base_url(url).and_then(|u| u.host_str().map(str::to_ascii_lowercase))
}

/// Which token a forge base URL may receive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TokenBinding {
    /// None at all.
    Denied(String),
    /// Only a token stored for this host (`<key>@<host>`).
    PerHostOnly(String),
    /// The per-host token, else the provider-wide one.
    Any(String),
}

pub(crate) fn token_binding(
    provider: &str,
    base: &str,
    allowed_hosts: &str,
    allow_http: bool,
) -> TokenBinding {
    let Some(host) = url_host(base) else {
        return TokenBinding::Denied("not a plain http(s) base URL".into());
    };
    if base.trim().to_ascii_lowercase().starts_with("http://") && !allow_http {
        return TokenBinding::Denied(format!("plain http (set {ALLOW_HTTP_ENV}=1 to allow)"));
    }
    let listed = allowed_hosts
        .split(',')
        .map(|h| h.trim().to_ascii_lowercase())
        .any(|h| !h.is_empty() && h == host);
    if host == saas_host(provider) || listed {
        TokenBinding::Any(host)
    } else {
        TokenBinding::PerHostOnly(host)
    }
}

/// Whether a secret-store key holds forge credentials (including the
/// per-host `<provider>_token@<host>` form).
pub fn is_forge_auth_key(key: &str) -> bool {
    let key = key.trim();
    let base = key.split_once('@').map_or(key, |(k, _)| k);
    FORGE_AUTH_KEYS.contains(&key)
        || (key.contains('@') && FORGE_AUTH_KEYS.contains(&base) && base.ends_with("_token"))
}

/// Secret-store keys holding forge credentials; a change to any of them
/// must rebuild the daemon's provider.
pub const FORGE_AUTH_KEYS: [&str; 8] = [
    "github_token",
    "github_app_id",
    "github_app_installation_id",
    "github_app_private_key",
    "gitlab_token",
    "gitea_token",
    "forgejo_token",
    "azure_devops_token",
];

/// HTTPS clone URL of the configured repository (no credentials).
pub fn clone_url(config: &crate::config::Config) -> Option<String> {
    let owner = &config.repo_owner;
    let repo = &config.repo_name;
    let provider = provider_id(config);
    let base = forge_base_url(config, provider);
    // No base (a `git_url` that is not a plain base URL): no clone URL.
    url_host(&base)?;
    match provider {
        "github" | "gitlab" | "gitea" | "forgejo" => Some(format!("{base}/{owner}/{repo}.git")),
        "azure-devops" | "azure" => {
            let (project, name) = repo.split_once('/').unwrap_or((repo, repo));
            Some(format!("{base}/{owner}/{project}/_git/{name}"))
        }
        _ => None,
    }
}

/// Build a public web URL for an issue on the configured forge.
///
/// Used by the daemon's REST API to surface a "View on …" link from
/// the SPA modals. Returns `None` for unknown providers; callers
/// fall back to hiding the link rather than guessing.
pub fn web_url_for_issue(config: &crate::config::Config, number: u64) -> Option<String> {
    let owner = &config.repo_owner;
    let repo = &config.repo_name;
    let provider = config.git_provider.as_deref().unwrap_or("github");
    let base = forge_base_url(config, provider);
    match provider {
        "github" => Some(format!("{base}/{owner}/{repo}/issues/{number}")),
        "gitlab" => Some(format!("{base}/{owner}/{repo}/-/issues/{number}")),
        "gitea" | "forgejo" => Some(format!("{base}/{owner}/{repo}/issues/{number}")),
        "azure-devops" | "azure" => {
            // Azure DevOps "issues" are work items, identified by ID across the whole org.
            // `repo_owner` here is the org, `repo_name` carries `project/repo`.
            let project = repo.split('/').next().unwrap_or(repo);
            let (owner, project) = (azure_seg(owner), azure_seg(project));
            Some(format!("{base}/{owner}/{project}/_workitems/edit/{number}"))
        }
        _ => None,
    }
}

/// Build a public web URL for a pull/merge request on the configured forge.
pub fn web_url_for_pr(config: &crate::config::Config, number: u64) -> Option<String> {
    let owner = &config.repo_owner;
    let repo = &config.repo_name;
    let provider = config.git_provider.as_deref().unwrap_or("github");
    let base = forge_base_url(config, provider);
    match provider {
        "github" => Some(format!("{base}/{owner}/{repo}/pull/{number}")),
        "gitlab" => Some(format!("{base}/{owner}/{repo}/-/merge_requests/{number}")),
        "gitea" | "forgejo" => Some(format!("{base}/{owner}/{repo}/pulls/{number}")),
        "azure-devops" | "azure" => {
            let parts: Vec<&str> = repo.splitn(2, '/').collect();
            let project = parts.first().copied().unwrap_or(repo.as_str());
            let repo_only = parts.get(1).copied().unwrap_or(repo.as_str());
            let (owner, project, repo_only) =
                (azure_seg(owner), azure_seg(project), azure_seg(repo_only));
            Some(format!(
                "{base}/{owner}/{project}/_git/{repo_only}/pullrequest/{number}"
            ))
        }
        _ => None,
    }
}

/// Azure DevOps names may contain spaces ("My Project"): one URL path
/// segment each.
fn azure_seg(s: &str) -> String {
    urlencoding::encode(s).into_owned()
}

/// Resolve the public base URL for the configured forge, with sensible
/// defaults for the SaaS instance of each provider.
///
/// A custom `git_url` is returned as parsed (see [`plain_base_url`]), so
/// the REST client, libgit2 and the git CLI all get the host the token
/// binding decided on. One that is not a plain base URL gives an empty
/// base: no token ([`token_binding`]), no clone URL, failing requests.
pub(crate) fn forge_base_url(config: &crate::config::Config, provider: &str) -> String {
    if let Some(custom) = config.git_url.as_deref() {
        let trimmed = custom.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return plain_base_url(trimmed)
                .map(|u| u.as_str().trim_end_matches('/').to_string())
                .unwrap_or_default();
        }
    }
    match provider {
        "github" => "https://github.com",
        "gitlab" => "https://gitlab.com",
        "gitea" => "https://gitea.com",
        "forgejo" => "https://codeberg.org",
        "azure-devops" | "azure" => "https://dev.azure.com",
        _ => "",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(provider: Option<&str>, slug: (&str, &str)) -> crate::config::Config {
        crate::config::Config {
            git_provider: provider.map(String::from),
            repo_owner: slug.0.into(),
            repo_name: slug.1.into(),
            ..Default::default()
        }
    }

    #[test]
    fn build_provider_routes_on_git_provider() {
        for (id, name, mermaid) in [
            ("gitlab", "gitlab", true),
            ("gitea", "gitea", true),
            ("forgejo", "forgejo", true),
            ("azure-devops", "azure-devops", false),
            ("azure", "azure-devops", false),
        ] {
            let p = build_provider(&config(Some(id), ("acme", "proj/repo"))).unwrap();
            assert_eq!(p.provider_name(), name);
            assert_eq!(p.supports_mermaid(), mermaid, "{id}");
            assert!(p.as_github().is_none());
        }
        assert!(build_provider(&config(Some("svn"), ("a", "b"))).is_err());
    }

    #[test]
    fn tokens_only_go_to_the_host_they_are_for() {
        use TokenBinding::*;
        let b = |p, url, hosts, http| token_binding(p, url, hosts, http);
        assert_eq!(
            b("gitlab", "https://gitlab.com", "", false),
            Any("gitlab.com".into())
        );
        // A self-managed (or attacker-chosen) host only gets its own token.
        assert_eq!(
            b("gitlab", "https://evil.example", "", false),
            PerHostOnly("evil.example".into())
        );
        assert_eq!(
            b(
                "gitlab",
                "https://GL.corp.example/",
                " gl.corp.example ,x",
                false
            ),
            Any("gl.corp.example".into())
        );
        // gitlab.com is not the SaaS host of gitea.
        assert_eq!(
            b("gitea", "https://gitlab.com", "", false),
            PerHostOnly("gitlab.com".into())
        );
        assert!(matches!(
            b("gitlab", "http://gl.corp.example", "gl.corp.example", false),
            Denied(_)
        ));
        assert_eq!(
            b("gitlab", "http://gl.corp.example", "gl.corp.example", true),
            Any("gl.corp.example".into())
        );
        assert!(matches!(b("gitlab", "file:///etc", "", true), Denied(_)));

        assert!(is_forge_auth_key("gitlab_token"));
        assert!(is_forge_auth_key("gitlab_token@gl.corp.example"));
        assert!(!is_forge_auth_key("github_app_id@x"));
        assert!(!is_forge_auth_key("anthropic_api_key"));
    }

    #[test]
    fn github_token_only_goes_to_github_or_a_listed_host() {
        assert!(github_token_goes_to("https://github.com", "", false));
        assert!(!github_token_goes_to("https://attacker.example", "", false));
        assert!(!github_token_goes_to(
            "https://github.com.attacker.example",
            "",
            false
        ));
        assert!(!github_token_goes_to("http://github.com", "", false));
        assert!(!github_token_goes_to("not a url", "", false));
        // A GitHub Enterprise host the operator listed.
        assert!(github_token_goes_to(
            "https://ghe.example.com",
            "ghe.example.com",
            false
        ));
    }

    #[test]
    fn git_url_means_the_same_host_to_every_client() {
        // Read as github.com by the URL parser, as another host by git/curl
        // (backslash, tab), or carrying user info, a query or a fragment.
        for bad in [
            "https://github.com\\@attacker.example",
            "https://github.com\\.attacker.example",
            "https://github.com\t.attacker.example",
            "https://github.com\n@attacker.example",
            "https://git hub.com",
            "https://user@github.com",
            "https://user:pw@github.com",
            "https://github.com?x=1",
            "https://github.com#@attacker.example",
            "ssh://github.com",
            "github.com",
        ] {
            assert!(plain_base_url(bad).is_none(), "{bad:?}");
            assert_eq!(url_host(bad), None, "{bad:?}");
            assert!(!github_token_goes_to(bad, "", false), "{bad:?}");
        }
        let mut c = config(None, ("o", "r"));
        assert_eq!(clone_url(&c).as_deref(), Some("https://github.com/o/r.git"));
        c.git_url = Some("https://github.com\\@attacker.example".into());
        assert_eq!(forge_base_url(&c, "github"), "");
        assert_eq!(clone_url(&c), None);
        assert!(build_provider(&c).is_err());
        // A plain base is handed out as parsed, not as typed.
        c.git_url = Some(" https://GHE.Example.com:443/ ".into());
        assert_eq!(forge_base_url(&c, "github"), "https://ghe.example.com");
        assert_eq!(
            clone_url(&c).as_deref(),
            Some("https://ghe.example.com/o/r.git")
        );
        c.git_url = Some("https://git.example.com:8443/forge/".into());
        assert_eq!(
            forge_base_url(&c, "github"),
            "https://git.example.com:8443/forge"
        );
    }

    #[test]
    fn unlisted_host_gets_no_provider_wide_token() {
        // No secret store in unit tests: the env token would be the
        // fallback, and it must not reach an unlisted self-managed host.
        // Only this test reads GITLAB_TOKEN through forge_token.
        std::env::set_var("GITLAB_TOKEN", "glpat-test");
        let mut c = config(Some("gitlab"), ("g", "p"));
        assert_eq!(forge_token(&c, "gitlab").as_deref(), Some("glpat-test"));
        c.git_url = Some("https://attacker.example".into());
        assert_eq!(forge_token(&c, "gitlab"), None);
        std::env::remove_var("GITLAB_TOKEN");
    }

    #[tokio::test]
    async fn github_is_the_default_and_keeps_its_client() {
        #[allow(deprecated)]
        rustls::crypto::ring::default_provider()
            .install_default()
            .ok();
        let p = build_provider(&config(None, ("rtk-ai", "rtk"))).unwrap();
        assert_eq!(p.provider_name(), "github");
        assert!(p.supports_mermaid());
        assert!(p.supports(Capability::ReviewDecisions));
        assert!(p.as_github().is_some());
        assert_eq!(p.repo_slug(), "rtk-ai/rtk");
    }
}

#[cfg(test)]
mod approval_tests {
    use super::*;

    #[test]
    fn github_reviews_need_a_write_association() {
        let reviews: Vec<serde_json::Value> = serde_json::from_value(serde_json::json!([
            {"user": {"login": "owner"}, "state": "APPROVED", "commit_id": "h", "author_association": "OWNER"},
            {"user": {"login": "member"}, "state": "APPROVED", "commit_id": "h", "author_association": "MEMBER"},
            {"user": {"login": "collab"}, "state": "APPROVED", "commit_id": "h", "author_association": "COLLABORATOR"},
            {"user": {"login": "drive-by"}, "state": "APPROVED", "commit_id": "h", "author_association": "CONTRIBUTOR"},
            {"user": {"login": "anon"}, "state": "APPROVED", "commit_id": "h"},
            {"user": {"login": "app[bot]", "type": "Bot"}, "state": "APPROVED", "commit_id": "h", "author_association": "MEMBER"}
        ]))
        .unwrap();
        let a = approvals_from_reviews(&reviews);
        let counted: Vec<&str> = a
            .iter()
            .filter(|a| a.write_access && !a.bot)
            .map(|a| a.login.as_str())
            .collect();
        assert_eq!(counted, ["owner", "member", "collab"]);
        assert_eq!(a.len(), 6, "all parsed; the approval step filters");
    }
}
