use anyhow::Result;
use serde::Serialize;

use crate::config::Config;
use crate::db::backend::DatabaseBackend;

#[derive(Serialize)]
struct StatusOutput {
    open_issues: usize,
    untriaged: usize,
    open_prs: usize,
    unanalyzed: usize,
    conflicts: usize,
    last_sync: Option<String>,
}

/// Summary data for the `wshm summary` command.
#[derive(Debug, Serialize)]
pub struct Summary {
    pub repo: String,
    pub timestamp: String,
    pub open_issues: usize,
    pub untriaged_issues: usize,
    pub high_priority_issues: Vec<IssueBrief>,
    pub top_issues: Vec<IssueBrief>,
    pub open_prs: usize,
    pub unanalyzed_prs: usize,
    pub high_risk_prs: Vec<PrBrief>,
    pub top_prs: Vec<PrBrief>,
    pub conflicts: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct IssueBrief {
    pub number: u64,
    pub title: String,
    pub priority: Option<String>,
    pub category: Option<String>,
    pub labels: Vec<String>,
    pub age_days: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PrBrief {
    pub number: u64,
    pub title: String,
    pub risk_level: Option<String>,
    pub ci_status: Option<String>,
    pub has_conflicts: bool,
    pub age_days: i64,
}

impl IssueBrief {
    /// High or critical priority, as decided by the triage.
    pub fn is_urgent(&self) -> bool {
        self.urgency().0 <= 1
    }

    /// Sort key, most urgent first: priority, then age.
    pub fn urgency(&self) -> (u8, std::cmp::Reverse<i64>) {
        let rank = match self.priority.as_deref() {
            Some("critical") => 0,
            Some("high") => 1,
            Some("medium") => 2,
            Some("low") => 3,
            _ => 4,
        };
        (rank, std::cmp::Reverse(self.age_days))
    }
}

impl PrBrief {
    /// Conflicts with its base, or high risk.
    pub fn is_urgent(&self) -> bool {
        self.has_conflicts || matches!(self.risk_level.as_deref(), Some("high" | "critical"))
    }

    /// Sort key, most urgent first: conflicts, then age.
    pub fn urgency(&self) -> (std::cmp::Reverse<bool>, std::cmp::Reverse<i64>) {
        (
            std::cmp::Reverse(self.has_conflicts),
            std::cmp::Reverse(self.age_days),
        )
    }
}

pub fn show(db: &dyn DatabaseBackend, json: bool) -> Result<()> {
    let counts = db.status_counts(None)?;

    let last_sync = db
        .get_sync_entry("issues")
        .ok()
        .flatten()
        .map(|e| e.last_synced_at);

    if json {
        let output = StatusOutput {
            open_issues: counts.open_issues,
            untriaged: counts.untriaged,
            open_prs: counts.open_prs,
            unanalyzed: counts.unanalyzed,
            conflicts: counts.conflicts,
            last_sync,
        };
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    println!("wshm — status");
    println!("─────────────────────────");
    println!(
        "Issues:  {} open ({} untriaged)",
        counts.open_issues, counts.untriaged
    );
    println!(
        "PRs:     {} open ({} unanalyzed)",
        counts.open_prs, counts.unanalyzed
    );

    if counts.conflicts > 0 {
        println!("Conflicts: {}", counts.conflicts);
    }

    if let Some(ref sync_time) = last_sync {
        println!("Last sync: {sync_time}");
    } else {
        println!("Last sync: never (run `wshm sync`)");
    }

    Ok(())
}

/// Every open issue and PR with its triage and analysis, most urgent first.
pub fn open_items(db: &dyn DatabaseBackend) -> Result<(Vec<IssueBrief>, Vec<PrBrief>)> {
    // Batch-load triage results and PR analyses once to avoid N+1 queries.
    let triage_map = db.get_all_triage_results().unwrap_or_default();
    let analyses_map = db.get_all_pr_analyses().unwrap_or_default();
    let now = chrono::Utc::now();
    let age_days = |created_at: &str| {
        chrono::DateTime::parse_from_rfc3339(created_at)
            .map(|dt| (now - dt.with_timezone(&chrono::Utc)).num_days())
            .unwrap_or(0)
    };

    let mut issues: Vec<IssueBrief> = db
        .get_open_issues()?
        .into_iter()
        .map(|issue| {
            let triage = triage_map.get(&issue.number);
            IssueBrief {
                number: issue.number,
                title: crate::pipelines::truncate(&issue.title, 80),
                priority: triage.and_then(|t| t.priority.clone()),
                category: triage.map(|t| t.category.clone()),
                age_days: age_days(&issue.created_at),
                labels: issue.labels,
            }
        })
        .collect();
    issues.sort_by_key(IssueBrief::urgency);

    let mut prs: Vec<PrBrief> = db
        .get_open_pulls()?
        .into_iter()
        .map(|pr| PrBrief {
            number: pr.number,
            title: crate::pipelines::truncate(&pr.title, 80),
            risk_level: analyses_map.get(&pr.number).map(|a| a.risk_level.clone()),
            has_conflicts: pr.mergeable == Some(false),
            age_days: age_days(&pr.created_at),
            ci_status: pr.ci_status,
        })
        .collect();
    prs.sort_by_key(PrBrief::urgency);

    Ok((issues, prs))
}

/// Build a summary from the local database cache.
pub fn build_summary(config: &Config, db: &dyn DatabaseBackend) -> Result<Summary> {
    let (mut top_issues, mut top_prs) = open_items(db)?;
    let counts = db.status_counts(None)?;
    let (open_issues, open_prs) = (top_issues.len(), top_prs.len());

    let mut high_priority_issues: Vec<_> = top_issues
        .iter()
        .filter(|i| i.is_urgent())
        .cloned()
        .collect();
    // Oldest first = most urgent at the top
    high_priority_issues.sort_by_key(|b| std::cmp::Reverse(b.age_days));
    let high_risk_prs = top_prs.iter().filter(|p| p.is_urgent()).cloned().collect();
    top_issues.truncate(10);
    top_prs.truncate(10);

    Ok(Summary {
        repo: config.repo_slug(),
        timestamp: chrono::Utc::now().to_rfc3339(),
        open_issues,
        untriaged_issues: counts.untriaged,
        high_priority_issues,
        top_issues,
        open_prs,
        unanalyzed_prs: counts.unanalyzed,
        high_risk_prs,
        top_prs,
        conflicts: counts.conflicts,
    })
}

/// Format summary output for terminal display.
fn format_terminal(summary: &Summary) -> String {
    let mut output = String::new();

    // Header
    output.push_str(&format!("wshm — {}\n\n", summary.repo));

    // Stats
    output.push_str(&format!(
        "Issues: {} open ({} untriaged)\n",
        summary.open_issues, summary.untriaged_issues
    ));
    output.push_str(&format!(
        "Pull Requests: {} open ({} unanalyzed)\n",
        summary.open_prs, summary.unanalyzed_prs
    ));
    if summary.conflicts > 0 {
        output.push_str(&format!("Conflicts: {}\n", summary.conflicts));
    }

    // Action Required
    if !summary.high_priority_issues.is_empty() {
        output.push_str("\nAction Required:\n");
        for i in summary.high_priority_issues.iter().take(10) {
            let prio = i.priority.as_deref().unwrap_or("?");
            let age = if i.age_days > 0 {
                format!(" ({}d)", i.age_days)
            } else {
                String::new()
            };
            output.push_str(&format!("  #{} {}{} — {}\n", i.number, prio, age, i.title));
        }
    }

    // Attention PRs
    if !summary.high_risk_prs.is_empty() {
        output.push_str("\nAttention PRs:\n");
        for p in summary.high_risk_prs.iter().take(10) {
            let mut tags = Vec::new();
            if let Some(ref risk) = p.risk_level {
                tags.push(format!("risk:{risk}"));
            }
            if p.has_conflicts {
                tags.push("CONFLICT".to_string());
            }
            output.push_str(&format!(
                "  #{} [{}] {}\n",
                p.number,
                tags.join(", "),
                p.title
            ));
        }
    }

    // Issues TODO
    if !summary.top_issues.is_empty() {
        output.push_str("\nIssues TODO:\n");
        for i in &summary.top_issues {
            let prio = i.priority.as_deref().unwrap_or("-");
            let cat = i.category.as_deref().unwrap_or("-");
            let age = if i.age_days > 0 {
                format!(" ({}d)", i.age_days)
            } else {
                String::new()
            };
            output.push_str(&format!(
                "  #{} {}/{}{} — {}\n",
                i.number, prio, cat, age, i.title
            ));
        }
    }

    // PRs TODO
    if !summary.top_prs.is_empty() {
        output.push_str("\nPRs TODO:\n");
        for p in &summary.top_prs {
            let risk = p.risk_level.as_deref().unwrap_or("-");
            let age = if p.age_days > 0 {
                format!(" ({}d)", p.age_days)
            } else {
                String::new()
            };
            let conflict = if p.has_conflicts { " CONFLICT" } else { "" };
            output.push_str(&format!(
                "  #{} {}{}{} — {}\n",
                p.number, risk, conflict, age, p.title
            ));
        }
    }

    output
}

/// Display a daily digest summary (same data format as notifications would send).
pub fn show_summary(config: &Config, db: &dyn DatabaseBackend, json: bool) -> Result<()> {
    let summary = build_summary(config, db)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        print!("{}", format_terminal(&summary));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untriaged_is_not_capped() {
        let db = crate::db::status::db_with_untriaged(25);
        let summary = build_summary(&Config::default(), &db).unwrap();
        assert_eq!(summary.untriaged_issues, 25);
    }
}
