use anyhow::Result;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub body: Option<String>,
    pub state: String,
    pub labels: Vec<String>,
    pub author: Option<String>,
    pub head_sha: Option<String>,
    pub base_sha: Option<String>,
    pub head_ref: Option<String>,
    pub base_ref: Option<String>,
    pub mergeable: Option<bool>,
    pub ci_status: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// GitHub review decision for open PRs: "approved" /
    /// "changes_requested" / "review_required" (None when unknown or not
    /// yet synced). Maintained by a dedicated sync pass — NOT written by
    /// the upsert path, so a regular PR sync never wipes it.
    #[serde(default)]
    pub review_decision: Option<String>,
    /// When the current `review_decision` value was first observed. Lets
    /// the UI detect "author pushed after changes were requested"
    /// (updated_at > review_decision_at) without per-review API calls.
    #[serde(default)]
    pub review_decision_at: Option<String>,
    /// GitHub 👍 (+1) reaction count on the PR. Like `review_decision`, this is
    /// NOT set by the regular upsert (GitHub's `/pulls` list endpoint carries no
    /// reactions) — a dedicated sync pass (`set_pull_reactions`) fills it from
    /// the Search API. Defaults to 0. Sizes the PR node in the label graph.
    #[serde(default)]
    pub reactions_plus1: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrAnalysisRow {
    pub pr_number: u64,
    pub summary: String,
    pub risk_level: String,
    pub pr_type: String,
    pub review_notes: Option<String>,
    /// "Grand domains" the AI review tagged this PR with (codex, bun, …).
    #[serde(default)]
    pub domains: Vec<String>,
    pub analyzed_at: String,
    #[serde(default)]
    pub content_hash: Option<String>,
}

use crate::db::Database;

impl Database {
    pub fn get_pr_analysis(&self, pr_number: u64) -> Result<Option<PrAnalysisRow>> {
        self.with_read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT pr_number, summary, risk_level, pr_type, review_notes, analyzed_at, content_hash, domains
                 FROM pr_analyses WHERE pr_number = ?1",
            )?;

            let result = stmt.query_row(params![pr_number], |row| {
                Ok(PrAnalysisRow {
                    pr_number: row.get(0)?,
                    summary: row.get(1)?,
                    risk_level: row.get(2)?,
                    pr_type: row.get(3)?,
                    review_notes: row.get(4)?,
                    analyzed_at: row.get(5)?,
                    content_hash: row.get(6)?,
                    domains: super::parse_labels_json(&row.get::<_, String>(7)?),
                })
            });

