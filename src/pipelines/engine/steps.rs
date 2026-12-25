//! Step catalog: the [`Step`] trait and the built-in steps.
//!
//! A step kind is registered under a name (`uses = "..."` in a template).
//! The built-in kinds wrap the existing pipelines unchanged; Pro registers
//! extra kinds through [`crate::pro_hooks::set_pipeline_steps`].

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use tracing::{info, warn};

use super::template::StepDef;
use super::{ItemKind, RunContext, RunSource};
use crate::github::sync as gh_sync;

/// What a step reports. A failure that should apply the step's
/// `on_failure` policy is an `Err`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StepOutput {
    /// `Some(reason)` when the step decided not to act (recorded as skipped).
    pub skipped: Option<String>,
    /// `Some(error)` for a failure the wrapped pipeline already handled by
    /// logging and going on (its historical behaviour): recorded as failed,
    /// but never aborts the run.
    pub failed: Option<String>,
    /// Short human summary of what the step did.
    pub summary: Option<String>,
    /// Number of findings (review comments, ...).
    pub findings: u32,
}

impl StepOutput {
    pub fn done(summary: impl Into<String>) -> Self {
        Self {
            summary: Some(summary.into()),
            ..Default::default()
        }
    }

    pub fn skipped(reason: impl Into<String>) -> Self {
        Self {
            skipped: Some(reason.into()),
            ..Default::default()
        }
    }

    pub fn soft_failed(error: impl Into<String>) -> Self {
        Self {
            failed: Some(error.into()),
            ..Default::default()
        }
    }

    pub fn with_findings(mut self, n: u32) -> Self {
        self.findings = n;
        self
    }
}

/// A pipeline step kind.
#[async_trait]
pub trait Step: Send + Sync {
    /// Name used in templates (`uses`).
    fn kind(&self) -> &'static str;
    /// Item kinds the step can run on. Steps of a template that do not
    /// support the run's item are left out of the run.
    fn items(&self) -> &'static [ItemKind];
    /// Validate the step's `with` parameters. The default accepts none.
    fn validate_params(
        &self,
        params: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), String> {
        if params.is_empty() {
            Ok(())
        } else {
            Err(format!("step kind '{}' takes no parameters", self.kind()))
        }
    }
    /// Whether the step has side effects outside wshm's cache (labels,
    /// comments, reviews, ...). A `timeout_secs` on such a step is warned
    /// about: the timeout drops the step mid-way. Default: true.
    fn mutating(&self) -> bool {
        true
    }
    /// Run the step. AI calls made through `AiBackend` while this future
    /// runs are counted by the engine.
    async fn run(&self, ctx: &RunContext, def: &StepDef) -> anyhow::Result<StepOutput>;
}

/// Step kinds by name.
#[derive(Clone, Default)]
pub struct StepRegistry {
    steps: BTreeMap<&'static str, Arc<dyn Step>>,
}

impl StepRegistry {
    /// Built-in steps only.
    pub fn builtin() -> Self {
        let mut r = Self::default();
        r.register(Arc::new(SyncStep));
        r.register(Arc::new(TriageStep));
        r.register(Arc::new(ReviewStep));
        r.register(Arc::new(AnalyzeStep));
        r.register(Arc::new(MemoryStep));
        r.register(Arc::new(super::review_steps::ContextStep));
        r.register(Arc::new(super::review_steps::SecurityStep));
        r.register(Arc::new(super::review_steps::VerifyStep));
        r.register(Arc::new(super::check_step::CheckStep));
        r.register(Arc::new(super::gate_steps::RiskStep));
        r.register(Arc::new(super::gate_steps::ApprovalStep));
        r.register(Arc::new(super::gate_steps::StatusCheckStep));
        r
    }

    /// Built-in steps plus the ones registered by Pro.
    pub fn global() -> Self {
        let mut r = Self::builtin();
        for s in crate::pro_hooks::pipeline_steps() {
            r.register(s);
        }
        r
    }

    /// Add (or replace) a step kind.
    pub fn register(&mut self, step: Arc<dyn Step>) {
        self.steps.insert(step.kind(), step);
    }

    pub fn get(&self, kind: &str) -> Option<&Arc<dyn Step>> {
        self.steps.get(kind)
    }

    pub fn kinds(&self) -> Vec<&'static str> {
        self.steps.keys().copied().collect()
    }
}

const BOTH: &[ItemKind] = &[ItemKind::Issue, ItemKind::Pr];
const ISSUE: &[ItemKind] = &[ItemKind::Issue];
const PR: &[ItemKind] = &[ItemKind::Pr];

/// `sync`: read the item of the event again (the whole list when nothing was
/// synced yet, or without an item). Skipped when the forge does not return
/// it (deleted, transferred, or a PR seen as an issue).
pub struct SyncStep;

