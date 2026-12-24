//! DatabaseBackend trait — abstraction over SQLite and PostgreSQL backends.

use anyhow::Result;

use crate::ai::schemas::IssueClassification;
use crate::db::diagrams::PrDiagramRow;
use crate::db::events::WebhookEventRow;
use crate::db::history::{ChangeEvent, ChangeEventFilter};
use crate::db::injection::InjectionFlagRow;
use crate::db::issues::Issue;
use crate::db::pulls::{PrAnalysisRow, PullRequest};
use crate::db::reviews::PrReviewRow;
use crate::db::runs::{
    NewPipelineRun, PipelineRunFilter, PipelineRunFinish, PipelineRunRow, PipelineStepRunRow,
};
use crate::db::search::SearchHit;
use crate::db::sync::SyncEntry;
use crate::db::triage::TriageResultRow;
use crate::db::usage::UsageCounts;

/// Unified interface for both SQLite and PostgreSQL database backends.
///
/// All methods mirror the existing `Database` (SQLite) implementation.
/// Implementations must be Send + Sync for use across async contexts.
pub trait DatabaseBackend: Send + Sync {
    // ── Issues ──────────────────────────────────────────────────

    fn upsert_issue(&self, issue: &Issue) -> Result<()>;
    fn batch_upsert_issues(&self, issues: &[Issue]) -> Result<()>;
    fn get_issue(&self, number: u64) -> Result<Option<Issue>>;
    fn get_open_issues(&self) -> Result<Vec<Issue>>;
    /// The first 20 only: to count them, use [`Self::status_counts`].
    fn get_untriaged_issues(&self) -> Result<Vec<Issue>>;
    /// Counters of the open backlog. The default reads every open row: a
    /// backend should count in its own SQL.
    fn status_counts(&self, new_since: Option<&str>) -> Result<super::status::StatusCounts> {
        super::status::from_rows(self, new_since)
    }
    fn get_issues_needing_triage(
        &self,
        limit: usize,
        relabel_labels: &[String],
        no_labels_min_age_hours: u32,
    ) -> Result<Vec<Issue>>;
    fn merge_issue_labels(&self, number: u64, add: &[String], remove: &[String]) -> Result<()>;

    // ── Pull Requests ───────────────────────────────────────────

    fn upsert_pull(&self, pr: &PullRequest) -> Result<()>;
    fn batch_upsert_pulls(&self, pulls: &[PullRequest]) -> Result<()>;
    fn get_pull(&self, number: u64) -> Result<Option<PullRequest>>;
    fn get_open_pulls(&self) -> Result<Vec<PullRequest>>;
    fn get_unanalyzed_pulls(&self) -> Result<Vec<PullRequest>>;
    fn get_pr_analysis(&self, pr_number: u64) -> Result<Option<PrAnalysisRow>>;
    /// Batch loader: every PR analysis keyed by PR number, in one query.
    /// Used by the web handlers to avoid an N+1 `get_pr_analysis` per open
    /// PR. Default impl returns an empty map; SQLite overrides it.
    fn get_all_pr_analyses(&self) -> Result<std::collections::HashMap<u64, PrAnalysisRow>> {
        Ok(std::collections::HashMap::new())
    }
    /// Recently-closed pull requests (highest `updated_at` first), capped
    /// at `limit`. Backs the changelog view in TUI and the /api/v1/changelog
    /// endpoint.
    fn get_closed_pulls(&self, limit: usize) -> Result<Vec<PullRequest>>;
    /// Latest merged pull requests with their merge date. `None`: this
    /// backend does not store merge dates, so none are fetched for it.
    fn get_merged_pulls(&self, _limit: usize) -> Result<Option<Vec<(PullRequest, String)>>> {
        Ok(None)
    }
    /// Store merge dates, by PR number.
    fn set_merged_dates(&self, _merged: &[(u64, String)]) -> Result<()> {
        Ok(())
    }

    // ── Triage ──────────────────────────────────────────────────