            match result {
                Ok(r) => Ok(Some(r)),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(e.into()),
            }
        })
    }

    /// Load every PR analysis in a single query, keyed by PR number.
    ///
    /// Batch loader used by the web handlers to avoid an N+1 pattern where
    /// `get_pr_analysis` was called once per open PR (each call took the
    /// connection mutex and prepared a fresh statement).
    pub fn get_all_pr_analyses(&self) -> Result<std::collections::HashMap<u64, PrAnalysisRow>> {
        self.with_read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT pr_number, summary, risk_level, pr_type, review_notes, analyzed_at, content_hash, domains
                 FROM pr_analyses",
            )?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(PrAnalysisRow {
                        pr_number: row.get(0)?,
                        summary: row.get(1)?,
                        risk_level: row.get(2)?,
                        pr_type: row.get(3)?,
                        review_notes: row.get(4)?,
                        analyzed_at: row.get(5)?,
                        content_hash: row.get(6)?,
                        domains: super::parse_labels_json(&row.get::<_, String>(7)?),
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows.into_iter().map(|r| (r.pr_number, r)).collect())
        })
    }

    pub fn upsert_pull(&self, pr: &PullRequest) -> Result<()> {
        self.with_conn(|conn| {
            upsert_pull(conn, pr)?;
            Ok(())
        })
    }

    pub fn batch_upsert_pulls(&self, pulls: &[PullRequest]) -> Result<()> {
        self.in_batches(pulls, upsert_pull)
    }

    /// Apply freshly-synced GitHub review decisions to open PRs.
    ///
    /// `decisions` maps PR number → decision ("approved" /
    /// "changes_requested" / "review_required"); open PRs absent from the
    /// map get their decision cleared (no review activity bucket matched).
    /// `review_decision_at` is only rewritten when the decision VALUE
    /// changes, so the UI can detect "author pushed after the decision"
    /// via `updated_at > review_decision_at`. Returns the number of PRs
    /// whose decision changed.
    pub fn set_review_decisions(
        &self,
        decisions: &std::collections::HashMap<u64, Option<String>>,
    ) -> Result<u64> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let now = chrono::Utc::now().to_rfc3339();
            let mut changed = 0u64;
            {
                let mut current = tx.prepare(
                    "SELECT number, review_decision FROM pull_requests WHERE state = 'open'",
                )?;
                let rows: Vec<(u64, Option<String>)> = current
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<_, _>>()?;
                let mut update = tx.prepare(
                    "UPDATE pull_requests SET review_decision = ?1, review_decision_at = ?2
                     WHERE number = ?3",
                )?;
                for (number, old) in rows {
                    let new = decisions.get(&number).cloned().unwrap_or(None);
                    if new != old {
                        update.execute(params![new, now, number])?;
                        changed += 1;
                    }
                }
            }
            tx.commit()?;
            Ok(changed)
        })
    }

    pub fn get_pull(&self, number: u64) -> Result<Option<PullRequest>> {
        self.with_read(|conn| get_pull(conn, number))
    }

    /// Apply freshly-synced CI statuses to open PRs; PRs absent from the map
    /// (no commit status/check run reported) get their status cleared, same
    /// "absence clears it" contract as `set_review_decisions`. Backs the CI
    /// column on the PRs and Merge Queue views. Returns the number of PRs
    /// whose status changed.
    pub fn set_ci_statuses(
        &self,
        statuses: &std::collections::HashMap<u64, Option<String>>,
    ) -> Result<u64> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let mut changed = 0u64;
            {
                let mut current =
                    tx.prepare("SELECT number, ci_status FROM pull_requests WHERE state = 'open'")?;
                let rows: Vec<(u64, Option<String>)> = current
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<_, _>>()?;
                let mut update =
                    tx.prepare("UPDATE pull_requests SET ci_status = ?1 WHERE number = ?2")?;
                for (number, old) in rows {
                    let new = statuses.get(&number).cloned().unwrap_or(None);
                    if new != old {
                        update.execute(params![new, number])?;
                        changed += 1;
                    }
                }
            }
            tx.commit()?;
            Ok(changed)
        })
    }

    /// Apply freshly-synced 👍 (+1) reaction counts to open PRs. Mirrors
    /// `set_review_decisions`: maintained by a dedicated sync pass, NOT the
    /// upsert (GitHub's `/pulls` list carries no reactions). `reactions` maps
    /// PR number → +1 count. Returns the number of PRs whose count changed.
    pub fn set_pull_reactions(
        &self,
        reactions: &std::collections::HashMap<u64, u32>,
    ) -> Result<u64> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let mut changed = 0u64;
            {
                let mut update = tx.prepare(
                    "UPDATE pull_requests SET reactions_plus1 = ?1
                     WHERE number = ?2 AND reactions_plus1 != ?1",
                )?;
                for (number, plus1) in reactions {
                    changed += update.execute(params![plus1, number])? as u64;
                }
            }
            tx.commit()?;
            Ok(changed)
        })
    }

    /// Write the mergeable state of open PRs, and nothing else of their row:
    /// it changes when their base moves, without a new `updated_at`. Returns
    /// the number of PRs whose state changed.
    pub fn set_mergeable(&self, mergeable: &std::collections::HashMap<u64, bool>) -> Result<u64> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let mut changed = 0u64;
            {
                let mut update = tx.prepare(
                    "UPDATE pull_requests SET mergeable = ?1
                     WHERE number = ?2 AND state = 'open' AND mergeable IS NOT ?1",
                )?;
                for (number, mergeable) in mergeable {
                    changed += update.execute(params![mergeable, number])? as u64;
                }
            }
            tx.commit()?;
            Ok(changed)
        })
    }

    pub fn get_open_pulls(&self) -> Result<Vec<PullRequest>> {
        self.with_read(get_open_pulls)
    }

    pub fn get_unanalyzed_pulls(&self) -> Result<Vec<PullRequest>> {
        self.with_read(get_unanalyzed_pulls)
    }

    pub fn get_pulls_needing_analysis(&self) -> Result<Vec<PullRequest>> {
        self.with_read(get_pulls_needing_analysis)
    }

    pub fn get_closed_pulls(&self, limit: usize) -> Result<Vec<PullRequest>> {
        self.with_read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT number, title, body, state, labels, author, head_sha, base_sha, head_ref, base_ref, mergeable, ci_status, created_at, updated_at, review_decision, review_decision_at, reactions_plus1
                 FROM pull_requests WHERE state = 'closed'
                 ORDER BY updated_at DESC LIMIT ?1",
            )?;
            let pulls = stmt
                .query_map(params![limit as i64], row_to_pull)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(pulls)
        })
    }

    /// Upsert one PR analysis row. Extracted from `pipelines::pr_analysis`
    /// so the pipeline can run against any `DatabaseBackend` impl rather
    /// than reaching into a SQLite-specific `with_conn`.
    pub fn upsert_pr_analysis(&self, row: &PrAnalysisRow) -> Result<()> {
        self.with_conn(|conn| {
            let domains_json = serde_json::to_string(&row.domains).unwrap_or_else(|_| "[]".into());
            conn.execute(
                "INSERT INTO pr_analyses (pr_number, summary, risk_level, pr_type, review_notes, analyzed_at, content_hash, domains)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(pr_number) DO UPDATE SET
                    summary = excluded.summary,
                    risk_level = excluded.risk_level,
                    pr_type = excluded.pr_type,
                    review_notes = excluded.review_notes,
                    analyzed_at = excluded.analyzed_at,
                    content_hash = excluded.content_hash,
                    domains = excluded.domains",
                params![
                    row.pr_number,
                    row.summary,
                    row.risk_level,
                    row.pr_type,
                    row.review_notes,
                    row.analyzed_at,
                    row.content_hash,
                    domains_json,
                ],
            )?;
            Ok(())
        })
    }
}

