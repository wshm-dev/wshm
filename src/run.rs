//! Shared OSS command dispatcher.
//!
//! This module contains the full dispatch logic for the OSS subcommand set.
//! It is used by both the standalone `wshm` binary (shipped with the
//! `wshm-core` crate) and the Pro `wshm-pro` binary, which falls back to
//! this dispatcher for non-Pro commands. Keeping a single source of truth
//! here ensures the OSS surface stays in sync across both releases.

use std::sync::Arc;

use anyhow::{Context, Result};

use crate::cli::{Cli, Command};
use crate::db::backend::DatabaseBackend;
use crate::pipelines::triage::OutputFormat;

/// Convert global CLI flags into the triage pipeline output format.
pub fn triage_format(cli: &Cli) -> OutputFormat {
    if cli.csv {
        OutputFormat::Csv
    } else if cli.json {
        OutputFormat::Json
    } else {
        OutputFormat::Text
    }
}

/// Load the per-repo config, open the database (as a trait object so the
/// Pro binary can swap in a Postgres backend at runtime), and build a
/// forge client (GitHub, GitLab, Gitea/Forgejo or Azure DevOps).
pub fn init_core(
    cli: &Cli,
) -> Result<(
    crate::Config,
    Arc<dyn DatabaseBackend>,
    crate::git_provider::SharedForge,
)> {
    let config = crate::Config::load(cli)?;
    let db: Arc<dyn DatabaseBackend> = Arc::new(crate::Database::open(&config)?);
    crate::config::seed_skills_logged(db.as_ref(), &config.skills);
    let gh = crate::git_provider::build_provider_with_db(&config, Some(Arc::clone(&db)))?;
    Ok((config, db, gh))
}

/// Same as [`init_core`] but also builds an optional export manager.
#[allow(clippy::type_complexity)]
pub fn init_full(
    cli: &Cli,
) -> Result<(
    crate::Config,
    Arc<dyn DatabaseBackend>,
    crate::git_provider::SharedForge,
    Option<crate::export::ExportManager>,
)> {
    let (config, db, gh) = init_core(cli)?;
    let exporter = crate::export::ExportManager::from_config(&config.export)?;
    Ok((config, db, gh, exporter))
}

