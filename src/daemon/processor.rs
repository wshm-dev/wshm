use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::FutureExt;
use tokio::sync::{mpsc, Semaphore};
use tracing::{error, info, warn};

/// Maximum concurrent event processing tasks.
const MAX_CONCURRENT_TASKS: usize = 5;

use super::commands;
use super::lanes::{Job, Key, Lanes};
use super::{DaemonState, MultiDaemonState};
use crate::pipelines;

#[derive(Debug, Clone)]
pub struct WebhookEvent {
    pub id: i64,
    pub event_type: String,
    pub action: String,
    pub number: Option<u64>,
    pub payload: String,
}

pub async fn run(state: Arc<DaemonState>, mut rx: mpsc::Receiver<WebhookEvent>) {
    info!("Event processor started (max {MAX_CONCURRENT_TASKS} concurrent)");
    let (processor, tasks) = Processor::new();
    while let Some(event) = rx.recv().await {
        processor.submit(Arc::clone(&state), "", event);
    }

    tasks.end().await;
    info!("Event processor stopped");
}

/// Multi-repo processor: events are tagged with repo slug.
pub async fn run_multi(
    multi: Arc<MultiDaemonState>,
    mut rx: mpsc::Receiver<(String, WebhookEvent)>,
) {
    info!("Multi-repo event processor started (max {MAX_CONCURRENT_TASKS} concurrent)");
    let (processor, tasks) = Processor::new();
    while let Some((slug, event)) = rx.recv().await {
        let state = {
            let repos = multi.repos.read().await;
            match repos.get(&slug) {
                Some(s) => Arc::clone(s),
                None => {
                    error!("No state for repo '{slug}', dropping event id={}", event.id);
                    continue;
                }
            }
        };
        processor.submit(state, &slug, event);
    }

    tasks.end().await;
    info!("Multi-repo event processor stopped");
}

struct Processor {
    lanes: Lanes,
    permits: Semaphore,
    /// Token of the tasks at work. The timer of a held push has none: this
    /// push is pending in the database, for the next start.
    token: mpsc::WeakSender<()>,
}

/// The tasks at work: each one has a clone of `token`.
struct Tasks {
    token: mpsc::Sender<()>,
    ended: mpsc::Receiver<()>,
}

impl Tasks {
    /// Wait for the last task, even one that panicked.
    async fn end(self) {
        let Self { token, mut ended } = self;
        drop(token);
        ended.recv().await;
    }
}

impl Processor {
    fn new() -> (Arc<Self>, Tasks) {
        let (token, ended) = mpsc::channel(1);
        let processor = Self {
            lanes: Lanes::default(),
            permits: Semaphore::new(MAX_CONCURRENT_TASKS),
            token: token.downgrade(),
        };
        (Arc::new(processor), Tasks { token, ended })
    }

    /// Process `event`, after the ones of the same issue or PR.
    fn submit(self: &Arc<Self>, state: Arc<DaemonState>, slug: &str, event: WebhookEvent) {
        // Stopped: the event stays pending.
        let Some(token) = self.token.upgrade() else {
            return;
        };
        let this = Arc::clone(self);
        let Some(number) = event.number else {
            tokio::spawn(async move {
                let _token = token;
                let _permit = this.permits.acquire().await;
                process_event(&state, &event, None).await;
            });
            return;
        };
        let key = (slug.to_string(), number);
        let (start, replaced) = self.lanes.push(&key, Job { state, event });
        for job in replaced {
            set_aside(&job, "done", None);
        }
        if start {
            tokio::spawn(async move {
                let _token = token;
                this.run_lane(key).await;
            });
        }
    }

    async fn run_lane(self: Arc<Self>, key: Key) {
        let _permit = self.permits.acquire().await;
        while let Some((job, not_before)) = self.lanes.next(&key) {
            if job.state.is_cancelled() {
                set_aside(&job, "failed", Some("repo removed"));
                continue;
            }
            let run = process_event(&job.state, &job.event, not_before);
            // A panic must not leave the lane marked as running.
            let Ok(ran) = AssertUnwindSafe(run).catch_unwind().await else {
                set_aside(&job, "failed", Some("panicked"));
                continue;
            };
            if ran.ai_called {
                let at = Instant::now() + reanalysis_interval(&job.state);
                self.lanes.set_not_before(&key, at);
            }
            if let Some(wait) = ran.retry_in {
                self.hold(&key, job, wait);
            }
        }
    }

