use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha2::Digest;
use tracing::{error, info, warn};

use crate::cli::TriageArgs;
use crate::github;
use crate::pipelines;

use super::DaemonState;

/// Number of consecutive failures before sending an alert.
const ALERT_THRESHOLD: u32 = 3;

/// Process-global last-auto-update timestamp (unix seconds). Per-repo
/// schedulers all check the same atomic before triggering
/// `run_auto_update()` so 50 repos don't race to download the same
/// release artifact and clobber each other on the file replace.
static LAST_AUTO_UPDATE_AT: AtomicI64 = AtomicI64::new(0);

/// Try to claim the next auto-update slot. Returns true exactly once per
/// `interval` across all callers; returns false otherwise.
fn try_claim_auto_update(interval: Duration) -> bool {
    let now = chrono::Utc::now().timestamp();
    let interval_secs = interval.as_secs() as i64;
    loop {
        let prev = LAST_AUTO_UPDATE_AT.load(Ordering::Acquire);
        if prev != 0 && now.saturating_sub(prev) < interval_secs {
            return false;
        }
        if LAST_AUTO_UPDATE_AT
            .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return true;
        }
        // Lost the race — another scheduler claimed the slot; retry the
        // freshness check, which will now report "too soon".
    }
}

/// `offline` (the daemon's `--offline`): the periodic GitHub sync is skipped
/// and the rest of each cycle works on the data already in the DB.
pub async fn run(state: Arc<DaemonState>, offline: bool) {
    let interval = Duration::from_secs(state.config.sync.interval_minutes as u64 * 60);
    let update_interval = Duration::from_secs(state.config.update.interval_hours as u64 * 3600);
    let retriage_interval_hours = state.config.triage.retriage_interval_hours;
    let retriage_interval = Duration::from_secs(retriage_interval_hours as u64 * 3600);

    let mut last_update_check = Instant::now();
    let mut last_retriage = Instant::now();
    let mut last_daily_notify = Instant::now();
    // PR diagram cleanup (closed PRs, retention, max_pages). Hourly, and on
    // the first cycle so a restart catches up.
    let mut last_diagram_sweep: Option<Instant> = None;
    let daily_notify_interval = Duration::from_secs(24 * 3600);

    // Failure counters
    let mut sync_failures: u32 = 0;
    let mut triage_failures: u32 = 0;
    let mut sync_alert_sent = false;
    let mut triage_alert_sent = false;
    // Log the dry-run skip notice only once instead of every cycle.
    let mut dry_run_triage_logged = false;
    let mut merge_queue = pipelines::merge_queue::Scheduled::default();
    let mut fix_rounds: Option<tokio::task::JoinHandle<()>> = None;

    if offline {
        info!(
            "[{}] Scheduler started (--offline: no periodic sync, cached data only)",
            state.config.repo_slug()
        );
    } else {
        info!(
            "Scheduler started (sync every {}m)",
            state.config.sync.interval_minutes
        );
    }

    if retriage_interval_hours > 0 {
        info!("Retriage enabled (every {retriage_interval_hours}h)");
    }

    if state.config.update.enabled {
        info!(
            "Auto-update enabled (every {}h, checking now...)",
            state.config.update.interval_hours
        );
        crate::pro_hooks::run_auto_update().await;
    }

    let mut wait = interval;
    if state.config.sync.stagger {
        wait = first_wait(&state.config.repo_slug(), interval);
    }
    loop {
        if state
            .sleep_or_cancel(std::mem::replace(&mut wait, interval))
            .await
        {
            info!(
                "[{}] repo removed — stopping scheduler",
                state.config.repo_slug()
            );
            if let Some(rounds) = &fix_rounds {
                rounds.abort();
            }
            break;
        }

        if diagram_sweep_due(last_diagram_sweep, Instant::now()) {
            last_diagram_sweep = Some(Instant::now());
            crate::diagrams::sweep(&state.config, state.db.as_ref(), state.gh().as_ref()).await;
        }

        let features = state.features();
        if !features.collect_issues && !features.collect_prs {
            info!(
                "[{}] collect_issues and collect_prs both disabled — skipping periodic sync",
                state.config.repo_slug()
            );
            continue;
        }
        let synced = if offline {
            Ok(())
        } else {
            info!("Periodic sync triggered");
            let full_every = state.config.sync.full_sync_interval_hours;
            github::sync::periodic_sync(&*state.gh(), state.db.as_ref(), full_every).await
        };
        match synced {
            Ok(_) => {
                if !offline {
                    info!("Periodic sync complete");
                }

                // Reset sync failure counter
                if sync_alert_sent {
                    // Alert via log only (the daemon sends no notifications).
                    warn!("Sync recovered after {} failures", sync_failures);
                    sync_alert_sent = false;
                }
                sync_failures = 0;
            }
            Err(e) => {
                sync_failures += 1;
                error!("Periodic sync failed ({sync_failures}x): {e:#}");

                if sync_failures >= ALERT_THRESHOLD && !sync_alert_sent {
                    warn!("GitHub sync has failed {sync_failures} times in a row. Last error: {e}");
                    sync_alert_sent = true;
                }
                continue;
            }
        }

        // Merge queue: `[queue] auto_merge`, the repo's auto_merge toggle and
        // apply must all be on. Right after the sync, on fresh PRs.
        if features.auto_merge && state.apply() && !offline {
            // Half a cycle: a little drift must not skip a turn.
            let every = chrono::Duration::from_std(interval / 2).unwrap_or_default();
            merge_queue
                .run(
                    &state.config,
                    &features.filters,
                    state.db.as_ref(),
                    &*state.gh(),
                    every,
                )
                .await;
        }

        // Follow-up of the PRs of `wshm fix`. On its own task: a round lasts
        // minutes and must not hold back the sync.
        let idle = fix_rounds.as_ref().is_none_or(|t| t.is_finished());
        if state.config.fix.max_rounds > 0 && state.apply() && !offline && idle {
            let state = Arc::clone(&state);
            fix_rounds = Some(tokio::spawn(async move {
                let gh = state.gh();
                pipelines::fix_rounds::run(&state.config, state.db.as_ref(), &*gh).await;
            }));
        }

        // Triage untriaged issues after sync. Both the legacy
        // [triage].enabled config flag AND the per-repo features.triage_issues
        // toggle must be true.
        //
        // The scheduled batch only runs when applying: in dry-run nothing is
        // persisted, so get_issues_needing_triage() returns the same issues
        // every cycle — an infinite re-triage loop that burns AI quota for no
        // visible effect. Webhook-driven triage still works in dry-run for
        // one-off previews.
        if state.config.triage.enabled && features.triage_issues && !state.apply() {
            if !dry_run_triage_logged {
                warn!(
                    "Scheduled triage skipped in dry-run mode (apply=false): it would \
                     re-triage the same issues every cycle and waste AI quota. Set \
                     apply=true to enable applied triage."
                );
                dry_run_triage_logged = true;
            }
        } else if state.config.triage.enabled && features.triage_issues {
            match scheduled_triage(&state, false).await {
                Ok(()) => {
                    info!("Scheduled triage complete");

                    if triage_alert_sent {
                        warn!("Triage recovered after {} failures", triage_failures);
                        triage_alert_sent = false;
                    }
                    triage_failures = 0;
                }
                Err(e) => {
                    triage_failures += 1;
                    error!("Scheduled triage failed ({triage_failures}x): {e:#}");

                    if triage_failures >= ALERT_THRESHOLD && !triage_alert_sent {
                        warn!(
                            "AI triage has failed {triage_failures} times in a row. Last error: {e}"
                        );
                        triage_alert_sent = true;
                    }
                }
            }
        }

        // Periodic retriage: re-evaluate stale triage results. Same dual
        // gate as the regular triage loop above, plus apply (retriage only
        // makes sense once results are persisted, which requires apply).
        if state.config.triage.enabled
            && features.triage_issues
            && state.apply()
            && retriage_interval_hours > 0
            && last_retriage.elapsed() >= retriage_interval
        {
            last_retriage = Instant::now();
            info!("Periodic retriage triggered (interval: {retriage_interval_hours}h)");

            match scheduled_triage(&state, true).await {
                Ok(()) => info!("Scheduled retriage complete"),
                Err(e) => error!("Scheduled retriage failed: {e:#}"),
            }
        }

        // Cleanup old webhook events (keep 7 days)
        if let Err(e) = state.db.cleanup_old_events(7) {
            error!("Event cleanup failed: {e:#}");
        }
        // Cleanup the issue/PR change history (default 90 days, 0 = keep forever)
        let retention = state.config.daemon.history_retention_days;
        if retention > 0 {
            if let Err(e) = state.db.cleanup_old_change_events(retention) {
                error!("Change history cleanup failed: {e:#}");
            }
        }
        // Bounded pipeline run history ([pipeline_runs] retention_days /
        // max_per_item, DB override included).
        if let Err(e) = crate::pipelines::engine::cleanup_runs(&state.config, state.db.as_ref()) {
            error!("Pipeline run cleanup failed: {e:#}");
        }

        // Nightly review of existing code ([pipeline_nightly], off by
        // default): once a UTC day, on one pod.
        crate::pipelines::engine::nightly::maybe_run(
            &state.config,
            state.db.as_ref(),
            &*state.gh(),
            state.apply(),
        )
        .await;

        // Auto-update check — gated on a process-global atomic so only
        // one repo's scheduler triggers the download per interval, even
        // when N>1 schedulers race here at the same tick.
        if state.config.update.enabled
            && last_update_check.elapsed() >= update_interval
            && try_claim_auto_update(update_interval)
        {
            last_update_check = Instant::now();
            crate::pro_hooks::run_auto_update().await;
        }

        // Daily recap: log only. The daemon sends no notifications; use
        // `wshm notify` (e.g. from cron) for a Discord/Slack/Teams digest.
        if last_daily_notify.elapsed() >= daily_notify_interval {
            last_daily_notify = Instant::now();
            info!("Daily recap: {} repos active", 1);
        }
    }
}

