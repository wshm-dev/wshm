//! Safety limits for fixes and merges done without a human (`[autonomy]`,
//! #268): a pause switch and a maximum number of each per UTC day.
//!
//! The state is stored per repo in the DB settings: it survives a restart
//! and every pod sees it. The counters only change by compare-and-swap, so
//! two fixes, or two pods, can never take the same slot.
//!
//! [`may_fix`] and [`may_merge`] reserve a [`Slot`] before anything is done.
//! Dropping the slot gives it back, unless [`Slot::keep`] was called.

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::config::Config;
use crate::db::backend::DatabaseBackend;

/// Setting key: the pause switch ([`PauseState`] as JSON).
const PAUSE_KEY: &str = "autonomy_pause";
/// Tries to change a counter. A lost try means that another caller won.
const MAX_ATTEMPTS: usize = 64;

#[derive(Debug, Clone, Copy)]
enum Action {
    Fix,
    Merge,
}

impl Action {
    /// Setting key of the counter ([`Counter`] as JSON).
    fn key(self) -> &'static str {
        match self {
            Action::Fix => "autonomy_fixes",
            Action::Merge => "autonomy_merges",
        }
    }

    /// Name of the limit in `[autonomy]`, and its value.
    fn limit(self, config: &Config) -> (&'static str, u32) {
        match self {
            Action::Fix => ("max_fixes_per_day", config.autonomy.max_fixes_per_day),
            Action::Merge => ("max_merges_per_day", config.autonomy.max_merges_per_day),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct PauseState {
    paused: bool,
    /// When the switch was last changed.
    since: DateTime<Utc>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Counter {
    day: NaiveDate,
    count: u32,
}

/// Why a fix or a merge may not start now. This text can be posted on the
/// forge: database errors only go to the logs.
#[derive(Debug)]
pub struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for Refused {}

/// One fix or merge counted on the day it was reserved. Given back on drop.
#[must_use = "dropping the slot gives it back"]
pub struct Slot<'a> {
    db: &'a dyn DatabaseBackend,
    action: Action,
    /// `None`: nothing to give back.
    day: Option<NaiveDate>,
}

impl Slot<'_> {
    /// The action is done (or can no longer be undone): it counts.
    pub fn keep(mut self) {
        self.day = None;
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let Some(day) = self.day.take() else { return };
        if let Err(e) = give_back(self.db, self.action, day) {
            // It stays counted: the limit is reached earlier, never later.
            warn!("Could not give back a slot of {}: {e:#}", self.action.key());
        }
    }
}

/// Reserve one fix, or say why no fix may start now.
pub fn may_fix<'a>(config: &Config, db: &'a dyn DatabaseBackend) -> Result<Slot<'a>, Refused> {
    reserve(config, db, Action::Fix, Utc::now())
}

/// Reserve one merge, or say why nothing may be merged now.
pub fn may_merge<'a>(config: &Config, db: &'a dyn DatabaseBackend) -> Result<Slot<'a>, Refused> {
    reserve(config, db, Action::Merge, Utc::now())
}

fn reserve<'a>(
    config: &Config,
    db: &'a dyn DatabaseBackend,
    action: Action,
    now: DateTime<Utc>,
) -> Result<Slot<'a>, Refused> {
    match paused_since(db) {
        Ok(None) => {}
        Ok(Some(since)) => {
            return Err(Refused(format!(
                "wshm is paused on this repo since {}; run `wshm resume` to allow fixes and merges again",
                since.format("%Y-%m-%d %H:%M UTC")
            )))
        }
        Err(e) => {
            warn!("[{}] pause state: {e:#}", config.repo_slug());
            return Err(Refused(
                "the pause state cannot be read, so wshm acts as paused; check the logs, then run `wshm resume`"
                    .into(),
            ));
        }
    }
    let (name, max) = action.limit(config);
    let day = match take(db, action, max, now.date_naive()) {
        Ok(Some(day)) => Some(day),
        Ok(None) => {
            return Err(Refused(format!(
                "daily limit reached ([autonomy] {name} = {max}); it starts again at 00:00 UTC"
            )))
        }
        Err(e) => {
            warn!("[{}] {}: {e:#}", config.repo_slug(), action.key());
            if max > 0 {
                return Err(Refused(format!(
                    "today's count cannot be read or saved, so [autonomy] {name} cannot be checked; check the logs"
                )));
            }
            // No limit: the counter is only there for `wshm pause --status`.
            None
        }
    };
    Ok(Slot { db, action, day })
}

