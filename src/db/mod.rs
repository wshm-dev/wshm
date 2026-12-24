pub mod backend;
pub mod diagrams;
pub mod events;
pub mod history;
pub mod injection;
pub mod issues;
pub mod licenses;
pub mod merged;
pub mod pulls;
pub mod repro;
pub mod reviews;
pub mod runs;
pub mod schema;
pub mod search;
pub mod settings;
pub mod status;
pub mod sync;
pub mod triage;
pub mod usage;

pub use search::{sanitize_query, SearchHit};
pub use usage::{UsageByKind, UsageCounts};

pub use backend::DatabaseBackend;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use crate::config::Config;

/// Parse labels JSON from DB, logging a warning on corrupt data.
pub fn parse_labels_json(json_str: &str) -> Vec<String> {
    serde_json::from_str(json_str).unwrap_or_else(|_| {
        tracing::warn!("Corrupt labels JSON in DB, defaulting to empty");
        Vec::new()
    })
}

pub struct Database {
    conn: Mutex<Connection>,
    /// Second, read-only connection: in WAL mode it neither waits for a write
    /// nor blocks it, so the dashboard answers while a sync is stored. `None`
    /// in memory, or where the disk does not support WAL.
    reader: Option<Mutex<Connection>>,
}

/// Rows per transaction of the batch upserts: other writers (webhooks) get
/// their turn in between.
const BATCH_ROWS: usize = 200;

/// Run `f`, which may hold the thread, without stalling the other tasks: a
/// multi-thread runtime moves them to another thread first.
fn blocking<T>(f: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(h) if h.runtime_flavor() == RuntimeFlavor::MultiThread => tokio::task::block_in_place(f),
        _ => f(),
    }
}

impl Database {
    pub fn open(config: &Config) -> Result<Self> {
        let db_path = config.wshm_dir.join("state.db");
        Self::open_path(&db_path)
    }

    pub fn open_path(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let conn = Connection::open(path)
            .with_context(|| format!("Failed to open database: {}", path.display()))?;

        let journal: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;")?;

        let mut db = Self {
            conn: Mutex::new(conn),
            reader: None,
        };

        db.migrate()?;
        if journal == "wal" {
            let reader = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            reader.busy_timeout(Duration::from_secs(5))?;
            db.reader = Some(Mutex::new(reader));
        }
        Ok(db)
    }

    pub fn open_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;

        let db = Self {
            conn: Mutex::new(conn),
            reader: None,
        };

        db.migrate()?;
        Ok(db)
    }

    fn migrate(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        // Seconds on a large database: another process opening it (the CLI
        // next to the daemon) waits for the end.
        conn.busy_timeout(Duration::from_secs(120))?;
        let result = schema::run_migrations(&conn);
        conn.busy_timeout(Duration::from_secs(5))?;
        result
    }

    pub fn with_conn<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T>,
    {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        f(&conn)
    }

    /// Like [`Self::with_conn`], for queries that only read. Sees all that was
    /// committed before the call.
    pub fn with_read<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T>,
    {
        let conn = self.reader.as_ref().unwrap_or(&self.conn);
        let conn = conn.lock().unwrap_or_else(|e| e.into_inner());
        f(&conn)
    }

    /// Store `items`, [`BATCH_ROWS`] per transaction. A failure keeps the
    /// batches already stored: the caller moves its sync cursor at the end.
    fn in_batches<T>(
        &self,
        items: &[T],
        store: impl Fn(&Connection, &T) -> Result<()>,
    ) -> Result<()> {
        blocking(|| {
            for (i, batch) in items.chunks(BATCH_ROWS).enumerate() {
                if i > 0 {
                    // `Mutex` is not fair: without a pause this thread takes
                    // it back before a waiting one wakes up.
                    std::thread::sleep(Duration::from_millis(1));
                }
                self.with_conn(|conn| {
                    let tx = conn.unchecked_transaction()?;
                    for item in batch {
                        store(&tx, item)?;
                    }
                    Ok(tx.commit()?)
                })?;
            }
            Ok(())
        })
    }

    /// Wipe every triage result and PR analysis. Used by the `revert` flow.
    /// Lives here (rather than in the revert pipeline) so the same operation
    /// is available to any `DatabaseBackend` impl.
    pub fn clear_triage_and_analyses(&self) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM triage_results", [])?;
            conn.execute("DELETE FROM pr_analyses", [])?;
            Ok(())
        })
    }
}