/// Dispatch an OSS subcommand.
///
/// This is the authoritative OSS command surface: any subcommand in
/// [`crate::cli::Command`] is handled here. Pro binaries reuse this
/// function for their non-Pro subcommands.
pub async fn run_oss(cli: Cli) -> Result<()> {
    crate::config::load_operator_ai();
    crate::secrets::install_local();
    match &cli.command {
        Some(Command::Sync) => {
            let (config, db, gh, exporter) = init_full(&cli)?;
            crate::github::sync::full_sync(&*gh, db.as_ref()).await?;
            if let Some(ref em) = exporter {
                em.emit(&crate::export::ExportEvent {
                    kind: crate::export::EventKind::SyncCompleted,
                    repo: config.repo_slug(),
                    timestamp: chrono::Utc::now(),
                    data: serde_json::json!({"sync_type": "full"}),
                })
                .await?;
            }
            println!("Sync complete.");
        }
        Some(Command::Triage(args)) => {
            let (config, db, gh, exporter) = init_full(&cli)?;
            if !cli.offline {
                crate::github::sync::incremental_sync(&*gh, db.as_ref(), "issues").await?;
            }
            crate::pipelines::triage::run(
                &config,
                db.as_ref(),
                &*gh,
                args,
                triage_format(&cli),
                exporter.as_ref(),
            )
            .await?;
        }
        Some(Command::Pr(args)) => {
            let (config, db, gh, exporter) = init_full(&cli)?;
            if !cli.offline {
                crate::github::sync::incremental_sync(&*gh, db.as_ref(), "pulls").await?;
            }
            crate::pipelines::pr_analysis::run(
                &config,
                db.as_ref(),
                &*gh,
                args,
                cli.json,
                exporter.as_ref(),
            )
            .await?;
        }
        Some(Command::Queue(args)) => {
            let (config, db, gh, exporter) = init_full(&cli)?;
            if !cli.offline {
                crate::github::sync::incremental_sync(&*gh, db.as_ref(), "pulls").await?;
            }
            crate::pipelines::merge_queue::run(
                &config,
                db.as_ref(),
                &*gh,
                args,
                cli.json,
                exporter.as_ref(),
            )
            .await?;
        }
        Some(Command::Run(args)) => {
            let (config, db, gh, exporter) = init_full(&cli)?;
            if !cli.offline {
                crate::github::sync::incremental_sync(&*gh, db.as_ref(), "issues").await?;
                crate::github::sync::incremental_sync(&*gh, db.as_ref(), "pulls").await?;
            }

            let triage_args = crate::cli::TriageArgs {
                issue: None,
                apply: args.apply,
                retriage: false,
            };
            crate::pipelines::triage::run(
                &config,
                db.as_ref(),
                &*gh,
                &triage_args,
                triage_format(&cli),
                exporter.as_ref(),
            )
            .await?;

            let pr_args = crate::cli::PrArgs {
                pr: None,
                apply: args.apply,
            };
            crate::pipelines::pr_analysis::run(
                &config,
                db.as_ref(),
                &*gh,
                &pr_args,
                cli.json,
                exporter.as_ref(),
            )
            .await?;

            let queue_args = crate::cli::QueueArgs { apply: args.apply };
            crate::pipelines::merge_queue::run(
                &config,
                db.as_ref(),
                &*gh,
                &queue_args,
                cli.json,
                exporter.as_ref(),
            )
            .await?;

            let conflict_args = crate::cli::ConflictArgs { apply: args.apply };
            crate::pipelines::conflict_resolution::run(
                &config,
                db.as_ref(),
                &*gh,
                &conflict_args,
                cli.json,
                exporter.as_ref(),
            )
            .await?;

            if config.notify.on_run && config.notify.has_targets() {
                crate::pipelines::notify::run(&config, db.as_ref(), cli.json).await?;
            }

            if !cli.json {
                println!("Full cycle complete.");
            }
        }
        Some(Command::Conflicts(args)) => {
            let (config, db, gh, exporter) = init_full(&cli)?;
            if !cli.offline {
                crate::github::sync::incremental_sync(&*gh, db.as_ref(), "pulls").await?;
            }
            crate::pipelines::conflict_resolution::run(
                &config,
                db.as_ref(),
                &*gh,
                args,
                cli.json,
                exporter.as_ref(),
            )
            .await?;
        }
        Some(Command::Review(args)) => {
            let (config, db, gh) = init_core(&cli)?;
            if !cli.offline {
                crate::github::sync::incremental_sync(&*gh, db.as_ref(), "pulls").await?;
            }
            crate::pipelines::review::run(&config, db.as_ref(), &*gh, args, cli.json).await?;
        }
        Some(Command::Fix(args)) => {
            let (config, db, gh, exporter) = init_full(&cli)?;
            if !cli.offline {
                crate::github::sync::incremental_sync(&*gh, db.as_ref(), "issues").await?;
            }
            let mut args = args.clone();
            args.model = crate::ai::choice::fix_model(&config, db.as_ref(), &args).await?;
            crate::pipelines::autogen::run(&config, db.as_ref(), &*gh, &args, exporter.as_ref())
                .await?;
        }
        Some(Command::Pause(args)) => {
            run_autonomy(&cli, (!args.status).then_some(true))?;
        }
        Some(Command::Resume) => {
            run_autonomy(&cli, Some(false))?;
        }
        Some(Command::Report(args)) => {
            let config = crate::Config::load(&cli)?;
            let db = crate::Database::open(&config)?;
            let slug = config.repo_slug();
            crate::pipelines::report::run(&config, &db, args, &slug)?;
        }
        Some(Command::Improve(args)) => {
            let (config, db, gh) = init_core(&cli)?;
            if !cli.offline {
                crate::github::sync::incremental_sync(&*gh, db.as_ref(), "issues").await?;
            }
            crate::pipelines::improve::run(&config, db.as_ref(), &*gh, args, cli.json).await?;
        }
        Some(Command::Notify) => {
            let config = crate::Config::load(&cli)?;
            let db: Arc<dyn DatabaseBackend> = Arc::new(crate::Database::open(&config)?);
            crate::pipelines::notify::run(&config, db.as_ref(), cli.json).await?;
        }
        Some(Command::Changelog(args)) => {
            let config = crate::Config::load(&cli)?;
            let gh = crate::git_provider::build_provider(&config)?;
            crate::pipelines::changelog::run(&*gh, args).await?;
        }
        Some(Command::Dashboard(args)) => {
            let config = crate::Config::load(&cli)?;
            let db = crate::Database::open(&config)?;
            crate::pipelines::dashboard::run(&config, &db, args)?;
        }
        Some(Command::Plan(args)) => {
            let plan_args = crate::pipelines::plan::PlanArgs {
                json: cli.json,
                csv: cli.csv,
                limit: args.limit,
            };
            let global_path = crate::config::GlobalConfig::default_path();
            if global_path.exists() {
                let global = crate::config::GlobalConfig::load(&global_path)?;
                crate::pipelines::plan::run_multi(&global, &plan_args)?;
            } else {
                let config = crate::Config::load(&cli)?;
                crate::pipelines::plan::run_single(&config, &plan_args)?;
            }
        }
        Some(Command::Health(args)) => {
            let config = crate::Config::load(&cli)?;
            let db: Arc<dyn DatabaseBackend> = Arc::new(crate::Database::open(&config)?);
            if !cli.offline {
                let gh =
                    crate::git_provider::build_provider_with_db(&config, Some(Arc::clone(&db)))?;
                crate::github::sync::incremental_sync(&*gh, db.as_ref(), "pulls").await?;
            }
            crate::pipelines::pr_health::run(db.as_ref(), args, cli.json)?;
        }
        Some(Command::Models(args)) => crate::models_cmd::run(args, cli.json).await?,
        Some(Command::Context) => {
            let config = crate::Config::load(&cli)?;
            let db: Arc<dyn DatabaseBackend> = Arc::new(crate::Database::open(&config)?);
            let slug = config.repo_slug();
            crate::pipelines::context::run(db.as_ref(), &slug)?;
        }
        Some(Command::Login(args)) => {
            if args.license {
                crate::license::login()?;
            }
            if !args.license {
                crate::login::run(args)?;
            }
        }
        Some(Command::Update(args)) => {
            crate::pro_hooks::run_update(args.apply, cli.json).await?;
        }
        Some(Command::Config(config_cmd)) => match config_cmd {
            crate::cli::ConfigCommand::Init => {
                crate::models_cmd::init().await?;
                println!("Created .wshm/config.toml template.");
            }
        },
        Some(Command::Migrate(args)) => {
            crate::pipelines::migrate::run(args, &cli).await?;
        }
        Some(Command::Revert(args)) => {
            let (_config, db, gh, _) = init_full(&cli)?;
            if !cli.offline {
                crate::github::sync::full_sync(&*gh, db.as_ref()).await?;
            }
            crate::pipelines::revert::run(db.as_ref(), &*gh, args.apply).await?;
        }
        Some(Command::Backup(args)) => {
            crate::pipelines::backup::backup(args)?;
        }
        Some(Command::Restore(args)) => {
            crate::pipelines::backup::restore(args)?;
        }
        Some(Command::Telemetry(args)) => {
            handle_telemetry_command(args)?;
        }
        Some(Command::Summary) => {
            let config = crate::Config::load(&cli)?;
            let db: Arc<dyn DatabaseBackend> = Arc::new(crate::Database::open(&config)?);
            if !cli.offline {
                let gh =
                    crate::git_provider::build_provider_with_db(&config, Some(Arc::clone(&db)))?;
                crate::github::sync::incremental_sync(&*gh, db.as_ref(), "issues").await?;
                crate::github::sync::incremental_sync(&*gh, db.as_ref(), "pulls").await?;
            }
            crate::pipelines::status::show_summary(&config, db.as_ref(), cli.json)?;
        }
        Some(Command::Tui) => match crate::Config::load(&cli) {
            Ok(config) => {
                let db: Arc<dyn DatabaseBackend> = Arc::new(crate::Database::open(&config)?);
                crate::tui::run(&config, db.as_ref()).await?;
            }
            Err(_) => {
                let global_path = crate::config::GlobalConfig::default_path();
                if !global_path.exists() {
                    anyhow::bail!("Not in a git repo and no ~/.wshm/global.toml found.");
                }
                let global = crate::config::GlobalConfig::load(&global_path)?;
                let first = global
                    .repos
                    .iter()
                    .find(|r| r.enabled)
                    .ok_or_else(|| anyhow::anyhow!("No enabled repos in global.toml"))?;
                let config = crate::config::Config::load_for_entry(first)?;
                let db: Arc<dyn DatabaseBackend> = Arc::new(crate::Database::open(&config)?);
                crate::tui::run(&config, db.as_ref()).await?;
            }
        },
        Some(Command::Daemon(args)) => {
            let args = &crate::cli::DaemonArgs {
                offline: cli.offline,
                ..args.clone()
            };
            // Handle systemd install/uninstall first
            if args.install {
                return crate::daemon::systemd::install(args);
            }
            if args.uninstall {
                return crate::daemon::systemd::uninstall();
            }

            // Always run in multi-repo mode. If no ~/.wshm/global.toml exists
            // yet, start with an empty config — the operator adds repos
            // through Settings → Repositories at runtime via
            // POST /api/v1/repos. We deliberately skip the legacy single-repo
            // auto-detect (git remote of cwd) because it surprises users by
            // pre-configuring whatever repo they happened to cd into.
            let global_path = args
                .config
                .clone()
                .unwrap_or_else(crate::config::GlobalConfig::default_path);

            let global = if global_path.exists() {
                crate::config::GlobalConfig::load(&global_path)?
            } else {
                // Parse an empty TOML so all `#[serde(default = "fn")]`
                // attributes fire (bind = "127.0.0.1:3000" etc.).
                toml::from_str::<crate::config::GlobalConfig>("")
                    .context("building empty default global config")?
            };
            crate::daemon::run_multi(global, args.clone()).await?;
        }
        None => {
            let config = crate::Config::load(&cli)?;
            let db: Arc<dyn DatabaseBackend> = Arc::new(crate::Database::open(&config)?);
            crate::pipelines::status::show(db.as_ref(), cli.json)?;
        }
    }

    Ok(())
}