    fn upsert_triage_result(&self, result: &IssueClassification, issue_number: u64) -> Result<()>;
    /// Same as `upsert_triage_result` but also persists the content hash so
    /// the next batch can detect whether the issue changed and skip re-spending
    /// AI credits.
    fn upsert_triage_result_with_hash(
        &self,
        result: &IssueClassification,
        issue_number: u64,
        content_hash: Option<&str>,
    ) -> Result<()>;
    fn get_triage_result(&self, issue_number: u64) -> Result<Option<TriageResultRow>>;
    /// Batch loader: every triage result keyed by issue number. Used by the
    /// web handlers to avoid an N+1 `get_triage_result` per open issue.
    /// Default impl falls back to an empty map; the SQLite backend overrides
    /// it with a single query.
    fn get_all_triage_results(&self) -> Result<std::collections::HashMap<u64, TriageResultRow>> {
        Ok(std::collections::HashMap::new())
    }
    /// Batch loader: count of wshm-applied labels per issue, in one query.
    /// Default impl returns an empty map; SQLite overrides it.
    fn get_applied_label_counts(&self) -> Result<std::collections::HashMap<u64, usize>> {
        Ok(std::collections::HashMap::new())
    }
    /// Insert `triage_results` stubs for open issues that already carry
    /// wshm-managed labels on the forge but have no local row. Lets a
    /// fresh install / migration / wiped state.db avoid re-spending LLM
    /// credits on issues that are clearly already triaged. See
    /// [`Database::seed_triage_stubs_from_labels`] for details. Default
    /// impl returns 0 so a backend without label-aware seeding still
    /// compiles — the SQLite impl overrides it.
    fn seed_triage_stubs_from_labels(
        &self,
        managed_label_prefixes: &[String],
        grace_hours: u32,
    ) -> Result<u64> {
        let _ = (managed_label_prefixes, grace_hours);
        Ok(0)
    }
    fn get_stale_triage_results(&self, max_age_hours: u32) -> Result<Vec<TriageResultRow>>;
    fn get_wshm_applied_labels(&self, issue_number: u64) -> Result<Vec<String>>;
    fn recent_activity(&self, limit: usize) -> Result<Vec<TriageResultRow>>;
    fn is_triaged(&self, issue_number: u64) -> Result<bool>;

    // ── PR analysis ─────────────────────────────────────────────

    /// Open PRs that need (re)analysis: never analyzed OR content_hash changed.
    fn get_pulls_needing_analysis(&self) -> Result<Vec<PullRequest>>;
    /// Upsert one row into `pr_analyses`. Replaces the previous inline
    /// `with_conn(|conn| INSERT ... ON CONFLICT ...)` so callers can run
    /// against any backend that implements this trait.
    fn upsert_pr_analysis(&self, row: &PrAnalysisRow) -> Result<()>;

    // ── PR inline review ────────────────────────────────────────
    //
    // Distinct from PR analysis above: `pr_reviews` stores the actual
    // line-anchored inline-comment findings from `pipelines::review`
    // (a real code review), not the coarse risk/type/summary classification
    // `pr_analyses` holds. Written whenever a review is computed, regardless
    // of whether it was also posted to GitHub — `posted_to_github` records
    // that separately so the web UI can show "reviewed, not posted".

    fn get_pr_review(&self, pr_number: u64) -> Result<Option<PrReviewRow>>;
    /// Batch loader mirroring `get_all_pr_analyses`.
    fn get_all_pr_reviews(&self) -> Result<std::collections::HashMap<u64, PrReviewRow>>;
    fn upsert_pr_review(&self, row: &PrReviewRow) -> Result<()>;

    /// Apply freshly-synced GitHub review decisions (PR number → decision)
    /// to open PRs; PRs absent from the map get their decision cleared.
    /// Backs the "To Validate" review-radar view. Default impl is a no-op
    /// returning 0 so backends without the columns keep compiling — the
    /// SQLite impl overrides it.
    fn set_review_decisions(
        &self,
        decisions: &std::collections::HashMap<u64, Option<String>>,
    ) -> Result<u64> {
        let _ = decisions;
        Ok(0)
    }

    /// Apply 👍 (+1) reaction counts to open PRs (number → count). Sizes the
    /// PR node in the label graph. Default no-op returning 0 so backends
    /// without the column keep compiling — real backends override it.
    fn set_pull_reactions(&self, reactions: &std::collections::HashMap<u64, u32>) -> Result<u64> {
        let _ = reactions;
        Ok(0)
    }

