//! GitHub polling fallback for when webhooks are not available.
//!
//! Polls /repos/{owner}/{repo}/events every N seconds and dispatches
//! new events to the processor queue, just like the webhook server would.

use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use super::processor::WebhookEvent;
use super::DaemonState;
use crate::git_provider::http::ts_before;

/// Poll interval (default 30s, GitHub events API has 1-min cache)
const POLL_INTERVAL_SECS: u64 = 30;

/// `sync_log.table_name` slot reused to persist the poller's
/// `last_event_id` across daemon restarts. Without this, every restart
/// reads the last 30 GitHub events as fresh and re-runs the analyze /
/// triage pipelines, burning AI credits and posting duplicate review
/// comments when `apply=true`.
const POLLER_SYNC_KEY: &str = "__poller_last_event";

fn load_last_event_id(state: &DaemonState) -> Option<String> {
    state
        .db
        .get_sync_entry(POLLER_SYNC_KEY)
        .ok()
        .flatten()
        .and_then(|e| e.etag)
}

/// Where the poller starts. The first time, from now: what is older is handled
/// by the scheduler's sync and triage. Replaying it would run old slash
/// commands again and review closed PRs.
fn start_cursor(state: &DaemonState) -> String {
    load_last_event_id(state).unwrap_or_else(|| {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let cursor = format!("{FORGE_CURSOR_PREFIX}{now}");
        store_last_event_id(state, &cursor);
        cursor
    })
}

fn store_last_event_id(state: &DaemonState, id: &str) {
    let now = chrono::Utc::now().to_rfc3339();
    if let Err(e) = state.db.update_sync_entry(POLLER_SYNC_KEY, &now, Some(id)) {
        warn!("Failed to persist poller last_event_id: {e}");
    }
}

/// Multi-repo poller: tags events with the repo slug before sending.
pub async fn run_multi(
    state: Arc<DaemonState>,
    tx: mpsc::Sender<(String, WebhookEvent)>,
    interval_secs: Option<u64>,
    slug: String,
) {
    let interval = Duration::from_secs(interval_secs.unwrap_or(POLL_INTERVAL_SECS));
    let mut last_event_id = Some(start_cursor(&state));

    info!(
        "[{slug}] Event poller started (every {}s, last_event_id={:?})",
        interval.as_secs(),
        last_event_id
    );

    loop {
        if state.sleep_or_cancel(interval).await {
            info!("[{slug}] repo removed — stopping poller");
            break;
        }

        match poll_events(&state, &mut last_event_id).await {
            Ok(events) => {
                if events.is_empty() {
                    debug!("[{slug}] No new events");
                } else {
                    info!("[{slug}] Polled {} new event(s)", events.len());
                }
                for event in events {
                    if let Err(e) = tx.send((slug.clone(), event)).await {
                        error!("[{slug}] Failed to enqueue polled event: {e}");
                    }
                }
            }
            Err(e) => {
                warn!("[{slug}] Polling error: {}", crate::retry::one_line(&e));
            }
        }
    }
}

pub async fn run(
    state: Arc<DaemonState>,
    tx: mpsc::Sender<WebhookEvent>,
    interval_secs: Option<u64>,
) {
    let interval = Duration::from_secs(interval_secs.unwrap_or(POLL_INTERVAL_SECS));
    let mut last_event_id = Some(start_cursor(&state));

    info!(
        "Event poller started (every {}s) — no webhook needed (last_event_id={:?})",
        interval.as_secs(),
        last_event_id
    );

    loop {
        tokio::time::sleep(interval).await;

        match poll_events(&state, &mut last_event_id).await {
            Ok(events) => {
                if events.is_empty() {
                    debug!("No new events");
                } else {
                    info!("Polled {} new event(s)", events.len());
                }
                for event in events {
                    if let Err(e) = tx.send(event).await {
                        error!("Failed to enqueue polled event: {e}");
                    }
                }
            }
            Err(e) => {
                warn!("Polling error: {}", crate::retry::one_line(&e));
            }
        }
    }
}