/// Scheduled (re)triage through the pipeline engine: the issues the batch
/// selects (needing triage, or stale for a retriage), each as a partial run
/// of its template's `triage` steps (trigger `scheduler`), so routes and
/// step conditions apply as on the webhook path. A run is recorded only
/// when a step actually runs (otherwise every cycle would record an
/// all-skipped run per pending issue). Stops at the first AI usage-limit
/// error, as the batch did.
async fn scheduled_triage(state: &DaemonState, retriage: bool) -> anyhow::Result<()> {
    use crate::pipelines::engine::{self, ExecOptions, ItemKind, ItemRef, RunContext, RunSource};
    let features = state.features();
    let args = TriageArgs {
        issue: None,
        apply: state.apply(),
        retriage,
    };
    let issues = pipelines::triage::select_issues(
        &state.config,
        state.db.as_ref(),
        &args,
        false,
        Some(&features.filters),
    )?;
    if issues.is_empty() {
        return Ok(());
    }
    info!(
        "[{}] scheduled {} of {} issue(s) through the pipeline",
        state.config.repo_slug(),
        if retriage { "retriage" } else { "triage" },
        issues.len()
    );
    for issue in &issues {
        if state.config.issues_blacklist.contains(&issue.number) {
            info!("Skipping blacklisted issue #{}", issue.number);
            continue;
        }
        let ctx = RunContext::new(
            Arc::clone(&state.config),
            Arc::clone(&state.db),
            state.gh(),
            state.apply(),
            features.clone(),
            ItemRef {
                kind: ItemKind::Issue,
                number: Some(issue.number),
            },
            "scheduler",
        )
        .with_source(RunSource::Scheduler);
        let report = engine::run_kinds(
            &ctx,
            &["triage"],
            ExecOptions {
                record_only_if_active: true,
                ..Default::default()
            },
        )
        .await;
        let mut errors: Vec<String> = report
            .steps
            .iter()
            .filter(|s| s.status == engine::StepStatus::Failed)
            .filter_map(|s| s.reason.clone())
            .collect();
        if let Some((id, e)) = &report.failure {
            error!(
                "Failed to triage issue #{} (step '{id}'): {e:#}",
                issue.number
            );
            errors.push(format!("{e:#}"));
        }
        if errors
            .iter()
            .any(|e| pipelines::is_usage_limit_error(&anyhow::anyhow!(e.clone())))
        {
            warn!("Aborting scheduled triage — AI usage limit reached");
            break;
        }
    }
    Ok(())
}

