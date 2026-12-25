use std::collections::HashMap;

use anyhow::Result;
use serde::Serialize;
use tracing::{info, warn};

use super::truncate;
use crate::cli::QueueArgs;
use crate::config::{Config, RepoFeatures, RepoFilters};
use crate::db::backend::DatabaseBackend;
use crate::db::pulls::PullRequest;
use crate::export::ExportManager;
use crate::git_provider::{Capability, CheckResult, CheckState, Forge as GhClient, MergeOutcome};

struct ScoredPr {
    pr: PullRequest,
    score: i32,
    breakdown: Vec<String>,
}

#[derive(Serialize)]
struct QueueOutput {
    pr_number: u64,
    title: String,
    score: i32,
    breakdown: Vec<String>,
}

pub async fn run(
    config: &Config,
    db: &dyn DatabaseBackend,
    gh: &GhClient,
    args: &QueueArgs,
    json: bool,
    _exporter: Option<&ExportManager>,
) -> Result<()> {
    let pulls = db.get_open_pulls()?;

    if pulls.is_empty() {
        if json {
            println!("[]");
        } else {
            println!("No open PRs in queue.");
        }
        return Ok(());
    }

    let mut scored: Vec<ScoredPr> = pulls.into_iter().map(|pr| score_pr(&pr, config)).collect();
    scored.sort_by_key(|b| std::cmp::Reverse(b.score));

    if !json {
        println!("Merge Queue ({} PRs):", scored.len());
        println!("{:<6} {:<8} {:<60} Breakdown", "#", "Score", "Title");
        println!("{}", "-".repeat(90));

        for item in &scored {
            println!(
                "#{:<5} {:<8} {:<60} {}",
                item.pr.number,
                item.score,
                truncate(&item.pr.title, 58),
                item.breakdown.join(", "),
            );
        }
    }

    if args.apply {
        // `prs_blacklist`: PRs wshm never touches.
        let top = scored
            .iter()
            .find(|p| !config.prs_blacklist.contains(&p.pr.number));
        if let Some(top) = top {
            // A PR flagged as possible prompt injection (#235) is never
            // merged automatically, whatever its score.
            if crate::ai::guard::is_flagged(db, "pull", top.pr.number) {
                info!(
                    "Top PR #{} is flagged as possible prompt injection: not merging",
                    top.pr.number
                );
                if !json {
                    println!(
                        "\nTop PR #{} is flagged as possible prompt injection. Not merging.",
                        top.pr.number
                    );
                }
            } else if top.score >= config.queue.merge_threshold && !config.queue.auto_merge {
                info!("Would merge PR #{} (score: {})", top.pr.number, top.score);
                if !json {
                    println!(
                        "\nWould merge PR #{} (score: {} >= threshold: {}). Set [queue] auto_merge = true to merge.",
                        top.pr.number, top.score, config.queue.merge_threshold
                    );
                }
            } else if top.score >= config.queue.merge_threshold {
                if !json {
                    println!(
                        "\nMerging PR #{} (score: {} >= threshold: {})",
                        top.pr.number, top.score, config.queue.merge_threshold
                    );
                }
                let msg = merge_top(config, db, gh, &top.pr).await;
                if !json {
                    println!("{msg}");
                }
            } else if !json {
                println!(
                    "\nTop PR #{} has score {} (below threshold: {}). Not merging.",
                    top.pr.number, top.score, config.queue.merge_threshold
                );
            }
        }
    }

    if json {
        let results: Vec<QueueOutput> = scored
            .iter()
            .map(|item| QueueOutput {
                pr_number: item.pr.number,
                title: item.pr.title.clone(),
                score: item.score,
                breakdown: item.breakdown.clone(),
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&results)?);
    }

    Ok(())
}

/// Merge-queue policy shared by every forge: why `scored` (the PR as it
/// was scored, from the DB) may not be merged automatically right now, or
/// the live head SHA to pin the merge to. All of these must hold, whatever
/// the score (labels set by the AI never stand in for an approval):
/// `[queue] auto_merge` on, forge merge support, not flagged by the
/// injection guard, no reviewer asking for changes, still open with the
/// scored head, no conflicts, CI green now (pending: wait for the next run,
/// never scheduled; see [`checks_gate`]), and `approvals` approvals from members with write access
/// (the author, wshm's own account and bots not counting). With `analyzed`
/// (PR analysis or review is on), wshm must also have processed this very
/// commit, see [`super::processed`]. A change of what decides on the change
/// itself, or an error found by the review, needs one approval in any case.
pub async fn merge_gate(
    config: &Config,
    db: &dyn DatabaseBackend,
    gh: &GhClient,
    scored: &PullRequest,
    approvals: u32,
    analyzed: bool,
) -> std::result::Result<String, String> {
    let n = scored.number;
    if !config.queue.auto_merge {
        return Err("[queue] auto_merge is off".into());
    }
    if !gh.supports(Capability::Merge) {
        return Err(format!(
            "merging is not supported on {}",
            gh.provider_name()
        ));
    }
    if crate::ai::guard::is_flagged(db, "pull", n) {
        return Err("flagged as possible prompt injection".into());
    }
    if scored.review_decision.as_deref() == Some("changes_requested") {
        return Err("a reviewer requested changes".into());
    }
    let Some(scored_sha) = scored.head_sha.as_deref().filter(|s| !s.is_empty()) else {
        return Err("no head SHA was scored".into());
    };
    let live = match gh.fetch_pull(n).await {
        Ok(Some(pr)) => pr,
        Ok(None) => return Err("not found on the forge".into()),
        Err(e) => return Err(format!("cannot read its live state: {e:#}")),
    };
    if live.state != "open" {
        return Err(format!("is {}", live.state));
    }
    if live.head_sha.as_deref() != Some(scored_sha) {
        return Err("new commits since it was scored: next run".into());
    }
    match live.mergeable {
        Some(true) => {}
        Some(false) => return Err("has conflicts".into()),
        None => return Err("mergeability not computed yet: next run".into()),
    }
    let required_checks = &config.queue.required_checks;
    if gh.supports(Capability::Checks) {
        let checks = gh
            .fetch_checks(scored_sha)
            .await
            .map_err(|e| format!("cannot read its CI checks: {e:#}"))?;
        checks_gate(&checks, required_checks)?;
    } else if !required_checks.is_empty() {
        return Err(format!(
            "[queue] required_checks is not supported on {}",
            gh.provider_name()
        ));
    } else {
        match live.ci_status.as_deref() {
            Some("success") => {}
            Some("pending") => return Err("CI is still running: next run".into()),
            Some(other) => return Err(format!("CI is {other}")),
            None => return Err("no CI status (green CI is required)".into()),
        }
    }
    if analyzed {
        super::processed::gate(config, db, gh, scored, scored_sha).await?;
    }
    let mut required = approvals;
    if required == 0 && analyzed {
        // A bug wshm found itself is never merged without a human.
        let review = db
            .get_pr_review(n)
            .map_err(|e| format!("cannot read its review: {e:#}"))?;
        let errors = review.map_or(0, |r| {
            let found = r.result.comments.iter();
            found.filter(|c| c.severity == "error").count()
        });
        if errors > 0 {
            info!("PR #{n}: {errors} error(s) in the review of wshm, one approval is required");
            required = 1;
        }
    }
    if required == 0 {
        // What decides whether a change is good (CI, build scripts, hooks)
        // is never changed without a human.
        let diff = gh
            .fetch_pr_diff(n)
            .await
            .map_err(|e| format!("cannot read its diff: {e:#}"))?;
        if let Some(path) = crate::pipelines::engine::condition::diff_paths(&diff)
            .iter()
            .find(|p| super::autogen::is_protected_path(p))
        {
            info!("PR #{n} changes `{path}`: one approval is required");
            required = 1;
        }
    }
    if required > 0 {
        let have = qualified_approvals(gh, n, live.author.as_deref(), required).await?;
        if have < required {
            return Err(format!(
                "{have}/{required} approval(s) from members with write access"
            ));
        }
    }
    Ok(scored_sha.to_string())
}

