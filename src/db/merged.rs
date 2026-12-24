//! Merge dates of pull requests. The PR lists of the forges only tell open
//! from closed, so a dedicated sync pass fills `pull_requests.merged_at`.

use anyhow::Result;
use rusqlite::params;

use super::backend::DatabaseBackend;
use super::pulls::{row_to_pull, PullRequest};
use super::Database;

/// `sync_log` entry of that pass. It holds the `updated_at` of the newest
/// closed PR it covered: no entry means that merges are not known yet.
pub const MERGED_SYNC: &str = "merged_pulls";

/// A pull request that is over, with the date to show for it.
pub struct FinishedPull {
    pub pr: PullRequest,
    /// Merge date, or last update when merges are not known.
    pub date: String,
}

/// The latest merged PRs. `known` is false when wshm cannot tell merged from
/// closed for this repo: the rows are then all closed PRs.
pub struct FinishedPulls {
    pub known: bool,
    pub pulls: Vec<FinishedPull>,
}

pub fn latest_merged(db: &dyn DatabaseBackend, limit: usize) -> Result<FinishedPulls> {
    if db.get_sync_entry(MERGED_SYNC)?.is_some() {
        if let Some(rows) = db.get_merged_pulls(limit)? {
            let pulls = rows
                .into_iter()
                .map(|(pr, date)| FinishedPull { pr, date })
                .collect();
            return Ok(FinishedPulls { known: true, pulls });
        }
    }
    let pulls: Vec<_> = db
        .get_closed_pulls(limit)?
        .into_iter()
        .map(|pr| FinishedPull {
            date: pr.updated_at.clone(),
            pr,
        })
        .collect();
    Ok(FinishedPulls {
        // Nothing closed: there is nothing left to learn.
        known: pulls.is_empty(),
        pulls,
    })
}

impl Database {
    pub fn get_merged_pulls(&self, limit: usize) -> Result<Vec<(PullRequest, String)>> {
        self.with_read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT number, title, body, state, labels, author, head_sha, base_sha, head_ref, base_ref, mergeable, ci_status, created_at, updated_at, review_decision, review_decision_at, reactions_plus1, merged_at
                 FROM pull_requests WHERE merged_at IS NOT NULL
                 ORDER BY merged_at DESC LIMIT ?1",
            )?;
            let rows = stmt
                .query_map(params![limit as i64], |row| {
                    Ok((row_to_pull(row)?, row.get(17)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    pub fn set_merged_dates(&self, merged: &[(u64, String)]) -> Result<()> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            {
                let mut update =
                    tx.prepare("UPDATE pull_requests SET merged_at = ?2 WHERE number = ?1")?;
                for (number, date) in merged {
                    update.execute(params![number, date])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }
}