/// Fetch new events from GitHub Events API and return them as WebhookEvents.
async fn poll_events(
    state: &DaemonState,
    last_event_id: &mut Option<String>,
) -> anyhow::Result<Vec<WebhookEvent>> {
    let gh = state.gh();
    let Some(client) = gh.as_github() else {
        // GitLab / Gitea / Forgejo / Azure DevOps have no GitHub-style
        // repository events feed: diff the forge state instead.
        return poll_forge_changes(state, last_event_id).await;
    };

    let mut events = poll_github_events(state, client, last_event_id).await?;
    events.extend(pushed_pulls(state)?);
    Ok(events)
}

/// Keep a polled event in the DB, like the webhook server does.
fn stored(
    state: &DaemonState,
    event_type: &str,
    action: &str,
    number: Option<u64>,
    payload: String,
) -> Option<WebhookEvent> {
    match state
        .db
        .insert_webhook_event(event_type, action, number, &payload)
    {
        Ok(id) => Some(WebhookEvent {
            id,
            event_type: event_type.to_string(),
            action: action.to_string(),
            number,
            payload,
        }),
        Err(e) => {
            error!("Failed to store polled event: {e}");
            None
        }
    }
}

/// `pull_request.synchronize` for each PR with a new commit. The events feed
/// of GitHub does not tell about them: the heads are those of the last sync.
fn pushed_pulls(state: &DaemonState) -> anyhow::Result<Vec<WebhookEvent>> {
    let slug = state.config.repo_slug();
    let mut events = Vec::new();
    for pr in state.db.get_open_pulls()? {
        let Some(head) = pr.head_sha.filter(|h| !h.is_empty()) else {
            continue;
        };
        let seen = match SEEN_HEADS.lock() {
            Ok(mut m) => m.insert((slug.clone(), pr.number), head.clone()),
            Err(_) => continue,
        };
        // First look since the start: a push may have come while wshm was
        // stopped. A PR it never processed is no push.
        let before = match seen {
            Some(s) => Some(s),
            None => crate::pipelines::processed::head(state.db.as_ref(), pr.number)?,
        };
        if before.is_some_and(|b| b != head) {
            let payload = serde_json::json!({
                "action": "synchronize",
                "pull_request": {"number": pr.number, "head": {"sha": head}},
            });
            events.extend(stored(
                state,
                "pull_request",
                "synchronize",
                Some(pr.number),
                payload.to_string(),
            ));
        }
    }
    Ok(events)
}