/// Statuses set by wshm itself (`status_check` step). They always count, so
/// the queue never merges what wshm's own review holds back.
const OWN_CHECKS: &str = "wshm/";

/// Whether CI allows the merge. With `required`, each of these checks must
/// have run and be green: one that is missing or was skipped blocks, so an
/// OS whose job never started cannot pass for a green one. The other checks
/// are ignored, except wshm's own. Without `required`, every check that ran
/// must be green, and at least one must have run.
fn checks_gate(checks: &[CheckResult], required: &[String]) -> std::result::Result<(), String> {
    let mut wanted: Vec<&str> = required.iter().map(|s| s.trim()).collect();
    if required.is_empty() {
        wanted.extend(
            checks
                .iter()
                .filter(|c| c.state != CheckState::Skipped)
                .map(|c| c.name.as_str()),
        );
        if wanted.is_empty() {
            return Err("no CI status (green CI is required)".into());
        }
    } else {
        wanted.extend(
            checks
                .iter()
                .map(|c| c.name.as_str())
                .filter(|n| n.starts_with(OWN_CHECKS)),
        );
    }
    wanted.sort_unstable();
    wanted.dedup();

    let (mut failed, mut pending, mut absent) = (Vec::new(), Vec::new(), Vec::new());
    for name in wanted {
        // The same check can have run twice (push and pull request).
        let has = |state| checks.iter().any(|c| c.name == name && c.state == state);
        if has(CheckState::Failure) {
            failed.push(name);
        } else if has(CheckState::Pending) {
            pending.push(name);
        } else if !has(CheckState::Success) {
            absent.push(name);
        }
    }
    if !failed.is_empty() {
        return Err(format!("CI is failure: {}", failed.join(", ")));
    }
    if !pending.is_empty() {
        return Err(format!(
            "CI is still running: next run ({})",
            pending.join(", ")
        ));
    }
    if !absent.is_empty() {
        return Err(format!(
            "required check(s) did not run: {}",
            absent.join(", ")
        ));
    }
    Ok(())
}

/// Approvers counted by [`merge_gate`], up to `enough`.
async fn qualified_approvals(
    gh: &GhClient,
    number: u64,
    author: Option<&str>,
    enough: u32,
) -> std::result::Result<u32, String> {
    let approvers = gh
        .fetch_pr_approvers(number)
        .await
        .map_err(|e| format!("cannot read approvals: {e:#}"))?;
    let me = gh.self_username().await;
    let mut seen: Vec<String> = Vec::new();
    let mut count = 0;
    for login in approvers {
        let key = login.trim().to_ascii_lowercase();
        let is_author = author.is_some_and(|a| a.eq_ignore_ascii_case(&key));
        let is_me = me.as_deref().is_some_and(|m| m.eq_ignore_ascii_case(&key));
        if key.is_empty() || is_author || is_me || looks_like_bot(&key) || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        match gh.is_collaborator(&login).await {
            Ok(true) => count += 1,
            Ok(false) => info!("PR #{number}: approval by '{login}' ignored (no write access)"),
            Err(e) => warn!("PR #{number}: cannot check approver '{login}': {e:#}"),
        }
        if count >= enough {
            break;
        }
    }
    Ok(count)
}

/// Bot naming conventions across forges (GitHub apps, GitLab access
/// tokens, ...). Adapters also drop accounts the forge marks as bots.
fn looks_like_bot(login: &str) -> bool {
    login.ends_with("[bot]")
        || login.ends_with("_bot")
        || login.ends_with("-bot")
        || login.contains("_bot_")
        || login == "ghost"
}

/// Setting key: when the daemon last tried a merge (RFC 3339).
const LAST_KEY: &str = "merge_queue_last";

/// Take the turn to merge, once per `every` on all pods: two pods must not
/// merge two PRs side by side. When in doubt, no.
fn claim_turn(
    db: &dyn DatabaseBackend,
    now: chrono::DateTime<chrono::Utc>,
    every: chrono::Duration,
) -> bool {
    let new = now.to_rfc3339();
    let won = match db.get_app_setting(LAST_KEY) {
        Ok(None) => db.set_app_setting_if_absent(LAST_KEY, &new),
        Ok(Some(old)) => {
            let last = chrono::DateTime::parse_from_rfc3339(&old).ok();
            if last.is_some_and(|t| (now - t.to_utc()).abs() < every) {
                return false;
            }
            db.compare_and_set_app_setting(LAST_KEY, &old, &new)
        }
        Err(e) => Err(e),
    };
    won.unwrap_or_else(|e| {
        warn!("Merge queue: cannot take the turn to merge: {e:#}");
        false
    })
}

