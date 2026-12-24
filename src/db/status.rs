//! Counters of the open backlog: `/api/v1/status`, `wshm status`, reports.

use anyhow::Result;
use rusqlite::{params, Connection};
use std::collections::HashMap;

use crate::db::backend::DatabaseBackend;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusCounts {
    pub open_issues: usize,
    pub untriaged: usize,
    pub open_prs: usize,
    pub unanalyzed: usize,
    pub conflicts: usize,
    /// Open items created at or after the cutoff (0 without one).
    pub issues_new: usize,
    pub prs_new: usize,
    /// "YYYY-MM-DD" -> open items created that day.
    pub issues_by_day: HashMap<String, usize>,
    pub prs_by_day: HashMap<String, usize>,
}

fn by_day<'a>(dates: impl Iterator<Item = &'a str>) -> HashMap<String, usize> {
    let mut m = HashMap::new();
    for day in dates.filter_map(|d| d.get(..10)) {
        *m.entry(day.to_string()).or_default() += 1;
    }
    m
}

/// Fallback for backends without a dedicated query.
pub(crate) fn from_rows<B: DatabaseBackend + ?Sized>(
    db: &B,
    new_since: Option<&str>,
) -> Result<StatusCounts> {
    let is_new = |created: &str| new_since.is_some_and(|since| created >= since);
    let issues = db.get_open_issues()?;
    let prs = db.get_open_pulls()?;
    let triaged = db.get_all_triage_results()?;
    let analyzed = db.get_all_pr_analyses()?;
    Ok(StatusCounts {
        open_issues: issues.len(),
        untriaged: issues
            .iter()
            .filter(|i| !triaged.contains_key(&i.number))
            .count(),
        open_prs: prs.len(),
        unanalyzed: prs
            .iter()
            .filter(|p| !analyzed.contains_key(&p.number))
            .count(),
        conflicts: prs.iter().filter(|p| p.mergeable == Some(false)).count(),
        issues_new: issues.iter().filter(|i| is_new(&i.created_at)).count(),
        prs_new: prs.iter().filter(|p| is_new(&p.created_at)).count(),
        issues_by_day: by_day(issues.iter().map(|i| i.created_at.as_str())),
        prs_by_day: by_day(prs.iter().map(|p| p.created_at.as_str())),
    })
}

pub(crate) fn count(conn: &Connection, new_since: Option<&str>) -> Result<StatusCounts> {
    let mut c = StatusCounts::default();
    // NULL: SUM of `created_at >= NULL`.
    let n = |v: Option<i64>| v.unwrap_or(0) as usize;
    let mut q = conn.prepare_cached(
        "SELECT substr(i.created_at, 1, 10), COUNT(*), SUM(i.created_at >= ?1), SUM(t.issue_number IS NULL)
         FROM issues i LEFT JOIN triage_results t ON t.issue_number = i.number
         WHERE i.state = 'open' GROUP BY 1",
    )?;
    let mut rows = q.query(params![new_since])?;
    while let Some(r) = rows.next()? {
        let total = n(r.get(1)?);
        c.open_issues += total;
        c.issues_new += n(r.get(2)?);
        c.untriaged += n(r.get(3)?);
        c.issues_by_day.insert(r.get(0)?, total);
    }
    let mut q = conn.prepare_cached(
        "SELECT substr(p.created_at, 1, 10), COUNT(*), SUM(p.created_at >= ?1), SUM(a.pr_number IS NULL),
                SUM(p.mergeable IS 0)
         FROM pull_requests p LEFT JOIN pr_analyses a ON a.pr_number = p.number
         WHERE p.state = 'open' GROUP BY 1",
    )?;
    let mut rows = q.query(params![new_since])?;
    while let Some(r) = rows.next()? {
        let total = n(r.get(1)?);
        c.open_prs += total;
        c.prs_new += n(r.get(2)?);
        c.unanalyzed += n(r.get(3)?);
        c.conflicts += n(r.get(4)?);
        c.prs_by_day.insert(r.get(0)?, total);
    }
    Ok(c)
}

#[cfg(test)]
pub(crate) fn db_with_untriaged(n: u64) -> crate::db::Database {
    let db = crate::db::Database::open_memory().unwrap();
    for number in 1..=n {
        db.upsert_issue(&crate::db::issues::Issue {
            number,
            title: "t".into(),
            body: None,
            state: "open".into(),
            labels: vec![],
            author: None,
            created_at: "2026-12-01T00:00:00Z".into(),
            updated_at: "2026-12-01T00:00:00Z".into(),
            reactions_plus1: 0,
            reactions_total: 0,
        })
        .unwrap();
    }
    db
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;

    /// The SQL counters and the row-based fallback must agree.
    #[test]
    fn sql_counts_match_rows() {
        let db = Database::open_memory().unwrap();
        db.with_conn(|c| {
            for n in 1..=60i64 {
                let state = if n % 5 == 0 { "closed" } else { "open" };
                let created = format!("2026-12-{:02}T10:00:00Z", 1 + n % 20);
                c.execute(
                    "INSERT INTO issues (number,title,state,created_at,updated_at) VALUES (?1,'t',?2,?3,?3)",
                    params![n, state, created],
                )?;
                c.execute(
                    "INSERT INTO pull_requests (number,title,state,mergeable,created_at,updated_at) VALUES (?1,'t',?2,?3,?4,?4)",
                    params![1000 + n, state, [None, Some(0), Some(1)][(n % 3) as usize], created],
                )?;
                if n % 4 == 0 {
                    c.execute("INSERT INTO triage_results (issue_number,category,confidence,acted_at) VALUES (?1,'bug',0.9,?2)", params![n, created])?;
                    c.execute("INSERT INTO pr_analyses (pr_number,summary,risk_level,pr_type,analyzed_at) VALUES (?1,'s','low','bug',?2)", params![1000 + n, created])?;
                }
            }
            Ok(())
        })
        .unwrap();
        let sql = db.status_counts(None).unwrap();
        assert_eq!(sql, from_rows(&db, None).unwrap());
        assert_eq!((sql.issues_new, sql.prs_new), (0, 0));
        let since = Some("2026-12-14T00:00:00Z");
        let sql = db.status_counts(since).unwrap();
        assert_eq!(sql, from_rows(&db, since).unwrap());
        assert_eq!(sql.open_issues, 48);
        assert_eq!(sql.untriaged, 36);
        assert!(sql.conflicts > 0 && sql.issues_new > 0);
    }
}