async fn poll_github_events(
    state: &DaemonState,
    client: &crate::github::Client,
    last_event_id: &mut Option<String>,
) -> anyhow::Result<Vec<WebhookEvent>> {
    let url = format!(
        "/repos/{}/{}/events?per_page=30",
        state.config.repo_owner, state.config.repo_name
    );
    let known = client.events.lock().ok().and_then(|etag| etag.clone());
    let answer = client
        .get_if_changed(&url, "poller: github events", known)
        .await?;
    let Some(answer) = answer else {
        return Ok(Vec::new());
    };
    let events = crate::github::parse_json_array(&answer.body, "events")?;
    if let Ok(mut etag) = client.events.lock() {
        *etag = answer.etag;
    }

    if events.is_empty() {
        return Ok(Vec::new());
    }

    // Find new events (everything after last_event_id)
    let mut new_events = Vec::new();
    for event in &events {
        let id = event.get("id").and_then(|v| v.as_str()).unwrap_or("");

        let at = event["created_at"].as_str().unwrap_or("");
        let seen = last_event_id.as_deref().is_some_and(|last| {
            match last.strip_prefix(FORGE_CURSOR_PREFIX) {
                Some(start) => ts_before(at, start),
                None => id == last,
            }
        });
        if seen {
            break;
        }

        new_events.push(event.clone());
    }

    // Update last seen — both in-memory and persisted to sync_log so
    // a daemon restart doesn't re-process the last 30 events.
    if let Some(first) = events.first() {
        if let Some(id) = first.get("id").and_then(|v| v.as_str()) {
            *last_event_id = Some(id.to_string());
            store_last_event_id(state, id);
        }
    }

    // Process in chronological order (API returns newest first)
    new_events.reverse();

    let mut result = Vec::new();
    for event in &new_events {
        let event_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("");

        let payload = event.get("payload").cloned().unwrap_or_default();
        let action = payload.get("action").and_then(|v| v.as_str()).unwrap_or("");
        // The feed says "merged" where a webhook says "closed".
        let action = match (event_type, action) {
            ("PullRequestEvent", "merged") => "closed",
            _ => action,
        };

        // Map GitHub event types to webhook event types
        let (mapped_type, number) = match event_type {
            "IssuesEvent" if action == "opened" => {
                let n = payload
                    .get("issue")
                    .and_then(|i| i.get("number"))
                    .and_then(|n| n.as_u64());
                ("issues", n)
            }
            "PullRequestEvent" if polled_pr_action(action) => {
                let n = payload
                    .get("pull_request")
                    .and_then(|p| p.get("number"))
                    .and_then(|n| n.as_u64());
                ("pull_request", n)
            }
            "IssueCommentEvent" if action == "created" => {
                let n = payload
                    .get("issue")
                    .and_then(|i| i.get("number"))
                    .and_then(|n| n.as_u64());
                // Only dispatch if it contains a slash command
                let body = payload
                    .get("comment")
                    .and_then(|c| c.get("body"))
                    .and_then(|b| b.as_str())
                    .unwrap_or("");
                if !body.contains(&state.config.branding.command_prefix) {
                    continue;
                }
                ("issue_comment", n)
            }
            _ => continue,
        };

        // Store in DB
        let payload_str = match serde_json::to_string(&payload) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("Failed to serialize poller event payload: {e}");
                continue;
            }
        };
        result.extend(stored(state, mapped_type, action, number, payload_str));
    }

    Ok(result)
}

/// Last head SHA seen by the poller, per (repo, PR), so a push is
/// detected even when the periodic sync already refreshed the DB cache.
static SEEN_HEADS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<(String, u64), String>>,
> = std::sync::LazyLock::new(Default::default);

/// Cursor prefix distinguishing the generic poller's timestamp from a
/// GitHub event id in the shared sync-log slot.
const FORGE_CURSOR_PREFIX: &str = "ts:";