/// Since when the repo is paused, `None` when it is not.
fn paused_since(db: &dyn DatabaseBackend) -> Result<Option<DateTime<Utc>>> {
    let Some(raw) = db.get_app_setting(PAUSE_KEY)? else {
        return Ok(None);
    };
    let state: PauseState =
        serde_json::from_str(&raw).with_context(|| format!("invalid {PAUSE_KEY} setting"))?;
    Ok(state.paused.then_some(state.since))
}

/// Turn the pause switch on or off.
pub fn set_paused(db: &dyn DatabaseBackend, paused: bool) -> Result<()> {
    // Already paused: keep the date.
    if paused && matches!(paused_since(db), Ok(Some(_))) {
        return Ok(());
    }
    let state = PauseState {
        paused,
        since: Utc::now(),
    };
    db.set_app_setting(PAUSE_KEY, &serde_json::to_string(&state)?)?;
    // Never report a pause that was not stored.
    anyhow::ensure!(
        paused_since(db)?.is_some() == paused,
        "the pause state was not saved"
    );
    Ok(())
}

/// The stored counter, or 0 on a new day. A stored day after `today` is
/// kept: clocks differ a little between pods, and going back one day would
/// clear the count.
fn counter(raw: Option<&str>, today: NaiveDate) -> Result<Counter> {
    let stored: Option<Counter> = raw
        .map(serde_json::from_str)
        .transpose()
        .context("invalid counter")?;
    Ok(stored.filter(|c| c.day >= today).unwrap_or(Counter {
        day: today,
        count: 0,
    }))
}

/// Count one more action, unless `max` (0 = no limit) is reached. Returns
/// the day it was counted on.
fn take(
    db: &dyn DatabaseBackend,
    action: Action,
    max: u32,
    today: NaiveDate,
) -> Result<Option<NaiveDate>> {
    for _ in 0..MAX_ATTEMPTS {
        let raw = db.get_app_setting(action.key())?;
        let mut c = counter(raw.as_deref(), today)?;
        if max > 0 && c.count >= max {
            return Ok(None);
        }
        c.count = c.count.saturating_add(1);
        let new = serde_json::to_string(&c)?;
        let won = match &raw {
            None => db.set_app_setting_if_absent(action.key(), &new)?,
            Some(old) => db.compare_and_set_app_setting(action.key(), old, &new)?,
        };
        if won {
            return Ok(Some(c.day));
        }
    }
    anyhow::bail!("gave up after {MAX_ATTEMPTS} concurrent updates")
}

/// Undo one [`take`] of `day`. Nothing to do once a new day has started.
fn give_back(db: &dyn DatabaseBackend, action: Action, day: NaiveDate) -> Result<()> {
    for _ in 0..MAX_ATTEMPTS {
        let raw = db.get_app_setting(action.key())?;
        let mut c = counter(raw.as_deref(), day)?;
        let Some(old) = raw.filter(|_| c.day == day && c.count > 0) else {
            return Ok(());
        };
        c.count -= 1;
        if db.compare_and_set_app_setting(action.key(), &old, &serde_json::to_string(&c)?)? {
            return Ok(());
        }
    }
    anyhow::bail!("gave up after {MAX_ATTEMPTS} concurrent updates")
}

/// State shown by `wshm pause --status` and the API.
#[derive(Debug, Serialize)]
pub struct Status {
    /// True too when the state cannot be read (see `readable`).
    pub paused: bool,
    pub paused_since: Option<DateTime<Utc>>,
    /// False: the stored switch cannot be read, wshm acts as paused.
    pub readable: bool,
    pub fixes: Usage,
    pub merges: Usage,
}

#[derive(Debug, Serialize)]
pub struct Usage {
    /// Count of the current UTC day, `None` when it cannot be read.
    pub today: Option<u32>,
    /// 0 = no limit.
    pub max_per_day: u32,
}