    /// Submit a push again after `wait`, or the newest one received by then.
    fn hold(self: &Arc<Self>, key: &Key, job: Job, wait: Duration) {
        let state = Arc::clone(&job.state);
        if let Some(replaced) = self.lanes.hold(key, job) {
            set_aside(&replaced, "done", None);
            return;
        }
        let (this, key) = (Arc::clone(self), key.clone());
        tokio::spawn(async move {
            state.sleep_or_cancel(wait).await;
            if let Some(job) = this.lanes.take_held(&key) {
                this.submit(job.state, &key.0, job.event);
            }
        });
    }
}

/// Final status of an event that is not (fully) processed.
fn set_aside(job: &Job, status: &str, error: Option<&str>) {
    let id = job.event.id;
    match error {
        Some(e) => error!("Event id={id} not processed: {e}"),
        None => info!("Event id={id} replaced by a newer one"),
    }
    if let Err(e) = job.state.db.update_event_status(id, status, error) {
        error!("Failed to update event status: {e}");
    }
}

/// Events received by the previous daemon and not processed when it stopped.
/// Those older than an hour are given up: a late command could surprise.
pub(super) fn left_over(state: &DaemonState) -> Vec<WebhookEvent> {
    let since = chrono::Utc::now() - chrono::Duration::hours(1);
    let rows = match state.db.take_pending_events(&since.to_rfc3339()) {
        Ok(rows) => rows,
        Err(e) => {
            error!("Failed to read the pending events: {e:#}");
            return Vec::new();
        }
    };
    if !rows.is_empty() {
        info!("{} event(s) left by the previous run", rows.len());
    }
    rows.into_iter()
        .map(|row| WebhookEvent {
            id: row.id,
            event_type: row.event_type,
            action: row.action,
            number: row.number,
            payload: row.payload,
        })
        .collect()
}

/// What the lane must know about a processed event.
#[derive(Default)]
struct Ran {
    /// A PR pipeline called the AI.
    ai_called: bool,
    /// Too soon to analyze this PR again: retry after this delay.
    retry_in: Option<Duration>,
}

fn reanalysis_interval(state: &DaemonState) -> Duration {
    Duration::from_secs(u64::from(state.config.pr.reanalysis_interval_minutes) * 60)
}

/// Time left before a PR may be analyzed again. `not_before` also covers a
/// failed analysis: it is not stored, but it had a cost.
fn wait_before_analysis(
    interval: Duration,
    analyzed_at: Option<&str>,
    not_before: Option<Instant>,
) -> Option<Duration> {
    let stored = analyzed_at
        .and_then(|at| at.parse::<chrono::DateTime<chrono::Utc>>().ok())
        .map(|at| (chrono::Utc::now() - at).to_std().unwrap_or_default())
        .and_then(|elapsed| interval.checked_sub(elapsed));
    let in_memory = not_before.and_then(|t| t.checked_duration_since(Instant::now()));
    stored.max(in_memory).filter(|wait| !wait.is_zero())
}

async fn process_event(
    state: &DaemonState,
    event: &WebhookEvent,
    not_before: Option<Instant>,
) -> Ran {
    let mut ran = Ran::default();
    info!(
        "Processing event id={} type={}.{}",
        event.id, event.event_type, event.action
    );

    // Mark as processing
    if let Err(e) = state.db.update_event_status(event.id, "processing", None) {
        error!("Failed to update event status: {e}");
        return ran;
    }

    // Every cache write below (direct fetch or the sync it triggers) is
    // attributed to the webhook in the change history.
    let result = crate::db::history::scoped(crate::db::history::SOURCE_WEBHOOK, async {
        match event.event_type.as_str() {
            "issues" => handle_issue(state, event).await,
            "pull_request" => handle_pull_request(state, event, not_before, &mut ran).await,
            "pull_request_review" => handle_pull_request_review(state, event).await,
            "issue_comment" => handle_comment(state, event).await,
            _ => {
                info!("Unknown event type: {}", event.event_type);
                Ok(())
            }
        }
    })
    .await;

    match result {
        // Pending again, so that a restart picks it up.
        Ok(()) if ran.retry_in.is_some() => {
            if let Err(e) = state.db.update_event_status(event.id, "pending", None) {
                error!("Failed to update event status to pending: {e}");
            }
        }
        Ok(()) => {
            info!("Event id={} processed successfully", event.id);
            if let Err(e) = state.db.update_event_status(event.id, "done", None) {
                error!("Failed to update event status to done: {e}");
            }
        }
        Err(e) => {
            error!("Event id={} failed: {e}", event.id);
            let err_msg = format!("{e:#}");
            if let Err(e2) = state
                .db
                .update_event_status(event.id, "failed", Some(&err_msg))
            {
                error!("Failed to update event status to failed: {e2}");
            }
        }
    }
    ran
}