/// Polling for forges without an events API: everything created/updated in
/// the window `(cursor, poll start]` becomes the same events a webhook would
/// produce — `issues.opened`, `pull_request.opened` / `.synchronize` (head
/// SHA changed) and, where the provider supports it, `issue_comment.created`
/// with a GitHub-shaped payload for the slash-command handler.
///
/// The first poll only records the cursor: the backlog is handled by the
/// scheduler's sync + triage, not replayed as events.
async fn poll_forge_changes(
    state: &DaemonState,
    cursor: &mut Option<String>,
) -> anyhow::Result<Vec<WebhookEvent>> {
    use crate::git_provider::Capability;

    let gh = state.gh();
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let since = match cursor
        .as_deref()
        .and_then(|c| c.strip_prefix(FORGE_CURSOR_PREFIX))
    {
        Some(ts) => ts.to_string(),
        None => {
            let c = format!("{FORGE_CURSOR_PREFIX}{now}");
            store_last_event_id(state, &c);
            *cursor = Some(c);
            return Ok(Vec::new());
        }
    };
    let in_window = |ts: &str| {
        let parse = |s: &str| chrono::DateTime::parse_from_rfc3339(s).ok();
        match (parse(ts), parse(&since), parse(&now)) {
            (Some(t), Some(lo), Some(hi)) => t > lo && t <= hi,
            _ => false,
        }
    };
    let slug = state.config.repo_slug();
    let mut raw: Vec<(&'static str, &'static str, u64, serde_json::Value)> = Vec::new();

    for issue in gh.fetch_all_issues(Some(&since)).await? {
        if issue.state == "open" && in_window(&issue.created_at) {
            raw.push((
                "issues",
                "opened",
                issue.number,
                serde_json::json!({"action": "opened", "issue": {"number": issue.number}}),
            ));
        }
    }

    for pr in gh.fetch_pulls_incremental("open", Some(&since)).await? {
        let head = pr.head_sha.clone().unwrap_or_default();
        let key = (slug.clone(), pr.number);
        let seen = SEEN_HEADS.lock().ok().and_then(|m| m.get(&key).cloned());
        // A head this process saw at the previous poll changed: a push
        // happened in the window even when the forge has no PR "updated"
        // date (Azure DevOps).
        let seen_moved = seen
            .as_deref()
            .is_some_and(|p| !head.is_empty() && p != head);
        let db_head = state
            .db
            .get_pull(pr.number)
            .ok()
            .flatten()
            .and_then(|p| p.head_sha);
        // No updated date (Azure DevOps: updated_at is the creation date):
        // the cached head decides, which survives restarts and is the same
        // for every pod. Fired once per head by this process.
        let moved_vs_db = pr.updated_at == pr.created_at
            && !head.is_empty()
            && db_head.as_deref().is_some_and(|d| d != head)
            && seen.as_deref() != Some(head.as_str());
        let previous = seen.or(db_head);
        if let Ok(mut m) = SEEN_HEADS.lock() {
            m.insert(key, head.clone());
        }
        let action = if in_window(&pr.created_at) {
            "opened"
        } else if seen_moved
            || moved_vs_db
            || (in_window(&pr.updated_at)
                && !head.is_empty()
                && previous.as_deref().is_some_and(|p| p != head))
        {
            "synchronize"
        } else {
            continue;
        };
        raw.push((
            "pull_request",
            action,
            pr.number,
            serde_json::json!({"action": action, "pull_request": {"number": pr.number}}),
        ));
    }

    if gh.supports(Capability::CommentPolling) {
        let prefix = &state.config.branding.command_prefix;
        let marker = state.config.branding.comment_marker();
        for c in gh.fetch_comments_since(&since).await? {
            if !in_window(&c.created_at)
                || !c.body.contains(prefix.as_str())
                || c.body.contains(&marker)
            {
                continue;
            }
            let mut issue = serde_json::json!({"number": c.number});
            if c.is_pr {
                issue["pull_request"] = serde_json::json!({});
            }
            raw.push((
                "issue_comment",
                "created",
                c.number,
                serde_json::json!({
                    "action": "created",
                    "issue": issue,
                    "comment": {"id": c.id, "body": c.body, "user": {"login": c.author}},
                    "sender": {"login": c.author},
                }),
            ));
        }
    }

    let c = format!("{FORGE_CURSOR_PREFIX}{now}");
    store_last_event_id(state, &c);
    *cursor = Some(c);

    let mut result = Vec::with_capacity(raw.len());
    for (event_type, action, number, payload) in raw {
        result.extend(stored(
            state,
            event_type,
            action,
            Some(number),
            payload.to_string(),
        ));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_provider::gitea::GiteaProvider;
    use crate::git_provider::http::{Auth, Rest};
    use crate::git_provider::mock::{MockServer, Reply};
    use serde_json::json;

    const R: &str = "/api/v1/repos/acme/widgets";

    fn pr(number: u64, head: &str, created: &str, updated: &str) -> serde_json::Value {
        json!({"number": number, "title": "t", "state": "open", "head": {"sha": head, "ref": "f"},
               "base": {"sha": "b", "ref": "main"}, "created_at": created, "updated_at": updated})
    }

    #[tokio::test]
    async fn a_quiet_repo_is_polled_for_free() {
        let hub = Arc::new(crate::github::fake::FakeGitHub::default());
        let config = crate::config::Config {
            repo_owner: "o".into(),
            repo_name: "r".into(),
            ..Default::default()
        };
        let db = Arc::new(crate::Database::open_memory().unwrap());
        let state = DaemonState::new(db, hub.forge(), Arc::new(config), false);
        let push = |id: &str, number: u64| {
            let payload = json!({"action": "opened", "pull_request": {"number": number}});
            let event = json!({"id": id, "type": "PullRequestEvent", "payload": payload});
            hub.events.lock().unwrap().insert(0, event);
        };
        let mut last = Some("0".to_string());
        push("1", 7);
        let mut polled = Vec::new();
        for round in 0..4 {
            if round == 2 {
                push("2", 8);
            }
            let events = poll_events(&state, &mut last).await.unwrap();
            polled.push(events.iter().filter_map(|e| e.number).collect::<Vec<_>>());
        }
        assert_eq!(polled, [vec![7], vec![], vec![8], vec![]]);
        let get = "GET /repos/o/r/events";
        let free = format!("{get} 304");
        assert_eq!(hub.take_requests(), [get, &free, get, &free]);
    }

    /// GitHub's feed tells about neither pushes nor, by that name, closed PRs.
    #[tokio::test]
    async fn github_pushes_and_merges_are_polled() {
        let hub = Arc::new(crate::github::fake::FakeGitHub::default());
        let config = crate::config::Config {
            repo_owner: "o".into(),
            repo_name: "r".into(),
            ..Default::default()
        };
        let db = Arc::new(crate::Database::open_memory().unwrap());
        let head = |number: u64, sha: &str| {
            let pr = json!({"number": number, "title": "t", "state": "open", "labels": [],
                "head_sha": sha, "created_at": "2026-05-01T10:00:00Z",
                "updated_at": "2026-05-01T10:00:00Z"});
            db.upsert_pull(&serde_json::from_value(pr).unwrap())
                .unwrap();
        };
        let state = DaemonState::new(db.clone(), hub.forge(), Arc::new(config), false);
        let mut last = Some("0".to_string());
        let mut poll = async || -> Vec<(String, Option<u64>)> {
            let events = poll_events(&state, &mut last).await.unwrap();
            events.into_iter().map(|e| (e.action, e.number)).collect()
        };
        // At the start: #1 was never processed, #2 got a push while wshm was
        // stopped, #3 did not.
        crate::pipelines::processed::mark(db.as_ref(), 2, "a");
        crate::pipelines::processed::mark(db.as_ref(), 3, "a");
        for (n, sha) in [(1, "a"), (2, "b"), (3, "a")] {
            head(n, sha);
        }
        assert_eq!(poll().await, [("synchronize".to_string(), Some(2))]);
        assert_eq!(poll().await, []);
        head(1, "b");
        assert_eq!(poll().await, [("synchronize".to_string(), Some(1))]);
        assert_eq!(poll().await, []);

        let payload = json!({"action": "merged", "pull_request": {"number": 3}});
        let merged = json!({"id": "1", "type": "PullRequestEvent", "payload": payload});
        hub.events.lock().unwrap().insert(0, merged);
        assert_eq!(poll().await, [("closed".to_string(), Some(3))]);
    }

    /// A new database on an old repo: old commands do not run again.
    #[tokio::test]
    async fn the_first_poll_ignores_what_happened_before() {
        let hub = Arc::new(crate::github::fake::FakeGitHub::default());
        let config = crate::config::Config {
            repo_owner: "o".into(),
            repo_name: "r".into(),
            ..Default::default()
        };
        let db = Arc::new(crate::Database::open_memory().unwrap());
        let state = DaemonState::new(db, hub.forge(), Arc::new(config), false);
        let mut last = Some(start_cursor(&state));
        assert_eq!(start_cursor(&state), *last.as_ref().unwrap(), "stored");
        let command = |id: &str, issue: u64, at: chrono::DateTime<chrono::Utc>| {
            json!({"id": id, "type": "IssueCommentEvent", "created_at": at.to_rfc3339(),
                "payload": {"action": "created", "issue": {"number": issue},
                            "comment": {"body": "/wshm fix"}}})
        };
        let now = chrono::Utc::now();
        *hub.events.lock().unwrap() = vec![
            command("2", 8, now + chrono::Duration::seconds(5)),
            command("1", 7, now - chrono::Duration::hours(1)),
        ];
        let events = poll_events(&state, &mut last).await.unwrap();
        let numbers: Vec<_> = events.iter().map(|e| e.number).collect();
        assert_eq!(numbers, [Some(8)]);
        assert_eq!(load_last_event_id(&state).as_deref(), Some("2"));
    }

    #[tokio::test]
    async fn generic_poller_synthesizes_webhook_events() {
        let server = MockServer::start().await;
        server.on(
            "GET",
            &format!("{R}/issues"),
            Reply::json(json!([
                {"number": 1, "title": "new", "state": "open",
                 "created_at": "2026-05-01T10:05:00Z", "updated_at": "2026-05-01T10:05:00Z"},
                {"number": 2, "title": "old", "state": "open",
                 "created_at": "2026-04-01T00:00:00Z", "updated_at": "2026-05-01T10:06:00Z"}
            ])),
        );
        server.on(
            "GET",
            &format!("{R}/pulls"),
            Reply::json(json!([
                pr(3, "h3", "2026-05-01T10:06:00Z", "2026-05-01T10:06:00Z"),
                pr(4, "new", "2026-04-01T00:00:00Z", "2026-05-01T10:07:00Z"),
                pr(5, "same", "2026-04-01T00:00:00Z", "2026-05-01T10:07:00Z")
            ])),
        );
        server.on(
            "GET",
            &format!("{R}/issues/comments"),
            Reply::json(json!([
                {"id": 7, "body": "/wshm triage", "user": {"login": "bob"},
                 "created_at": "2026-05-01T10:08:00Z",
                 "issue_url": "https://h/acme/widgets/issues/2", "pull_request_url": ""},
                {"id": 8, "body": "/wshm help <!-- wshm -->", "user": {"login": "bot"},
                 "created_at": "2026-05-01T10:08:00Z",
                 "issue_url": "https://h/acme/widgets/issues/2", "pull_request_url": ""}
            ])),
        );
        let config = crate::config::Config {
            git_provider: Some("gitea".into()),
            repo_owner: "acme".into(),
            repo_name: "widgets".into(),
            ..Default::default()
        };
        let gh = Arc::new(GiteaProvider::with_rest(
            Rest::new("Gitea", Auth::None).unwrap(),
            &server.url(),
            "acme",
            "widgets",
            config.branding.comment_marker(),
            "gitea",
        ));
        let db = Arc::new(crate::Database::open_memory().unwrap());
        for (n, head) in [(4, "old"), (5, "same")] {
            let mut p = crate::git_provider::GitProvider::fetch_pulls(gh.as_ref())
                .await
                .unwrap()
                .into_iter()
                .find(|p| p.number == n)
                .unwrap();
            p.head_sha = Some(head.into());
            db.upsert_pull(&p).unwrap();
        }
        let state = DaemonState::new(db, gh, Arc::new(config), false);

        // First poll only records a cursor.
        let mut cursor = None;
        assert!(poll_events(&state, &mut cursor).await.unwrap().is_empty());
        assert!(cursor.as_deref().unwrap().starts_with(FORGE_CURSOR_PREFIX));

        let mut cursor = Some(format!("{FORGE_CURSOR_PREFIX}2026-05-01T10:00:00Z"));
        let events = poll_events(&state, &mut cursor).await.unwrap();
        let summary: Vec<(String, String, Option<u64>)> = events
            .iter()
            .map(|e| (e.event_type.clone(), e.action.clone(), e.number))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("issues".into(), "opened".into(), Some(1)),
                ("pull_request".into(), "opened".into(), Some(3)),
                ("pull_request".into(), "synchronize".into(), Some(4)),
                ("issue_comment".into(), "created".into(), Some(2)),
            ]
        );
        let comment: serde_json::Value = serde_json::from_str(&events[3].payload).unwrap();
        assert_eq!(comment["comment"]["user"]["login"], "bob");
        assert!(comment["issue"].get("pull_request").is_none());
        assert_ne!(cursor.as_deref(), Some("ts:2026-05-01T10:00:00Z"));

        // Same head again: no second synchronize.
        let mut cursor = Some(format!("{FORGE_CURSOR_PREFIX}2026-05-01T10:00:00Z"));
        let again = poll_events(&state, &mut cursor).await.unwrap();
        assert!(!again.iter().any(|e| e.action == "synchronize"));
        assert!(state
            .db
            .as_ref()
            .get_sync_entry(POLLER_SYNC_KEY)
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn push_without_updated_date_is_detected_from_the_cached_head() {
        // Azure DevOps PRs have no "updated" date (updated_at = creation),
        // and a restarted process has no in-memory head: the DB decides.
        let server = MockServer::start().await;
        server.on(
            "POST",
            "/acme/Proj/_apis/wit/wiql",
            Reply::json(json!({"workItems": []})),
        );
        server.on(
            "GET",
            "/acme/Proj/_apis/git/repositories/push-test/pullrequests",
            Reply::json(json!({"value": [
                {"pullRequestId": 8, "status": "active", "creationDate": "2026-04-01T00:00:00Z",
                 "lastMergeSourceCommit": {"commitId": "new"}},
                {"pullRequestId": 9, "status": "active", "creationDate": "2026-04-01T00:00:00Z",
                 "lastMergeSourceCommit": {"commitId": "same"}}
            ]})),
        );
        let config = crate::config::Config {
            git_provider: Some("azure-devops".into()),
            repo_owner: "acme".into(),
            repo_name: "Proj/push-test".into(),
            ..Default::default()
        };
        let gh = Arc::new(
            crate::git_provider::azure_devops::AzureDevOpsProvider::with_rest(
                Rest::new("Azure DevOps", Auth::None).unwrap(),
                &server.url(),
                "acme",
                "Proj/push-test",
                config.branding.comment_marker(),
            ),
        );
        let db = Arc::new(crate::Database::open_memory().unwrap());
        for p in
            crate::git_provider::GitProvider::fetch_pulls_incremental(gh.as_ref(), "open", None)
                .await
                .unwrap()
        {
            let mut p = p;
            p.head_sha = Some(if p.number == 8 { "old" } else { "same" }.into());
            db.upsert_pull(&p).unwrap();
        }
        let state = DaemonState::new(db, gh, Arc::new(config), false);
        let mut cursor = Some(format!("{FORGE_CURSOR_PREFIX}2026-05-01T10:00:00Z"));
        let events = poll_events(&state, &mut cursor).await.unwrap();
        let sync: Vec<Option<u64>> = events
            .iter()
            .filter(|e| e.action == "synchronize")
            .map(|e| e.number)
            .collect();
        assert_eq!(sync, vec![Some(8)]);
        // Same head at the next poll (DB not refreshed yet): not again.
        let again = poll_events(&state, &mut cursor).await.unwrap();
        assert!(!again.iter().any(|e| e.action == "synchronize"));
    }
}

/// PR actions the poller forwards to the processor. `closed` is included so
/// polling deployments (no webhooks) also clean up closed/merged PRs. The feed
/// has no `synchronize`, see [`pushed_pulls`].
fn polled_pr_action(action: &str) -> bool {
    matches!(action, "opened" | "closed")
}

#[cfg(test)]
mod polled_action_tests {
    use super::polled_pr_action;

    #[test]
    fn closed_prs_reach_the_processor() {
        assert!(polled_pr_action("opened"));
        assert!(polled_pr_action("closed"));
        assert!(!polled_pr_action("labeled"));
        assert!(!polled_pr_action("edited"));
    }
}
