use anyhow::Result;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use super::parse_labels_json;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub body: Option<String>,
    pub state: String,
    pub labels: Vec<String>,
    pub author: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub reactions_plus1: u32,
    pub reactions_total: u32,
}

use crate::db::Database;

impl Database {
    pub fn upsert_issue(&self, issue: &Issue) -> Result<()> {
        self.with_conn(|conn| {
            upsert_issue(conn, issue)?;
            Ok(())
        })
    }

    pub fn batch_upsert_issues(&self, issues: &[Issue]) -> Result<()> {
        if issues.is_empty() {
            return Ok(());
        }
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            for issue in issues {
                upsert_issue(&tx, issue)?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn get_issue(&self, number: u64) -> Result<Option<Issue>> {
        self.with_conn(|conn| get_issue(conn, number))
    }

    pub fn get_open_issues(&self) -> Result<Vec<Issue>> {
        self.with_conn(get_open_issues)
    }

    pub fn get_untriaged_issues(&self) -> Result<Vec<Issue>> {
        self.with_conn(get_untriaged_issues)
    }

    /// Get issues that need triage: either never triaged OR content changed since last triage,
    /// OR carrying a `relabel_labels` marker, OR (zero-label + last triage older than
    /// `no_labels_min_age_hours`). Returns up to `limit` issues prioritized by reaction count.
    pub fn get_issues_needing_triage(
        &self,
        limit: usize,
        relabel_labels: &[String],
        no_labels_min_age_hours: u32,
    ) -> Result<Vec<Issue>> {
        self.with_conn(|conn| {
            get_issues_needing_triage(conn, limit, relabel_labels, no_labels_min_age_hours)
        })
    }

    /// Merge new labels into the issue's existing labels in the DB cache (additive, no overwrite).
    pub fn merge_issue_labels(&self, number: u64, add: &[String], remove: &[String]) -> Result<()> {
        self.with_conn(|conn| {
            // Read current labels
            let current: String = conn
                .query_row(
                    "SELECT labels FROM issues WHERE number = ?1",
                    params![number],
                    |row| row.get(0),
                )
                .unwrap_or_else(|_| "[]".to_string());
            let mut labels: Vec<String> = serde_json::from_str(&current).unwrap_or_default();

            // Remove old wshm labels
            labels.retain(|l| !remove.iter().any(|r| r.eq_ignore_ascii_case(l)));

            // Add new labels (dedup)
            for label in add {
                if !labels.iter().any(|l| l.eq_ignore_ascii_case(label)) {
                    labels.push(label.clone());
                }
            }

            let labels_json = serde_json::to_string(&labels)?;
            conn.execute(
                "UPDATE issues SET labels = ?1 WHERE number = ?2",
                params![labels_json, number],
            )?;
            // This is wshm rewriting the label set itself → source = "wshm".
            let before: Vec<String> = serde_json::from_str(&current).unwrap_or_default();
            if let Some(ev) = crate::db::history::label_merge_event(number, &before, &labels) {
                crate::db::history::append_change_events(conn, &[ev])?;
            }
            Ok(())
        })
    }
}

pub fn upsert_issue(conn: &Connection, issue: &Issue) -> Result<()> {
    // Snapshot the cached row first so the history captures what changed
    // (nothing is recorded on first sighting, see `db::history`).
    let before = get_issue(conn, issue.number)?;
    if before.as_ref().is_some_and(|b| same_content(b, issue)) {
        return Ok(());
    }
    let labels_json = serde_json::to_string(&issue.labels)?;
    conn.prepare_cached(
        "INSERT INTO issues (number, title, body, state, labels, author, created_at, updated_at, reactions_plus1, reactions_total)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(number) DO UPDATE SET
            title = excluded.title,
            body = excluded.body,
            state = excluded.state,
            labels = excluded.labels,
            author = excluded.author,
            updated_at = excluded.updated_at,
            reactions_plus1 = excluded.reactions_plus1,
            reactions_total = excluded.reactions_total",
    )?
    .execute(params![
        issue.number,
        issue.title,
        issue.body,
        issue.state,
        labels_json,
        issue.author,
        issue.created_at,
        issue.updated_at,
        issue.reactions_plus1,
        issue.reactions_total,
    ])?;
    let events = crate::db::history::diff_issue(before.as_ref(), issue);
    crate::db::history::append_change_events(conn, &events)?;
    Ok(())
}

/// Whether storing `new` over `old` would change nothing (`created_at` is
/// never updated by the upsert).
fn same_content(old: &Issue, new: &Issue) -> bool {
    old.title == new.title
        && old.body == new.body
        && old.state == new.state
        && old.labels == new.labels
        && old.author == new.author
        && old.updated_at == new.updated_at
        && old.reactions_plus1 == new.reactions_plus1
        && old.reactions_total == new.reactions_total
}

fn row_to_issue(row: &rusqlite::Row) -> rusqlite::Result<Issue> {
    let labels_json: String = row.get(4)?;
    Ok(Issue {
        number: row.get(0)?,
        title: row.get(1)?,
        body: row.get(2)?,
        state: row.get(3)?,
        labels: parse_labels_json(&labels_json),
        author: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
        reactions_plus1: row.get(8)?,
        reactions_total: row.get(9)?,
    })
}

pub fn get_issue(conn: &Connection, number: u64) -> Result<Option<Issue>> {
    let mut stmt = conn.prepare_cached(
        "SELECT number, title, body, state, labels, author, created_at, updated_at, reactions_plus1, reactions_total
         FROM issues WHERE number = ?1",
    )?;

    let result = stmt.query_row(params![number], row_to_issue);

    match result {
        Ok(issue) => Ok(Some(issue)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn get_open_issues(conn: &Connection) -> Result<Vec<Issue>> {
    let mut stmt = conn.prepare(
        "SELECT number, title, body, state, labels, author, created_at, updated_at, reactions_plus1, reactions_total
         FROM issues WHERE state = 'open' ORDER BY number DESC",
    )?;

    let issues = stmt
        .query_map([], row_to_issue)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(issues)
}

pub fn get_untriaged_issues(conn: &Connection) -> Result<Vec<Issue>> {
    let mut stmt = conn.prepare(
        "SELECT i.number, i.title, i.body, i.state, i.labels, i.author, i.created_at, i.updated_at, i.reactions_plus1, i.reactions_total
         FROM issues i
         LEFT JOIN triage_results t ON i.number = t.issue_number
         WHERE i.state = 'open' AND t.issue_number IS NULL
         ORDER BY i.reactions_total DESC, i.number ASC
         LIMIT 20",
    )?;

    let issues = stmt
        .query_map([], row_to_issue)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(issues)
}

/// Get issues that need triage. An open issue qualifies if any of:
///   * never triaged (no stored content_hash),
///   * its content_hash differs from the freshly recomputed one,
///   * it carries one of `relabel_labels` (case-insensitive),
///   * it has zero labels AND its last triage is older than
///     `no_labels_min_age_hours` (0 disables this trigger).
///
/// Returns up to `limit` issues prioritized by reaction count, then issue number.
pub fn get_issues_needing_triage(
    conn: &Connection,
    limit: usize,
    relabel_labels: &[String],
    no_labels_min_age_hours: u32,
) -> Result<Vec<Issue>> {
    use crate::db::schema::compute_issue_hash;

    let mut stmt = conn.prepare(
        "SELECT i.number, i.title, i.body, i.state, i.labels, i.author, i.created_at, i.updated_at, i.reactions_plus1, i.reactions_total,
                t.content_hash, t.acted_at
         FROM issues i
         LEFT JOIN triage_results t ON i.number = t.issue_number
         WHERE i.state = 'open'
         ORDER BY i.reactions_total DESC, i.number ASC",
    )?;

    let mut issues_needing_triage = Vec::new();
    let rows = stmt.query_map([], |row| {
        let issue = Issue {
            number: row.get(0)?,
            title: row.get(1)?,
            body: row.get(2)?,
            state: row.get(3)?,
            labels: parse_labels_json(&row.get::<_, String>(4)?),
            author: row.get(5)?,
            created_at: row.get(6)?,
            updated_at: row.get(7)?,
            reactions_plus1: row.get(8)?,
            reactions_total: row.get(9)?,
        };
        let stored_hash: Option<String> = row.get(10)?;
        let acted_at: Option<String> = row.get(11)?;
        Ok((issue, stored_hash, acted_at))
    })?;

    let now = chrono::Utc::now();
    let age_cutoff = if no_labels_min_age_hours > 0 {
        Some(now - chrono::Duration::hours(no_labels_min_age_hours as i64))
    } else {
        None
    };

    for row in rows {
        if issues_needing_triage.len() >= limit {
            break;
        }

        let (issue, stored_hash, acted_at) = row?;

        // Short-circuit: a never-triaged issue (no stored hash) always
        // needs triage, so we can skip the comparatively expensive content
        // hash computation entirely.
        let needs_triage = stored_hash.is_none()
            || stored_hash.as_deref()
                != Some(compute_issue_hash(&issue.title, issue.body.as_deref()).as_str())
            || (!relabel_labels.is_empty()
                && issue
                    .labels
                    .iter()
                    .any(|l| relabel_labels.iter().any(|r| r.eq_ignore_ascii_case(l))))
            || (issue.labels.is_empty()
                && match age_cutoff {
                    Some(cutoff) => acted_at
                        .as_deref()
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .map(|dt| dt.with_timezone(&chrono::Utc) < cutoff)
                        .unwrap_or(false),
                    None => false,
                });

        if needs_triage {
            issues_needing_triage.push(issue);
        }
    }

    Ok(issues_needing_triage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;

    fn test_issue() -> Issue {
        Issue {
            number: 1,
            title: "Test issue".to_string(),
            body: Some("Description".to_string()),
            state: "open".to_string(),
            labels: vec!["bug".to_string()],
            author: Some("user".to_string()),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            reactions_plus1: 0,
            reactions_total: 0,
        }
    }

    /// A row is written when any stored column differs, and only then.
    #[test]
    fn upsert_writes_changed_rows_only() {
        let db = Database::open_memory().unwrap();
        let issue = test_issue();
        db.upsert_issue(&issue).unwrap();
        let written = |issue: &Issue| {
            let count = || db.with_conn(|c| Ok(c.total_changes())).unwrap();
            let before = count();
            db.batch_upsert_issues(std::slice::from_ref(issue)).unwrap();
            count() > before
        };
        assert!(!written(&issue));
        type Change = fn(&mut Issue);
        let changes: [(&str, Change); 8] = [
            ("title", |i| i.title.push('x')),
            ("body", |i| i.body = None),
            ("state", |i| i.state = "closed".into()),
            ("labels", |i| i.labels.push("x".into())),
            ("author", |i| i.author = None),
            ("updated_at", |i| i.updated_at.push('x')),
            ("reactions_plus1", |i| i.reactions_plus1 += 1),
            ("reactions_total", |i| i.reactions_total += 1),
        ];
        for (column, change) in changes {
            let mut changed = issue.clone();
            change(&mut changed);
            assert!(written(&changed), "{column}");
            assert!(!written(&changed), "{column}, again");
            let stored = db.get_issue(1).unwrap().unwrap();
            assert_eq!(
                serde_json::to_value(&stored).unwrap(),
                serde_json::to_value(&changed).unwrap(),
                "{column}"
            );
            db.upsert_issue(&issue).unwrap();
        }
    }

    #[test]
    fn test_upsert_and_get() {
        let db = Database::open_memory().unwrap();
        let issue = test_issue();
        db.upsert_issue(&issue).unwrap();

        let fetched = db.get_issue(1).unwrap().unwrap();
        assert_eq!(fetched.title, "Test issue");
        assert_eq!(fetched.labels, vec!["bug".to_string()]);
    }

    #[test]
    fn test_get_open_issues() {
        let db = Database::open_memory().unwrap();
        db.upsert_issue(&test_issue()).unwrap();

        let mut closed = test_issue();
        closed.number = 2;
        closed.state = "closed".to_string();
        db.upsert_issue(&closed).unwrap();

        let open = db.get_open_issues().unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].number, 1);
    }

    #[test]
    fn test_get_untriaged_issues() {
        let db = Database::open_memory().unwrap();
        db.upsert_issue(&test_issue()).unwrap();

        let untriaged = db.get_untriaged_issues().unwrap();
        assert_eq!(untriaged.len(), 1);
    }

    fn test_classification() -> crate::ai::schemas::IssueClassification {
        crate::ai::schemas::IssueClassification {
            category: "bug".to_string(),
            confidence: 0.9,
            priority: Some("high".to_string()),
            summary: "Test summary".to_string(),
            suggested_labels: vec![],
            is_duplicate_of: None,
            is_simple_fix: false,
            relevant_files: vec![],
            domains: vec![],
            suggested_actions: vec![],
        }
    }

    /// Overwrite `acted_at` for an existing triage row (the public upsert
    /// stamps `now()`, but the relabel/age triggers need historic timestamps).
    fn force_acted_at(db: &Database, issue_number: u64, acted_at: &str) {
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE triage_results SET acted_at = ?1 WHERE issue_number = ?2",
                params![acted_at, issue_number],
            )?;
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn test_get_issues_needing_triage() {
        use crate::db::schema::compute_issue_hash;

        let db = Database::open_memory().unwrap();

        // Issue 1: never triaged
        let mut issue1 = test_issue();
        issue1.number = 1;
        db.upsert_issue(&issue1).unwrap();

        // Issue 2: triaged, content unchanged
        let mut issue2 = test_issue();
        issue2.number = 2;
        issue2.title = "Already triaged".to_string();
        db.upsert_issue(&issue2).unwrap();
        let classification = test_classification();
        let hash2 = compute_issue_hash(&issue2.title, issue2.body.as_deref());
        db.upsert_triage_result_with_hash(&classification, 2, Some(&hash2))
            .unwrap();

        // Issue 3: triaged, but content changed
        let mut issue3 = test_issue();
        issue3.number = 3;
        issue3.title = "Content changed".to_string();
        db.upsert_issue(&issue3).unwrap();
        let hash3_old = compute_issue_hash(&issue3.title, issue3.body.as_deref());
        db.upsert_triage_result_with_hash(&classification, 3, Some(&hash3_old))
            .unwrap();

        // Now modify issue 3's title (simulates content change)
        issue3.title = "Content changed - UPDATED".to_string();
        db.upsert_issue(&issue3).unwrap();

        let needing_triage = db.get_issues_needing_triage(10, &[], 0).unwrap();

        // Should return issue 1 (never triaged) and issue 3 (content changed)
        assert_eq!(needing_triage.len(), 2);
        let numbers: Vec<u64> = needing_triage.iter().map(|i| i.number).collect();
        assert!(numbers.contains(&1));
        assert!(numbers.contains(&3));
        assert!(!numbers.contains(&2)); // Issue 2 unchanged, should not be returned
    }

    #[test]
    fn test_relabel_label_forces_retriage() {
        use crate::db::schema::compute_issue_hash;

        let db = Database::open_memory().unwrap();

        // Issue triaged, content unchanged, but carries the relabel marker.
        let mut issue = test_issue();
        issue.number = 42;
        issue.labels = vec!["bug".to_string(), "wshm:relabel".to_string()];
        db.upsert_issue(&issue).unwrap();
        let hash = compute_issue_hash(&issue.title, issue.body.as_deref());
        db.upsert_triage_result_with_hash(&test_classification(), 42, Some(&hash))
            .unwrap();

        let relabel = vec!["wshm:relabel".to_string()];

        // Without the relabel list, the issue would be skipped (hash matches).
        let none = db.get_issues_needing_triage(10, &[], 0).unwrap();
        assert!(!none.iter().any(|i| i.number == 42));

        // With the relabel list, the issue is forced back into the batch.
        let forced = db.get_issues_needing_triage(10, &relabel, 0).unwrap();
        assert!(forced.iter().any(|i| i.number == 42));

        // Case-insensitive match.
        let forced_ci = db
            .get_issues_needing_triage(10, &["WSHM:Relabel".to_string()], 0)
            .unwrap();
        assert!(forced_ci.iter().any(|i| i.number == 42));
    }

    #[test]
    fn test_no_labels_triggers_retriage_after_age() {
        use crate::db::schema::compute_issue_hash;

        let db = Database::open_memory().unwrap();

        // Issue triaged, content unchanged, zero labels — the no-labels
        // trigger should pick it up once acted_at is older than the cap.
        let mut issue = test_issue();
        issue.number = 7;
        issue.labels = vec![]; // zero labels
        db.upsert_issue(&issue).unwrap();
        let hash = compute_issue_hash(&issue.title, issue.body.as_deref());
        db.upsert_triage_result_with_hash(&test_classification(), 7, Some(&hash))
            .unwrap();

        // Case A: acted_at = now - 25h → triggers when min_age = 24.
        let old = (chrono::Utc::now() - chrono::Duration::hours(25)).to_rfc3339();
        force_acted_at(&db, 7, &old);
        let triggered = db.get_issues_needing_triage(10, &[], 24).unwrap();
        assert!(
            triggered.iter().any(|i| i.number == 7),
            "expected zero-label issue to re-trigger after 25h, got {:?}",
            triggered.iter().map(|i| i.number).collect::<Vec<_>>()
        );

        // Case B: acted_at = now - 1h → does NOT trigger.
        let recent = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        force_acted_at(&db, 7, &recent);
        let not_triggered = db.get_issues_needing_triage(10, &[], 24).unwrap();
        assert!(!not_triggered.iter().any(|i| i.number == 7));

        // Case C: min_age = 0 disables the trigger even when old.
        force_acted_at(&db, 7, &old);
        let disabled = db.get_issues_needing_triage(10, &[], 0).unwrap();
        assert!(!disabled.iter().any(|i| i.number == 7));

        // Case D: same old timestamp but the issue has labels → not triggered.
        let mut labelled = issue.clone();
        labelled.labels = vec!["bug".to_string()];
        db.upsert_issue(&labelled).unwrap();
        force_acted_at(&db, 7, &old);
        let labelled_skip = db.get_issues_needing_triage(10, &[], 24).unwrap();
        assert!(!labelled_skip.iter().any(|i| i.number == 7));
    }
}