/// NOTE: review_decision / review_decision_at are deliberately NOT part of
/// this upsert - they are maintained by the dedicated review-decision sync
/// pass (set_review_decisions), so a regular PR sync never wipes them.
pub fn upsert_pull(conn: &Connection, pr: &PullRequest) -> Result<()> {
    // Snapshot the cached row first so the history captures what changed.
    let before = get_pull(conn, pr.number)?;
    // PR lists carry no CI status: `None` keeps the stored one while the head
    // is the same (`set_ci_statuses` clears it).
    let mut pr = std::borrow::Cow::Borrowed(pr);
    if let Some(b) = &before {
        if pr.ci_status.is_none() && b.ci_status.is_some() && b.head_sha == pr.head_sha {
            pr.to_mut().ci_status = b.ci_status.clone();
        }
        if same_content(b, &pr) {
            return Ok(());
        }
    }
    let pr = pr.as_ref();
    let labels_json = serde_json::to_string(&pr.labels)?;
    conn.prepare_cached(
        "INSERT INTO pull_requests (number, title, body, state, labels, author, head_sha, base_sha, head_ref, base_ref, mergeable, ci_status, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
         ON CONFLICT(number) DO UPDATE SET
            title = excluded.title,
            body = excluded.body,
            state = excluded.state,
            labels = excluded.labels,
            author = excluded.author,
            head_sha = excluded.head_sha,
            base_sha = excluded.base_sha,
            head_ref = excluded.head_ref,
            base_ref = excluded.base_ref,
            mergeable = excluded.mergeable,
            ci_status = excluded.ci_status,
            updated_at = excluded.updated_at",
    )?
    .execute(params![
        pr.number,
        pr.title,
        pr.body,
        pr.state,
        labels_json,
        pr.author,
        pr.head_sha,
        pr.base_sha,
        pr.head_ref,
        pr.base_ref,
        pr.mergeable,
        pr.ci_status,
        pr.created_at,
        pr.updated_at,
    ])?;
    let events = crate::db::history::diff_pull(before.as_ref(), pr);
    crate::db::history::append_change_events(conn, &events)?;
    Ok(())
}

/// Whether storing `new` over `old` would change nothing: the columns the
/// upsert updates (not `created_at`, nor the review/reaction ones).
fn same_content(old: &PullRequest, new: &PullRequest) -> bool {
    old.title == new.title
        && old.body == new.body
        && old.state == new.state
        && old.labels == new.labels
        && old.author == new.author
        && old.head_sha == new.head_sha
        && old.base_sha == new.base_sha
        && old.head_ref == new.head_ref
        && old.base_ref == new.base_ref
        && old.mergeable == new.mergeable
        && old.ci_status == new.ci_status
        && old.updated_at == new.updated_at
}