    /// Apply freshly-synced CI statuses (PR number → state) to open PRs;
    /// PRs absent from the map get their status cleared. Backs the CI
    /// column on the PRs and Merge Queue views. Default no-op returning 0
    /// so backends without the column keep compiling — real backends
    /// override it.
    fn set_ci_statuses(
        &self,
        statuses: &std::collections::HashMap<u64, Option<String>>,
    ) -> Result<u64> {
        let _ = statuses;
        Ok(0)
    }

    /// Write the mergeable state of open PRs, and nothing else of their row:
    /// a webhook may have changed the rest. Returns the number of PRs whose
    /// state changed. The default writes nothing.
    fn set_mergeable(&self, mergeable: &std::collections::HashMap<u64, bool>) -> Result<u64> {
        let _ = mergeable;
        Ok(0)
    }

    /// Read a runtime K/V setting (DB-backed so it survives on stateless pods
    /// and is shared across replicas). Default: unset. Real backends override.
    fn get_app_setting(&self, key: &str) -> Result<Option<String>> {
        let _ = key;
        Ok(None)
    }

    /// Upsert a runtime K/V setting. Default no-op; real backends override.
    fn set_app_setting(&self, key: &str, value: &str) -> Result<()> {
        let _ = (key, value);
        Ok(())
    }

    // ── PR diagrams (see `db::diagrams`) ────────────────────────
    //
    // Default impls keep backends without the table compiling: no cache,
    // nothing to clean up. SQLite and Postgres (Pro) override them.

    fn get_pr_diagram(&self, pr_number: u64) -> Result<Option<PrDiagramRow>> {
        let _ = pr_number;
        Ok(None)
    }

    /// Every cached diagram of the repo (cleanup sweeps, dashboard stats).
    fn list_pr_diagrams(&self) -> Result<Vec<PrDiagramRow>> {
        Ok(Vec::new())
    }

    fn upsert_pr_diagram(&self, row: &PrDiagramRow) -> Result<()> {
        let _ = row;
        Ok(())
    }

    fn delete_pr_diagram(&self, pr_number: u64) -> Result<()> {
        let _ = pr_number;
        Ok(())
    }

    // ── Pipeline runs (see `db::runs`) ──────────────────────────
    //
    // Default impls keep backends without the tables compiling: nothing is
    // recorded (`start_pipeline_run` returns `None`, so no step is written
    // either). SQLite and Postgres (Pro) override them.

    /// Record the start of a run (status `running`). Returns its id.
    fn start_pipeline_run(&self, run: &NewPipelineRun) -> Result<Option<i64>> {
        let _ = run;
        Ok(None)
    }

    /// Record one finished step of a run.
    fn record_pipeline_step(&self, step: &PipelineStepRunRow) -> Result<()> {
        let _ = step;
        Ok(())
    }

    /// Record the end of a run.
    fn finish_pipeline_run(&self, finish: &PipelineRunFinish) -> Result<()> {
        let _ = finish;
        Ok(())
    }

    /// Add AI calls made after the step returned (background diagram
    /// jobs) to a step and its run.
    fn add_pipeline_ai_calls(&self, run_id: i64, seq: u32, n: u32) -> Result<()> {
        let _ = (run_id, seq, n);
        Ok(())
    }

    /// Runs (newest first, with their steps), at most `limit` (capped at
    /// [`crate::db::runs::MAX_LIST`]).
    fn list_pipeline_runs(
        &self,
        filter: &PipelineRunFilter,
        limit: usize,
    ) -> Result<Vec<PipelineRunRow>> {
        let _ = (filter, limit);
        Ok(Vec::new())
    }

    /// Retention: drop runs older than `retention_days` and beyond the
    /// `max_per_item` newest per issue/PR (0 disables either bound).
    fn cleanup_pipeline_runs(&self, retention_days: u32, max_per_item: u32) -> Result<u64> {
        let _ = (retention_days, max_per_item);
        Ok(0)
    }

    // ── Injection flags (see `db::injection`, #235) ─────────────
    //
    // Defaults keep backends without the table compiling (nothing stored,
    // nothing flagged). SQLite and Postgres (Pro) override them.

    fn upsert_injection_flag(&self, row: &InjectionFlagRow) -> Result<()> {
        let _ = row;
        Ok(())
    }

