use anyhow::Result;
use chrono::Utc;
use tracing::info;

use crate::db::backend::DatabaseBackend;
use crate::db::merged::MERGED_SYNC;
use crate::db::settings::DEFAULT_BRANCH_KEY;
use crate::git_provider::http::ts_before;
use crate::git_provider::{Capability, Forge};

/// Full sync: fetch ALL issues and ALL PRs (open + closed). Used on first run or manual sync.
pub async fn full_sync(gh: &Forge, db: &dyn DatabaseBackend) -> Result<()> {
    info!("Starting full sync...");
    sync_issues(gh, db, None).await?;
    sync_pulls(gh, db).await?;
    sync_merge_dates(gh, db, true).await;
    sync_default_branch(gh, db).await;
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
        .map(|e| e.last_synced_at);
    let pulls_since = db
        .get_sync_entry("pulls")
        .ok()
        .flatten()
        .map(|e| e.last_synced_at);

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
    sync_merge_dates(gh, db, false).await;
    // It hardly ever changes: a full sync refreshes it.
    if matches!(db.get_app_setting(DEFAULT_BRANCH_KEY), Ok(None)) {
        sync_default_branch(gh, db).await;
    }

    info!("Incremental sync complete.");
    Ok(())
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
    let mut pulls = gh.fetch_pulls_incremental("all", since).await?;
    sync_pulls_finalize(gh, db, &mut pulls).await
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
            Some(e.last_synced_at.clone())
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
        "pulls" => sync_pulls(gh, db).await?,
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

async fn sync_issues(gh: &Forge, db: &dyn DatabaseBackend, since: Option<&str>) -> Result<()> {
    info!("Syncing issues...");
    // Fetch ALL states (open+closed) so closed issues get updated in local DB
    let issues = gh.fetch_all_issues(since).await?;
    let count = issues.len();

    db.batch_upsert_issues(&issues)?;

    let now = Utc::now().to_rfc3339();
    db.update_sync_entry("issues", &now, None)?;

    info!("Synced {count} issues.");
    Ok(())
}

async fn sync_pulls(gh: &Forge, db: &dyn DatabaseBackend) -> Result<()> {
    info!("Syncing pull requests...");
    let mut pulls = gh.fetch_pulls().await?;
    sync_pulls_finalize(gh, db, &mut pulls).await
}

/// Shared finalize step: fetch mergeable status, upsert, update sync log.
async fn sync_pulls_finalize(
    gh: &Forge,
    db: &dyn DatabaseBackend,
    pulls: &mut [crate::db::pulls::PullRequest],
) -> Result<()> {
    let count = pulls.len();

    // Fetch mergeable status concurrently (GitHub only returns it on single-PR endpoint)
    let needs_mergeable: Vec<(usize, u64)> = pulls
        .iter()
        .enumerate()
        .filter(|(_, pr)| pr.mergeable.is_none())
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

    let now = Utc::now().to_rfc3339();
    db.update_sync_entry("pulls", &now, None)?;

    info!("Synced {count} pull requests.");
    Ok(())
}

/// Best effort: only PR Insights needs it.
async fn sync_default_branch(gh: &Forge, db: &dyn DatabaseBackend) {
    let stored = match gh.fetch_default_branch().await {
        Ok(Some(branch)) => db.set_app_setting(DEFAULT_BRANCH_KEY, &branch),
        Ok(None) => Ok(()),
        Err(e) => Err(e),
    };
    if let Err(e) = stored {
        tracing::warn!("Failed to sync the default branch: {e:#}");
    }
}

/// Closed PRs whose merge date the first pass looks for: what the changelog
/// can show. The next passes only cover what closed since, except in a full
/// sync, which also catches a PR stored after a more recent one.
const FIRST_MERGE_PASS: usize = 100;

/// Learn which closed PRs were merged, and when. Best effort: on a failure the
/// next sync starts again from the same point.
async fn sync_merge_dates(gh: &Forge, db: &dyn DatabaseBackend, full: bool) {
    if let Err(e) = try_sync_merge_dates(gh, db, full).await {
        tracing::warn!("Failed to sync merge dates: {e:#}");
    }
}

async fn try_sync_merge_dates(gh: &Forge, db: &dyn DatabaseBackend, full: bool) -> Result<()> {
    if db.get_merged_pulls(0)?.is_none() {
        return Ok(());
    }
    let closed = db.get_closed_pulls(FIRST_MERGE_PASS)?;
    let (Some(newest), Some(oldest)) = (closed.first(), closed.last()) else {
        return Ok(());
    };
    let done = if full {
        None
    } else {
        db.get_sync_entry(MERGED_SYNC)?
    };
    let since = match done {
        // Nothing closed since the last pass: no request.
        Some(done) if !ts_before(&done.last_synced_at, &newest.updated_at) => return Ok(()),
        Some(done) => done.last_synced_at,
        None => oldest.updated_at.clone(),
    };
    let merged: Vec<(u64, String)> = gh
        .fetch_merged_pulls(Some(&since))
        .await?
        .into_iter()
        .map(|pr| (pr.number, pr.merged_at))
        .collect();
    db.set_merged_dates(&merged)?;
    db.update_sync_entry(MERGED_SYNC, &newest.updated_at, None)?;
    info!("Merge dates stored for {} PR(s)", merged.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::merged::latest_merged;
    use crate::git_provider::recording::RecordingForge;
    use crate::git_provider::MergedPr;

    fn closed(number: u64, updated_at: &str) -> crate::db::pulls::PullRequest {
        serde_json::from_value(serde_json::json!({
            "number": number, "title": "t", "body": null, "state": "closed", "labels": [],
            "author": null, "head_sha": null, "base_sha": null, "head_ref": null,
            "base_ref": null, "mergeable": null, "ci_status": null,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": updated_at,
            "review_decision": null, "review_decision_at": null, "reactions_plus1": 0
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn merge_dates_tell_merged_from_closed_and_cost_nothing_when_idle() {
        let db = crate::db::Database::open_memory().unwrap();
        db.upsert_pull(&closed(1, "2026-03-01T00:00:00Z")).unwrap();
        db.upsert_pull(&closed(2, "2026-03-02T00:00:00Z")).unwrap();
        let before = latest_merged(&db, 10).unwrap();
        assert!(!before.known, "closed PRs must not pass for merged ones");
        assert_eq!(before.pulls.len(), 2);

        let gh = RecordingForge {
            merged: vec![MergedPr {
                number: 1,
                title: "t".into(),
                body: None,
                author: None,
                labels: Vec::new(),
                merged_at: "2026-02-20T00:00:00Z".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
            }],
            ..Default::default()
        };
        sync_merge_dates(&gh, &db, false).await;
        sync_merge_dates(&gh, &db, false).await;
        let after = latest_merged(&db, 10).unwrap();
        assert!(after.known);
        assert_eq!(after.pulls.len(), 1);
        assert_eq!(after.pulls[0].pr.number, 1);
        assert_eq!(after.pulls[0].date, "2026-02-20T00:00:00Z");
        // The first pass covers the PRs already stored, the second has nothing new.
        assert_eq!(
            gh.any_of(&["fetch_merged_pulls"]),
            ["fetch_merged_pulls 2026-03-01T00:00:00Z"]
        );
        // A PR stored late, older than the last pass: the full sync finds it.
        db.upsert_pull(&closed(3, "2026-02-28T00:00:00Z")).unwrap();
        sync_merge_dates(&gh, &db, false).await;
        sync_merge_dates(&gh, &db, true).await;
        assert_eq!(
            gh.any_of(&["fetch_merged_pulls"])[1..],
            ["fetch_merged_pulls 2026-02-28T00:00:00Z"]
        );
    }
}
