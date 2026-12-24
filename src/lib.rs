pub mod ai;
pub mod auth;
pub mod cli;
pub mod config;
pub mod daemon;
pub mod db;
pub mod diagrams;
pub mod export;
pub mod git_provider;
pub mod github;
pub mod icm;
pub mod license;
pub mod login;
pub mod models_cmd;
pub mod pipelines;
pub mod pro_hooks;
pub mod retry;
pub mod run;
pub mod secrets;
pub mod storage;
pub mod telemetry;
pub mod tui;
pub mod update;
pub mod vault;

pub use cli::{Cli, Command};
pub use config::Config;
pub use db::Database;
pub use github::Client;
pub use run::{init_core, init_full, run_oss, triage_format};

// Re-export the daemon extension type so external bins (e.g. wshm-pro) can
// build it without going through the long module path.
pub use daemon::DaemonExtensions;