/// Handle `wshm pause` / `wshm resume` (`set`) and `wshm pause --status`
/// (`None`) for the detected repo.
fn run_autonomy(cli: &Cli, set: Option<bool>) -> Result<()> {
    // SQLite only here: a pause no pod would see must not look like one.
    if crate::pro_hooks::is_pro()
        && std::env::var("DATABASE_URL").is_ok_and(|u| !u.trim().is_empty())
    {
        anyhow::bail!(
            "this repo's state is in PostgreSQL (DATABASE_URL); use GET / PUT /api/v1/repos/{{slug}}/autonomy"
        );
    }
    let here = crate::Config::load(cli)?;
    let slug = here.repo_slug();
    let mut configs = vec![here];
    let global = crate::config::GlobalConfig::load(&crate::config::GlobalConfig::default_path())?;
    for entry in global.repos.iter().filter(|r| r.enabled) {
        if entry.slug.eq_ignore_ascii_case(&slug) {
            configs.push(crate::Config::load_for_entry(entry)?);
        }
    }
    set_autonomy(&configs, set, cli.json)
}

/// Apply the switch to every database of the repo: the daemon can run from
/// another checkout (`~/.wshm/global.toml`) than the current one.
fn set_autonomy(configs: &[crate::Config], set: Option<bool>, json: bool) -> Result<()> {
    let mut done = Vec::new();
    for config in configs {
        let db = crate::Database::open(config)?;
        let dir = config.wshm_dir.canonicalize()?;
        if done.contains(&dir) {
            continue;
        }
        if !done.is_empty() && !json {
            println!("\nDatabase of the daemon ({}):", config.wshm_dir.display());
        }
        crate::pipelines::autonomy::run(config, &db, set, json)?;
        done.push(dir);
    }
    Ok(())
}

