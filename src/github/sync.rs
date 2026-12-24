use anyhow::Result;
use chrono::Utc;
use tracing::info;

use crate::db::backend::DatabaseBackend;
use crate::db::pulls::PullRequest;
use crate::git_provider::{Capability, Forge};

/// `sync_log` entry of the last full sync.
const FULL: &str = "full";

/// Sync of the daemon's scheduler: a full one every `full_every_hours`
/// (0 = never), for what the incremental one cannot see (an item missed by a
/// failed or cut sync, a renamed label), else incremental.
pub async fn periodic_sync(
    gh: &Forge,
    db: &dyn DatabaseBackend,
    full_every_hours: u32,
) -> Result<()> {
    let every = chrono::Duration::hours(full_every_hours.into());
    let last = db.get_sync_entry(FULL)?;
    let recent = last
        .and_then(|e| e.last_synced_at.parse::<chrono::DateTime<Utc>>().ok())
        .is_some_and(|at| Utc::now() - at < every);
    if full_every_hours == 0 || recent {
        incremental_sync_full(gh, db).await
    } else {
        full_sync(gh, db).await
    }
}

/// Full sync: fetch ALL issues and ALL PRs (open + closed). Used on first run or manual sync.
pub async fn full_sync(gh: &Forge, db: &dyn DatabaseBackend) -> Result<()> {
    info!("Starting full sync...");
    // Before it runs: one that fails is not tried again at every cycle.
    db.update_sync_entry(FULL, &Utc::now().to_rfc3339(), None)?;
    sync_issues(gh, db, None).await?;
    sync_pulls(gh, db).await?;
    info!("Full sync complete.");
    Ok(())
}

/// Incremental sync: forever-incremental, never re-fetches everything.
/// - Issues: `since` query param (server-side filtering). On GitHub this list
///   has the PRs too: they are listed only if one changed.
/// - PRs: uses sort=updated&direction=desc and stops at last sync timestamp (client-side filtering)
///
/// First call (no sync log) → fetches everything once.
/// Subsequent calls → only fetches what changed.
pub async fn incremental_sync_full(gh: &Forge, db: &dyn DatabaseBackend) -> Result<()> {
    info!("Starting incremental sync...");

    let issues_since = db
        .get_sync_entry("issues")
        .ok()
        .flatten()
        .map(|e| with_overlap(&e.last_synced_at));
    let pulls_since = db
        .get_sync_entry("pulls")
        .ok()
        .flatten()
        .map(|e| with_overlap(&e.last_synced_at));

    if issues_since.is_none() && pulls_since.is_none() {
        info!("First sync — fetching all data");
    } else {
        info!(
            "Incremental: issues since {:?}, pulls since {:?}",
            issues_since.as_deref(),
            pulls_since.as_deref()
        );
    }

    let (Some(issues_since), Some(pulls_since)) = (&issues_since, &pulls_since) else {
        sync_issues(gh, db, issues_since.as_deref()).await?;
        sync_pulls_incremental(gh, db, pulls_since.as_deref()).await?;
        info!("Incremental sync complete.");
        return Ok(());
    };

    let started = Utc::now();
    let changes = gh
        .fetch_issue_changes(issues_since.min(pulls_since))
        .await?;
    db.batch_upsert_issues(&changes.issues)?;
    db.update_sync_entry("issues", &started.to_rfc3339(), None)?;
    info!("Synced {} issues.", changes.issues.len());
    let mut pulls = Vec::new();
    if changes.pulls_changed {
        pulls = gh.fetch_pulls_incremental("all", Some(pulls_since)).await?;
    }
    sync_pulls_finalize(gh, db, &mut pulls, started).await?;

    info!("Incremental sync complete.");
    Ok(())
}