    fn delete_injection_flag(&self, kind: &str, number: u64, pipeline: &str) -> Result<()> {
        let _ = (kind, number, pipeline);
        Ok(())
    }

    fn get_injection_flags(&self, kind: &str, number: u64) -> Result<Vec<InjectionFlagRow>> {
        let _ = (kind, number);
        Ok(Vec::new())
    }

    fn list_injection_flags(&self) -> Result<Vec<InjectionFlagRow>> {
        Ok(Vec::new())
    }

    /// Insert `value` only if `key` has never been written. Returns `true`
    /// when this call created the row. Real backends implement it as a
    /// single atomic `INSERT … ON CONFLICT DO NOTHING` so several pods
    /// seeding at once can't clobber each other; this default is a
    /// non-atomic read-then-write fallback.
    fn set_app_setting_if_absent(&self, key: &str, value: &str) -> Result<bool> {
        if self.get_app_setting(key)?.is_some() {
            return Ok(false);
        }
        self.set_app_setting(key, value)?;
        Ok(true)
    }

    /// Replace `key`'s value with `new` only if it still equals `expected`
    /// (compare-and-swap). Returns `true` when the swap happened, `false`
    /// when someone else changed (or removed) the value in between — the
    /// caller re-reads and retries. Real backends do this in one
    /// conditional `UPDATE`; this default is a non-atomic fallback.
    fn compare_and_set_app_setting(&self, key: &str, expected: &str, new: &str) -> Result<bool> {
        if self.get_app_setting(key)?.as_deref() != Some(expected) {
            return Ok(false);
        }
        self.set_app_setting(key, new)?;
        Ok(true)
    }

    // ── Issue reproduction (#229) ───────────────────────────────
    //
    // Defaults fail closed: a backend that does not store runs cannot
    // enforce `max_runs_per_day` or dedupe, so reproduction must not run.

    /// Append one reproduction attempt. Returns the new row id.
    fn insert_repro_run(&self, run: &super::repro::ReproRunRow) -> Result<i64> {
        let _ = run;
        anyhow::bail!("repro_runs is not supported by this database backend")
    }

    /// Atomically check the daily limits (`max_repo` for this repo,
    /// `max_global` across repos where the backend can see them) over rows
    /// created at or after `since`, and insert `run` to reserve the slot.
    fn reserve_repro_run(
        &self,
        run: &super::repro::ReproRunRow,
        max_repo: u32,
        max_global: u32,
        since: &str,
    ) -> Result<super::repro::Reservation> {
        let _ = (run, max_repo, max_global, since);
        anyhow::bail!("repro_runs is not supported by this database backend")
    }

    /// Store the final state of a reserved run (matched by `run.id`).
    fn update_repro_run(&self, run: &super::repro::ReproRunRow) -> Result<()> {
        let _ = run;
        anyhow::bail!("repro_runs is not supported by this database backend")
    }

    /// Latest reproduction attempt for an issue.
    fn latest_repro_run(&self, issue_number: u64) -> Result<Option<super::repro::ReproRunRow>> {
        let _ = issue_number;
        anyhow::bail!("repro_runs is not supported by this database backend")
    }

    /// Attempts created at or after `since` (RFC 3339 UTC, second precision).
    fn count_repro_runs_since(&self, since: &str) -> Result<u64> {
        let _ = since;
        anyhow::bail!("repro_runs is not supported by this database backend")
    }

    // ── Admin / maintenance ─────────────────────────────────────

    /// Wipe every triage result and PR analysis. Used by the `revert` flow
    /// to undo all wshm-applied state before re-syncing from the forge.
    fn clear_triage_and_analyses(&self) -> Result<()>;

    // ── Sync Log ────────────────────────────────────────────────

    fn get_sync_entry(&self, table_name: &str) -> Result<Option<SyncEntry>>;
    fn update_sync_entry(
        &self,
        table_name: &str,
        last_synced_at: &str,
        etag: Option<&str>,
    ) -> Result<()>;

    // ── Webhook Events ──────────────────────────────────────────