/// Handle the `wshm telemetry` subcommand (GDPR consent management).
fn handle_telemetry_command(args: &crate::cli::TelemetryArgs) -> Result<()> {
    use crate::telemetry::{consent_state, set_consent, ConsentState};

    if args.accept {
        set_consent(true)?;
        println!("Telemetry: ACCEPTED");
        println!("Anonymous pings will be sent occasionally (see `wshm telemetry --status`).");
        println!("Revoke anytime with `wshm telemetry --decline`.");
    } else if args.decline {
        set_consent(false)?;
        println!("Telemetry: DECLINED");
        println!("No telemetry will be sent.");
    } else {
        // Default: show status
        let state = consent_state();
        let status = match state {
            ConsentState::Accepted => "ACCEPTED",
            ConsentState::Declined => "DECLINED",
            ConsentState::Unknown => "NOT SET (default: disabled)",
        };
        println!("Telemetry consent: {status}");
        println!();
        println!("Manage:");
        println!("  wshm telemetry --accept    # enable anonymous telemetry");
        println!("  wshm telemetry --decline   # disable (default)");
        println!();
        println!("Env override: WSHM_TELEMETRY_DISABLED=1");
        println!();
        println!("What we collect (ONLY if accepted):");
        println!("  - Anonymous device hash (SHA256, not reversible)");
        println!("  - wshm version, OS, architecture");
        println!("  - Number of configured repos (count only)");
        println!("  - Install method (brew/cargo/manual)");
        println!();
        println!("What we NEVER collect:");
        println!("  - Repo names, URLs, or content");
        println!("  - Issue or PR content");
        println!("  - API tokens or credentials");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_reaches_every_database_of_the_repo() {
        let root = std::env::temp_dir().join(format!("wshm-pause-{:032x}", rand::random::<u128>()));
        let config = |dir: &str| crate::Config {
            wshm_dir: root.join(dir).join(".wshm"),
            ..Default::default()
        };
        let configs = [config("checkout"), config("daemon"), config("checkout")];
        let paused = || -> Vec<bool> {
            configs
                .iter()
                .map(|c| {
                    let db = crate::Database::open(c).unwrap();
                    crate::pipelines::autonomy::status(c, &db).paused
                })
                .collect()
        };
        set_autonomy(&configs, Some(true), false).unwrap();
        assert_eq!(paused(), [true, true, true]);
        // `--status` changes nothing.
        set_autonomy(&configs, None, true).unwrap();
        assert_eq!(paused(), [true, true, true]);
        set_autonomy(&configs, Some(false), false).unwrap();
        assert_eq!(paused(), [false, false, false]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pause_commands_parse() {
        use clap::Parser;
        let parse = |args: &[&str]| Cli::try_parse_from(args).unwrap().command;
        assert!(matches!(
            parse(&["wshm", "pause"]),
            Some(Command::Pause(a)) if !a.status
        ));
        assert!(matches!(
            parse(&["wshm", "pause", "--status"]),
            Some(Command::Pause(a)) if a.status
        ));
        assert!(matches!(parse(&["wshm", "resume"]), Some(Command::Resume)));
    }
}