#[async_trait]
impl Step for SyncStep {
    fn kind(&self) -> &'static str {
        "sync"
    }

    fn mutating(&self) -> bool {
        false
    }

    fn items(&self) -> &'static [ItemKind] {
        BOTH
    }

    async fn run(&self, ctx: &RunContext, _def: &StepDef) -> anyhow::Result<StepOutput> {
        let (gh, db) = (&*ctx.gh, ctx.db.as_ref());
        let table = match ctx.item.kind {
            ItemKind::Issue => "issues",
            ItemKind::Pr => "pulls",
        };
        // Later steps compare the item with the rest of the repo: an empty
        // cache is filled first. The scheduler keeps it up to date.
        if ctx.item.number.is_none() || db.get_sync_entry(table)?.is_none() {
            match ctx.item.kind {
                ItemKind::Issue => gh_sync::sync_issues_now(gh, db).await?,
                ItemKind::Pr => gh_sync::sync_pulls_now(gh, db).await?,
            }
        }
        let Some(n) = ctx.item.number else {
            return Ok(StepOutput::done(format!("{table} synced")));
        };
        let found = match ctx.item.kind {
            ItemKind::Issue => gh_sync::refresh_issue(gh, db, n).await?,
            ItemKind::Pr => gh_sync::refresh_pull(gh, db, n).await?,
        };
        if !found {
            info!(
                "[{}] #{n} not returned by the forge (deleted, transferred, or a PR seen as an issue) — skipping",
                ctx.config.repo_slug()
            );
            return Ok(StepOutput::skipped(
                "not returned by the forge (deleted, transferred, or a PR seen as an issue)",
            ));
        }
        Ok(StepOutput::done(format!("#{n} read again")))
    }
}

/// `triage`: the issue triage pipeline (classification, labels, comment,
/// and the auto-fix of `[triage] auto_fix`). Posts only in apply mode. A
/// scheduler run also applies the repo filters' relabel-marker cleanup, as
/// the scheduled batch did.
pub struct TriageStep;

#[async_trait]
impl Step for TriageStep {
    fn kind(&self) -> &'static str {
        "triage"
    }

    fn items(&self) -> &'static [ItemKind] {
        ISSUE
    }

    async fn run(&self, ctx: &RunContext, _def: &StepDef) -> anyhow::Result<StepOutput> {
        let args = crate::cli::TriageArgs {
            issue: ctx.item.number,
            apply: ctx.apply,
            retriage: false,
        };
        let filters = (ctx.source == RunSource::Scheduler).then_some(&ctx.features.filters);
        let report = crate::pipelines::triage::run_with_report(
            &ctx.config,
            ctx.db.as_ref(),
            &*ctx.gh,
            &args,
            crate::pipelines::triage::OutputFormat::Text,
            None,
            filters,
        )
        .await?;
        if let Some((_, e)) = report.failures.into_iter().next() {
            return Ok(StepOutput::soft_failed(e));
        }
        let summary = ctx
            .item
            .number
            .and_then(|n| ctx.db.get_triage_result(n).ok().flatten())
            .map(|t| format!("{} (confidence {:.2})", t.category, t.confidence))
            .unwrap_or_else(|| "no triage result".into());
        Ok(StepOutput::done(summary))
    }
}

/// `review`: the inline code review. Computed and stored always;
/// posted only when apply mode and `review_post_comments` are both on (a
/// slash command posts in apply mode, as before). With
/// `with = { mode = "collect" }` the findings are kept for the `verify`
/// step instead (see `review_steps::collect_review`).
pub struct ReviewStep;

#[async_trait]
impl Step for ReviewStep {
    fn kind(&self) -> &'static str {
        "review"
    }

    fn items(&self) -> &'static [ItemKind] {
        PR
    }

    fn validate_params(
        &self,
        params: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), String> {
        super::params::check(
            self.kind(),
            params,
            &[("mode", super::params::Param::OneOf(&["post", "collect"]))],
        )
    }

    async fn run(&self, ctx: &RunContext, def: &StepDef) -> anyhow::Result<StepOutput> {
        use crate::pipelines::review::ReviewOutcome;
        if super::params::str_or(&def.with, "mode", "post") == "collect" {
            return super::review_steps::collect_review(ctx, def).await;
        }
        let Some(n) = ctx.item.number else {
            return Ok(StepOutput::skipped("no PR number"));
        };
        let should_post = ctx.should_post_review();
        // Read before the review reads the diff: a sync can change it later.
        let head = ctx.info_from_db().and_then(|i| i.head_sha);
        let outcome = crate::pro_hooks::run_review(
            &ctx.config,
            ctx.db.as_ref(),
            &*ctx.gh,
            n,
            should_post,
            ctx.asked_by_a_person(),
        )
        .await
        .inspect_err(|e| warn!("Review failed for PR #{n}: {e:#}"))?;
        match outcome {
            ReviewOutcome::Skipped(reason) => Ok(StepOutput::skipped(reason)),
            ReviewOutcome::Failed(e) => {
                warn!("Review failed for PR #{n}: {e}");
                anyhow::bail!("review failed: {e}")
            }
            ReviewOutcome::Reviewed {
                comments,
                posted,
                known,
            } => {
                ctx.state().reviewed_head = head;
                let posted = if posted { "posted" } else { "not posted" };
                let mut summary = format!("{comments} comment(s), {posted}");
                if known > 0 {
                    summary.push_str(&format!(" ({known} by an earlier review)"));
                }
                Ok(StepOutput::done(summary).with_findings(comments))
            }
        }
    }
}