async fn handle_issue(state: &DaemonState, event: &WebhookEvent) -> anyhow::Result<()> {
    let number = event.number;
    info!("Handling issue event: number={number:?}");

    // A collaborator's approval label (#235): recorded bound to the content
    // of the event, then the triage re-runs once for it.
    let approved = event.action == "labeled"
        && match serde_json::from_str::<serde_json::Value>(&event.payload) {
            Ok(p) => crate::ai::guard::on_issue_labeled(
                &state.config,
                state.db.as_ref(),
                &*state.gh(),
                &p,
            )
            .await
            .is_some(),
            Err(_) => false,
        };

    if event.action == "labeled" && !approved {
        return Ok(());
    }

    // Skip if already triaged (prevents AI credit exhaustion via issue spam)
    if let Some(n) = number {
        if state.config.issues_blacklist.contains(&n) {
            info!("Skipping blacklisted issue #{n}");
            return Ok(());
        }
        match state.db.is_triaged(n) {
            Ok(true) if !approved => {
                info!("Issue #{n} already triaged, skipping");
                return Ok(());
            }
            Ok(_) => {}
            Err(e) => {
                // A transient DB/IO error must NOT fall through to a
                // re-triage: that would burn AI credits on every error.
                // Treat an unknown triage state as already-triaged (skip).
                warn!("is_triaged check failed for #{n}, skipping to avoid re-triage: {e:#}");
                return Ok(());
            }
        }
    }

    // Everything after the admission checks above is a pipeline run: the
    // repo's template (default `standard`, which mirrors the former inline
    // flow and reads the repo toggles as step conditions), recorded per step.
    let ctx = run_context(state, event, pipelines::engine::ItemKind::Issue);
    pipelines::engine::run_item(&ctx).await
}

async fn handle_pull_request(
    state: &DaemonState,
    event: &WebhookEvent,
    not_before: Option<Instant>,
    ran: &mut Ran,
) -> anyhow::Result<()> {
    let number = event.number;
    info!("Handling pull_request event: number={number:?}");

    // Closed or merged: remove its diagram page (`[pr.review_diagrams]`) and
    // the review answers kept for the next push, refresh the cached state, and
    // stop there (nothing to analyze or review on a closed PR).
    if event.action == "closed" {
        if let Some(n) = number {
            crate::pipelines::review_store::forget_answers(state.db.as_ref(), n);
            crate::diagrams::cleanup_pr(&state.config, state.db.as_ref(), state.gh().as_ref(), n)
                .await;
        }
        // Refresh just this PR (state closed/merged), not a full sync: every
        // merge would otherwise re-list every PR of the repo.
        if let (Some(n), true) = (number, state.features().collect_prs) {
            match state.gh().fetch_pull(n).await {
                Ok(Some(pr)) => {
                    if let Err(e) = state.db.upsert_pull(&pr) {
                        warn!("Failed to cache closed PR #{n}: {e}");
                    }
                }
                Ok(None) => {}
                Err(e) => warn!("Could not refresh closed PR #{n}: {e:#}"),
            }
        }
        return Ok(());
    }

    // Skip if blacklisted or already analyzed (prevent AI credit exhaustion)
    if let Some(n) = number {
        if state.config.prs_blacklist.contains(&n) {
            info!("Skipping blacklisted PR #{n}");
            return Ok(());
        }
        let analysis = state.db.get_pr_analysis(n).ok().flatten();
        if analysis.is_some() && event.action == "opened" {
            info!("PR #{n} already analyzed, skipping");
            return Ok(());
        }
        let analyzed_at = analysis.as_ref().map(|a| a.analyzed_at.as_str());
        ran.retry_in = wait_before_analysis(reanalysis_interval(state), analyzed_at, not_before);
        if let Some(wait) = ran.retry_in {
            info!("PR #{n} analyzed recently, next run in {}s", wait.as_secs());
            return Ok(());
        }
    }

    // Everything after the admission checks above is a pipeline run: the
    // repo's template (default `standard`, which mirrors the former inline
    // flow and reads the repo toggles as step conditions), recorded per step.
    let ctx = run_context(state, event, pipelines::engine::ItemKind::Pr);
    let report = pipelines::engine::run_item_report(&ctx).await;
    ran.ai_called = report.ai_calls() > 0;
    report.into_result()
}