/// Open a database backend based on the config.
///
/// OSS only ships the SQLite backend. The PostgreSQL backend is provided
/// by wshm-pro for self-hosted enterprise deployments. Setting
/// `database.provider = "postgresql"` in OSS is rejected with a clear
/// error.
pub fn open_backend(config: &Config) -> Result<Box<dyn DatabaseBackend>> {
    let provider = config
        .database
        .as_ref()
        .map(|d| d.provider.as_str())
        .unwrap_or("sqlite");

    match provider {
        "postgresql" | "postgres" => {
            anyhow::bail!(
                "PostgreSQL backend is a wshm-pro feature. \
                 Use the SQLite backend in OSS, or upgrade to wshm-pro."
            );
        }
        _ => {
            let db = Database::open(config)?;
            Ok(Box::new(db))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FileDb {
        db: Database,
        dir: std::path::PathBuf,
    }

    impl FileDb {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("wshm-db-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let db = Database::open_path(&dir.join("state.db")).unwrap();
            Self { db, dir }
        }
    }

    impl Drop for FileDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn issues(numbers: std::ops::RangeInclusive<u64>) -> Vec<issues::Issue> {
        numbers
            .map(|number| issues::Issue {
                number,
                title: format!("issue {number}"),
                body: None,
                state: "open".into(),
                labels: vec![],
                author: None,
                created_at: "2026-01-01T00:00:00Z".into(),
                updated_at: "2026-01-01T00:00:00Z".into(),
                reactions_plus1: 0,
                reactions_total: 0,
            })
            .collect()
    }

    /// With one connection this would wait for itself forever.
    #[test]
    fn reads_answer_during_a_write() {
        let f = FileDb::new("read");
        f.db.batch_upsert_issues(&issues(1..=1)).unwrap();
        f.db.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute("DELETE FROM issues", [])?;
            assert_eq!(f.db.get_open_issues()?.len(), 1);
            assert_eq!(f.db.status_counts(None)?.open_issues, 1);
            Ok(tx.commit()?)
        })
        .unwrap();
        assert!(f.db.get_open_issues().unwrap().is_empty());
    }

    #[test]
    fn the_read_connection_cannot_write() {
        let f = FileDb::new("readonly");
        let write = |conn: &Connection| Ok(conn.execute("DELETE FROM issues", [])?);
        assert!(f.db.with_read(write).is_err());
        assert!(f.db.with_conn(write).is_ok());
    }

    /// `block_in_place` panics in some contexts: store from each kind.
    #[test]
    fn batches_are_stored_from_any_runtime() {
        let f = FileDb::new("batch");
        let db = std::sync::Arc::new(Database::open_path(&f.dir.join("state.db")).unwrap());
        let last = BATCH_ROWS as u64 * 2 + 1;
        db.batch_upsert_issues(&issues(1..=last)).unwrap();
        let one = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        one.block_on(async { db.batch_upsert_issues(&issues(last + 1..=last + 1)) })
            .unwrap();
        let many = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        many.block_on(async {
            db.batch_upsert_issues(&issues(last + 2..=last + 2))
                .unwrap();
            let task = std::sync::Arc::clone(&db);
            tokio::spawn(async move { task.batch_upsert_issues(&issues(last + 3..=last + 3)) })
                .await
                .unwrap()
                .unwrap();
            let task = std::sync::Arc::clone(&db);
            tokio::task::spawn_blocking(move || {
                task.batch_upsert_issues(&issues(last + 4..=last + 4))
            })
            .await
            .unwrap()
            .unwrap();
        });
        assert_eq!(f.db.get_open_issues().unwrap().len() as u64, last + 4);
    }
}
