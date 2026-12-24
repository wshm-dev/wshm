//! Backup and restore of wshm data: `state.db`, `config.toml`, `credentials`
//! and, on request, `logs/`, in a `.tar.gz`.
//!
//! `state.db` is never handled as a plain file: in WAL mode the latest rows
//! are in `state.db-wal`, and a daemon may have the database open. SQLite
//! makes the copy (`VACUUM INTO`, one consistent read) and writes a restored
//! database over the live one in one transaction (backup API), so nothing is
//! missed, no old WAL is replayed and open connections see the new content.

use anyhow::{Context, Result};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, ErrorCode, OpenFlags};
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use crate::cli::{BackupArgs, RestoreArgs};

const DB: &str = "state.db";
const FILES: [&str; 3] = [DB, "config.toml", "credentials"];
const LOCAL: &str = ".wshm";
/// How long to wait for another writer of the database.
const BUSY_TIMEOUT: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 10_000 });

/// Why a backup or a restore was refused, for callers that map it to a
/// status code. Other errors are unexpected failures.
#[derive(Debug)]
pub enum Refused {
    NotFound(String),
    /// The archive cannot be restored by this binary.
    Invalid(String),
    /// The data on this machine is in the way.
    Conflict(String),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::NotFound(m) | Self::Invalid(m) | Self::Conflict(m)) = self;
        f.write_str(m)
    }
}

impl std::error::Error for Refused {}

fn invalid(message: impl fmt::Display) -> anyhow::Error {
    Refused::Invalid(message.to_string()).into()
}

/// A `.wshm/` directory and its place in the archive: `.wshm` for the one of
/// the working directory, `repos/<slug>` for a repository kept elsewhere.
#[derive(Clone, Debug)]
pub struct DataDir {
    prefix: String,
    path: PathBuf,
}

impl DataDir {
    fn has_data(&self) -> bool {
        // An unreadable directory counts: reading it reports the error.
        FILES
            .iter()
            .any(|name| self.path.join(name).try_exists().unwrap_or(true))
    }
}

/// The `.wshm/` of the working directory, then those of `repos` (slug and
/// `.wshm/` path) that are other directories.
pub fn data_dirs<'a>(repos: impl IntoIterator<Item = (&'a str, &'a Path)>) -> Vec<DataDir> {
    dirs_from(Path::new(LOCAL), repos)
}

fn dirs_from<'a>(
    local: &Path,
    repos: impl IntoIterator<Item = (&'a str, &'a Path)>,
) -> Vec<DataDir> {
    let mut dirs = vec![DataDir {
        prefix: LOCAL.into(),
        path: local.to_path_buf(),
    }];
    let mut repos: Vec<_> = repos.into_iter().collect();
    repos.sort();
    for (slug, path) in repos {
        let real = path.canonicalize().ok();
        if real.is_none() || !dirs.iter().any(|d| d.path.canonicalize().ok() == real) {
            dirs.push(DataDir {
                prefix: format!("repos/{slug}"),
                path: path.to_path_buf(),
            });
        }
    }
    dirs
}

/// Private scratch directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(parent: &Path) -> Result<Self> {
        let dir = parent.join(format!(".backup-tmp-{:016x}", rand::random::<u64>()));
        let mut builder = fs::DirBuilder::new();
        // Must not exist yet.
        builder.recursive(false);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&dir)
            .with_context(|| format!("Cannot write in {}", parent.display()))?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ── Backup ──────────────────────────────────────────────────────────────

pub struct Created {
    pub path: PathBuf,
    pub size: u64,
    /// Names in the archive.
    pub files: Vec<String>,
}

/// CLI: back up the `.wshm/` of the working directory.
pub fn backup(args: &BackupArgs) -> Result<()> {
    if !Path::new(LOCAL).exists() {
        anyhow::bail!(".wshm/ directory not found. Run `wshm config init` first.");
    }
    let made = create(
        &data_dirs([]),
        args.output.as_deref().map(Path::new),
        args.include_logs,
    )?;
    println!(
        "Backup created: {} ({})",
        made.path.display(),
        human_size(made.size)
    );
    println!("  Files: {}", made.files.join(", "));
    println!("  Restore with: wshm restore {}", made.path.display());
    Ok(())
}