/// The merge queue of the daemon, for a repo with the `auto_merge` toggle on.
#[derive(Default)]
pub struct Scheduled {
    /// PRs whose merge the forge refused, with the run it happened in: they
    /// go to the back of the queue, so one of them cannot block the others.
    refused: HashMap<u64, u64>,
    runs: u64,
}

impl Scheduled {
    /// Merge the first PR, in score order, that the repo filters and
    /// [`merge_gate`] allow. One merge at most: the others are checked again
    /// on the new base by the next run. Returns the merged PR.
    pub async fn run(
        &mut self,
        config: &Config,
        features: &RepoFeatures,
        db: &dyn DatabaseBackend,
        gh: &GhClient,
        every: chrono::Duration,
    ) -> Option<u64> {
        let filters = &features.filters;
        // Both run the injection check, see `processed`.
        let analyzed = features.analyze_prs || features.review_prs;
        if !config.queue.auto_merge {
            return None;
        }
        let pulls = match db.get_open_pulls() {
            Ok(pulls) => pulls,
            Err(e) => {
                warn!("Merge queue: cannot read the open PRs: {e:#}");
                return None;
            }
        };
        let mut queue: Vec<ScoredPr> = pulls
            .iter()
            .map(|pr| score_pr(pr, config))
            .filter(|p| p.score >= config.queue.merge_threshold)
            .collect();
        if queue.is_empty() || !claim_turn(db, chrono::Utc::now(), every) {
            return None;
        }
        self.runs += 1;
        self.refused
            .retain(|n, _| queue.iter().any(|p| p.pr.number == *n));
        queue.sort_by_key(|p| {
            let refused = self.refused.get(&p.pr.number).copied().unwrap_or(0);
            (refused, std::cmp::Reverse(p.score))
        });

        // The stricter of the two settings.
        let approvals = config
            .queue
            .required_approvals
            .max(filters.auto_merge_min_approvals);

        for ScoredPr { pr, .. } in &queue {
            let n = pr.number;
            if let Err(why) = filters_gate(config, filters, gh, pr).await {
                info!("Merge queue: PR #{n} skipped: {why}");
                continue;
            }
            match try_merge(config, db, gh, pr, approvals, analyzed).await {
                Attempt::Blocked(_) => {}
                Attempt::Merged(_) => return Some(n),
                Attempt::Failed(_) => {
                    // It may have been merged after all: nothing more until
                    // the next sync.
                    self.refused.insert(n, self.runs);
                    return None;
                }
            }
        }
        None
    }
}

/// Repo filters of the Settings page that apply to an automatic merge.
async fn filters_gate(
    config: &Config,
    filters: &RepoFilters,
    gh: &GhClient,
    pr: &PullRequest,
) -> std::result::Result<(), String> {
    let author = pr.author.as_deref();
    if config.prs_blacklist.contains(&pr.number) {
        return Err("in prs_blacklist".into());
    }
    if filters.is_author_skipped(author) {
        return Err("its author is in skip_authors".into());
    }
    if !filters.branch_allowed(pr.base_ref.as_deref()) {
        return Err("its base is not in target_branches".into());
    }
    let only = &filters.auto_merge_only_authors;
    if !only.is_empty() && !author.is_some_and(|a| only.iter().any(|o| o.eq_ignore_ascii_case(a))) {
        return Err("its author is not in auto_merge_only_authors".into());
    }
    let only = &filters.auto_merge_only_labels;
    if !only.is_empty() && !pr.labels.iter().any(|l| only.contains(l)) {
        return Err("it has no label of auto_merge_only_labels".into());
    }
    let max = filters.auto_merge_max_loc as usize;
    if max > 0 {
        let diff = gh
            .fetch_pr_diff(pr.number)
            .await
            .map_err(|e| format!("cannot read its diff: {e:#}"))?;
        let loc = changed_lines(&diff);
        if loc > max {
            return Err(format!("{loc} changed lines (auto_merge_max_loc = {max})"));
        }
    }
    Ok(())
}

/// Added and removed lines of a diff.
fn changed_lines(diff: &str) -> usize {
    let mut in_hunk = false;
    diff.lines()
        .filter(|l| {
            if l.starts_with("diff --git ") {
                in_hunk = false;
            } else if l.starts_with("@@") {
                in_hunk = true;
            }
            in_hunk && (l.starts_with('+') || l.starts_with('-'))
        })
        .count()
}

/// Result of [`try_merge`], with the line to print.
enum Attempt {
    /// [`merge_gate`] said no: nothing was sent to the forge.
    Blocked(String),
    Merged(String),
    /// The forge did not merge it, or did not say.
    Failed(String),
}

/// Merge the top PR when [`merge_gate`] allows it. Returns the line to print.
pub async fn merge_top(
    config: &Config,
    db: &dyn DatabaseBackend,
    gh: &GhClient,
    pr: &PullRequest,
) -> String {
    let approvals = config.queue.required_approvals;
    match try_merge(config, db, gh, pr, approvals, config.pr.enabled).await {
        Attempt::Blocked(s) | Attempt::Merged(s) | Attempt::Failed(s) => s,
    }
}

/// Merge `pr` when [`merge_gate`] allows it, pinned to the scored head SHA.
async fn try_merge(
    config: &Config,
    db: &dyn DatabaseBackend,
    gh: &GhClient,
    pr: &PullRequest,
    approvals: u32,
    analyzed: bool,
) -> Attempt {
    // The pause switch and the daily limit ([autonomy], #268) come last,
    // right before the merge.
    let gate = merge_gate(config, db, gh, pr, approvals, analyzed).await;
    let (sha, slot) = match gate.and_then(|sha| {
        let slot = super::autonomy::may_merge(config, db).map_err(|why| why.to_string())?;
        Ok((sha, slot))
    }) {
        Ok(ready) => ready,
        Err(why) => {
            info!("PR #{} not merged: {why}", pr.number);
            return Attempt::Blocked(format!("PR #{} not merged: {why}.", pr.number));
        }
    };
    let squash = config.queue.strategy.eq_ignore_ascii_case("squash");
    let result = gh.merge_pr(pr.number, Some(&sha), squash).await;
    // An error gives the slot back. `NotMerged` counts: Azure DevOps can
    // still finish the merge later.
    if result.is_ok() {
        slot.keep();
    }
    match result {
        Ok(MergeOutcome::Merged) => {
            info!("Merged PR #{}", pr.number);
            Attempt::Merged(format!("Merged PR #{}.", pr.number))
        }
        Ok(MergeOutcome::NotMerged) => {
            warn!("PR #{}: merge accepted but not merged", pr.number);
            Attempt::Failed(format!(
                "PR #{} was not merged (the forge did not merge it).",
                pr.number
            ))
        }
        Err(e) => {
            warn!("Failed to merge PR #{}: {e:#}", pr.number);
            Attempt::Failed(format!("Failed to merge PR #{}: {e:#}", pr.number))
        }
    }
}