    fn insert_webhook_event(
        &self,
        event_type: &str,
        action: &str,
        number: Option<u64>,
        payload: &str,
    ) -> Result<i64>;
    fn update_event_status(&self, id: i64, status: &str, error: Option<&str>) -> Result<()>;
    fn pending_event_count(&self) -> Result<u64>;
    fn cleanup_old_events(&self, days: u32) -> Result<u64>;

    // ── Change history (see `db::history`) ──────────────────────
    //
    // Defaults are no-ops so a backend that has not wired the table yet
    // keeps compiling; the SQLite backend and Pro's Postgres backend
    // implement all three.

    fn append_change_events(&self, events: &[ChangeEvent]) -> Result<()> {
        let _ = events;
        Ok(())
    }
    /// Newest first; returns `(page, total_matching)`.
    fn list_change_events(
        &self,
        filter: &ChangeEventFilter,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<ChangeEvent>, u64)> {
        let _ = (filter, limit, offset);
        Ok((Vec::new(), 0))
    }
    fn cleanup_old_change_events(&self, days: u32) -> Result<u64> {
        let _ = days;
        Ok(0)
    }
    fn get_pending_events(&self) -> Result<Vec<WebhookEventRow>>;
    /// At startup: the events still pending from the previous run, oldest
    /// first. Those received before `since` are marked failed instead. The
    /// default returns none: on a database shared by several daemons,
    /// another one may be processing them.
    fn take_pending_events(&self, since: &str) -> Result<Vec<WebhookEventRow>> {
        let _ = since;
        Ok(Vec::new())
    }

    // ── Search ──────────────────────────────────────────────────

    /// Full-text search across issues, pull requests, triage results and
    /// comments for this repo. The free-form `query` is sanitised inside
    /// each backend implementation (FTS5 prefix-AND on SQLite, websearch
    /// tsquery on Postgres) so callers pass user input as-is.
    ///
    /// Returns at most `limit` hits ordered best first. `limit` is clamped
    /// to [1, 500] inside each implementation to bound per-repo cost — the
    /// handler paginates the merged result set across repos.
    fn search_fts(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>>;

    /// Same index as [`Self::search_fts`] but ANY of `terms` may match
    /// (OR semantics) — the recall-oriented variant used by
    /// `ai::related` to find history for a prompt, where a long title
    /// AND-ed together would match nothing. Default falls back to the
    /// AND search on the joined terms.
    fn search_related(&self, terms: &[String], limit: usize) -> Result<Vec<SearchHit>> {
        self.search_fts(&terms.join(" "), limit)
    }

    // ── LLM accounting ──────────────────────────────────────────

    /// Record one successful LLM invocation so the usage dashboard
    /// can show real call counts (vs cache-hit "triages" that touch no
    /// LLM). `kind` is a short label like `"triage"` or `"pr_analysis"`;
    /// `model` is the model identifier if known.
    ///
    /// The SQLite and Postgres backends insert into `llm_invocations`;
    /// the default impl is a no-op for other backends.
    fn record_llm_invocation(&self, kind: &str, model: Option<&str>) -> Result<()> {
        let _ = (kind, model);
        Ok(())
    }

    /// Roll-up of LLM invocation counts over the last 24h / 7d / 30d
    /// (plus all-time total and a per-kind breakdown) for this repo's
    /// backend. Default impl returns zeroes.
    fn usage_counts(&self) -> Result<UsageCounts> {
        Ok(UsageCounts::default())
    }

    // ── Escape hatch ────────────────────────────────────────────

    /// Downcast to the concrete SQLite `Database` if this backend is SQLite.
    /// Returns `None` for non-SQLite backends (e.g. Postgres).
    ///
    /// Use sparingly — every call site here is a feature that is silently
    /// unavailable on non-SQLite backends. Prefer adding the operation to
    /// this trait so all backends implement it. Today this hatch backs:
    /// the FTS search endpoint and a handful of ad-hoc Pro-only SQL queries
    /// that have not been ported to the trait yet.
    fn as_sqlite_db(&self) -> Option<&super::Database> {
        None
    }
}

/// Implement DatabaseBackend for the existing SQLite Database.
impl DatabaseBackend for super::Database {
    fn upsert_issue(&self, issue: &Issue) -> Result<()> {
        self.upsert_issue(issue)
    }

    fn batch_upsert_issues(&self, issues: &[Issue]) -> Result<()> {
        self.batch_upsert_issues(issues)
    }

