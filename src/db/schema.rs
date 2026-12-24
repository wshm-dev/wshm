use anyhow::Result;
use rusqlite::{Connection, TransactionBehavior};

pub fn run_migrations(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS issues (
            number      INTEGER PRIMARY KEY,
            title       TEXT NOT NULL,
            body        TEXT,
            state       TEXT NOT NULL DEFAULT 'open',
            labels      TEXT NOT NULL DEFAULT '[]',
            author      TEXT,
            created_at  TEXT NOT NULL,
            updated_at  TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS pull_requests (
            number      INTEGER PRIMARY KEY,
            title       TEXT NOT NULL,
            body        TEXT,
            state       TEXT NOT NULL DEFAULT 'open',
            labels      TEXT NOT NULL DEFAULT '[]',
            author      TEXT,
            head_sha    TEXT,
            base_sha    TEXT,
            head_ref    TEXT,
            base_ref    TEXT,
            mergeable   INTEGER,
            ci_status   TEXT,
            created_at  TEXT NOT NULL,
            updated_at  TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS comments (
            id            INTEGER PRIMARY KEY,
            issue_number  INTEGER NOT NULL,
            body          TEXT NOT NULL,
            author        TEXT,
            created_at    TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS labels (
            name        TEXT PRIMARY KEY,
            color       TEXT,
            description TEXT
        );

        CREATE TABLE IF NOT EXISTS triage_results (
            issue_number    INTEGER PRIMARY KEY,
            category        TEXT NOT NULL,
            confidence      REAL NOT NULL,
            priority        TEXT,
            summary         TEXT,
            suggested_labels TEXT NOT NULL DEFAULT '[]',
            is_duplicate_of INTEGER,
            is_simple_fix   INTEGER NOT NULL DEFAULT 0,
            relevant_files  TEXT NOT NULL DEFAULT '[]',
            acted_at        TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS pr_analyses (
            pr_number     INTEGER PRIMARY KEY,
            summary       TEXT NOT NULL,
            risk_level    TEXT NOT NULL,
            pr_type       TEXT NOT NULL,
            review_notes  TEXT,
            analyzed_at   TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS pr_reviews (
            pr_number        INTEGER PRIMARY KEY,
            result_json      TEXT NOT NULL,
            posted_to_github INTEGER NOT NULL DEFAULT 0,
            content_hash     TEXT,
            reviewed_at      TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS sync_log (
            table_name     TEXT PRIMARY KEY,
            last_synced_at TEXT NOT NULL,
            etag           TEXT
        );

        CREATE TABLE IF NOT EXISTS webhook_events (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            event_type   TEXT NOT NULL,
            action       TEXT NOT NULL,
            number       INTEGER,
            payload      TEXT NOT NULL,
            status       TEXT NOT NULL DEFAULT 'pending',
            error        TEXT,
            received_at  TEXT NOT NULL,
            processed_at TEXT
        );

        CREATE TABLE IF NOT EXISTS app_settings (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS llm_invocations (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            kind        TEXT NOT NULL,
            model       TEXT,
            occurred_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
        );
        CREATE INDEX IF NOT EXISTS idx_llm_invocations_kind_at
          ON llm_invocations (kind, occurred_at);
        DROP INDEX IF EXISTS idx_llm_invocations_at;

        CREATE TABLE IF NOT EXISTS pr_diagrams (
            pr_number   INTEGER PRIMARY KEY,
            diff_hash   TEXT NOT NULL,
            head_sha    TEXT,
            gen_hash    TEXT NOT NULL,
            graph_json  TEXT NOT NULL,
            page_target TEXT,
            page_key    TEXT,
            page_url    TEXT,
            page_token  TEXT,
            page_bytes  INTEGER NOT NULL DEFAULT 0,
            is_private  INTEGER NOT NULL DEFAULT 0,
            created_at  TEXT NOT NULL,
            updated_at  TEXT NOT NULL,
            page_hash   TEXT
        );

        CREATE INDEX IF NOT EXISTS idx_issues_state ON issues(state);
        CREATE INDEX IF NOT EXISTS idx_pulls_state ON pull_requests(state);
        CREATE INDEX IF NOT EXISTS idx_pulls_state_updated ON pull_requests(state, updated_at DESC);
        CREATE INDEX IF NOT EXISTS idx_comments_issue ON comments(issue_number);
        CREATE INDEX IF NOT EXISTS idx_webhook_status ON webhook_events(status);
        CREATE INDEX IF NOT EXISTS idx_triage_acted_at ON triage_results(acted_at);
        ",
    )?;

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS change_events (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            kind        TEXT NOT NULL,
            number      INTEGER NOT NULL,
            field       TEXT NOT NULL,
            old_value   TEXT,
            new_value   TEXT,
            source      TEXT NOT NULL,
            actor       TEXT,
            observed_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_change_events_lookup ON change_events(kind, number, observed_at DESC);
        CREATE INDEX IF NOT EXISTS idx_change_events_source ON change_events(source, observed_at DESC);
        CREATE INDEX IF NOT EXISTS idx_change_events_time ON change_events(observed_at DESC);
        CREATE INDEX IF NOT EXISTS idx_change_events_field ON change_events(field, observed_at DESC);
        ",
    )?;

    // Automatic bug-report reproduction results (#229), append-only.
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS repro_runs (
            id               INTEGER PRIMARY KEY AUTOINCREMENT,
            issue_number     INTEGER NOT NULL,
            outcome          TEXT NOT NULL,
            reason           TEXT NOT NULL DEFAULT '',
            dedupe_key       TEXT NOT NULL,
            issue_hash       TEXT NOT NULL,
            head_sha         TEXT,
            default_branch   TEXT,
            command          TEXT,
            files_json       TEXT NOT NULL DEFAULT '[]',
            expected_failure TEXT,
            output           TEXT,
            exit_code        INTEGER,
            missing_info     TEXT NOT NULL DEFAULT '[]',
            comment_posted   INTEGER NOT NULL DEFAULT 0,
            test_pr          INTEGER,
            created_at       TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_repro_runs_issue ON repro_runs(issue_number, id DESC);
        CREATE INDEX IF NOT EXISTS idx_repro_runs_time ON repro_runs(created_at);
        ",
    )?;
    // Pipeline run tracking (see `db::runs`).
    conn.execute_batch(crate::db::runs::SQLITE_DDL)?;
    conn.execute_batch(crate::db::injection::CREATE_TABLE)?;

    // Migration: pr_diagrams from early builds stored the page HTML; the
    // page is now rendered on request and only its size is kept.
    if conn
        .prepare("SELECT page_bytes FROM pr_diagrams LIMIT 0")
        .is_err()
    {
        conn.execute_batch(
            "ALTER TABLE pr_diagrams ADD COLUMN page_bytes INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    if conn
        .prepare("SELECT page_hash FROM pr_diagrams LIMIT 0")
        .is_err()
    {
        conn.execute_batch("ALTER TABLE pr_diagrams ADD COLUMN page_hash TEXT;")?;
    }

    // Migration: add reactions columns to issues
    let has_reactions: bool = conn
        .prepare("SELECT reactions_plus1 FROM issues LIMIT 0")
        .is_ok();
    if !has_reactions {
        conn.execute_batch(
            "
            ALTER TABLE issues ADD COLUMN reactions_plus1 INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE issues ADD COLUMN reactions_total INTEGER NOT NULL DEFAULT 0;
            ",
        )?;
    }

    // Composite index covering the WHERE state='open' filter + the
    // ORDER BY reactions_total DESC used by get_issues_needing_triage and
    // get_untriaged_issues, so the scan no longer forces a full-table sort.
    // Created here (after the reactions columns exist) rather than in the
    // initial batch above, where reactions_total may not yet be present.
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_issues_state_reactions
         ON issues(state, reactions_total DESC);",
    )?;

    // Migration: add review state to pull_requests (backs the "To Validate"
    // review-radar view: ready-to-merge / awaiting-re-review buckets).
    let has_review_decision: bool = conn
        .prepare("SELECT review_decision FROM pull_requests LIMIT 0")
        .is_ok();
    if !has_review_decision {
        conn.execute_batch(
            "ALTER TABLE pull_requests ADD COLUMN review_decision TEXT;
             ALTER TABLE pull_requests ADD COLUMN review_decision_at TEXT;",
        )?;
    }

    // Migration: add 👍 (+1) reaction count to pull_requests (sizes the PR
    // node in the label graph). Filled by the set_pull_reactions sync pass.
    let has_pull_reactions: bool = conn
        .prepare("SELECT reactions_plus1 FROM pull_requests LIMIT 0")
        .is_ok();
    if !has_pull_reactions {
        conn.execute_batch(
            "ALTER TABLE pull_requests ADD COLUMN reactions_plus1 INTEGER NOT NULL DEFAULT 0;",
        )?;
    }

    // Migration: add the merge date to pull_requests. Filled by the
    // sync_merge_dates pass; NULL for a PR closed without a merge.
    if conn
        .prepare("SELECT merged_at FROM pull_requests LIMIT 0")
        .is_err()
    {
        conn.execute_batch("ALTER TABLE pull_requests ADD COLUMN merged_at TEXT;")?;
    }

    // Migration: add content_hash to triage_results and pr_analyses (for LLM call deduplication)
    let has_triage_hash: bool = conn
        .prepare("SELECT content_hash FROM triage_results LIMIT 0")
        .is_ok();
    if !has_triage_hash {
        conn.execute_batch("ALTER TABLE triage_results ADD COLUMN content_hash TEXT;")?;
    }

    let has_pr_hash: bool = conn
        .prepare("SELECT content_hash FROM pr_analyses LIMIT 0")
        .is_ok();
    if !has_pr_hash {
        conn.execute_batch("ALTER TABLE pr_analyses ADD COLUMN content_hash TEXT;")?;
    }

    // Migration: add `domains` (JSON array) to pr_analyses + triage_results —
    // the "grand domains" the AI review tags each PR/issue with (codex, bun…).
    let has_pr_domains: bool = conn
        .prepare("SELECT domains FROM pr_analyses LIMIT 0")
        .is_ok();
    if !has_pr_domains {
        conn.execute_batch(
            "ALTER TABLE pr_analyses ADD COLUMN domains TEXT NOT NULL DEFAULT '[]';",
        )?;
    }
    let has_triage_domains: bool = conn
        .prepare("SELECT domains FROM triage_results LIMIT 0")
        .is_ok();
    if !has_triage_domains {
        conn.execute_batch(
            "ALTER TABLE triage_results ADD COLUMN domains TEXT NOT NULL DEFAULT '[]';",
        )?;
    }
    // Migration: add suggested_actions to triage_results
    let has_suggested_actions: bool = conn
        .prepare("SELECT suggested_actions FROM triage_results LIMIT 0")
        .is_ok();
    if !has_suggested_actions {
        conn.execute_batch(
            "ALTER TABLE triage_results ADD COLUMN suggested_actions TEXT NOT NULL DEFAULT '[]';",
        )?;
    }

    // One-shot migration: recompute every existing triage_results.content_hash
    // with the new label-free formula. Without this, an upgrading pod would
    // see hash mismatches on every previously-triaged issue and burn AI
    // credits re-triaging them all on first boot.
    let triage_hash_v2_done: bool = conn
        .query_row(
            "SELECT 1 FROM sync_log WHERE table_name = '__triage_hash_v2_migrated'",
            [],
            |_| Ok(()),
        )
        .is_ok();
    if !triage_hash_v2_done {
        let tx = conn.unchecked_transaction()?;
        {
            let mut select = tx.prepare(
                "SELECT t.issue_number, i.title, i.body
                 FROM triage_results t JOIN issues i ON t.issue_number = i.number
                 WHERE t.content_hash IS NOT NULL",
            )?;
            let rows: Vec<(i64, String, Option<String>)> = select
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut update =
                tx.prepare("UPDATE triage_results SET content_hash = ?1 WHERE issue_number = ?2")?;
            for (issue_number, title, body) in rows {
                let new_hash = compute_issue_hash(&title, body.as_deref());
                update.execute(rusqlite::params![new_hash, issue_number])?;
            }
        }
        tx.execute(
            "INSERT INTO sync_log (table_name, last_synced_at, etag)
             VALUES ('__triage_hash_v2_migrated', CURRENT_TIMESTAMP, NULL)",
            [],
        )?;
        tx.commit()?;
    }

    // License storage. Single-row table (CHECK id = 1) so the active
    // license survives pod restarts and PVC-mounted file truncation —
    // the previous on-disk `~/.wshm/license.jwt` would silently vanish
    // when an `fs::write` got interrupted, leaving the daemon unable to
    // re-activate without operator intervention.
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS licenses (
            id                INTEGER PRIMARY KEY CHECK (id = 1),
            jwt               TEXT NOT NULL,
            license_key       TEXT,
            plan              TEXT,
            activated_at      TEXT NOT NULL,
            activated_by      TEXT,
            expires_at        TEXT,
            last_validated_at TEXT
        );
        ",
    )?;

    install_search_fts(conn)?;

    Ok(())
}

/// Triggers that keep `search_fts` (one row per issue, PR, triage result and
/// comment) in sync with its source tables.
///
/// The rowid is derived from the source row: `number * 4 + kind`, or
/// `id * 4 + 3` for a comment. FTS5 has no index on its columns, so finding a
/// row by `kind` and `number` reads the whole table.
const FTS_TRIGGERS: &str = "
    CREATE TRIGGER search_fts_issues_ai
    AFTER INSERT ON issues BEGIN
        INSERT INTO search_fts(rowid, kind, number, title, body, extra, updated_at)
        VALUES(NEW.number * 4, 'issue', NEW.number, NEW.title, COALESCE(NEW.body, ''),
               COALESCE(NEW.labels, ''), NEW.updated_at);
    END;
    CREATE TRIGGER search_fts_issues_au
    AFTER UPDATE OF number, title, body, labels, updated_at ON issues
    WHEN OLD.number IS NOT NEW.number OR OLD.title IS NOT NEW.title
      OR OLD.body IS NOT NEW.body OR OLD.labels IS NOT NEW.labels
      OR OLD.updated_at IS NOT NEW.updated_at
    BEGIN
        DELETE FROM search_fts WHERE rowid = OLD.number * 4;
        INSERT INTO search_fts(rowid, kind, number, title, body, extra, updated_at)
        VALUES(NEW.number * 4, 'issue', NEW.number, NEW.title, COALESCE(NEW.body, ''),
               COALESCE(NEW.labels, ''), NEW.updated_at);
    END;
    CREATE TRIGGER search_fts_issues_ad
    AFTER DELETE ON issues BEGIN
        DELETE FROM search_fts WHERE rowid = OLD.number * 4;
    END;

    CREATE TRIGGER search_fts_pulls_ai
    AFTER INSERT ON pull_requests BEGIN
        INSERT INTO search_fts(rowid, kind, number, title, body, extra, updated_at)
        VALUES(NEW.number * 4 + 1, 'pull', NEW.number, NEW.title, COALESCE(NEW.body, ''),
               COALESCE(NEW.labels, ''), NEW.updated_at);
    END;
    CREATE TRIGGER search_fts_pulls_au
    AFTER UPDATE OF number, title, body, labels, updated_at ON pull_requests
    WHEN OLD.number IS NOT NEW.number OR OLD.title IS NOT NEW.title
      OR OLD.body IS NOT NEW.body OR OLD.labels IS NOT NEW.labels
      OR OLD.updated_at IS NOT NEW.updated_at
    BEGIN
        DELETE FROM search_fts WHERE rowid = OLD.number * 4 + 1;
        INSERT INTO search_fts(rowid, kind, number, title, body, extra, updated_at)
        VALUES(NEW.number * 4 + 1, 'pull', NEW.number, NEW.title, COALESCE(NEW.body, ''),
               COALESCE(NEW.labels, ''), NEW.updated_at);
    END;
    CREATE TRIGGER search_fts_pulls_ad
    AFTER DELETE ON pull_requests BEGIN
        DELETE FROM search_fts WHERE rowid = OLD.number * 4 + 1;
    END;

    CREATE TRIGGER search_fts_triage_ai
    AFTER INSERT ON triage_results BEGIN
        INSERT INTO search_fts(rowid, kind, number, title, body, extra, updated_at)
        VALUES(NEW.issue_number * 4 + 2, 'triage', NEW.issue_number, COALESCE(NEW.summary, ''),
               COALESCE(NEW.summary, ''), NEW.category, NEW.acted_at);
    END;
    CREATE TRIGGER search_fts_triage_au
    AFTER UPDATE ON triage_results BEGIN
        DELETE FROM search_fts WHERE rowid = OLD.issue_number * 4 + 2;
        INSERT INTO search_fts(rowid, kind, number, title, body, extra, updated_at)
        VALUES(NEW.issue_number * 4 + 2, 'triage', NEW.issue_number, COALESCE(NEW.summary, ''),
               COALESCE(NEW.summary, ''), NEW.category, NEW.acted_at);
    END;
    CREATE TRIGGER search_fts_triage_ad
    AFTER DELETE ON triage_results BEGIN
        DELETE FROM search_fts WHERE rowid = OLD.issue_number * 4 + 2;
    END;

    -- Comments: `number` is the issue, so a click-through opens the issue.
    CREATE TRIGGER search_fts_comments_ai
    AFTER INSERT ON comments BEGIN
        INSERT INTO search_fts(rowid, kind, number, title, body, extra, updated_at)
        VALUES(NEW.id * 4 + 3, 'comment', NEW.issue_number, '', NEW.body,
               COALESCE(NEW.author, ''), NEW.created_at);
    END;
    CREATE TRIGGER search_fts_comments_au
    AFTER UPDATE ON comments BEGIN
        DELETE FROM search_fts WHERE rowid = OLD.id * 4 + 3;
        INSERT INTO search_fts(rowid, kind, number, title, body, extra, updated_at)
        VALUES(NEW.id * 4 + 3, 'comment', NEW.issue_number, '', NEW.body,
               COALESCE(NEW.author, ''), NEW.created_at);
    END;
    CREATE TRIGGER search_fts_comments_ad
    AFTER DELETE ON comments BEGIN
        DELETE FROM search_fts WHERE rowid = OLD.id * 4 + 3;
    END;
";

/// Row of `sync_log` set once the index uses the rowids of [`FTS_TRIGGERS`].
const FTS_SENTINEL: &str = "__search_fts_rowid_v2";

fn has_sentinel(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sync_log WHERE table_name = ?1",
        [name],
        |_| Ok(()),
    )
    .is_ok()
}

/// Create the search index, or rebuild once the one of 0.34.2 and before, whose
/// rowids are arbitrary.
fn install_search_fts(conn: &Connection) -> Result<()> {
    if has_sentinel(conn, FTS_SENTINEL) {
        return Ok(());
    }
    if !has_sentinel(conn, "__search_fts_backfilled") {
        return build_search_fts(conn);
    }
    let path = conn.path().unwrap_or_default().to_string();
    let start = std::time::Instant::now();
    tracing::info!("Rebuilding the search index of {path} (once, seconds on a large repository)");
    match build_search_fts(conn) {
        Ok(()) => tracing::info!(
            "Search index rebuilt in {:.1}s",
            start.elapsed().as_secs_f64()
        ),
        // Rolled back: the old index still works, only slower.
        Err(e) => tracing::warn!("Search index not rebuilt, retrying at the next start: {e:#}"),
    }
    Ok(())
}

fn build_search_fts(conn: &Connection) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if has_sentinel(&tx, FTS_SENTINEL) {
        return Ok(()); // built by another process while this one waited
    }
    for table in ["issues", "pulls", "triage", "comments"] {
        for event in ["ai", "au", "ad"] {
            tx.execute_batch(&format!(
                "DROP TRIGGER IF EXISTS search_fts_{table}_{event};"
            ))?;
        }
    }
    tx.execute_batch(
        "
        DROP TABLE IF EXISTS search_fts;
        CREATE VIRTUAL TABLE search_fts USING fts5(
            kind        UNINDEXED,
            number      UNINDEXED,
            title,
            body,
            extra,
            updated_at  UNINDEXED,
            tokenize    = 'porter unicode61 remove_diacritics 1'
        );
        INSERT INTO search_fts(rowid, kind, number, title, body, extra, updated_at)
        SELECT number * 4, 'issue', number, title, COALESCE(body, ''),
               COALESCE(labels, ''), updated_at
        FROM issues;
        INSERT INTO search_fts(rowid, kind, number, title, body, extra, updated_at)
        SELECT number * 4 + 1, 'pull', number, title, COALESCE(body, ''),
               COALESCE(labels, ''), updated_at
        FROM pull_requests;
        INSERT INTO search_fts(rowid, kind, number, title, body, extra, updated_at)
        SELECT issue_number * 4 + 2, 'triage', issue_number, COALESCE(summary, ''),
               COALESCE(summary, ''), category, acted_at
        FROM triage_results;
        INSERT INTO search_fts(rowid, kind, number, title, body, extra, updated_at)
        SELECT id * 4 + 3, 'comment', issue_number, '', body,
               COALESCE(author, ''), created_at
        FROM comments;
        ",
    )?;
    tx.execute_batch(FTS_TRIGGERS)?;
    // `__search_fts_backfilled` stops an older binary from filling it again.
    tx.execute(
        "INSERT OR REPLACE INTO sync_log (table_name, last_synced_at)
         VALUES ('__search_fts_backfilled', CURRENT_TIMESTAMP), (?1, CURRENT_TIMESTAMP)",
        [FTS_SENTINEL],
    )?;
    tx.commit()?;
    Ok(())
}

/// Compute a stable content hash for an issue (title + body only).
///
/// Labels are intentionally excluded: when the bot applies labels itself
/// it would otherwise see a hash mismatch on the next cycle and re-triage
/// the same issue forever (see `__triage_hash_v2_migrated` migration).
pub fn compute_issue_hash(title: &str, body: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(title.as_bytes());
    hasher.update(b"\n");
    hasher.update(body.unwrap_or("").as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Compute a stable content hash for a PR (title + body + head commit).
/// Labels are not part of it, for the reason given in [`compute_issue_hash`];
/// the parameter stays for the callers outside this crate.
pub fn compute_pr_hash(
    title: &str,
    body: Option<&str>,
    head_sha: Option<&str>,
    _labels: &[String],
) -> String {
    pr_hash(title, body, head_sha, &[])
}

/// Whether `stored` is the hash of this PR. The hashes stored up to 0.34
/// covered the labels: still accepted, so an upgrade does not analyze every
/// open PR again.
pub fn pr_hash_matches(
    stored: Option<&str>,
    title: &str,
    body: Option<&str>,
    head_sha: Option<&str>,
    labels: &[String],
) -> bool {
    stored.is_some_and(|h| {
        h == pr_hash(title, body, head_sha, &[]) || h == pr_hash(title, body, head_sha, labels)
    })
}

fn pr_hash(title: &str, body: Option<&str>, head_sha: Option<&str>, labels: &[String]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(title.as_bytes());
    hasher.update(b"\n");
    hasher.update(body.unwrap_or("").as_bytes());
    hasher.update(b"\n");
    hasher.update(head_sha.unwrap_or("").as_bytes());
    hasher.update(b"\n");
    let mut sorted_labels: Vec<&String> = labels.iter().collect();
    sorted_labels.sort();
    for label in sorted_labels {
        hasher.update(label.as_bytes());
        hasher.update(b",");
    }
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_migrations_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        run_migrations(&conn).unwrap();
        run_migrations(&conn).unwrap(); // should not fail
    }

    #[test]
    fn test_compute_issue_hash_ignores_labels() {
        let h1 = compute_issue_hash("title", Some("body"));
        let h2 = compute_issue_hash("title", Some("body"));
        assert_eq!(h1, h2);
        // The hash is now independent of any caller-side label set — the
        // function no longer accepts labels at all, so this test simply
        // pins the stability of the new (title, body) signature.
        let h3 = compute_issue_hash("title", Some("different"));
        assert_ne!(h1, h3);
    }

    #[test]
    fn pr_hash_ignores_labels_and_accepts_the_former_formula() {
        let (none, labels) = (Vec::new(), vec!["bug".to_string()]);
        let hash = |title, sha, l: &[String]| compute_pr_hash(title, Some("b"), Some(sha), l);
        assert_eq!(hash("t", "s", &none), hash("t", "s", &labels));
        assert_ne!(hash("t", "s", &none), hash("t", "other", &none));
        assert_ne!(hash("t", "s", &none), hash("other", "s", &none));

        let matches = |stored: &str, sha, l: &[String]| {
            pr_hash_matches(Some(stored), "t", Some("b"), Some(sha), l)
        };
        let former = pr_hash("t", Some("b"), Some("s"), &labels);
        assert!(matches(&former, "s", &labels));
        assert!(!matches(&former, "s", &none));
        assert!(!matches(&former, "other", &labels));
        assert!(matches(&hash("t", "s", &none), "s", &labels));
        assert!(!pr_hash_matches(None, "t", Some("b"), Some("s"), &none));
    }

    #[test]
    fn test_triage_hash_v2_migration_recomputes_existing() {
        let conn = Connection::open_in_memory().unwrap();
        run_migrations(&conn).unwrap();

        // Seed an issue and a triage row whose content_hash was computed
        // with the OLD (title+body+labels) formula — simulate by inserting
        // an arbitrary placeholder.
        conn.execute(
            "INSERT INTO issues (number, title, body, state, labels, created_at, updated_at)
             VALUES (1, 't', 'b', 'open', '[\"bug\"]', '2026-01-01', '2026-01-01')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO triage_results (issue_number, category, confidence, acted_at, content_hash)
             VALUES (1, 'bug', 0.9, '2026-01-01', 'OLD_HASH_PLACEHOLDER')",
            [],
        )
        .unwrap();

        // Clear the sentinel so the migration runs again on next call.
        conn.execute(
            "DELETE FROM sync_log WHERE table_name = '__triage_hash_v2_migrated'",
            [],
        )
        .unwrap();

        run_migrations(&conn).unwrap();

        let stored: String = conn
            .query_row(
                "SELECT content_hash FROM triage_results WHERE issue_number = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, compute_issue_hash("t", Some("b")));
    }

    /// Differences between `search_fts` and its source tables (0 = in sync).
    fn search_index_diff(conn: &Connection) -> i64 {
        conn.query_row(
            "WITH want AS (
                 SELECT 'issue' k, number n, title t, COALESCE(body, '') b FROM issues
                 UNION ALL SELECT 'pull', number, title, COALESCE(body, '') FROM pull_requests
                 UNION ALL SELECT 'triage', issue_number, COALESCE(summary, ''), COALESCE(summary, '')
                           FROM triage_results
                 UNION ALL SELECT 'comment', issue_number, '', body FROM comments),
             have AS (SELECT kind k, number n, title t, body b FROM search_fts)
             SELECT (SELECT COUNT(*) FROM (SELECT * FROM want EXCEPT SELECT * FROM have))
                  + (SELECT COUNT(*) FROM (SELECT * FROM have EXCEPT SELECT * FROM want))
                  + ABS((SELECT COUNT(*) FROM want) - (SELECT COUNT(*) FROM have))",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// Issue, PR and triage row 5, plus two comments of issue 5.
    const ROWS: &str = "
        INSERT INTO issues (number, title, body, created_at, updated_at)
        VALUES (5, 'alpha', 'one', '2026', '2026'), (6, 'alpha', NULL, '2026', '2026');
        INSERT INTO pull_requests (number, title, body, created_at, updated_at)
        VALUES (5, 'bravo', 'two', '2026', '2026');
        INSERT INTO triage_results (issue_number, category, confidence, summary, acted_at)
        VALUES (5, 'bug', 0.9, 'charlie', '2026');
        INSERT INTO comments (id, issue_number, body, created_at)
        VALUES (1, 5, 'delta', '2026'), (2, 5, 'echo', '2026');";

    #[test]
    fn search_index_follows_every_write() {
        let conn = Connection::open_in_memory().unwrap();
        run_migrations(&conn).unwrap();
        for sql in [
            ROWS,
            "UPDATE issues SET title = 'golf' WHERE number = 5",
            "UPDATE issues SET body = 'hotel' WHERE number = 6",
            "UPDATE pull_requests SET body = NULL, ci_status = 'success'",
            "UPDATE triage_results SET summary = 'india'",
            // One comment changes: the other one of the issue stays.
            "UPDATE comments SET body = 'juliet' WHERE id = 1",
            "DELETE FROM comments WHERE id = 2",
            "DELETE FROM issues WHERE number = 5",
            "DELETE FROM pull_requests",
            "DELETE FROM triage_results",
        ] {
            conn.execute_batch(sql).unwrap();
            assert_eq!(search_index_diff(&conn), 0, "after {sql}");
        }
    }

    /// Turn a current database into one of 0.34.2: arbitrary rowids.
    fn downgrade_search_index(conn: &Connection) {
        conn.execute_batch(
            "CREATE TEMP TABLE old AS SELECT * FROM search_fts ORDER BY rowid DESC;
             DELETE FROM search_fts;
             INSERT INTO search_fts(rowid, kind, number, title, body, extra, updated_at)
             SELECT rowid + 100, * FROM old;
             DROP TABLE old;
             DELETE FROM sync_log WHERE table_name = '__search_fts_rowid_v2';",
        )
        .unwrap();
    }

    #[test]
    fn old_search_index_is_rebuilt_once() {
        let conn = Connection::open_in_memory().unwrap();
        run_migrations(&conn).unwrap();
        conn.execute_batch(ROWS).unwrap();
        downgrade_search_index(&conn);
        run_migrations(&conn).unwrap();
        run_migrations(&conn).unwrap();
        assert_eq!(search_index_diff(&conn), 0);
        conn.execute_batch("UPDATE issues SET title = 'golf'")
            .unwrap();
        assert_eq!(search_index_diff(&conn), 0);
    }

    /// Not enough disk space: the daemon still starts, with the old index.
    #[test]
    fn failed_rebuild_keeps_the_old_search_index() {
        let conn = Connection::open_in_memory().unwrap();
        run_migrations(&conn).unwrap();
        conn.execute_batch(ROWS).unwrap();
        downgrade_search_index(&conn);
        // Text the old index lacks, so that the new one needs more room.
        conn.execute_batch("DROP TRIGGER search_fts_issues_au")
            .unwrap();
        conn.execute("UPDATE issues SET body = ?1", ["kilo ".repeat(20_000)])
            .unwrap();
        let pages: i64 = conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();
        conn.pragma_update(None, "max_page_count", pages).unwrap();
        let before = search_index_diff(&conn);
        run_migrations(&conn).unwrap();
        assert!(!has_sentinel(&conn, FTS_SENTINEL));
        assert_eq!(search_index_diff(&conn), before);
    }
}