pub fn status(config: &Config, db: &dyn DatabaseBackend) -> Status {
    let pause = paused_since(db);
    if let Err(e) = &pause {
        warn!("[{}] pause state: {e:#}", config.repo_slug());
    }
    let usage = |action: Action| Usage {
        today: db
            .get_app_setting(action.key())
            .and_then(|raw| counter(raw.as_deref(), Utc::now().date_naive()))
            .map(|c| c.count)
            .map_err(|e| warn!("[{}] {}: {e:#}", config.repo_slug(), action.key()))
            .ok(),
        max_per_day: action.limit(config).1,
    };
    Status {
        paused: !matches!(pause, Ok(None)),
        readable: pause.is_ok(),
        paused_since: pause.ok().flatten(),
        fixes: usage(Action::Fix),
        merges: usage(Action::Merge),
    }
}

impl std::fmt::Display for Usage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.today {
            Some(n) => write!(f, "{n} today (UTC)")?,
            None => write!(f, "unknown today (the count cannot be read)")?,
        }
        match self.max_per_day {
            0 => write!(f, ", no limit"),
            max => write!(f, ", limit {max}"),
        }
    }
}

/// `wshm pause` (`set` = true), `wshm resume` (false) and
/// `wshm pause --status` (`None`): change the switch, then print the state.
pub fn run(config: &Config, db: &dyn DatabaseBackend, set: Option<bool>, json: bool) -> Result<()> {
    if let Some(paused) = set {
        set_paused(db, paused)?;
    }
    let s = status(config, db);
    if json {
        println!("{}", serde_json::to_string_pretty(&s)?);
        return Ok(());
    }
    let state = match (s.readable, s.paused_since) {
        (false, _) => "UNKNOWN: the state cannot be read, wshm acts as paused".to_string(),
        (true, None) => "running".to_string(),
        (true, Some(since)) => format!("PAUSED since {}", since.format("%Y-%m-%d %H:%M UTC")),
    };
    println!("{}: {state}", config.repo_slug());
    if s.paused {
        println!("No new fix and no merge. Triage, analysis and reviews go on.");
        println!("Run `wshm resume` to allow fixes and merges again.");
    }
    println!("Fixes:  {}", s.fixes);
    println!("Merges: {}", s.merges);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn config(max_fixes: u32, max_merges: u32) -> Config {
        let mut c = Config::default();
        c.autonomy.max_fixes_per_day = max_fixes;
        c.autonomy.max_merges_per_day = max_merges;
        c
    }

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn count(db: &Database, action: Action) -> u32 {
        let raw = db.get_app_setting(action.key()).unwrap();
        raw.map_or(0, |r| serde_json::from_str::<Counter>(&r).unwrap().count)
    }

    #[test]
    fn limits_are_read_from_the_toml() {
        let c: Config = toml::from_str("[autonomy]\nmax_fixes_per_day = 3").unwrap();
        assert_eq!(c.autonomy.max_fixes_per_day, 3);
        assert_eq!(c.autonomy.max_merges_per_day, 0);
    }

    #[test]
    fn no_limit_by_default_but_still_counted() {
        let db = Database::open_memory().unwrap();
        let config = Config::default();
        assert_eq!(config.autonomy.max_fixes_per_day, 0);
        assert_eq!(config.autonomy.max_merges_per_day, 0);
        for _ in 0..50 {
            may_fix(&config, &db).unwrap().keep();
        }
        may_merge(&config, &db).unwrap().keep();
        let s = status(&config, &db);
        assert!(!s.paused && s.readable);
        assert_eq!(s.fixes.today, Some(50));
        assert_eq!(s.merges.today, Some(1));
    }

    #[test]
    fn limits_are_separate_and_a_dropped_slot_is_given_back() {
        let db = Database::open_memory().unwrap();
        let config = config(2, 1);
        may_fix(&config, &db).unwrap().keep();
        // Nothing done (dry run, refusal, error): not counted.
        for _ in 0..5 {
            drop(may_fix(&config, &db).unwrap());
        }
        assert_eq!(count(&db, Action::Fix), 1);
        // A reserved slot counts while it is held.
        let held = may_fix(&config, &db).unwrap();
        let why = may_fix(&config, &db).err().unwrap().to_string();
        assert!(why.contains("max_fixes_per_day = 2"), "{why}");
        held.keep();
        assert!(may_fix(&config, &db).is_err());

        may_merge(&config, &db).unwrap().keep();
        let why = may_merge(&config, &db).err().unwrap().to_string();
        assert!(why.contains("max_merges_per_day = 1"), "{why}");
    }

    #[test]
    fn the_count_starts_again_on_a_new_utc_day() {
        let db = Database::open_memory().unwrap();
        let config = config(1, 0);
        let fix = |t: &str| reserve(&config, &db, Action::Fix, at(t));
        let late = fix("2026-12-23T23:59:59Z").unwrap();
        assert!(fix("2026-12-23T23:59:59Z").is_err());
        fix("2026-12-24T00:00:00Z").unwrap().keep();
        assert!(fix("2026-12-24T00:00:01Z").is_err());
        // Yesterday's slot does not free one of today.
        drop(late);
        assert_eq!(count(&db, Action::Fix), 1);
        // Nor does a pod whose clock is still on the day before.
        assert!(fix("2026-12-23T23:59:59Z").is_err());
    }

    #[test]
    fn pause_stops_fixes_and_merges_until_resume() {
        let db = Database::open_memory().unwrap();
        let config = Config::default();
        set_paused(&db, true).unwrap();
        let since = status(&config, &db).paused_since.unwrap();
        for why in [may_fix(&config, &db).err(), may_merge(&config, &db).err()] {
            let why = why.unwrap().to_string();
            assert!(
                why.contains("paused") && why.contains("wshm resume"),
                "{why}"
            );
        }
        assert_eq!(count(&db, Action::Fix), 0);
        // Pausing again keeps the date.
        set_paused(&db, true).unwrap();
        assert_eq!(status(&config, &db).paused_since, Some(since));

        set_paused(&db, false).unwrap();
        assert!(!status(&config, &db).paused);
        may_fix(&config, &db).unwrap().keep();
        may_merge(&config, &db).unwrap().keep();
    }

    #[test]
    fn unreadable_pause_state_counts_as_paused() {
        let config = Config::default();
        // Not a state wshm wrote: `resume` repairs it.
        let db = Database::open_memory().unwrap();
        db.set_app_setting(PAUSE_KEY, "false").unwrap();
        assert!(may_fix(&config, &db).is_err());
        assert!(may_merge(&config, &db).is_err());
        let s = status(&config, &db);
        assert!(s.paused && !s.readable);
        set_paused(&db, false).unwrap();
        assert!(may_fix(&config, &db).is_ok());

        // The database does not answer. Its error stays out of the reason.
        db.with_conn(|c| Ok(c.execute_batch("DROP TABLE app_settings")?))
            .unwrap();
        let why = may_fix(&config, &db).err().unwrap().to_string();
        assert!(why.contains("acts as paused"), "{why}");
        assert!(!why.contains("app_settings"), "{why}");
        assert!(may_merge(&config, &db).is_err());
        assert!(status(&config, &db).paused);
        assert!(set_paused(&db, true).is_err());
    }

    #[test]
    fn unreadable_count_only_matters_with_a_limit() {
        let db = Database::open_memory().unwrap();
        db.set_app_setting(Action::Fix.key(), "x").unwrap();
        assert!(may_fix(&config(5, 0), &db).is_err());
        assert!(may_fix(&config(0, 0), &db).is_ok());
        assert_eq!(status(&config(5, 0), &db).fixes.today, None);
    }

    /// Two connections to one database file (two pods), several fixes each.
    #[test]
    fn concurrent_reservations_never_pass_the_limit() {
        let dir = std::env::temp_dir().join(format!("wshm-auto-{:032x}", rand::random::<u128>()));
        let path = dir.join("state.db");
        let pods = [
            Database::open_path(&path).unwrap(),
            Database::open_path(&path).unwrap(),
        ];
        let config = config(5, 0);
        let kept = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for i in 0..16 {
                let (db, config, kept) = (&pods[i % 2], &config, &kept);
                s.spawn(move || {
                    // A slot given back can be taken by another thread.
                    drop(may_fix(config, db));
                    if let Ok(slot) = may_fix(config, db) {
                        slot.keep();
                        kept.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        });
        let kept = kept.load(Ordering::SeqCst);
        assert!((1..=5).contains(&kept), "{kept}");
        assert_eq!(count(&pods[0], Action::Fix) as usize, kept);
        // The free slots are still there, and no more than that.
        for _ in kept..5 {
            may_fix(&config, &pods[1]).unwrap().keep();
        }
        assert!(may_fix(&config, &pods[0]).is_err());
        drop(pods);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