pub(super) fn row_to_pull(row: &rusqlite::Row) -> rusqlite::Result<PullRequest> {
    let labels_json: String = row.get(4)?;
    Ok(PullRequest {
        number: row.get(0)?,
        title: row.get(1)?,
        body: row.get(2)?,
        state: row.get(3)?,
        labels: super::parse_labels_json(&labels_json),
        author: row.get(5)?,
        head_sha: row.get(6)?,
        base_sha: row.get(7)?,
        head_ref: row.get(8)?,
        base_ref: row.get(9)?,
        mergeable: row.get(10)?,
        ci_status: row.get(11)?,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
        review_decision: row.get(14)?,
        review_decision_at: row.get(15)?,
        reactions_plus1: row.get(16)?,
    })
}

pub fn get_pull(conn: &Connection, number: u64) -> Result<Option<PullRequest>> {
    let mut stmt = conn.prepare_cached(
        "SELECT number, title, body, state, labels, author, head_sha, base_sha, head_ref, base_ref, mergeable, ci_status, created_at, updated_at, review_decision, review_decision_at, reactions_plus1
         FROM pull_requests WHERE number = ?1",
    )?;

    let result = stmt.query_row(params![number], row_to_pull);

    match result {
        Ok(pr) => Ok(Some(pr)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn get_open_pulls(conn: &Connection) -> Result<Vec<PullRequest>> {
    let mut stmt = conn.prepare(
        "SELECT number, title, body, state, labels, author, head_sha, base_sha, head_ref, base_ref, mergeable, ci_status, created_at, updated_at, review_decision, review_decision_at, reactions_plus1
         FROM pull_requests WHERE state = 'open' ORDER BY number DESC",
    )?;

    let pulls = stmt
        .query_map([], row_to_pull)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(pulls)
}

pub fn get_unanalyzed_pulls(conn: &Connection) -> Result<Vec<PullRequest>> {
    let mut stmt = conn.prepare(
        "SELECT p.number, p.title, p.body, p.state, p.labels, p.author, p.head_sha, p.base_sha, p.head_ref, p.base_ref, p.mergeable, p.ci_status, p.created_at, p.updated_at, p.review_decision, p.review_decision_at, p.reactions_plus1
         FROM pull_requests p
         LEFT JOIN pr_analyses a ON p.number = a.pr_number
         WHERE p.state = 'open' AND a.pr_number IS NULL
         ORDER BY p.number DESC",
    )?;

    let pulls = stmt
        .query_map([], row_to_pull)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(pulls)
}

/// Open PRs that need (re)analysis: never analyzed (NULL hash) OR whose
/// content changed since the last analysis (stored hash != current hash).
/// Mirrors `get_issues_needing_triage` so the scheduled batch only spends
/// AI credits when a PR actually changed.
pub fn get_pulls_needing_analysis(conn: &Connection) -> Result<Vec<PullRequest>> {
    let mut stmt = conn.prepare(
        "SELECT p.number, p.title, p.body, p.state, p.labels, p.author, p.head_sha, p.base_sha, p.head_ref, p.base_ref, p.mergeable, p.ci_status, p.created_at, p.updated_at, p.review_decision, p.review_decision_at, p.reactions_plus1,
                a.content_hash
         FROM pull_requests p
         LEFT JOIN pr_analyses a ON p.number = a.pr_number
         WHERE p.state = 'open'
         ORDER BY p.number DESC",
    )?;

    let rows = stmt.query_map([], |row| {
        let pr = row_to_pull(row)?;
        let stored_hash: Option<String> = row.get(17)?;
        Ok((pr, stored_hash))
    })?;

    let mut pulls = Vec::new();
    for row in rows {
        let (pr, stored_hash) = row?;
        if !crate::db::schema::pr_hash_matches(
            stored_hash.as_deref(),
            &pr.title,
            pr.body.as_deref(),
            pr.head_sha.as_deref(),
            &pr.labels,
        ) {
            pulls.push(pr);
        }
    }
    Ok(pulls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schema::compute_pr_hash;
    use crate::db::Database;

    fn test_pull(number: u64, title: &str) -> PullRequest {
        PullRequest {
            number,
            title: title.to_string(),
            body: Some("Body".to_string()),
            state: "open".to_string(),
            labels: vec!["enhancement".to_string()],
            author: Some("user".to_string()),
            head_sha: Some("abc123".to_string()),
            base_sha: Some("def456".to_string()),
            head_ref: Some("feature".to_string()),
            base_ref: Some("main".to_string()),
            mergeable: Some(true),
            ci_status: Some("success".to_string()),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            review_decision: None,
            review_decision_at: None,
            reactions_plus1: 0,
        }
    }

    #[test]
    fn review_decisions_set_change_and_clear() {
        use std::collections::HashMap;
        let db = Database::open_memory().unwrap();
        db.upsert_pull(&test_pull(1, "a")).unwrap();
        db.upsert_pull(&test_pull(2, "b")).unwrap();

        // First sync: PR 1 approved, PR 2 absent from all buckets.
        let mut d: HashMap<u64, Option<String>> = HashMap::new();
        d.insert(1, Some("approved".to_string()));
        assert_eq!(db.set_review_decisions(&d).unwrap(), 1);
        let p1 = db.get_pull(1).unwrap().unwrap();
        assert_eq!(p1.review_decision.as_deref(), Some("approved"));
        let first_at = p1.review_decision_at.clone().expect("timestamp set");

        // Same decision again: no change, timestamp preserved.
        assert_eq!(db.set_review_decisions(&d).unwrap(), 0);
        let p1b = db.get_pull(1).unwrap().unwrap();
        assert_eq!(p1b.review_decision_at.as_deref(), Some(first_at.as_str()));

        // Decision changes: value + timestamp move.
        d.insert(1, Some("changes_requested".to_string()));
        assert_eq!(db.set_review_decisions(&d).unwrap(), 1);
        let p1c = db.get_pull(1).unwrap().unwrap();
        assert_eq!(p1c.review_decision.as_deref(), Some("changes_requested"));

        // PR dropped from the map entirely: decision cleared.
        d.remove(&1);
        assert_eq!(db.set_review_decisions(&d).unwrap(), 1);
        assert!(db.get_pull(1).unwrap().unwrap().review_decision.is_none());

        // A regular upsert must NOT wipe a stored decision.
        d.insert(2, Some("approved".to_string()));
        db.set_review_decisions(&d).unwrap();
        db.upsert_pull(&test_pull(2, "b updated")).unwrap();
        let p2 = db.get_pull(2).unwrap().unwrap();
        assert_eq!(p2.review_decision.as_deref(), Some("approved"));
    }

    #[test]
    fn pull_reactions_set_and_survive_upsert() {
        use std::collections::HashMap;
        let db = Database::open_memory().unwrap();
        db.upsert_pull(&test_pull(1, "a")).unwrap();
        db.upsert_pull(&test_pull(2, "b")).unwrap();

        // Fresh PRs default to 0 reactions.
        assert_eq!(db.get_pull(1).unwrap().unwrap().reactions_plus1, 0);

        // Apply counts: PR 1 → 7, PR 2 → 3.
        let mut r: HashMap<u64, u32> = HashMap::new();
        r.insert(1, 7);
        r.insert(2, 3);
        assert_eq!(db.set_pull_reactions(&r).unwrap(), 2);
        assert_eq!(db.get_pull(1).unwrap().unwrap().reactions_plus1, 7);

        // Same counts again: no change reported.
        assert_eq!(db.set_pull_reactions(&r).unwrap(), 0);

        // A regular PR sync (upsert) must NOT wipe the reaction count — it is
        // maintained solely by set_pull_reactions, like review_decision.
        db.upsert_pull(&test_pull(1, "a updated")).unwrap();
        assert_eq!(db.get_pull(1).unwrap().unwrap().reactions_plus1, 7);
    }

    /// A row is written when any stored column differs, and only then.
    #[test]
    fn upsert_writes_changed_rows_only() {
        let db = Database::open_memory().unwrap();
        let pr = test_pull(1, "a");
        db.upsert_pull(&pr).unwrap();
        let written = |pr: &PullRequest| {
            let count = || db.with_conn(|c| Ok(c.total_changes())).unwrap();
            let before = count();
            db.batch_upsert_pulls(std::slice::from_ref(pr)).unwrap();
            count() > before
        };
        assert!(!written(&pr));
        type Change = fn(&mut PullRequest);
        let changes: [(&str, Change); 12] = [
            ("title", |p| p.title.push('x')),
            ("body", |p| p.body = None),
            ("state", |p| p.state = "closed".into()),
            ("labels", |p| p.labels.push("x".into())),
            ("author", |p| p.author = None),
            ("head_sha", |p| p.head_sha = Some("x".into())),
            ("base_sha", |p| p.base_sha = Some("x".into())),
            ("head_ref", |p| p.head_ref = Some("x".into())),
            ("base_ref", |p| p.base_ref = Some("x".into())),
            ("mergeable", |p| {
                p.mergeable = Some(!p.mergeable.unwrap_or(false))
            }),
            ("ci_status", |p| p.ci_status = Some("x".into())),
            ("updated_at", |p| p.updated_at.push('x')),
        ];
        for (column, change) in changes {
            let mut changed = pr.clone();
            change(&mut changed);
            assert!(written(&changed), "{column}");
            assert!(!written(&changed), "{column}, again");
            let stored = db.get_pull(1).unwrap().unwrap();
            assert_eq!(
                serde_json::to_value(&stored).unwrap(),
                serde_json::to_value(&changed).unwrap(),
                "{column}"
            );
            db.upsert_pull(&pr).unwrap();
        }
    }

    /// The PR list has no CI status: storing it again is not a CI change.
    #[test]
    fn ci_status_survives_a_list_sync() {
        use std::collections::HashMap;
        let db = Database::open_memory().unwrap();
        let ci = HashMap::from([(1, Some("success".to_string()))]);
        let mut pr = test_pull(1, "a");
        pr.ci_status = None;
        db.upsert_pull(&pr).unwrap();
        db.set_ci_statuses(&ci).unwrap();
        db.batch_upsert_pulls(std::slice::from_ref(&pr)).unwrap();
        let stored = db.get_pull(1).unwrap().unwrap();
        assert_eq!(stored.ci_status.as_deref(), Some("success"));
        let events = |db: &Database| {
            db.with_conn(|c| {
                Ok(c.query_row("SELECT COUNT(*) FROM change_events", [], |r| {
                    r.get::<_, i64>(0)
                })?)
            })
            .unwrap()
        };
        assert_eq!(events(&db), 0);

        // A push resets it: the status was the one of the previous head.
        pr.head_sha = Some("sha2".into());
        db.batch_upsert_pulls(&[pr]).unwrap();
        assert_eq!(db.get_pull(1).unwrap().unwrap().ci_status, None);
    }

    /// Insert a pr_analyses row with the given content hash (mirrors the
    /// production insert in pipelines::pr_analysis).
    fn record_analysis(db: &Database, pr_number: u64, content_hash: &str) {
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO pr_analyses (pr_number, summary, risk_level, pr_type, review_notes, analyzed_at, content_hash)
                 VALUES (?1, 'summary', 'low', 'feature', '{}', '2026-01-01T00:00:00Z', ?2)",
                params![pr_number, content_hash],
            )?;
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn test_get_pulls_needing_analysis() {
        let db = Database::open_memory().unwrap();

        // PR 1: never analyzed
        db.upsert_pull(&test_pull(1, "Never analyzed")).unwrap();

        // PR 2: analyzed, content unchanged
        let pr2 = test_pull(2, "Already analyzed");
        db.upsert_pull(&pr2).unwrap();
        let hash2 = compute_pr_hash(
            &pr2.title,
            pr2.body.as_deref(),
            pr2.head_sha.as_deref(),
            &pr2.labels,
        );
        record_analysis(&db, 2, &hash2);

        // PR 3: analyzed, then new commits pushed (head_sha changed)
        let mut pr3 = test_pull(3, "New commits");
        db.upsert_pull(&pr3).unwrap();
        let hash3_old = compute_pr_hash(
            &pr3.title,
            pr3.body.as_deref(),
            pr3.head_sha.as_deref(),
            &pr3.labels,
        );
        record_analysis(&db, 3, &hash3_old);
        pr3.head_sha = Some("zzz999".to_string());
        db.upsert_pull(&pr3).unwrap();

        // PR 4: analyzed and unchanged, but closed — must be excluded
        let pr4 = test_pull(4, "Closed PR");
        let mut pr4_closed = pr4.clone();
        pr4_closed.state = "closed".to_string();
        db.upsert_pull(&pr4_closed).unwrap();
        let hash4 = compute_pr_hash(
            &pr4.title,
            pr4.body.as_deref(),
            pr4.head_sha.as_deref(),
            &pr4.labels,
        );
        record_analysis(&db, 4, &hash4);

        let needing = db.get_pulls_needing_analysis().unwrap();
        let numbers: Vec<u64> = needing.iter().map(|p| p.number).collect();

        assert!(numbers.contains(&1), "never-analyzed PR should be selected");
        assert!(
            numbers.contains(&3),
            "content-changed PR should be selected"
        );
        assert!(!numbers.contains(&2), "unchanged PR must be skipped");
        assert!(!numbers.contains(&4), "closed PR must be skipped");
        assert_eq!(numbers.len(), 2);
    }
}
