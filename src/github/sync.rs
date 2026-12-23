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
/// - Issues: uses GitHub `since` query param (server-side filtering)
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

    sync_issues(gh, db, issues_since.as_deref()).await?;
    sync_pulls_incremental(gh, db, pulls_since.as_deref()).await?;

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

    // Fetch mergeable status concurrently (GitHub only returns it on the
    // single-PR endpoint, and null for a closed PR).
    let needs_mergeable: Vec<(usize, u64)> = pulls
        .iter()
        .enumerate()
        .filter(|(_, pr)| pr.mergeable.is_none() && pr.state == "open")
        .map(|(i, pr)| (i, pr.number))
        .collect();

    if !needs_mergeable.is_empty() {
        info!(
            "Fetching mergeable status for {} PRs (concurrent)...",
            needs_mergeable.len()
        );
        // Bound concurrency so a large open-PR backlog doesn't fire hundreds
        // of simultaneous GitHub GETs (each also retrying with backoff),
        // which risks secondary/abuse rate limits and connection-pool
        // exhaustion. Keep N small to stay well under the abuse threshold.
        use futures::stream::StreamExt;
        const MERGEABLE_CONCURRENCY: usize = 6;
        let results: Vec<(usize, Result<Option<bool>>)> = futures::stream::iter(
            needs_mergeable
                .into_iter()
                .map(|(idx, number)| async move { (idx, gh.fetch_pr_mergeable(number).await) }),
        )
        .buffer_unordered(MERGEABLE_CONCURRENCY)
        .collect()
        .await;

        for (idx, result) in results {
            match result {
                Ok(m) => pulls[idx].mergeable = m,
                Err(e) => tracing::warn!(
                    "Failed to fetch mergeable for PR #{}: {e}",
                    pulls[idx].number
                ),
            }
        }
    }

    db.batch_upsert_pulls(pulls)?;

    // Review decisions back the "To Validate" view (ready-to-merge /
    // awaiting-re-review buckets). Best-effort: a Search API failure
    // (anonymous rate limit, transient error) must not fail the sync —
    // the previous decisions simply stay in place until the next pass.
    // Platforms without the data say so via `supports` (no request made).
    if gh.supports(Capability::ReviewDecisions) {
        match gh.fetch_review_decisions().await {
            Ok(decisions) => match db.set_review_decisions(&decisions) {
                Ok(0) => {}
                Ok(n) => info!("Review decisions updated for {n} PR(s)"),
                Err(e) => tracing::warn!("Failed to store review decisions: {e}"),
            },
            Err(e) => tracing::warn!("Failed to fetch review decisions: {e}"),
        }
    }

    // 👍 (+1) reaction counts size the PR nodes in the label graph. Same
    // best-effort contract as review decisions: a Search API failure leaves
    // the previous counts untouched.
    if gh.supports(Capability::Reactions) {
        match gh.fetch_pull_reactions().await {
            Ok(reactions) => match db.set_pull_reactions(&reactions) {
                Ok(0) => {}
                Ok(n) => info!("PR reactions updated for {n} PR(s)"),
                Err(e) => tracing::warn!("Failed to store PR reactions: {e}"),
            },
            Err(e) => tracing::warn!("Failed to fetch PR reactions: {e}"),
        }
    }

    // CI status backs the CI column on the PRs and Merge Queue views — never
    // populated by the /pulls list itself. Same best-effort contract as
    // review decisions/reactions: a Search API failure leaves prior statuses
    // untouched.
    if gh.supports(Capability::CiStatus) {
        match gh.fetch_ci_statuses().await {
            Ok(statuses) => match db.set_ci_statuses(&statuses) {
                Ok(0) => {}
                Ok(n) => info!("CI statuses updated for {n} PR(s)"),
                Err(e) => tracing::warn!("Failed to store CI statuses: {e}"),
            },
            Err(e) => tracing::warn!("Failed to fetch CI statuses: {e}"),
        }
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
        hub.refuse.lock().unwrap().insert("/search", 403);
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
        *hub.after_pulls.lock().unwrap() = Some(Box::new(|hub| {
            hub.edit(1, "edited");
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }));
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
    async fn a_full_sync_runs_at_its_interval() {
        let hub = Arc::new(FakeGitHub::new(0, 150, 0));
        let (gh, db) = (hub.forge(), db());
        let pages = async |every| {
            periodic_sync(&*gh, &db, every).await.unwrap();
            let asked = hub.take_requests();
            asked.iter().filter(|r| r.ends_with("/pulls")).count()
        };
        assert_eq!(pages(24).await, 2);
        assert_eq!(pages(24).await, 1);
        let old = (Utc::now() - chrono::Duration::hours(25)).to_rfc3339();
        db.update_sync_entry(FULL, &old, None).unwrap();
        assert_eq!(pages(0).await, 1);
        assert_eq!(pages(24).await, 2);
        assert_eq!(pages(24).await, 1);
    }
}