/// Write a backup of `dirs` to `output`, by default a dated file in the first
/// directory. The file appears complete or not at all.
pub fn create(dirs: &[DataDir], output: Option<&Path>, include_logs: bool) -> Result<Created> {
    match output {
        Some(path) => write_backup(dirs, path, include_logs, false),
        None => write_backup(dirs, &dated_path(&dirs[0].path, ""), include_logs, false),
    }
}

/// `keep_damaged`: store an unreadable database as raw files instead of
/// failing, so that a restore can still replace it.
fn write_backup(
    dirs: &[DataDir],
    output: &Path,
    include_logs: bool,
    keep_damaged: bool,
) -> Result<Created> {
    if !dirs.iter().any(DataDir::has_data) {
        return Err(Refused::Conflict("Nothing to back up yet.".into()).into());
    }
    let home = &dirs[0].path;
    fs::create_dir_all(home).with_context(|| format!("Cannot create {}", home.display()))?;
    let scratch = Scratch::new(home)?;
    let mut files = Vec::new();
    for dir in dirs {
        for name in FILES {
            let from = dir.path.join(name);
            if !from
                .try_exists()
                .with_context(|| format!("Cannot read {}", from.display()))?
            {
                continue;
            }
            if name != DB {
                files.push(stage(&scratch, dir, &from)?);
                continue;
            }
            let entry = format!("{}/{DB}", dir.prefix);
            match copy_db(&from, &staged_path(&scratch, &entry)?) {
                Ok(()) => files.push(entry),
                Err(e) if keep_damaged && is_damage(&e) => {
                    for suffix in ["", "-wal"] {
                        let raw = dir.path.join(format!("{DB}{suffix}"));
                        if raw.exists() {
                            let entry = format!("{entry}{suffix}.damaged");
                            fs::copy(&raw, staged_path(&scratch, &entry)?)
                                .with_context(|| format!("Cannot copy {}", raw.display()))?;
                            files.push(entry);
                        }
                    }
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("Cannot back up {}", from.display()))
                }
            }
        }
        if include_logs && dir.prefix == LOCAL {
            let mut logs = Vec::new();
            collect_files_recursive(&dir.path.join("logs"), &mut logs)?;
            for log in logs {
                files.push(stage(&scratch, dir, &log)?);
            }
        }
    }

    let parent = match output.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    // Written next to its destination, then renamed.
    let partial_dir = Scratch::new(parent)?;
    let partial = partial_dir.0.join("archive");
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    // The archive holds `credentials`.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = write_archive(options.open(&partial)?, &scratch.0, &files)
        .with_context(|| format!("Cannot write {}", output.display()))?;
    file.sync_all()?;
    let size = file.metadata()?.len();
    fs::rename(&partial, output).with_context(|| format!("Cannot create {}", output.display()))?;
    Ok(Created {
        path: output.to_path_buf(),
        size,
        files,
    })
}

/// `files` of `root` as a `.tar.gz`. The gzip stream is finished here:
/// dropping the encoder also ends it, but hides a failed write.
fn write_archive<W: Write>(out: W, root: &Path, files: &[String]) -> Result<W> {
    let gz = flate2::write::GzEncoder::new(out, flate2::Compression::default());
    let mut tar = tar::Builder::new(gz);
    for name in files {
        tar.append_path_with_name(root.join(name), name)
            .with_context(|| format!("Failed to add {name}"))?;
    }
    Ok(tar.into_inner()?.finish()?)
}