/// A review was submitted or dismissed: re-run only the template's
/// `risk`, `approval` and `status_check` steps (no AI call, no review
/// round), so a pending status clears once the approvals are there.
async fn handle_pull_request_review(
    state: &DaemonState,
    event: &WebhookEvent,
) -> anyhow::Result<()> {
    let Some(n) = event.number else {
        return Ok(());
    };
    if state.config.prs_blacklist.contains(&n) {
        info!("Skipping blacklisted PR #{n}");
        return Ok(());
    }
    let ctx = run_context(state, event, pipelines::engine::ItemKind::Pr);
    pipelines::engine::run_kinds(
        &ctx,
        pipelines::engine::APPROVAL_KINDS,
        pipelines::engine::ExecOptions {
            record_only_if_active: true,
            ..Default::default()
        },
    )
    .await
    .into_result()
}

/// Pipeline context for an issue / PR event, with the repo's live apply
/// mode and toggles.
fn run_context(
    state: &DaemonState,
    event: &WebhookEvent,
    kind: pipelines::engine::ItemKind,
) -> pipelines::engine::RunContext {
    pipelines::engine::RunContext::new(
        Arc::clone(&state.config),
        Arc::clone(&state.db),
        state.gh(),
        state.apply(),
        state.features(),
        pipelines::engine::ItemRef {
            kind,
            number: event.number,
        },
        format!("{}.{}", event.event_type, event.action),
    )
    .with_event_id(event.id)
    .with_payload_info(
        serde_json::from_str::<serde_json::Value>(&event.payload)
            .ok()
            .and_then(|v| pipelines::engine::ItemInfo::from_payload(kind, &v)),
    )
}

async fn handle_comment(state: &DaemonState, event: &WebhookEvent) -> anyhow::Result<()> {
    let number = match event.number {
        Some(n) => n,
        None => return Ok(()),
    };

    // Parse the comment body from the payload
    let mut payload: serde_json::Value = serde_json::from_str(&event.payload)?;
    // Forges whose deliveries cannot prove who wrote what (Azure DevOps):
    // the author and text are read back from the API by comment id.
    if let Some(c) = super::azure_hooks::comment_to_verify(&payload) {
        match state.gh().fetch_comment(&c).await {
            Ok(Some(found)) if found.number == number => {
                payload["comment"]["body"] = serde_json::json!(found.body);
                payload["comment"]["user"]["login"] = serde_json::json!(found.author);
                payload["sender"]["login"] = serde_json::json!(found.author);
            }
            Ok(_) => {
                info!("Ignoring comment {c} on #{number}: not found through the API");
                return Ok(());
            }
            Err(e) => {
                warn!("Ignoring comment {c} on #{number}: cannot read it back: {e:#}");
                return Ok(());
            }
        }
    }
    let comment_body = payload
        .get("comment")
        .and_then(|c| c.get("body"))
        .and_then(|b| b.as_str())
        .unwrap_or("");

    // Ignore our own comments (prevent infinite loops)
    let sender = payload
        .get("sender")
        .and_then(|s| s.get("login"))
        .and_then(|l| l.as_str())
        .unwrap_or("");
    let comment_marker = &state.config.branding.comment_marker();
    if comment_body.contains(comment_marker) || sender == "github-actions[bot]" {
        info!("Ignoring self-comment on #{number} by {sender}");
        return Ok(());
    }

    // Check if this is a slash command
    let cmd = match commands::parse(comment_body, &state.config.branding.command_prefix) {
        Some(c) => c,
        None => return Ok(()),
    };

    // Extract commenter username
    let triggered_by = payload
        .get("comment")
        .and_then(|c| c.get("user"))
        .and_then(|u| u.get("login"))
        .and_then(|l| l.as_str())
        .unwrap_or("unknown");

    // Never execute what wshm's own account wrote (a review or reply can
    // echo a command injected through PR content). GitHub returns None
    // here and keeps relying on the marker check above.
    if let Some(me) = state.gh().self_username().await {
        if me.eq_ignore_ascii_case(triggered_by) || me.eq_ignore_ascii_case(sender) {
            info!("Ignoring command on #{number} posted by wshm's own account {me}");
            return Ok(());
        }
    }

    info!("Slash command on #{number} by {triggered_by}: {cmd:?}");

    // Detect if this is a PR (issue_comment fires for both issues and PRs)
    let is_pr = payload
        .get("issue")
        .and_then(|i| i.get("pull_request"))
        .is_some();

    // Execute the command. triage / analyze / review go through the
    // repo's pipeline (template + step conditions, recorded as a run with
    // trigger "command").
    let kind = if is_pr {
        pipelines::engine::ItemKind::Pr
    } else {
        pipelines::engine::ItemKind::Issue
    };
    let ctx = run_context(state, event, kind)
        .with_source(pipelines::engine::RunSource::Command)
        .with_trigger("command");
    let response = commands::execute(&cmd, is_pr, &ctx, Some(triggered_by)).await?;

    // Post response as a comment
    if state.apply() {
        if is_pr {
            state.gh().comment_pr(number, &response).await?;
        } else {
            state.gh().comment_issue(number, &response).await?;
        }
        info!("Posted slash command response on #{number}");
    } else {
        info!("Dry-run slash command response for #{number}: {response}");
    }

    Ok(())
}