/// Wait before the first sync of a repo: always the same share of `interval`
/// for a slug, so never later than without it.
fn first_wait(slug: &str, interval: Duration) -> Duration {
    let digest = sha2::Sha256::digest(slug);
    interval.mul_f64(f64::from(u16::from_be_bytes([digest[0], digest[1]])) / 65_536.0)
}

/// Interval of the PR diagram cleanup sweep.
const DIAGRAM_SWEEP_EVERY: Duration = Duration::from_secs(3600);

fn diagram_sweep_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|t| now.duration_since(t) >= DIAGRAM_SWEEP_EVERY)
}

#[cfg(test)]
mod diagram_sweep_tests {
    use super::*;

    #[test]
    fn sweep_runs_first_then_hourly() {
        let now = Instant::now();
        assert!(diagram_sweep_due(None, now));
        assert!(!diagram_sweep_due(Some(now), now + Duration::from_secs(60)));
        assert!(diagram_sweep_due(
            Some(now),
            now + Duration::from_secs(3600)
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repos_do_not_all_sync_at_the_same_second() {
        let every = Duration::from_secs(300);
        let mut per_second = std::collections::HashMap::new();
        for n in 0..50 {
            let slug = format!("org/repo-{n}");
            let wait = first_wait(&slug, every);
            assert!(wait < every);
            assert_eq!(wait, first_wait(&slug, every));
            *per_second.entry(wait.as_secs()).or_insert(0) += 1;
        }
        assert!(per_second.values().all(|repos| *repos <= 3));
    }
}