    fn get_issue(&self, number: u64) -> Result<Option<Issue>> {
        self.get_issue(number)
    }

    fn get_open_issues(&self) -> Result<Vec<Issue>> {
        self.get_open_issues()
    }

    fn get_untriaged_issues(&self) -> Result<Vec<Issue>> {
        self.get_untriaged_issues()
    }

    fn status_counts(&self, new_since: Option<&str>) -> Result<super::status::StatusCounts> {
        self.with_read(|conn| super::status::count(conn, new_since))
    }

    fn get_issues_needing_triage(
        &self,
        limit: usize,
        relabel_labels: &[String],
        no_labels_min_age_hours: u32,
    ) -> Result<Vec<Issue>> {
        self.get_issues_needing_triage(limit, relabel_labels, no_labels_min_age_hours)
    }

    fn merge_issue_labels(&self, number: u64, add: &[String], remove: &[String]) -> Result<()> {
        self.merge_issue_labels(number, add, remove)
    }

    fn upsert_pull(&self, pr: &PullRequest) -> Result<()> {
        self.upsert_pull(pr)
    }

    fn batch_upsert_pulls(&self, pulls: &[PullRequest]) -> Result<()> {
        self.batch_upsert_pulls(pulls)
    }

    fn get_pull(&self, number: u64) -> Result<Option<PullRequest>> {
        self.get_pull(number)
    }

    fn get_open_pulls(&self) -> Result<Vec<PullRequest>> {
        self.get_open_pulls()
    }

    fn get_unanalyzed_pulls(&self) -> Result<Vec<PullRequest>> {
        self.get_unanalyzed_pulls()
    }

    fn get_pr_analysis(&self, pr_number: u64) -> Result<Option<PrAnalysisRow>> {
        self.get_pr_analysis(pr_number)
    }

    fn get_all_pr_analyses(&self) -> Result<std::collections::HashMap<u64, PrAnalysisRow>> {
        self.get_all_pr_analyses()
    }

    fn get_pr_review(&self, pr_number: u64) -> Result<Option<PrReviewRow>> {
        self.get_pr_review(pr_number)
    }

    fn get_all_pr_reviews(&self) -> Result<std::collections::HashMap<u64, PrReviewRow>> {
        self.get_all_pr_reviews()
    }

    fn upsert_pr_review(&self, row: &PrReviewRow) -> Result<()> {
        self.upsert_pr_review(row)
    }

    fn get_closed_pulls(&self, limit: usize) -> Result<Vec<PullRequest>> {
        self.get_closed_pulls(limit)
    }

    fn get_merged_pulls(&self, limit: usize) -> Result<Option<Vec<(PullRequest, String)>>> {
        self.get_merged_pulls(limit).map(Some)
    }

    fn set_merged_dates(&self, merged: &[(u64, String)]) -> Result<()> {
        self.set_merged_dates(merged)
    }

    fn upsert_triage_result(&self, result: &IssueClassification, issue_number: u64) -> Result<()> {
        self.upsert_triage_result(result, issue_number)
    }

    fn upsert_triage_result_with_hash(
        &self,
        result: &IssueClassification,
        issue_number: u64,
        content_hash: Option<&str>,
    ) -> Result<()> {
        self.upsert_triage_result_with_hash(result, issue_number, content_hash)
    }

    fn get_triage_result(&self, issue_number: u64) -> Result<Option<TriageResultRow>> {
        self.get_triage_result(issue_number)
    }

    fn get_all_triage_results(&self) -> Result<std::collections::HashMap<u64, TriageResultRow>> {
        self.get_all_triage_results()
    }

    fn get_applied_label_counts(&self) -> Result<std::collections::HashMap<u64, usize>> {
        self.get_applied_label_counts()
    }

    fn seed_triage_stubs_from_labels(
        &self,
        managed_label_prefixes: &[String],
        grace_hours: u32,
    ) -> Result<u64> {
        self.seed_triage_stubs_from_labels(managed_label_prefixes, grace_hours)
    }

    fn get_stale_triage_results(&self, max_age_hours: u32) -> Result<Vec<TriageResultRow>> {
        self.get_stale_triage_results(max_age_hours)
    }