#[cfg(test)]
mod close_tests {
    use super::*;
    use crate::ai::schemas::InlineReviewResult;
    use crate::db::backend::DatabaseBackend;
    use crate::pipelines::review_store::{load_answers, save_answers};

    #[tokio::test]
    async fn closing_a_pr_drops_its_review_answers() {
        let db: Arc<dyn DatabaseBackend> = Arc::new(crate::db::Database::open_memory().unwrap());
        let answer = InlineReviewResult::default();
        for n in [7, 8] {
            save_answers(db.as_ref(), n, &[("key", &answer)].into());
        }
        let gh = Arc::new(crate::git_provider::recording::RecordingForge::default());
        let state = DaemonState::new(Arc::clone(&db), gh, Default::default(), true);
        let event = WebhookEvent {
            id: 1,
            event_type: "pull_request".into(),
            action: "closed".into(),
            number: Some(7),
            payload: "{}".into(),
        };
        handle_pull_request(&state, &event, None, &mut Ran::default())
            .await
            .unwrap();
        assert!(load_answers(db.as_ref(), 7).is_empty());
        assert_eq!(load_answers(db.as_ref(), 8).len(), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, RepoFeatures};
    use crate::db::pulls::PrAnalysisRow;
    use crate::github::fake::FakeGitHub;

    const INTERVAL: Duration = Duration::from_secs(5 * 60);

    /// Repo of 3 PRs whose pipeline only syncs (no AI), on a slow GitHub.
    fn state() -> Arc<DaemonState> {
        let mut hub = FakeGitHub::new(0, 3, 3);
        hub.delay_ms = 50;
        state_on(&Arc::new(hub))
    }

    fn state_on(hub: &Arc<FakeGitHub>) -> Arc<DaemonState> {
        let features = RepoFeatures {
            collect_prs: true,
            analyze_prs: false,
            review_prs: false,
            ..Default::default()
        };
        Arc::new(DaemonState::with_features(
            Arc::new(crate::Database::open_memory().unwrap()),
            hub.forge(),
            Arc::new(Config::default()),
            false,
            features,
        ))
    }

    fn event(state: &DaemonState, action: &str, number: u64) -> WebhookEvent {
        let payload =
            serde_json::json!({"action": action, "pull_request": {"number": number}}).to_string();
        let id = state
            .db
            .insert_webhook_event("pull_request", action, Some(number), &payload)
            .unwrap();
        WebhookEvent {
            id,
            event_type: "pull_request".into(),
            action: action.into(),
            number: Some(number),
            payload,
        }
    }

    fn analyzed(state: &DaemonState, number: u64, ago: Duration) {
        let at = chrono::Utc::now() - ago;
        state
            .db
            .upsert_pr_analysis(&PrAnalysisRow {
                pr_number: number,
                summary: "s".into(),
                risk_level: "low".into(),
                pr_type: "fix".into(),
                review_notes: None,
                domains: vec![],
                analyzed_at: at.to_rfc3339(),
                content_hash: None,
            })
            .unwrap();
    }

    /// (pipeline runs, pending events)
    fn counts(state: &DaemonState) -> (usize, u64) {
        let runs = state.db.list_pipeline_runs(&Default::default(), 100);
        let pending = state.db.pending_event_count();
        (runs.unwrap().len(), pending.unwrap())
    }

    /// Wait for `expected`, then check that nothing more happens.
    async fn settles_on(state: &DaemonState, expected: (usize, u64)) {
        for _ in 0..100 {
            if counts(state) == expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(counts(state), expected, "(runs, pending)");
    }

    #[tokio::test]
    async fn pushes_received_during_a_run_are_processed_once_after_it() {
        let st = state();
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(run(Arc::clone(&st), rx));
        tx.send(event(&st, "opened", 1)).await.unwrap();
        while counts(&st).1 > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        for _ in 0..3 {
            tx.send(event(&st, "synchronize", 1)).await.unwrap();
        }
        settles_on(&st, (2, 0)).await;
    }

    #[tokio::test]
    async fn pushes_too_close_to_an_analysis_run_once_at_the_end_of_the_interval() {
        let st = state();
        analyzed(&st, 1, INTERVAL - Duration::from_secs(2));
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(run(Arc::clone(&st), rx));
        for _ in 0..3 {
            tx.send(event(&st, "synchronize", 1)).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Held, and pending for a restart. Another PR does not wait.
        assert_eq!(counts(&st), (0, 1));
        tx.send(event(&st, "synchronize", 2)).await.unwrap();
        settles_on(&st, (1, 1)).await;
        settles_on(&st, (2, 0)).await;
    }

    #[tokio::test]
    async fn a_webhook_reads_its_pr_only() {
        let mut hub = FakeGitHub::new(0, 250, 40);
        hub.delay_ms = 1;
        let hub = Arc::new(hub);
        let st = state_on(&hub);
        crate::github::sync::full_sync(&*st.gh(), st.db.as_ref())
            .await
            .unwrap();
        hub.edit(250, "edited");
        hub.take_requests();
        process_event(&st, &event(&st, "synchronize", 250), None).await;
        assert_eq!(hub.take_requests(), ["GET /repos/o/r/pulls/250"]);
        let pr = st.db.get_pull(250).unwrap().unwrap();
        assert_eq!(pr.title, "edited");
        // Not in the answer, still true for this commit.
        assert_eq!(pr.ci_status.as_deref(), Some("success"));
    }

    #[tokio::test]
    async fn a_stop_leaves_a_held_push_to_the_next_start() {
        let st = state();
        analyzed(&st, 1, Duration::ZERO);
        let (tx, rx) = mpsc::channel(16);
        let processor = tokio::spawn(run(Arc::clone(&st), rx));
        tx.send(event(&st, "synchronize", 1)).await.unwrap();
        settles_on(&st, (0, 1)).await;
        drop(tx);
        let stopped = tokio::time::timeout(Duration::from_secs(1), processor).await;
        stopped.expect("does not wait for its timer").unwrap();
        assert_eq!(left_over(&st).len(), 1);
    }

    #[tokio::test]
    async fn a_held_push_is_closed_with_its_repo() {
        let st = state();
        analyzed(&st, 1, Duration::ZERO);
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(run(Arc::clone(&st), rx));
        tx.send(event(&st, "synchronize", 1)).await.unwrap();
        settles_on(&st, (0, 1)).await;
        st.cancel();
        settles_on(&st, (0, 0)).await;
    }

    #[tokio::test]
    async fn a_restart_takes_the_recent_pending_events_only() {
        let st = state();
        let (old, recent) = (event(&st, "opened", 1), event(&st, "synchronize", 1));
        let done = event(&st, "closed", 1);
        st.db.update_event_status(done.id, "done", None).unwrap();
        let ids = |rows: Vec<WebhookEvent>| rows.iter().map(|e| e.id).collect::<Vec<_>>();
        assert_eq!(ids(left_over(&st)), [old.id, recent.id]);
        // Nothing is recent enough.
        let soon = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        assert!(st.db.take_pending_events(&soon).unwrap().is_empty());
        assert_eq!(counts(&st).1, 0);
    }

    #[test]
    fn a_failed_analysis_also_delays_the_next_one() {
        let now = chrono::Utc::now().to_rfc3339();
        let long_ago = Some("2026-01-01T00:00:00Z");
        let soon = Some(Instant::now() + INTERVAL);
        assert!(wait_before_analysis(INTERVAL, None, None).is_none());
        assert!(wait_before_analysis(INTERVAL, long_ago, None).is_none());
        assert!(wait_before_analysis(Duration::ZERO, Some(&now), None).is_none());
        for (stored, not_before) in [(Some(now.as_str()), None), (None, soon), (long_ago, soon)] {
            let wait = wait_before_analysis(INTERVAL, stored, not_before).unwrap();
            assert!(wait <= INTERVAL && wait > INTERVAL / 2);
        }
    }
}