/// The cursor, one minute earlier: GitHub's lists lag a few seconds behind
/// an edit, and our clock may be ahead of the forge's.
fn with_overlap(cursor: &str) -> String {
    match chrono::DateTime::parse_from_rfc3339(cursor) {
        Ok(at) => (at.to_utc() - chrono::Duration::minutes(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        Err(_) => cursor.to_string(),
    }
}

/// Forever-incremental PR sync: stops paginating once we hit PRs older than `since`.
async fn sync_pulls_incremental(
    gh: &Forge,
    db: &dyn DatabaseBackend,
    since: Option<&str>,
) -> Result<()> {
    if since.is_some() {
        info!(
            "Syncing pull requests (incremental, since {})",
            since.unwrap_or("")
        );
    } else {
        info!("Syncing pull requests (first sync, full fetch)");
    }
    let started = Utc::now();
    let mut pulls = gh.fetch_pulls_incremental("all", since).await?;
    sync_pulls_finalize(gh, db, &mut pulls, started).await
}

#[allow(dead_code)]
pub async fn incremental_sync(gh: &Forge, db: &dyn DatabaseBackend, table: &str) -> Result<()> {
    let entry = db.get_sync_entry(table)?;

    let since = entry.as_ref().map(|e| {
        // Check if last sync was within the interval
        if let Ok(last) = e.last_synced_at.parse::<chrono::DateTime<Utc>>() {
            let elapsed = Utc::now().signed_duration_since(last);
            if elapsed.num_minutes() < 5 {
                tracing::debug!("Skipping sync for {table}: last sync was {elapsed} ago");
                return None;
            }
            Some(with_overlap(&e.last_synced_at))
        } else {
            None
        }
    });

    // If inner Option is None (within interval), skip sync
    if let Some(None) = since {
        return Ok(());
    }

    let since_str = since.flatten();

    match table {
        "issues" => sync_issues(gh, db, since_str.as_deref()).await?,
        "pulls" => sync_pulls_incremental(gh, db, since_str.as_deref()).await?,
        _ => anyhow::bail!("Unknown sync table: {table}"),
    }

    Ok(())
}

/// Force sync issues now (bypass throttle). Used when we know there's a new event.
pub async fn sync_issues_now(gh: &Forge, db: &dyn DatabaseBackend) -> Result<()> {
    sync_issues(gh, db, None).await
}

/// Force sync pulls now (bypass throttle). Used when we know there's a new event.
pub async fn sync_pulls_now(gh: &Forge, db: &dyn DatabaseBackend) -> Result<()> {
    sync_pulls(gh, db).await
}

/// Read issue `number` again. `false`: the forge does not return it
/// (deleted, transferred, or a PR).
pub async fn refresh_issue(gh: &Forge, db: &dyn DatabaseBackend, number: u64) -> Result<bool> {
    // GitHub follows a transferred issue to its new repo and number.
    let issue = gh.fetch_issue(number).await?;
    let Some(issue) = issue.filter(|i| i.number == number) else {
        return Ok(false);
    };
    db.upsert_issue(&issue)?;
    Ok(true)
}

/// Read PR `number` again. `false`: the forge does not return it.
pub async fn refresh_pull(gh: &Forge, db: &dyn DatabaseBackend, number: u64) -> Result<bool> {
    let Some(mut pr) = gh.fetch_pull(number).await? else {
        return Ok(false);
    };
    if let Some(old) = db.get_pull(number)? {
        keep_known_state(&mut pr, &old);
    }
    db.upsert_pull(&pr)?;
    Ok(true)
}

/// The forge's lists and items carry no CI state: until the next one is
/// read, a PR keeps the one of its head commit.
fn keep_known_state(pr: &mut PullRequest, old: &PullRequest) {
    if pr.ci_status.is_none() && old.head_sha == pr.head_sha {
        pr.ci_status = old.ci_status.clone();
    }
}

async fn sync_issues(gh: &Forge, db: &dyn DatabaseBackend, since: Option<&str>) -> Result<()> {
    info!("Syncing issues...");
    let started = Utc::now();
    // Fetch ALL states (open+closed) so closed issues get updated in local DB
    let issues = gh.fetch_all_issues(since).await?;
    let count = issues.len();

    db.batch_upsert_issues(&issues)?;

    db.update_sync_entry("issues", &started.to_rfc3339(), None)?;

    info!("Synced {count} issues.");
    Ok(())
}

async fn sync_pulls(gh: &Forge, db: &dyn DatabaseBackend) -> Result<()> {
    info!("Syncing pull requests...");
    let started = Utc::now();
    let mut pulls = gh.fetch_pulls().await?;
    sync_pulls_finalize(gh, db, &mut pulls, started).await
}

/// `known`, else what `read` returns. `None`: not supported, or refused.
async fn known_or_read<T>(
    known: Option<T>,
    supported: bool,
    what: &str,
    read: impl std::future::Future<Output = Result<T>>,
) -> Option<T> {
    if known.is_some() || !supported {
        return known;
    }
    read.await
        .inspect_err(|e| tracing::warn!("Failed to fetch {what}: {e:#}"))
        .ok()
}

fn stored(what: &str, changed: Result<u64>) {
    match changed {
        Ok(0) => {}
        Ok(n) => info!("Updated {what} of {n} PR(s)"),
        Err(e) => tracing::warn!("Failed to store {what}: {e:#}"),
    }
}

/// Mergeable state of the open PRs among `pulls`, one request each (null for
/// a closed PR).
async fn fetch_mergeable(gh: &Forge, pulls: &mut [PullRequest]) {
    use futures::stream::StreamExt;
    // Few at a time: hundreds at once would hit GitHub's abuse limits.
    const CONCURRENCY: usize = 6;
    let unknown = |pr: &PullRequest| pr.mergeable.is_none() && pr.state == "open";
    let requests: Vec<_> = pulls
        .iter()
        .enumerate()
        .filter(|(_, pr)| unknown(pr))
        .map(|(i, pr)| (i, pr.number))
        .map(|(i, number)| async move { (i, gh.fetch_pr_mergeable(number).await) })
        .collect();
    let mut answers = futures::stream::iter(requests).buffer_unordered(CONCURRENCY);
    while let Some((i, answer)) = answers.next().await {
        match answer {
            Ok(mergeable) => pulls[i].mergeable = mergeable,
            Err(e) => tracing::warn!("Failed to fetch mergeable of #{}: {e:#}", pulls[i].number),
        }
    }
}

/// Shared finalize step: fetch mergeable status, upsert, update sync log.
/// `started` (before the list request) is the next cursor: a PR edited while
/// this runs is listed again next time.
async fn sync_pulls_finalize(
    gh: &Forge,
    db: &dyn DatabaseBackend,
    pulls: &mut [PullRequest],
    started: chrono::DateTime<Utc>,
) -> Result<()> {
    let count = pulls.len();

    let known: std::collections::HashMap<u64, _> = db
        .get_open_pulls()?
        .into_iter()
        .map(|pr| (pr.number, pr))
        .collect();
    for pr in pulls.iter_mut() {
        if let Some(old) = known.get(&pr.number) {
            keep_known_state(pr, old);
        }
    }

    // Every open PR in one pass, where the forge has it.
    let signals = match gh.fetch_open_pull_signals().await {
        Ok(signals) => signals,
        Err(e) => {
            tracing::warn!("Reading the state of each open PR and searching instead: {e:#}");
            None
        }
    };
    match &signals {
        Some(signals) => {
            for pr in pulls.iter_mut().filter(|pr| pr.mergeable.is_none()) {
                pr.mergeable = signals.mergeable.get(&pr.number).copied();
            }
        }
        None => fetch_mergeable(gh, pulls).await,
    }

    db.batch_upsert_pulls(pulls)?;

    let (mergeable, decisions, reactions, statuses) = match signals {
        Some(s) => (
            s.mergeable,
            Some(s.review_decisions),
            Some(s.reactions),
            s.ci_statuses,
        ),
        None => Default::default(),
    };
    stored("mergeable states", db.set_mergeable(&mergeable));

    // Best-effort: what cannot be read stays as it was.
    let supported = gh.supports(Capability::ReviewDecisions);
    let read = gh.fetch_review_decisions();
    if let Some(d) = known_or_read(decisions, supported, "review decisions", read).await {
        stored("review decisions", db.set_review_decisions(&d));
    }
    // 👍 counts size the PR nodes of the label graph.
    let supported = gh.supports(Capability::Reactions);
    let read = gh.fetch_pull_reactions();
    if let Some(r) = known_or_read(reactions, supported, "PR reactions", read).await {
        stored("PR reactions", db.set_pull_reactions(&r));
    }
    let supported = gh.supports(Capability::CiStatus);
    let read = gh.fetch_ci_statuses();
    if let Some(s) = known_or_read(statuses, supported, "CI statuses", read).await {
        stored("CI statuses", db.set_ci_statuses(&s));
    }

    db.update_sync_entry("pulls", &started.to_rfc3339(), None)?;

    info!("Synced {count} pull requests.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::github::fake::FakeGitHub;

    fn db() -> crate::Database {
        crate::Database::open_memory().unwrap()
    }

    #[tokio::test]
    async fn refused_search_keeps_known_reviews_and_ci() {
        let hub = Arc::new(FakeGitHub::new(0, 2, 2));
        let (gh, db) = (hub.forge(), db());
        incremental_sync_full(&*gh, &db).await.unwrap();
        for path in ["/graphql", "/search"] {
            hub.refuse.lock().unwrap().insert(path, 403);
        }
        // Listed again: its row is written before the searches.
        hub.edit(1, "edited");
        incremental_sync_full(&*gh, &db).await.unwrap();
        assert_eq!(db.get_pull(1).unwrap().unwrap().title, "edited");
        for number in [1, 2] {
            let pr = db.get_pull(number).unwrap().unwrap();
            assert_eq!(pr.ci_status.as_deref(), Some("success"));
            assert_eq!(pr.review_decision.as_deref(), Some("approved"));
        }
    }

    #[tokio::test]
    async fn pr_edited_during_a_sync_is_read_by_the_next_one() {
        let hub = Arc::new(FakeGitHub::new(0, 2, 2));
        let (gh, db) = (hub.forge(), db());
        // The edit, then a sync that goes on into the next second.
        hub.after("/pulls", |hub| {
            hub.edit(1, "edited");
            std::thread::sleep(std::time::Duration::from_millis(1100));
        });
        incremental_sync_full(&*gh, &db).await.unwrap();
        assert_eq!(db.get_pull(1).unwrap().unwrap().title, "t1");
        let edited = hub.items.lock().unwrap()[0].updated;
        let cursor = db.get_sync_entry("pulls").unwrap().unwrap().last_synced_at;
        assert!(cursor.parse::<chrono::DateTime<Utc>>().unwrap() < edited);
        incremental_sync_full(&*gh, &db).await.unwrap();
        assert_eq!(db.get_pull(1).unwrap().unwrap().title, "edited");
    }

    #[tokio::test]
    async fn lists_longer_than_ten_thousand_items_are_read_to_the_end() {
        let hub = Arc::new(FakeGitHub::new(10_150, 0, 0));
        let all = hub.forge().fetch_all_issues(None).await.unwrap();
        assert_eq!(all.len(), 10_150);
        // `[sync] max_items`, by whole pages.
        let mut config = crate::config::Config::default();
        config.sync.max_items = 250;
        let gh = hub.forge_with(&config);
        assert_eq!(gh.fetch_all_issues(None).await.unwrap().len(), 300);
    }

    #[tokio::test]
    async fn mergeable_is_asked_for_open_prs_only() {
        let hub = Arc::new(FakeGitHub::new(0, 30, 2));
        hub.refuse.lock().unwrap().insert("/graphql", 403);
        let (gh, db) = (hub.forge(), db());
        incremental_sync_full(&*gh, &db).await.unwrap();
        let mut asked = hub.take_requests();
        asked.retain(|r| r.contains("/pulls/"));
        asked.sort();
        let open = ["GET /repos/o/r/pulls/29", "GET /repos/o/r/pulls/30"];
        assert_eq!(asked, open);
        assert_eq!(db.get_pull(30).unwrap().unwrap().mergeable, Some(true));
    }

    #[tokio::test]
    async fn one_pass_stores_the_same_as_one_request_per_pr() {
        let mut stored = Vec::new();
        for path in ["", "/graphql"] {
            let hub = Arc::new(FakeGitHub::new(5, 150, 130));
            for (i, item) in hub.items.lock().unwrap().iter_mut().enumerate() {
                item.review = ["approved", "changes_requested", "review_required", "none"][i % 4];
                item.ci = ["success", "failure", "pending"][i % 3];
                item.mergeable = i % 5 > 0;
            }
            if !path.is_empty() {
                hub.refuse.lock().unwrap().insert(path, 403);
            }
            let db = db();
            incremental_sync_full(&*hub.forge(), &db).await.unwrap();
            let asked = hub.take_requests();
            let one_pass = asked.iter().filter(|r| *r == "POST /graphql").count();
            assert_eq!(one_pass, if path.is_empty() { 2 } else { 1 });
            let state =
                |pr: PullRequest| (pr.number, pr.mergeable, pr.review_decision, pr.ci_status);
            let pulls = db.get_open_pulls().unwrap().into_iter();
            stored.push(pulls.map(state).collect::<Vec<_>>());
        }
        assert_eq!(stored[0].len(), 130);
        assert_eq!(stored[0], stored[1]);
    }

    #[tokio::test]
    async fn a_token_that_cannot_read_the_checks_erases_nothing() {
        let mut hub = FakeGitHub::new(0, 2, 2);
        hub.checks_forbidden = true;
        let hub = Arc::new(hub);
        let (gh, db) = (hub.forge(), db());
        // The CI then comes from the searches, as without GraphQL.
        incremental_sync_full(&*gh, &db).await.unwrap();
        hub.refuse.lock().unwrap().insert("/search", 403);
        hub.edit(1, "edited");
        incremental_sync_full(&*gh, &db).await.unwrap();
        for pr in db.get_open_pulls().unwrap() {
            assert_eq!(pr.ci_status.as_deref(), Some("success"));
            assert_eq!(pr.review_decision.as_deref(), Some("approved"));
            assert_eq!(pr.mergeable, Some(true));
        }
    }

    /// A merge elsewhere makes a conflict: the PR is not listed again.
    #[tokio::test]
    async fn a_new_conflict_is_stored_without_undoing_a_webhook() {
        let hub = Arc::new(FakeGitHub::new(0, 2, 2));
        let (gh, db) = (hub.forge(), Arc::new(db()));
        incremental_sync_full(&*gh, &*db).await.unwrap();
        hub.items.lock().unwrap()[0].mergeable = false;
        // The webhook of an edit is stored while the sync runs.
        let webhook = Arc::clone(&db);
        hub.after("/graphql", move |_| {
            let mut pr = webhook.get_pull(1).unwrap().unwrap();
            pr.title = "from the webhook".into();
            webhook.upsert_pull(&pr).unwrap();
        });
        incremental_sync_full(&*gh, &*db).await.unwrap();
        let pr = db.get_pull(1).unwrap().unwrap();
        assert_eq!(pr.mergeable, Some(false));
        assert_eq!(pr.title, "from the webhook");
    }

    #[tokio::test]
    async fn a_sync_sends_few_requests() {
        let hub = Arc::new(FakeGitHub::new(150, 150, 120));
        let (gh, db) = (hub.forge(), db());
        incremental_sync_full(&*gh, &db).await.unwrap();
        hub.take_requests();
        let asked = async || {
            incremental_sync_full(&*gh, &db).await.unwrap();
            hub.take_requests()
        };
        let (issues, pulls) = ("GET /repos/o/r/issues", "GET /repos/o/r/pulls");
        let states = "POST /graphql"; // 100 open PRs each
        assert_eq!(asked().await, [issues, states, states]);
        // Nothing changed: the list is not counted by GitHub.
        let unchanged = format!("{issues} 304");
        assert_eq!(asked().await, [unchanged.as_str(), states, states]);
        for number in (1..=5).chain(296..=300) {
            hub.edit(number, "edited");
        }
        assert_eq!(asked().await, [issues, pulls, states, states]);
        for number in [1, 5, 296, 300] {
            let title = match db.get_issue(number).unwrap() {
                Some(issue) => issue.title,
                None => db.get_pull(number).unwrap().unwrap().title,
            };
            assert_eq!(title, "edited");
        }
    }

    #[tokio::test]
    async fn a_full_sync_runs_at_its_interval() {
        let hub = Arc::new(FakeGitHub::new(0, 150, 0));
        let (gh, db) = (hub.forge(), db());
        let pages = async |every| {
            periodic_sync(&*gh, &db, every).await.unwrap();
            let asked = hub.take_requests();
            asked.iter().filter(|r| r.ends_with("/pulls")).count()
        };
        assert_eq!(pages(24).await, 2);
        assert_eq!(pages(24).await, 0);
        let old = (Utc::now() - chrono::Duration::hours(25)).to_rfc3339();
        db.update_sync_entry(FULL, &old, None).unwrap();
        assert_eq!(pages(0).await, 0);
        assert_eq!(pages(24).await, 2);
        assert_eq!(pages(24).await, 0);
    }
}