    fn get_wshm_applied_labels(&self, issue_number: u64) -> Result<Vec<String>> {
        self.get_wshm_applied_labels(issue_number)
    }

    fn recent_activity(&self, limit: usize) -> Result<Vec<TriageResultRow>> {
        self.recent_activity(limit)
    }

    fn is_triaged(&self, issue_number: u64) -> Result<bool> {
        self.is_triaged(issue_number)
    }

    fn get_sync_entry(&self, table_name: &str) -> Result<Option<SyncEntry>> {
        self.get_sync_entry(table_name)
    }

    fn update_sync_entry(
        &self,
        table_name: &str,
        last_synced_at: &str,
        etag: Option<&str>,
    ) -> Result<()> {
        self.update_sync_entry(table_name, last_synced_at, etag)
    }

    fn insert_webhook_event(
        &self,
        event_type: &str,
        action: &str,
        number: Option<u64>,
        payload: &str,
    ) -> Result<i64> {
        self.insert_webhook_event(event_type, action, number, payload)
    }

    fn update_event_status(&self, id: i64, status: &str, error: Option<&str>) -> Result<()> {
        self.update_event_status(id, status, error)
    }

    fn pending_event_count(&self) -> Result<u64> {
        self.pending_event_count()
    }

    fn cleanup_old_events(&self, days: u32) -> Result<u64> {
        self.cleanup_old_events(days)
    }

    fn append_change_events(&self, events: &[ChangeEvent]) -> Result<()> {
        self.with_conn(|conn| crate::db::history::append_change_events(conn, events))
    }

    fn list_change_events(
        &self,
        filter: &ChangeEventFilter,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<ChangeEvent>, u64)> {
        self.with_read(|conn| crate::db::history::list_change_events(conn, filter, limit, offset))
    }

    fn cleanup_old_change_events(&self, days: u32) -> Result<u64> {
        self.with_conn(|conn| crate::db::history::cleanup_old_change_events(conn, days))
    }

    fn get_pending_events(&self) -> Result<Vec<WebhookEventRow>> {
        self.get_pending_events()
    }