/// `analyze`: the PR analysis (type, risk, labels, comment). Diagram jobs
/// it returns run in the background after the step; their AI calls are
/// added to the run (and to this step) when they finish. They are not
/// started once the run's AI budget is used up, but a started job is not
/// cut short by the budget. A slash command never generates diagrams.
pub struct AnalyzeStep;

#[async_trait]
impl Step for AnalyzeStep {
    fn kind(&self) -> &'static str {
        "analyze"
    }

    fn items(&self) -> &'static [ItemKind] {
        PR
    }

    async fn run(&self, ctx: &RunContext, _def: &StepDef) -> anyhow::Result<StepOutput> {
        use crate::pipelines::pr_analysis;
        let args = crate::cli::PrArgs {
            pr: ctx.item.number,
            apply: ctx.apply,
        };
        let diagrams = if ctx.source == RunSource::Command {
            pr_analysis::DiagramMode::Skip
        } else {
            pr_analysis::DiagramMode::Deferred
        };
        let done = pr_analysis::run_with(
            &ctx.config,
            ctx.db.as_ref(),
            &*ctx.gh,
            &args,
            false,
            None,
            pr_analysis::RunOptions {
                preview: false,
                diagrams,
            },
        )
        .await?;
        ctx.state().analyzed_head = done.processed.into_iter().next().map(|(_, head)| head);
        let jobs = done.jobs;
        let mut summary = ctx
            .item
            .number
            .and_then(|n| ctx.db.get_pr_analysis(n).ok().flatten())
            .map(|a| format!("{}, risk {}", a.pr_type, a.risk_level))
            .unwrap_or_else(|| "no analysis result".into());
        if !jobs.is_empty() {
            if ctx.budget_left() == Some(0) {
                summary.push_str("; diagram not started (AI call budget reached)");
            } else {
                summary.push_str("; diagram queued");
                for job in jobs {
                    pr_analysis::spawn_diagram_job(
                        Arc::clone(&ctx.config),
                        Arc::clone(&ctx.db),
                        Arc::clone(&ctx.gh),
                        job,
                        ctx.ai_call_sink(),
                    );
                }
            }
        }
        Ok(StepOutput::done(summary))
    }
}

/// `memory`: store the triage / analysis result in ICM
/// (`[daemon] icm_enabled`).
pub struct MemoryStep;

#[async_trait]
impl Step for MemoryStep {
    fn kind(&self) -> &'static str {
        "memory"
    }

    fn mutating(&self) -> bool {
        false
    }

    fn items(&self) -> &'static [ItemKind] {
        BOTH
    }

    async fn run(&self, ctx: &RunContext, _def: &StepDef) -> anyhow::Result<StepOutput> {
        if !ctx.config.daemon.icm_enabled {
            return Ok(StepOutput::skipped("[daemon] icm_enabled is off"));
        }
        let Some(n) = ctx.item.number else {
            return Ok(StepOutput::skipped("no item number"));
        };
        // Never a flagged item (#235): memory feeds later prompts.
        let flag_kind = match ctx.item.kind {
            ItemKind::Issue => "issue",
            ItemKind::Pr => "pull",
        };
        if crate::ai::guard::is_flagged(ctx.db.as_ref(), flag_kind, n) {
            return Ok(StepOutput::skipped(
                "flagged as possible prompt injection: not stored in memory",
            ));
        }
        match ctx.item.kind {
            ItemKind::Issue => match ctx.db.get_triage_result(n) {
                Ok(Some(t)) => {
                    crate::daemon::memory::store_triage(
                        &ctx.config,
                        n,
                        &t.category,
                        t.confidence,
                        t.summary.as_deref().unwrap_or(""),
                    )
                    .await;
                    Ok(StepOutput::done("triage stored in ICM"))
                }
                _ => Ok(StepOutput::skipped("no triage result to store")),
            },
            ItemKind::Pr => match ctx.db.get_pr_analysis(n) {
                Ok(Some(a)) => {
                    crate::daemon::memory::store_pr_analysis(
                        &ctx.config,
                        n,
                        &a.pr_type,
                        &a.risk_level,
                        &a.summary,
                    )
                    .await;
                    Ok(StepOutput::done("analysis stored in ICM"))
                }
                _ => Ok(StepOutput::skipped("no analysis to store")),
            },
        }
    }
}