fn score_pr(pr: &PullRequest, config: &Config) -> ScoredPr {
    let (score, breakdown) = super::pr_health::score_pr_with(pr, &config.scoring.pr);
    ScoredPr {
        pr: pr.clone(),
        score,
        breakdown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_provider::github::GitHubProvider;
    use crate::git_provider::gitlab::GitLabProvider;
    use crate::git_provider::http::{Auth, Rest};
    use crate::git_provider::mock::{MockServer, Reply};
    use crate::git_provider::GitProvider;
    use serde_json::{json, Value};

    const P: &str = "/api/v4/projects/g%2Fp";

    /// The PR as it was scored (DB copy), labelled high priority by the AI.
    fn scored() -> PullRequest {
        PullRequest {
            number: 5,
            title: "t".into(),
            body: None,
            state: "open".into(),
            labels: vec!["priority:critical".into()],
            author: Some("alice".into()),
            head_sha: Some("abc".into()),
            base_sha: None,
            head_ref: None,
            base_ref: None,
            mergeable: Some(true),
            ci_status: Some("success".into()),
            created_at: String::new(),
            updated_at: String::new(),
            review_decision: None,
            review_decision_at: None,
            reactions_plus1: 0,
        }
    }

    fn on(config: &mut Config) -> &mut Config {
        config.queue.auto_merge = true;
        config
    }

    fn live_mr(sha: &str, pipeline: &str, conflicts: bool) -> Value {
        json!({"iid": 5, "state": "opened", "sha": sha, "author": {"username": "alice"},
               "has_conflicts": conflicts, "detailed_merge_status": "mergeable",
               "head_pipeline": {"status": pipeline}})
    }

    /// Live MR + approvals: bob (Developer), the author, a project bot,
    /// wshm itself and carol (Reporter) approved.
    fn gitlab_with(server: &MockServer, mr: Value) -> GitLabProvider {
        server.on("GET", &format!("{P}/merge_requests/5"), Reply::json(mr));
        server.on(
            "GET",
            &format!("{P}/merge_requests/5/approvals"),
            Reply::json(json!({"approved_by": [
                {"user": {"username": "alice"}},
                {"user": {"username": "project_7_bot_3f2a"}},
                {"user": {"username": "helper", "bot": true}},
                {"user": {"username": "wshm-bot"}},
                {"user": {"username": "carol"}},
                {"user": {"username": "bob"}}
            ]})),
        );
        server.on(
            "GET",
            "/api/v4/user",
            Reply::json(json!({"username": "wshm-bot"})),
        );
        for (name, id, level) in [("bob", 1, 30), ("carol", 2, 20), ("alice", 3, 40)] {
            server.on(
                "GET",
                "/api/v4/users",
                Reply::json(json!([{"id": id, "username": name}]))
                    .when_query(&format!("username={name}")),
            );
            server.on(
                "GET",
                &format!("{P}/members/all/{id}"),
                Reply::json(json!({"access_level": level})),
            );
        }
        GitLabProvider::with_rest(
            Rest::new("GitLab", Auth::Header("Authorization", "Bearer t".into())).unwrap(),
            &server.url(),
            "g/p",
            "<!-- wshm -->".into(),
        )
    }

    /// The PR as scored was processed by wshm at commit `head`.
    fn processed_at(head: &str) -> crate::db::Database {
        let db = crate::db::Database::open_memory().unwrap();
        db.upsert_pull(&scored()).unwrap();
        crate::pipelines::processed::mark(&db, 5, head);
        db
    }

    #[tokio::test]
    async fn a_push_that_was_not_analyzed_is_not_merged() {
        let server = MockServer::start().await;
        server.on(
            "PUT",
            &format!("{P}/merge_requests/5/merge"),
            Reply::json(json!({"state": "merged"})),
        );
        let gl = gitlab_with(&server, live_mr("abc", "success", false));
        // The last push is synced and green, its analysis is held back by
        // `reanalysis_interval_minutes`.
        let db = processed_at("old");
        let mut config = Config::default();
        on(&mut config);
        let msg = merge_top(&config, &db, &gl, &scored()).await;
        assert!(puts(&server).is_empty(), "{msg}");
        assert!(msg.contains("has not processed commit abc"), "{msg}");

        // Without PR analysis there is nothing to wait for.
        config.pr.enabled = false;
        let msg = merge_top(&config, &db, &gl, &scored()).await;
        assert_eq!(msg, "Merged PR #5.");
    }

    #[tokio::test]
    async fn a_blacklisted_pr_is_neither_merged_nor_in_the_way() {
        let server = MockServer::start().await;
        let gl = gitlab_with(&server, live_mr("abc", "success", false));
        let db = processed_at("abc");
        let mut config = Config::default();
        on(&mut config).queue.merge_threshold = 0;
        let args = QueueArgs { apply: true };
        super::run(&config, &db, &gl, &args, true, None)
            .await
            .unwrap();
        assert_eq!(puts(&server).len(), 1);

        config.prs_blacklist = vec![5];
        super::run(&config, &db, &gl, &args, true, None)
            .await
            .unwrap();
        assert_eq!(puts(&server).len(), 1);
        // The next one takes its place.
        db.upsert_pull(&PullRequest {
            number: 6,
            labels: Vec::new(),
            ..scored()
        })
        .unwrap();
        super::run(&config, &db, &gl, &args, true, None)
            .await
            .unwrap();
        assert!(server
            .requests()
            .iter()
            .any(|r| r.path.ends_with("merge_requests/6")));
    }

    fn puts(server: &MockServer) -> Vec<Value> {
        server
            .requests()
            .into_iter()
            .filter(|r| r.method == "PUT")
            .map(|r| r.json())
            .collect()
    }

    #[tokio::test]
    async fn merges_only_when_every_gate_holds() {
        let server = MockServer::start().await;
        server.on(
            "PUT",
            &format!("{P}/merge_requests/5/merge"),
            Reply::json(json!({"state": "merged"})),
        );
        let gl = gitlab_with(&server, live_mr("abc", "success", false));
        let db = processed_at("abc");
        let mut config = Config::default();
        config.queue.strategy = "squash".into();
        let msg = merge_top(on(&mut config), &db, &gl, &scored()).await;
        assert_eq!(msg, "Merged PR #5.");
        // Pinned to the scored head, merged now (never scheduled on CI).
        assert_eq!(puts(&server), vec![json!({"sha": "abc", "squash": true})]);
    }

    #[tokio::test]
    async fn auto_merge_is_off_by_default() {
        let server = MockServer::start().await;
        let gl = gitlab_with(&server, live_mr("abc", "success", false));
        let db = crate::db::Database::open_memory().unwrap();
        let config = Config::default();
        assert!(!config.queue.auto_merge);
        assert_eq!(config.queue.required_approvals, 1);
        let msg = merge_top(&config, &db, &gl, &scored()).await;
        assert!(msg.contains("auto_merge is off"), "{msg}");
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn refuses_pending_ci_moved_head_conflicts_and_flagged() {
        let db = crate::db::Database::open_memory().unwrap();
        let mut config = Config::default();
        let config = on(&mut config);
        for (mr, why) in [
            (live_mr("abc", "running", false), "CI is still running"),
            (live_mr("abc", "failed", false), "CI is failure"),
            (live_mr("def", "success", false), "new commits"),
            (live_mr("abc", "success", true), "conflicts"),
        ] {
            let server = MockServer::start().await;
            let gl = gitlab_with(&server, mr);
            let msg = merge_top(config, &db, &gl, &scored()).await;
            assert!(msg.contains(why), "{why}: {msg}");
            assert!(puts(&server).is_empty(), "{why}");
        }

        db.upsert_injection_flag(&crate::db::injection::InjectionFlagRow {
            kind: "pull".into(),
            number: 5,
            pipeline: "review".into(),
            score: 9,
            reasons: vec![],
            findings: vec![],
            blocked: true,
            detected_at: String::new(),
        })
        .unwrap();
        let server = MockServer::start().await;
        let gl = gitlab_with(&server, live_mr("abc", "success", false));
        let msg = merge_top(config, &db, &gl, &scored()).await;
        assert!(msg.contains("prompt injection"), "{msg}");
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn approvals_need_members_with_write_access() {
        let db = processed_at("abc");
        let mut config = Config::default();
        // Only bob counts: author, bots, wshm itself and a Reporter do not.
        on(&mut config).queue.required_approvals = 2;
        let server = MockServer::start().await;
        let gl = gitlab_with(&server, live_mr("abc", "success", false));
        let msg = merge_top(&config, &db, &gl, &scored()).await;
        assert!(msg.contains("1/2 approval"), "{msg}");
        assert!(puts(&server).is_empty());

        // No approval at all: a high score (AI priority label) does not
        // stand in for one.
        config.queue.required_approvals = 1;
        let server = MockServer::start().await;
        server.on(
            "GET",
            &format!("{P}/merge_requests/5"),
            Reply::json(live_mr("abc", "success", false)),
        );
        server.on(
            "GET",
            &format!("{P}/merge_requests/5/approvals"),
            Reply::json(json!({"approved_by": [], "approvals_left": 0})),
        );
        let gl = GitLabProvider::with_rest(
            Rest::new("GitLab", Auth::Header("Authorization", "Bearer t".into())).unwrap(),
            &server.url(),
            "g/p",
            "<!-- wshm -->".into(),
        );
        let msg = merge_top(&config, &db, &gl, &scored()).await;
        assert!(msg.contains("0/1 approval"), "{msg}");
        assert!(puts(&server).is_empty());
    }

    #[tokio::test]
    async fn failed_merge_put_is_not_retried_and_reports_the_real_state() {
        let db = processed_at("abc");
        let mut config = Config::default();
        let config = on(&mut config);

        // 502 but GitLab merged it anyway: reported as merged.
        let server = MockServer::start().await;
        server.on(
            "PUT",
            &format!("{P}/merge_requests/5/merge"),
            Reply::json(json!({"message": "502"})).status(502),
        );
        let gl = gitlab_with(&server, live_mr("abc", "success", false));
        let sha = merge_gate(config, &db, &gl, &scored(), 1, true)
            .await
            .unwrap();
        assert_eq!(sha, "abc");
        // The re-read after the error sees it merged.
        let server2 = MockServer::start().await;
        server2.on(
            "PUT",
            &format!("{P}/merge_requests/5/merge"),
            Reply::json(json!({"message": "502"})).status(502),
        );
        server2.on(
            "GET",
            &format!("{P}/merge_requests/5"),
            Reply::json(json!({"iid": 5, "state": "merged"})),
        );
        let gl2 = GitLabProvider::with_rest(
            Rest::new("GitLab", Auth::Header("Authorization", "Bearer t".into())).unwrap(),
            &server2.url(),
            "g/p",
            "<!-- wshm -->".into(),
        );
        assert_eq!(
            gl2.merge_pr(5, Some(&sha), false).await.unwrap(),
            MergeOutcome::Merged
        );
        assert_eq!(puts(&server2).len(), 1);

        // 502 and still open: an error that says so, one PUT only.
        let msg = merge_top(config, &db, &gl, &scored()).await;
        assert!(
            msg.starts_with("Failed to merge PR #5") && msg.contains("not merged"),
            "{msg}"
        );
        assert_eq!(puts(&server).len(), 1);
    }

    const G: &str = "/repos/o/r";

    fn run(name: &str, status: &str, conclusion: Value) -> Value {
        json!({"name": name, "status": status, "conclusion": conclusion})
    }

    /// GitHub PR #5 on head `abc`, approved by bob on that head, by carol on
    /// an older one and by an app, with these check runs and statuses.
    fn github_with(server: &MockServer, runs: Vec<Value>, statuses: Vec<Value>) -> GitHubProvider {
        server.on(
            "GET",
            &format!("{G}/pulls/5"),
            Reply::json(json!({"number": 5, "state": "open", "mergeable": true,
                "user": {"login": "alice"}, "head": {"sha": "abc", "ref": "f"},
                "base": {"sha": "b", "ref": "main"}})),
        );
        server.on(
            "GET",
            &format!("{G}/commits/abc/check-runs"),
            Reply::json(json!({"total_count": runs.len(), "check_runs": runs})),
        );
        server.on(
            "GET",
            &format!("{G}/commits/abc/status"),
            Reply::json(json!({"state": "pending", "total_count": statuses.len(),
                "statuses": statuses})),
        );
        let review = |login: &str, kind: &str, sha: &str| {
            json!({"user": {"login": login, "type": kind}, "state": "APPROVED",
                   "commit_id": sha, "author_association": "MEMBER"})
        };
        server.on(
            "GET",
            &format!("{G}/pulls/5/reviews"),
            Reply::json(json!([
                review("bob", "User", "abc"),
                review("carol", "User", "old"),
                review("helper[bot]", "Bot", "abc"),
            ])),
        );
        for name in ["bob", "carol"] {
            server.on(
                "GET",
                &format!("{G}/collaborators/{name}/permission"),
                Reply::json(json!({"permission": "write"})),
            );
        }
        GitHubProvider::for_tests(&server.url(), "rebase")
    }

    fn green(name: &str) -> Value {
        run(name, "completed", json!("success"))
    }

    #[tokio::test]
    async fn github_merges_when_every_os_is_green() {
        let server = MockServer::start().await;
        server.on(
            "PUT",
            &format!("{G}/pulls/5/merge"),
            Reply::json(json!({"merged": true, "sha": "m"})),
        );
        // A red check that is not required does not block.
        let runs = vec![
            green("Linux"),
            green("macOS"),
            green("Windows"),
            run("coverage", "completed", json!("failure")),
        ];
        let gh = github_with(&server, runs, vec![]);
        let db = processed_at("abc");
        let mut config = Config::default();
        on(&mut config).queue.required_checks =
            vec!["Linux".into(), "macOS".into(), "Windows".into()];
        let msg = merge_top(&config, &db, &gh, &scored()).await;
        assert_eq!(msg, "Merged PR #5.");
        assert_eq!(
            puts(&server),
            vec![json!({"sha": "abc", "merge_method": "rebase"})]
        );

        // carol approved an older commit and the app is not a human.
        config.queue.required_approvals = 2;
        let msg = merge_top(&config, &db, &gh, &scored()).await;
        assert!(msg.contains("1/2 approval"), "{msg}");
        assert_eq!(puts(&server).len(), 1);
    }

    /// A second green PR, #6 on head `def`, whose merge answers `status`.
    fn second_pr(server: &MockServer, status: u16) {
        server.on(
            "GET",
            &format!("{G}/pulls/6"),
            Reply::json(json!({"number": 6, "state": "open", "mergeable": true,
                "user": {"login": "dave"}, "head": {"sha": "def", "ref": "g"},
                "base": {"sha": "b", "ref": "main"}})),
        );
        server.on(
            "GET",
            &format!("{G}/commits/def/check-runs"),
            Reply::json(json!({"total_count": 1, "check_runs": [green("Linux")]})),
        );
        server.on(
            "GET",
            &format!("{G}/commits/def/status"),
            Reply::json(json!({"state": "pending", "total_count": 0, "statuses": []})),
        );
        server.on(
            "PUT",
            &format!("{G}/pulls/6/merge"),
            Reply::json(json!({"merged": true, "message": "x"})).status(status),
        );
    }

    /// Open PRs #5 (alice) and #6 (dave), #5 first in score order.
    fn db_with_two() -> crate::db::Database {
        let db = processed_at("abc");
        let second = PullRequest {
            number: 6,
            labels: vec![],
            author: Some("dave".into()),
            head_sha: Some("def".into()),
            base_ref: Some("main".into()),
            ..scored()
        };
        db.upsert_pull(&second).unwrap();
        crate::pipelines::processed::mark(&db, 6, "def");
        db
    }

    fn features(filters: RepoFilters) -> RepoFeatures {
        RepoFeatures {
            analyze_prs: true,
            filters,
            ..Default::default()
        }
    }

    fn scheduled_config() -> Config {
        let mut config = Config::default();
        on(&mut config).queue.merge_threshold = -1000;
        config.queue.required_approvals = 0;
        config
    }

    /// The diffs of #5 and #6: one file, 3 changed lines. Call it before
    /// `github_with`.
    fn diffs(server: &MockServer, path: &str) {
        let diff = format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1,2 @@\n-a\n+b\n+c\n"
        );
        for n in [5, 6] {
            let reply = Reply::text(&diff).when_accept("diff");
            server.on("GET", &format!("{G}/pulls/{n}"), reply);
        }
    }

    /// PRs merged on `server`, by number.
    fn merged(server: &MockServer) -> Vec<String> {
        server
            .requests()
            .iter()
            .filter(|r| r.method == "PUT")
            .map(|r| r.path.clone())
            .collect()
    }

    const NOW: chrono::Duration = chrono::Duration::zero();

    #[tokio::test]
    async fn scheduled_run_skips_a_blocked_pr_and_merges_one() {
        let server = MockServer::start().await;
        diffs(&server, "src/a.rs");
        // #5 is first but one of its checks is red.
        let gh = github_with(
            &server,
            vec![run("Linux", "completed", json!("failure"))],
            vec![],
        );
        second_pr(&server, 200);
        let db = db_with_two();
        let config = scheduled_config();
        let on = features(RepoFilters::default());
        let mut queue = Scheduled::default();
        assert_eq!(queue.run(&config, &on, &db, &gh, NOW).await, Some(6));
        assert_eq!(merged(&server), [format!("{G}/pulls/6/merge")]);

        // Another pod right after: not its turn.
        let hour = chrono::Duration::hours(1);
        let mut other = Scheduled::default();
        assert_eq!(other.run(&config, &on, &db, &gh, hour).await, None);

        // `[queue] auto_merge` off: the toggle of the repo is not enough.
        let mut off = scheduled_config();
        off.queue.auto_merge = false;
        assert_eq!(queue.run(&off, &on, &db, &gh, NOW).await, None);
        assert_eq!(merged(&server).len(), 1);
    }

    #[tokio::test]
    async fn scheduled_run_waits_for_the_analysis_of_the_last_push() {
        let server = MockServer::start().await;
        diffs(&server, "src/a.rs");
        let gh = github_with(&server, vec![green("Linux")], vec![]);
        second_pr(&server, 200);
        server.on(
            "PUT",
            &format!("{G}/pulls/5/merge"),
            Reply::json(json!({"merged": true, "sha": "m"})),
        );
        let db = db_with_two();
        crate::pipelines::processed::mark(&db, 5, "old");
        let config = scheduled_config();
        let mut on = features(RepoFilters::default());
        let mut queue = Scheduled::default();
        // #5 is first but its last push is still to be analyzed.
        assert_eq!(queue.run(&config, &on, &db, &gh, NOW).await, Some(6));
        // A review alone runs the injection check too.
        on.analyze_prs = false;
        on.review_prs = true;
        assert_eq!(queue.run(&config, &on, &db, &gh, NOW).await, Some(6));
        // wshm looks at no PR of this repo: nothing to wait for.
        on.review_prs = false;
        assert_eq!(queue.run(&config, &on, &db, &gh, NOW).await, Some(5));
    }

    #[tokio::test]
    async fn a_refused_merge_does_not_block_the_queue() {
        let server = MockServer::start().await;
        diffs(&server, "src/a.rs");
        let gh = github_with(&server, vec![green("Linux")], vec![]);
        second_pr(&server, 200);
        server.on(
            "PUT",
            &format!("{G}/pulls/5/merge"),
            Reply::json(json!({"message": "branch protection"})).status(405),
        );
        let db = db_with_two();
        let config = scheduled_config();
        let on = features(RepoFilters::default());
        let mut queue = Scheduled::default();
        assert_eq!(queue.run(&config, &on, &db, &gh, NOW).await, None);
        assert_eq!(merged(&server), [format!("{G}/pulls/5/merge")]);
        assert_eq!(queue.run(&config, &on, &db, &gh, NOW).await, Some(6));
        assert_eq!(merged(&server).len(), 2);
    }

    #[tokio::test]
    async fn scheduled_run_applies_the_repo_filters() {
        let server = MockServer::start().await;
        diffs(&server, "src/a.rs");
        let gh = github_with(&server, vec![green("Linux")], vec![]);
        let config = scheduled_config();
        let list = |s: &str| vec![s.to_string()];
        let base = RepoFilters::default;
        for (filters, blacklist, why) in [
            (
                RepoFilters {
                    skip_authors: list("alice"),
                    ..base()
                },
                vec![],
                "skip_authors",
            ),
            (
                RepoFilters {
                    target_branches: list("dev"),
                    ..base()
                },
                vec![],
                "target_branches",
            ),
            (
                RepoFilters {
                    auto_merge_only_authors: list("bob"),
                    ..base()
                },
                vec![],
                "only_authors",
            ),
            (
                RepoFilters {
                    auto_merge_only_labels: list("ok"),
                    ..base()
                },
                vec![],
                "only_labels",
            ),
            (
                RepoFilters {
                    auto_merge_max_loc: 2,
                    ..base()
                },
                vec![],
                "3 changed lines",
            ),
            (base(), vec![5], "prs_blacklist"),
        ] {
            let mut config = scheduled_config();
            config.prs_blacklist = blacklist;
            let e = filters_gate(&config, &filters, &gh, &scored())
                .await
                .unwrap_err();
            assert!(e.contains(why), "{why}: {e}");
        }
        let ok = RepoFilters {
            auto_merge_only_authors: list("Alice"),
            auto_merge_max_loc: 3,
            ..base()
        };
        filters_gate(&config, &ok, &gh, &scored()).await.unwrap();

        // bob is the only valid approver: 2 asked by the repo, 0 in the TOML.
        let db = processed_at("abc");
        let two = features(RepoFilters {
            auto_merge_min_approvals: 2,
            ..base()
        });
        let mut queue = Scheduled::default();
        assert_eq!(queue.run(&config, &two, &db, &gh, NOW).await, None);
        assert!(merged(&server).is_empty());
    }

    #[tokio::test]
    async fn protected_paths_need_a_human_even_without_required_approvals() {
        let db = processed_at("abc");
        for (path, approved, ok) in [
            ("src/a.rs", false, true),
            (".github/workflows/ci.yml", false, false),
            ("build.rs", false, false),
            (".github/workflows/ci.yml", true, true),
        ] {
            let server = MockServer::start().await;
            diffs(&server, path);
            if !approved {
                let none = Reply::json(json!([]));
                server.on("GET", &format!("{G}/pulls/5/reviews"), none);
            }
            let gh = github_with(&server, vec![green("Linux")], vec![]);
            let gate = merge_gate(&scheduled_config(), &db, &gh, &scored(), 0, true).await;
            assert_eq!(gate.is_ok(), ok, "{path} {approved}: {gate:?}");
            if let Err(why) = gate {
                assert!(why.contains("0/1 approval"), "{why}");
            }
        }
    }

    #[tokio::test]
    async fn an_error_found_by_the_review_needs_a_human() {
        let db = processed_at("abc");
        for (severity, approved, ok) in [
            ("warning", false, true),
            ("error", false, false),
            ("error", true, true),
        ] {
            let comment = json!({"path": "a.rs", "line": 1, "body": "b", "severity": severity});
            db.upsert_pr_review(&crate::db::reviews::PrReviewRow {
                pr_number: 5,
                result: serde_json::from_value(json!({"comments": [comment]})).unwrap(),
                posted_to_github: true,
                content_hash: None,
                reviewed_at: "2026-12-24T00:00:00Z".into(),
            })
            .unwrap();
            let server = MockServer::start().await;
            diffs(&server, "src/a.rs");
            if !approved {
                let none = Reply::json(json!([]));
                server.on("GET", &format!("{G}/pulls/5/reviews"), none);
            }
            let gh = github_with(&server, vec![green("Linux")], vec![]);
            let gate = merge_gate(&scheduled_config(), &db, &gh, &scored(), 0, true).await;
            assert_eq!(gate.is_ok(), ok, "{severity} {approved}: {gate:?}");
            if let Err(why) = gate {
                assert!(why.contains("0/1 approval"), "{why}");
            }
        }
    }

    #[tokio::test]
    async fn github_refuses_an_os_that_is_missing_skipped_running_or_red() {
        let db = processed_at("abc");
        let mut config = Config::default();
        on(&mut config).queue.required_checks = vec!["Linux".into(), "Windows".into()];
        let own = |state: &str| json!({"context": "wshm/review", "state": state});
        for (windows, statuses, why) in [
            (vec![], vec![], "did not run: Windows"),
            (
                vec![run("Windows", "completed", json!("skipped"))],
                vec![],
                "did not run: Windows",
            ),
            (
                vec![run("Windows", "queued", Value::Null)],
                vec![],
                "still running: next run (Windows)",
            ),
            (
                vec![run("Windows", "completed", json!("cancelled"))],
                vec![],
                "CI is failure: Windows",
            ),
            // Green on push, red on pull request: red.
            (
                vec![
                    green("Windows"),
                    run("Windows", "completed", json!("timed_out")),
                ],
                vec![],
                "CI is failure: Windows",
            ),
            // wshm's own review status always counts.
            (
                vec![green("Windows")],
                vec![own("pending")],
                "(wshm/review)",
            ),
            (vec![green("Windows")], vec![own("failure")], "wshm/review"),
        ] {
            let server = MockServer::start().await;
            let mut runs = vec![green("Linux")];
            runs.extend(windows);
            let gh = github_with(&server, runs, statuses);
            let msg = merge_top(&config, &db, &gh, &scored()).await;
            assert!(msg.contains(why), "{why}: {msg}");
            assert!(puts(&server).is_empty(), "{why}");
        }
    }

    #[tokio::test]
    async fn github_without_required_checks_needs_every_check_green() {
        let db = processed_at("abc");
        let mut config = Config::default();
        let config = on(&mut config);
        for (runs, why) in [
            (vec![], "no CI status"),
            (
                vec![run("docs", "completed", json!("skipped"))],
                "no CI status",
            ),
            (
                vec![green("a"), run("b", "completed", json!("failure"))],
                "CI is failure: b",
            ),
            (
                vec![green("a"), run("b", "in_progress", Value::Null)],
                "still running",
            ),
        ] {
            let server = MockServer::start().await;
            let gh = github_with(&server, runs, vec![]);
            let msg = merge_top(config, &db, &gh, &scored()).await;
            assert!(msg.contains(why), "{why}: {msg}");
            assert!(puts(&server).is_empty(), "{why}");
        }
        let server = MockServer::start().await;
        let runs = vec![green("a"), run("docs", "completed", json!("skipped"))];
        let gh = github_with(
            &server,
            runs,
            vec![json!({"context": "s", "state": "success"})],
        );
        assert_eq!(
            merge_gate(config, &db, &gh, &scored(), 1, true)
                .await
                .as_deref(),
            Ok("abc")
        );
    }

    #[tokio::test]
    async fn github_checks_that_cannot_be_read_block_the_merge() {
        let db = processed_at("abc");
        let mut config = Config::default();
        let config = on(&mut config);
        for reply in [
            Reply::json(json!({"message": "Resource not accessible"})).status(403),
            // Fewer check runs than announced.
            Reply::json(json!({"total_count": 3, "check_runs": []})),
        ] {
            let server = MockServer::start().await;
            server.on("GET", &format!("{G}/commits/abc/check-runs"), reply);
            let gh = github_with(&server, vec![green("a")], vec![]);
            let msg = merge_top(config, &db, &gh, &scored()).await;
            assert!(msg.contains("cannot read its CI checks"), "{msg}");
            assert!(puts(&server).is_empty());
        }
    }

    #[tokio::test]
    async fn github_failed_merge_is_not_retried_and_reports_the_real_state() {
        let db = processed_at("abc");
        let mut config = Config::default();
        let config = on(&mut config);
        for (status, merged, want) in [
            (405, 404, "Pull Request is not mergeable"),
            (409, 404, "Pull Request is not mergeable"),
            (502, 204, "Merged PR #5."),
        ] {
            let server = MockServer::start().await;
            server.on(
                "PUT",
                &format!("{G}/pulls/5/merge"),
                Reply::json(json!({"message": "Pull Request is not mergeable"})).status(status),
            );
            server.on(
                "GET",
                &format!("{G}/pulls/5/merge"),
                Reply::text("").status(merged),
            );
            let gh = github_with(&server, vec![green("a")], vec![]);
            let msg = merge_top(config, &db, &gh, &scored()).await;
            assert!(msg.contains(want), "{want}: {msg}");
            assert_eq!(puts(&server).len(), 1);
        }
    }

    #[tokio::test]
    async fn requested_changes_and_unsupported_required_checks_block() {
        let db = processed_at("abc");
        let mut config = Config::default();
        let config = on(&mut config);
        let server = MockServer::start().await;
        let gl = gitlab_with(&server, live_mr("abc", "success", false));
        let mut pr = scored();
        pr.review_decision = Some("changes_requested".into());
        let msg = merge_top(config, &db, &gl, &pr).await;
        assert!(msg.contains("requested changes"), "{msg}");

        // Never silently ignored on a forge that cannot check them.
        config.queue.required_checks = vec!["Linux".into()];
        let msg = merge_top(config, &db, &gl, &scored()).await;
        assert!(msg.contains("required_checks is not supported"), "{msg}");
        assert!(puts(&server).is_empty());
    }

    #[tokio::test]
    async fn pause_and_daily_limit_stop_the_merge() {
        let merge = format!("{P}/merge_requests/5/merge");
        let db = processed_at("abc");
        let mut config = Config::default();
        on(&mut config).autonomy.max_merges_per_day = 1;

        // The forge refuses: nothing merged, nothing counted.
        let server = MockServer::start().await;
        server.on(
            "PUT",
            &merge,
            Reply::json(json!({"message": "405"})).status(405),
        );
        let gl = gitlab_with(&server, live_mr("abc", "success", false));
        let msg = merge_top(&config, &db, &gl, &scored()).await;
        assert!(msg.starts_with("Failed to merge"), "{msg}");

        let server = MockServer::start().await;
        server.on("PUT", &merge, Reply::json(json!({"state": "merged"})));
        let gl = gitlab_with(&server, live_mr("abc", "success", false));
        crate::pipelines::autonomy::set_paused(&db, true).unwrap();
        let msg = merge_top(&config, &db, &gl, &scored()).await;
        assert!(msg.contains("wshm resume"), "{msg}");
        assert!(puts(&server).is_empty());

        crate::pipelines::autonomy::set_paused(&db, false).unwrap();
        let msg = merge_top(&config, &db, &gl, &scored()).await;
        assert_eq!(msg, "Merged PR #5.");
        let msg = merge_top(&config, &db, &gl, &scored()).await;
        assert!(msg.contains("max_merges_per_day = 1"), "{msg}");
        assert_eq!(puts(&server).len(), 1);
    }

    #[tokio::test]
    async fn forge_without_merge_support_only_reports() {
        let db = processed_at("abc");
        let mut config = Config::default();
        let rec = crate::git_provider::recording::RecordingForge::default();
        let msg = merge_top(on(&mut config), &db, &rec, &scored()).await;
        assert!(msg.contains("not supported"), "{msg}");
    }
}