    fn take_pending_events(&self, since: &str) -> Result<Vec<WebhookEventRow>> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE webhook_events SET status = 'failed',
                        error = 'not processed before the daemon stopped'
                 WHERE status = 'pending' AND received_at < ?1",
                [since],
            )?;
            Ok(())
        })?;
        self.get_pending_events()
    }

    fn record_llm_invocation(&self, kind: &str, model: Option<&str>) -> Result<()> {
        self.with_conn(|conn| super::usage::record(conn, kind, model))
    }

    fn usage_counts(&self) -> Result<UsageCounts> {
        self.with_read(super::usage::counts)
    }

    fn search_fts(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        self.search_text(query, limit)
    }

    fn search_related(&self, terms: &[String], limit: usize) -> Result<Vec<SearchHit>> {
        // Each term is sanitised on its own (operators stripped, prefix
        // match) and the pieces are OR-ed into one MATCH expression.
        let parts: Vec<String> = terms
            .iter()
            .filter_map(|t| super::search::sanitize_query(t))
            .collect();
        if parts.is_empty() {
            return Ok(Vec::new());
        }
        self.search_fts(&parts.join(" OR "), limit)
    }

    fn get_pulls_needing_analysis(&self) -> Result<Vec<PullRequest>> {
        self.get_pulls_needing_analysis()
    }

    fn upsert_pr_analysis(&self, row: &PrAnalysisRow) -> Result<()> {
        self.upsert_pr_analysis(row)
    }

    fn set_review_decisions(
        &self,
        decisions: &std::collections::HashMap<u64, Option<String>>,
    ) -> Result<u64> {
        self.set_review_decisions(decisions)
    }

    fn set_pull_reactions(&self, reactions: &std::collections::HashMap<u64, u32>) -> Result<u64> {
        self.set_pull_reactions(reactions)
    }

    fn set_ci_statuses(
        &self,
        statuses: &std::collections::HashMap<u64, Option<String>>,
    ) -> Result<u64> {
        self.set_ci_statuses(statuses)
    }

    fn set_mergeable(&self, mergeable: &std::collections::HashMap<u64, bool>) -> Result<u64> {
        self.set_mergeable(mergeable)
    }

    fn get_app_setting(&self, key: &str) -> Result<Option<String>> {
        self.get_app_setting(key)
    }

    fn set_app_setting(&self, key: &str, value: &str) -> Result<()> {
        self.set_app_setting(key, value)
    }

    fn set_app_setting_if_absent(&self, key: &str, value: &str) -> Result<bool> {
        self.set_app_setting_if_absent(key, value)
    }

    fn compare_and_set_app_setting(&self, key: &str, expected: &str, new: &str) -> Result<bool> {
        self.compare_and_set_app_setting(key, expected, new)
    }

    fn clear_triage_and_analyses(&self) -> Result<()> {
        self.clear_triage_and_analyses()
    }

    fn insert_repro_run(&self, run: &super::repro::ReproRunRow) -> Result<i64> {
        super::Database::insert_repro_run(self, run)
    }

    fn latest_repro_run(&self, issue_number: u64) -> Result<Option<super::repro::ReproRunRow>> {
        super::Database::latest_repro_run(self, issue_number)
    }

    fn reserve_repro_run(
        &self,
        run: &super::repro::ReproRunRow,
        max_repo: u32,
        max_global: u32,
        since: &str,
    ) -> Result<super::repro::Reservation> {
        super::Database::reserve_repro_run(self, run, max_repo, max_global, since)
    }

    fn update_repro_run(&self, run: &super::repro::ReproRunRow) -> Result<()> {
        super::Database::update_repro_run(self, run)
    }

    fn count_repro_runs_since(&self, since: &str) -> Result<u64> {
        super::Database::count_repro_runs_since(self, since)
    }

    fn get_pr_diagram(&self, pr_number: u64) -> Result<Option<PrDiagramRow>> {
        self.get_pr_diagram(pr_number)
    }

    fn list_pr_diagrams(&self) -> Result<Vec<PrDiagramRow>> {
        self.list_pr_diagrams()
    }

    fn upsert_pr_diagram(&self, row: &PrDiagramRow) -> Result<()> {
        self.upsert_pr_diagram(row)
    }

    fn delete_pr_diagram(&self, pr_number: u64) -> Result<()> {
        self.delete_pr_diagram(pr_number)
    }

    fn start_pipeline_run(&self, run: &NewPipelineRun) -> Result<Option<i64>> {
        self.with_conn(|conn| crate::db::runs::start_pipeline_run(conn, run).map(Some))
    }

    fn record_pipeline_step(&self, step: &PipelineStepRunRow) -> Result<()> {
        self.with_conn(|conn| crate::db::runs::record_pipeline_step(conn, step))
    }

    fn finish_pipeline_run(&self, finish: &PipelineRunFinish) -> Result<()> {
        self.with_conn(|conn| crate::db::runs::finish_pipeline_run(conn, finish))
    }

    fn add_pipeline_ai_calls(&self, run_id: i64, seq: u32, n: u32) -> Result<()> {
        self.with_conn(|conn| crate::db::runs::add_pipeline_ai_calls(conn, run_id, seq, n))
    }

    fn list_pipeline_runs(
        &self,
        filter: &PipelineRunFilter,
        limit: usize,
    ) -> Result<Vec<PipelineRunRow>> {
        self.with_read(|conn| crate::db::runs::list_pipeline_runs(conn, filter, limit))
    }

    fn cleanup_pipeline_runs(&self, retention_days: u32, max_per_item: u32) -> Result<u64> {
        self.with_conn(|conn| {
            crate::db::runs::cleanup_pipeline_runs(conn, retention_days, max_per_item)
        })
    }

    fn upsert_injection_flag(&self, row: &InjectionFlagRow) -> Result<()> {
        self.upsert_injection_flag(row)
    }

    fn delete_injection_flag(&self, kind: &str, number: u64, pipeline: &str) -> Result<()> {
        self.delete_injection_flag(kind, number, pipeline)
    }

    fn get_injection_flags(&self, kind: &str, number: u64) -> Result<Vec<InjectionFlagRow>> {
        self.get_injection_flags(kind, number)
    }

    fn list_injection_flags(&self) -> Result<Vec<InjectionFlagRow>> {
        self.list_injection_flags()
    }

    fn as_sqlite_db(&self) -> Option<&super::Database> {
        Some(self)
    }
}