/// Consistent copy of a database other processes may be writing to. The
/// connection is read-only: closing a read-write one can fold the WAL into
/// the original.
fn copy_db(from: &Path, to: &Path) -> Result<()> {
    let conn = Connection::open_with_flags(
        from,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let to = to.to_str().context("path is not valid UTF-8")?;
    conn.execute("VACUUM INTO ?1", [to])?;
    Ok(())
}

/// Copy a file of `dir` to its archive name under `scratch`, so that the
/// archive never reads a file that is still growing. Returns the name.
fn stage(scratch: &Scratch, dir: &DataDir, from: &Path) -> Result<String> {
    let rel = from.strip_prefix(&dir.path)?;
    let rel: Vec<_> = rel.iter().map(|c| c.to_string_lossy()).collect();
    let entry = format!("{}/{}", dir.prefix, rel.join("/"));
    fs::copy(from, staged_path(scratch, &entry)?)
        .with_context(|| format!("Cannot copy {}", from.display()))?;
    Ok(entry)
}

fn staged_path(scratch: &Scratch, entry: &str) -> Result<PathBuf> {
    let path = scratch.0.join(entry);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(path)
}

/// `backup-<local time><suffix>.tar.gz` in `dir`, numbered if it is taken.
fn dated_path(dir: &Path, suffix: &str) -> PathBuf {
    let stamp = chrono::Local::now().format("%Y-%m-%d_%H%M%S");
    let mut path = dir.join(format!("backup-{stamp}{suffix}.tar.gz"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("backup-{stamp}{suffix}-{n}.tar.gz"));
        n += 1;
    }
    path
}

fn human_size(size: u64) -> String {
    if size > 1024 * 1024 {
        format!("{:.1} MB", size as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} KB", size as f64 / 1024.0)
    }
}

// ── Restore ─────────────────────────────────────────────────────────────

pub struct Restored {
    /// Archive names put in place.
    pub files: Vec<String>,
    /// Archive names left out: unknown file, or repository not tracked here.
    pub skipped: Vec<String>,
    /// Backup of what was there before; `None` when there was nothing.
    pub previous: Option<PathBuf>,
    /// `config.toml` or `credentials` changed: a daemon reads them at startup.
    pub restart_needed: bool,
}

const NOTHING_DONE: &str = "Nothing was restored";

struct Item {
    name: String,
    staged: PathBuf,
    dir: DataDir,
    live: PathBuf,
}

impl Item {
    fn is_db(&self) -> bool {
        self.live == self.dir.path.join(DB)
    }
}

/// CLI: restore a backup into the `.wshm/` of the working directory and, for
/// a backup made by a daemon, the repositories of `~/.wshm/global.toml`.
pub fn restore(args: &RestoreArgs) -> Result<()> {
    if Path::new(LOCAL).join(DB).exists() && !args.force {
        println!("WARNING: .wshm/state.db already exists.");
        println!("This will replace your current database (a backup of it is made first).");
        anyhow::bail!("Restore aborted. Use --force to confirm.");
    }
    let done = restore_into(Path::new(&args.file), &cli_dirs())?;
    if let Some(previous) = &done.previous {
        println!("Previous state saved to {}", previous.display());
    }
    println!("Restored from {}: {}", args.file, done.files.join(", "));
    if !done.skipped.is_empty() {
        println!(
            "Not restored (repository not tracked here, or unknown file): {}",
            done.skipped.join(", ")
        );
    }
    if done.restart_needed {
        println!("If a wshm daemon is running, restart it to load config.toml and credentials.");
    }
    println!("Done. Run `wshm sync` to refresh from GitHub.");
    Ok(())
}

/// Where the CLI and the TUI restore to.
pub fn cli_dirs() -> Vec<DataDir> {
    let global = crate::config::GlobalConfig::load(&crate::config::GlobalConfig::default_path())
        .unwrap_or_else(|e| {
            tracing::warn!("Repositories of the global config are ignored: {e:#}");
            Default::default()
        });
    let repos: Vec<_> = global
        .repos
        .iter()
        .map(|r| (r.slug.as_str(), r.path.join(LOCAL)))
        .collect();
    data_dirs(repos.iter().map(|(slug, path)| (*slug, path.as_path())))
}

/// Restore `archive` into `dirs`. The archive is checked in full before
/// anything is replaced, and the current state is backed up first.
pub fn restore_into(archive: &Path, dirs: &[DataDir]) -> Result<Restored> {
    if !archive.is_file() {
        let message = format!("Backup file not found: {}", archive.display());
        return Err(Refused::NotFound(message).into());
    }
    let home = &dirs[0].path;
    fs::create_dir_all(home).with_context(|| format!("Cannot create {}", home.display()))?;
    let scratch = Scratch::new(home)?;
    let (items, skipped) = unpack(archive, &scratch, dirs)
        .and_then(|found| {
            if found.0.is_empty() {
                return Err(invalid("This backup has no data for this wshm."));
            }
            found
                .0
                .iter()
                .filter(|i| i.is_db())
                .try_for_each(check_db)?;
            Ok(found)
        })
        .context(NOTHING_DONE)?;
    let (dbs, others): (Vec<&Item>, Vec<&Item>) = items.iter().partition(|i| i.is_db());

    let affected: Vec<DataDir> = dirs
        .iter()
        .filter(|d| items.iter().any(|i| i.dir.prefix == d.prefix))
        .cloned()
        .collect();
    let previous = if affected.iter().any(DataDir::has_data) {
        let logs = items.iter().any(|i| i.live.starts_with(home.join("logs")));
        let path = dated_path(home, "-before-restore");
        let made = write_backup(&affected, &path, logs, true)
            .context("The current state could not be saved first")
            .context(NOTHING_DONE)?;
        Some(made.path)
    } else {
        None
    };

    let mut files: Vec<String> = Vec::new();
    let mut restart_needed = false;
    for item in dbs.into_iter().chain(others) {
        let result = if item.is_db() {
            replace_db(&item.staged, &item.live)
        } else {
            replace_file(&item.staged, &item.live).map(|changed| restart_needed |= changed)
        };
        if let Err(e) = result {
            if files.is_empty() {
                // Nothing changed: the backup of the current state is noise.
                if let Some(path) = &previous {
                    let _ = fs::remove_file(path);
                }
                return Err(e.context(NOTHING_DONE));
            }
            let kept = match &previous {
                Some(path) => format!("; the previous state is in {}", path.display()),
                None => String::new(),
            };
            return Err(e.context(format!("Restore stopped after {}{kept}", files.join(", "))));
        }
        files.push(item.name.clone());
    }
    Ok(Restored {
        files,
        skipped,
        previous,
        restart_needed,
    })
}

/// Extract the files of `archive` that belong to `dirs` into `scratch`, and
/// list the others. An unsafe entry or a damaged archive is an error.
fn unpack(archive: &Path, scratch: &Scratch, dirs: &[DataDir]) -> Result<(Vec<Item>, Vec<String>)> {
    let damaged = |e: io::Error| invalid(format!("This backup file is damaged: {e}"));
    let file =
        fs::File::open(archive).with_context(|| format!("Cannot open {}", archive.display()))?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let (mut items, mut skipped) = (Vec::new(), Vec::new());
    for entry in tar.entries().map_err(damaged)? {
        let mut entry = entry.map_err(damaged)?;
        let path = entry.path().map_err(damaged)?.into_owned();
        let kind = entry.header().entry_type();
        // An absolute path, `..` or a link would write outside `.wshm/`.
        let mut parts = Vec::new();
        for part in path.components() {
            match part {
                Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
                Component::CurDir => {}
                _ => {
                    return Err(invalid(format!(
                        "Unsafe path in backup: {}",
                        path.display()
                    )))
                }
            }
        }
        if kind.is_dir() {
            continue;
        }
        if !kind.is_file() {
            return Err(invalid(format!(
                "Unsafe entry in backup: {}",
                path.display()
            )));
        }
        let name = parts.join("/");
        let Some((dir, rel)) = locate(&name, dirs) else {
            skipped.push(name);
            continue;
        };
        let live = dir.path.join(rel);
        if escapes(&dir.path, &live) {
            let message = format!("{} leads outside {}", live.display(), dir.path.display());
            return Err(Refused::Conflict(message).into());
        }
        let staged = staged_path(scratch, &name)?;
        let mut out = fs::File::create_new(&staged)
            .map_err(|e| invalid(format!("Cannot extract {name}: {e}")))?;
        io::copy(&mut entry, &mut out).map_err(|e| match e.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => {
                anyhow::Error::new(e).context("Cannot extract the backup")
            }
            _ => damaged(e),
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = match rel {
                "credentials" => 0o600,
                _ => entry.header().mode().map_err(damaged)? & 0o777,
            };
            fs::set_permissions(&staged, fs::Permissions::from_mode(mode))?;
        }
        items.push(Item {
            name,
            staged,
            dir: dir.clone(),
            live,
        });
    }
    // Read to the end: the gzip checksum comes last.
    io::copy(&mut tar.into_inner(), &mut io::sink()).map_err(damaged)?;
    Ok((items, skipped))
}

/// The directory an archive name belongs to, and the path in it.
fn locate<'a, 'n>(name: &'n str, dirs: &'a [DataDir]) -> Option<(&'a DataDir, &'n str)> {
    dirs.iter().find_map(|dir| {
        let rel = name.strip_prefix(&dir.prefix)?.strip_prefix('/')?;
        let known = FILES.contains(&rel) || (dir.prefix == LOCAL && rel.starts_with("logs/"));
        known.then_some((dir, rel))
    })
}

/// True when a symlink on disk sends `target` outside `root`.
fn escapes(root: &Path, target: &Path) -> bool {
    let Ok(root) = root.canonicalize() else {
        return false; // not created yet
    };
    target
        .ancestors()
        .skip(1)
        .find_map(|p| p.canonicalize().ok())
        .is_some_and(|p| !p.starts_with(&root))
}

/// Refuse a staged database that is damaged, not wshm's, or from a newer
/// version; bring an older one to the schema a running daemon expects.
fn check_db(item: &Item) -> Result<()> {
    let name = &item.name;
    let conn = Connection::open(&item.staged)?;
    let verdict = conn
        .query_row("PRAGMA integrity_check(1)", [], |r| r.get::<_, String>(0))
        .map_err(|e| invalid(format!("{name} is damaged: {e}")))?;
    if verdict != "ok" {
        return Err(invalid(format!("{name} is damaged: {verdict}")));
    }
    let found = columns(&conn)?;
    let mut known = crate::db::Database::open_memory()?.with_conn(columns)?;
    if found.is_disjoint(&known) {
        return Err(invalid(format!("{name} is not a wshm database.")));
    }
    // Columns dropped from the schema long ago may survive in both.
    if let Ok(live) = Connection::open_with_flags(&item.live, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        known.extend(columns(&live).unwrap_or_default());
    }
    if let Some(unknown) = found.difference(&known).next() {
        return Err(invalid(format!(
            "{name} was made by a newer wshm (unknown column {unknown}). Update wshm, then restore it."
        )));
    }
    crate::db::schema::run_migrations(&conn)
        .with_context(|| format!("Cannot update {name} to this version"))
}

/// `table.column` of every table, except the search index (rebuilt by the
/// migrations when its layout changes).
fn columns(conn: &Connection) -> Result<BTreeSet<String>> {
    let mut stmt = conn.prepare(
        "SELECT m.name || '.' || c.name FROM sqlite_schema m, pragma_table_info(m.name) c
         WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite%' AND m.name NOT LIKE 'search_fts%'",
    )?;
    let names = stmt.query_map([], |r| r.get(0))?;
    Ok(names.collect::<rusqlite::Result<_>>()?)
}

/// Write the content of `staged` over `live` in one transaction. Works while
/// other connections, in this process or another, have `live` open.
fn replace_db(staged: &Path, live: &Path) -> Result<()> {
    if let Some(parent) = live.parent() {
        fs::create_dir_all(parent)?;
    }
    let from = Connection::open(staged)?;
    let mut to = Connection::open(live)?;
    to.busy_timeout(BUSY_TIMEOUT)?;
    let live = live.display();
    match Backup::new(&from, &mut to).and_then(|b| b.step(-1)) {
        Ok(StepResult::Done) => Ok(()),
        Ok(_) => Err(Refused::Conflict(format!(
            "{live} is in use by another process. Try again, or stop wshm first."
        ))
        .into()),
        Err(e) => {
            let e = anyhow::Error::new(e);
            if is_damage(&e) {
                return Err(Refused::Conflict(format!(
                    "{live} is too damaged to be replaced in place. Stop wshm, move {live}, \
                     {live}-wal and {live}-shm away, then restore again."
                ))
                .into());
            }
            Err(e.context(format!("Cannot write {live}")))
        }
    }
}

fn is_damage(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<rusqlite::Error>()
            .and_then(|e| e.sqlite_error_code()),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

/// Replace `live` atomically. Returns whether its content changed.
fn replace_file(staged: &Path, live: &Path) -> Result<bool> {
    let changed = fs::read(live).ok() != Some(fs::read(staged)?);
    if let Some(parent) = live.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = live.file_name().unwrap_or_default().to_string_lossy();
    let next = live.with_file_name(format!(".{name}.restore"));
    fs::copy(staged, &next)
        .and_then(|_| fs::rename(&next, live))
        .with_context(|| format!("Cannot write {}", live.display()))?;
    Ok(changed)
}

fn collect_files_recursive(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    if dir.is_dir() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                collect_files_recursive(&path, files)?;
            } else {
                files.push(path);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::issues::Issue;
    use crate::db::Database;

    struct Tmp(PathBuf);

    impl Tmp {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("wshm-backup-{:032x}", rand::random::<u128>()));
            fs::create_dir_all(dir.join(LOCAL)).unwrap();
            Self(dir)
        }
        fn wshm(&self) -> PathBuf {
            self.0.join(LOCAL)
        }
        fn dirs(&self) -> Vec<DataDir> {
            dirs_from(&self.wshm(), [])
        }
        fn db(&self) -> Database {
            Database::open_path(&self.wshm().join(DB)).unwrap()
        }
        /// A valid archive holding one issue titled `title`.
        fn archive_with(title: &str) -> (Self, PathBuf) {
            let tmp = Self::new();
            add(&tmp.db(), 1, title);
            let path = create(&tmp.dirs(), None, false).unwrap().path;
            (tmp, path)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn add(db: &Database, number: u64, title: &str) {
        db.upsert_issue(&Issue {
            number,
            title: title.into(),
            body: None,
            state: "open".into(),
            labels: vec![],
            author: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            reactions_plus1: 0,
            reactions_total: 0,
        })
        .unwrap();
    }

    fn titles(db: &Database) -> Vec<String> {
        let mut t: Vec<_> = db.get_open_issues().unwrap();
        t.sort_by_key(|i| i.number);
        t.into_iter().map(|i| i.title).collect()
    }

    fn refused<T>(r: Result<T>) -> String {
        let e = r.err().expect("must be refused");
        match e.downcast_ref::<Refused>() {
            Some(Refused::NotFound(_)) => format!("404 {e:#}"),
            Some(Refused::Invalid(_)) => format!("422 {e:#}"),
            Some(Refused::Conflict(_)) => format!("409 {e:#}"),
            None => format!("500 {e:#}"),
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut n: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        n.sort();
        n
    }

    #[test]
    fn backup_has_the_rows_still_in_the_wal_and_leaves_the_original_alone() {
        let src = Tmp::new();
        let db = src.db();
        for n in 1..=3 {
            add(&db, n, &format!("issue {n}"));
        }
        let files = [src.wshm().join(DB), src.wshm().join("state.db-wal")];
        let before = files.clone().map(|f| fs::read(f).unwrap());
        assert!(!before[1].is_empty(), "the rows are in the WAL");

        let made = create(&src.dirs(), None, false).unwrap();
        assert_eq!(files.map(|f| fs::read(f).unwrap()), before);
        assert_eq!(made.size, fs::metadata(&made.path).unwrap().len());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&made.path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(!names(&src.wshm()).iter().any(|n| n.contains("tmp")));

        let dst = Tmp::new();
        let done = restore_into(&made.path, &dst.dirs()).unwrap();
        assert_eq!(done.previous, None);
        assert_eq!(titles(&dst.db()), ["issue 1", "issue 2", "issue 3"]);
    }

    /// The daemon's connection, a read-only one in the middle of a read and
    /// their statements stay open; the old WAL must not come back.
    #[test]
    fn restore_replaces_the_data_under_open_connections() {
        let (_src, archive) = Tmp::archive_with("from the backup");
        let live = Tmp::new();
        let db = live.db();
        for n in 1..=3 {
            add(&db, n, "current");
        }
        let path = live.wshm().join(DB);
        let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let count = |c: &Connection| -> i64 {
            c.prepare_cached("SELECT COUNT(*) FROM issues")
                .unwrap()
                .query_row([], |r| r.get(0))
                .unwrap()
        };
        reader.execute_batch("BEGIN").unwrap();
        assert_eq!(count(&reader), 3);

        let done = restore_into(&archive, &live.dirs()).unwrap();
        assert_eq!(done.files, [".wshm/state.db"]);
        assert_eq!(count(&reader), 3, "a read in progress keeps its view");
        reader.execute_batch("COMMIT").unwrap();
        assert_eq!(count(&reader), 1);
        assert_eq!(titles(&db), ["from the backup"]);
        assert_eq!(db.search_fts("backup", 5).unwrap().len(), 1);
        assert!(db.search_fts("current", 5).unwrap().is_empty());

        // Writes go on, and everything holds after a restart.
        add(&db, 2, "after");
        drop((db, reader));
        assert_eq!(titles(&live.db()), ["from the backup", "after"]);

        // The way back.
        restore_into(&done.previous.unwrap(), &live.dirs()).unwrap();
        assert_eq!(titles(&live.db()), ["current"; 3]);
    }

    #[test]
    fn restore_gives_up_when_the_database_stays_locked() {
        let (_src, archive) = Tmp::archive_with("from the backup");
        let live = Tmp::new();
        let db = live.db();
        add(&db, 1, "current");
        let writer = Connection::open(live.wshm().join(DB)).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let before = names(&live.wshm());
        let e = refused(restore_into(&archive, &live.dirs()));
        assert!(e.starts_with("409 Nothing was restored"), "{e}");
        assert_eq!(names(&live.wshm()), before);
        writer.execute_batch("ROLLBACK").unwrap();
        assert_eq!(titles(&db), ["current"]);
    }

    #[test]
    fn a_failed_write_never_passes_for_a_backup() {
        struct Full(usize);
        impl Write for Full {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    return Err(io::ErrorKind::StorageFull.into());
                }
                let n = buf.len().min(self.0);
                self.0 -= n;
                Ok(n)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let tmp = Tmp::new();
        fs::write(tmp.0.join("f"), "content").unwrap();
        let files = ["f".to_string()];
        let len = write_archive(Vec::new(), &tmp.0, &files).unwrap().len();
        for room in 0..len {
            assert!(write_archive(Full(room), &tmp.0, &files).is_err(), "{room}");
        }
        assert!(write_archive(Full(len), &tmp.0, &files).is_ok());
    }

    #[test]
    fn a_bad_archive_is_refused_before_anything_changes() {
        let (src, archive) = Tmp::archive_with("from the backup");
        let live = Tmp::new();
        let db = live.db();
        add(&db, 1, "current");
        fs::write(live.wshm().join("config.toml"), "current").unwrap();
        let before = names(&live.wshm());
        let bad = live.0.join("bad.tar.gz");
        let try_restore = || refused(restore_into(&bad, &live.dirs()));

        assert!(try_restore().starts_with("404"));
        // Cut anywhere, down to the last byte of the checksum.
        let bytes = fs::read(&archive).unwrap();
        let cuts = (0..bytes.len()).step_by(bytes.len() / 20 + 1);
        for len in cuts.chain(bytes.len() - 9..bytes.len()) {
            fs::write(&bad, &bytes[..len]).unwrap();
            let e = try_restore();
            assert!(e.starts_with("422"), "{len}: {e}");
        }
        // Valid archives, wrong databases.
        let staged = src.0.join(LOCAL).join(DB);
        let repack = |make: &dyn Fn(&Path)| {
            fs::remove_file(&staged).ok();
            make(&staged);
            let file = fs::File::create(&bad).unwrap();
            let names = [".wshm/state.db".to_string()];
            write_archive(file, &src.0, &names).unwrap();
        };
        repack(&|p| fs::write(p, "not a database, just some text").unwrap());
        assert!(try_restore().contains("damaged"));
        repack(&|p| fs::write(p, "").unwrap());
        assert!(try_restore().contains("not a wshm database"));
        repack(&|p| {
            let c = Connection::open(p).unwrap();
            c.execute_batch("CREATE TABLE issues(number, from_the_future)")
                .unwrap();
        });
        let e = try_restore();
        assert!(e.contains("newer wshm"), "{e}");
        assert!(e.contains("issues.from_the_future"), "{e}");

        assert_eq!(titles(&db), ["current"]);
        assert_eq!(names(&live.wshm()), before);
    }

    #[test]
    fn unsafe_entries_are_refused() {
        let live = Tmp::new();
        let bad = live.0.join("bad.tar.gz");
        for (name, kind) in [
            (".wshm/../../evil", tar::EntryType::Regular),
            ("/etc/evil", tar::EntryType::Regular),
            (".wshm/credentials", tar::EntryType::Symlink),
            (".wshm/config.toml", tar::EntryType::Link),
        ] {
            let mut h = tar::Header::new_gnu();
            // `set_path` refuses these names: write the raw field.
            h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            h.set_entry_type(kind);
            if !kind.is_file() {
                h.set_link_name("/etc/passwd").unwrap();
            }
            h.set_mode(0o644);
            h.set_size(0);
            h.set_cksum();
            let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            let mut tar = tar::Builder::new(gz);
            tar.append(&h, io::empty()).unwrap();
            fs::write(&bad, tar.into_inner().unwrap().finish().unwrap()).unwrap();
            let e = refused(restore_into(&bad, &live.dirs()));
            assert!(
                e.starts_with("422 Nothing was restored: Unsafe"),
                "{name}: {e}"
            );
        }
        assert!(names(&live.wshm()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_is_not_followed_out_of_wshm() {
        let src = Tmp::new();
        src.db();
        fs::create_dir_all(src.wshm().join("logs")).unwrap();
        fs::write(src.wshm().join("logs/a.log"), "x").unwrap();
        let archive = create(&src.dirs(), None, true).unwrap().path;
        let live = Tmp::new();
        fs::create_dir(live.0.join("outside")).unwrap();
        std::os::unix::fs::symlink(live.0.join("outside"), live.wshm().join("logs")).unwrap();
        assert!(refused(restore_into(&archive, &live.dirs())).contains("leads outside"));
        assert!(names(&live.0.join("outside")).is_empty());
    }

    #[test]
    fn repositories_kept_elsewhere_go_back_to_their_own_directory() {
        let (home, a, b) = (Tmp::new(), Tmp::new(), Tmp::new());
        for (tmp, title) in [(&a, "a"), (&b, "b")] {
            add(&tmp.db(), 1, title);
            fs::write(tmp.wshm().join("credentials"), title).unwrap();
        }
        let (dir_a, dir_b, dir_home) = (a.wshm(), b.wshm(), home.wshm());
        // `o/home` lives in the working directory: stored once.
        let all = [
            ("o/b", dir_b.as_path()),
            ("o/a", dir_a.as_path()),
            ("o/home", dir_home.as_path()),
        ];
        let made = create(&dirs_from(&dir_home, all), None, false).unwrap();
        assert_eq!(
            made.files,
            [
                "repos/o/a/state.db",
                "repos/o/a/credentials",
                "repos/o/b/state.db",
                "repos/o/b/credentials"
            ]
        );

        for tmp in [&a, &b] {
            add(&tmp.db(), 1, "changed");
            fs::write(tmp.wshm().join("credentials"), "changed").unwrap();
        }
        // `o/b` is no longer tracked.
        let done = restore_into(&made.path, &dirs_from(&dir_home, all[1..].to_vec())).unwrap();
        assert_eq!(done.files, ["repos/o/a/state.db", "repos/o/a/credentials"]);
        assert_eq!(
            done.skipped,
            ["repos/o/b/state.db", "repos/o/b/credentials"]
        );
        assert!(done.restart_needed);
        assert_eq!(titles(&a.db()), ["a"]);
        assert_eq!(fs::read(dir_a.join("credentials")).unwrap(), b"a");
        assert_eq!(titles(&b.db()), ["changed"]);
        assert_eq!(
            names(&home.wshm()).len(),
            2,
            "the backup and the previous state"
        );
    }

    #[test]
    fn an_older_backup_gets_the_current_schema() {
        let src = Tmp::new();
        add(&src.db(), 1, "old");
        Connection::open(src.wshm().join(DB))
            .unwrap()
            .execute_batch(
                "DROP TABLE injection_flags; ALTER TABLE pr_analyses DROP COLUMN domains",
            )
            .unwrap();
        let archive = create(&src.dirs(), None, false).unwrap().path;
        let live = Tmp::new();
        let db = live.db();
        restore_into(&archive, &live.dirs()).unwrap();
        assert_eq!(titles(&db), ["old"]);
        assert!(db.list_injection_flags().unwrap().is_empty());
        db.with_conn(|c| Ok(c.prepare("SELECT domains FROM pr_analyses").map(|_| ())?))
            .unwrap();
    }

    #[test]
    fn a_damaged_database_is_kept_aside_and_replaced() {
        let (_src, archive) = Tmp::archive_with("from the backup");
        let live = Tmp::new();
        add(&live.db(), 1, "current");
        let path = live.wshm().join(DB);
        let mut bytes = fs::read(&path).unwrap();
        bytes[4096..].fill(0xAA);
        fs::write(&path, &bytes).unwrap();
        assert!(create(&live.dirs(), None, false).is_err());

        let done = restore_into(&archive, &live.dirs()).unwrap();
        assert_eq!(titles(&live.db()), ["from the backup"]);
        let e = refused(restore_into(&done.previous.unwrap(), &live.dirs()));
        assert!(e.contains("no data"), "{e}");

        // Not even a database header: SQLite cannot take it over.
        fs::write(&path, "garbage".repeat(2000)).unwrap();
        let e = refused(restore_into(&archive, &live.dirs()));
        assert!(e.starts_with("409") && e.contains("too damaged"), "{e}");
    }
}
