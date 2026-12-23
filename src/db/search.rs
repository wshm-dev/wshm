//! Cross-entity full-text search backed by SQLite FTS5.
//!
//! The `search_fts` virtual table is populated by triggers in
//! [`crate::db::schema`]. Each row carries a `kind` discriminator
//! (issue / pull / triage / comment) so the same query can return hits
//! from any source. Results are ordered by FTS5's BM25 rank — most
//! relevant first.
//!
//! Per-repo storage means the search handler in `wshm-pro` iterates
//! every configured repo's `Database` and merges results.

use anyhow::Result;
use rusqlite::params;
use serde::Serialize;

use crate::db::Database;

#[derive(Clone, Debug, Serialize)]
pub struct SearchHit {
    /// One of `"issue"`, `"pull"`, `"triage"`, `"comment"`.
    pub kind: String,
    /// Issue / PR number (for `comment`, the parent issue's number).
    pub number: u64,
    /// Issue or PR title. Empty for `comment` rows.
    pub title: String,
    /// Short snippet around the matched terms (FTS5 `snippet()`): raw issue /
    /// PR / comment text with `<mark>` markers. It is not escaped, so a client
    /// must render it as text, never as HTML.
    pub snippet: String,
    /// Updated/acted/created timestamp depending on kind.
    pub updated_at: String,
    /// BM25 rank — lower is better; included for caller-side sort
    /// merges across repos.
    pub rank: f64,
}

impl Database {
    /// Run an FTS5 search over the local repo's `search_fts` table.
    ///
    /// `query` is interpreted as an FTS5 MATCH expression. To search
    /// for a literal phrase, the caller should wrap it in double
    /// quotes (`"foo bar"`). The handler in wshm-pro takes care of
    /// escaping user input.
    ///
    /// Returns at most `limit` hits ordered by rank ascending (best
    /// first). `limit` is clamped to [1, 500] internally to bound
    /// per-repo cost — the caller paginates the merged result set.
    pub fn search_fts(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        let limit = limit.clamp(1, 500);
        self.with_read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT kind, number, title,
                        snippet(search_fts, -1, '<mark>', '</mark>', '…', 16) AS snip,
                        updated_at,
                        bm25(search_fts) AS rank
                 FROM search_fts
                 WHERE search_fts MATCH ?1
                 ORDER BY rank ASC
                 LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![query, limit as i64], |r| {
                    let number: i64 = r.get(1)?;
                    Ok(SearchHit {
                        kind: r.get(0)?,
                        number: number as u64,
                        title: r.get::<_, String>(2)?,
                        snippet: r.get::<_, String>(3)?,
                        updated_at: r.get(4)?,
                        rank: r.get(5)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Search for what a user typed. A number (`5586`, `#5586`) lists the issue
    /// or PR of that number first, then the texts that mention it.
    pub fn search_text(&self, input: &str, limit: usize) -> Result<Vec<SearchHit>> {
        let Some(query) = sanitize_query(input) else {
            return Ok(Vec::new());
        };
        let mut hits = match as_number(input) {
            Some(n) => self.find_number(n)?,
            None => Vec::new(),
        };
        let found = hits.len();
        for hit in self.search_fts(&query, limit)? {
            let known = |h: &SearchHit| h.kind == hit.kind && h.number == hit.number;
            if !hits[..found].iter().any(known) {
                hits.push(hit);
            }
        }
        hits.truncate(limit.clamp(1, 500));
        Ok(hits)
    }

    fn find_number(&self, number: u32) -> Result<Vec<SearchHit>> {
        self.with_read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT 'issue', number, title, substr(COALESCE(body, ''), 1, 160), updated_at
                 FROM issues WHERE number = ?1
                 UNION ALL
                 SELECT 'pull', number, title, substr(COALESCE(body, ''), 1, 160), updated_at
                 FROM pull_requests WHERE number = ?1",
            )?;
            let rows = stmt
                .query_map([number], |r| {
                    Ok(SearchHit {
                        kind: r.get(0)?,
                        number: r.get(1)?,
                        title: r.get(2)?,
                        snippet: r.get(3)?,
                        updated_at: r.get(4)?,
                        // Before any BM25 rank, also once merged with other repos.
                        rank: -1e9,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }
}

/// Turn what a user typed into a safe FTS5 MATCH expression, `None` when it
/// has nothing to search for.
///
/// Each word is quoted, so FTS5 never reads it as syntax (`#`, `-`, `.`, `/`,
/// `AND`, `NEAR`…), and is a prefix: `hermes` finds `hermes-agent`. In quotes
/// `README.md` means `readme` followed by `md*`. All the words must match.
pub fn sanitize_query(input: &str) -> Option<String> {
    let words: Vec<String> = input
        .split(|c: char| {
            c.is_whitespace() || c.is_control() || matches!(c, '"' | '(' | ')' | '*' | '\'' | ':')
        })
        // FTS5 matches nothing for a word without any letter or digit.
        .filter(|w| w.contains(char::is_alphanumeric))
        .map(|w| format!("\"{w}\"*"))
        .collect();
    (!words.is_empty()).then(|| words.join(" AND "))
}

/// The number in `5586` or `#5586`.
fn as_number(input: &str) -> Option<u32> {
    let input = input.trim();
    input.strip_prefix('#').unwrap_or(input).parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Database, DatabaseBackend};

    #[test]
    fn sanitize_quotes_each_word() {
        for (input, expected) in [
            ("hermes agent", Some("\"hermes\"* AND \"agent\"*")),
            ("README.md", Some("\"README.md\"*")),
            (
                "a\"b c(d) NOT*x",
                Some("\"a\"* AND \"b\"* AND \"c\"* AND \"d\"* AND \"NOT\"* AND \"x\"*"),
            ),
            ("fix & test", Some("\"fix\"* AND \"test\"*")),
            ("   ", None),
            ("\"", None),
            ("# - . / *", None),
        ] {
            assert_eq!(sanitize_query(input).as_deref(), expected, "{input}");
        }
    }

    fn db_with(issues: &[(u64, &str)]) -> Database {
        let db = Database::open_memory().unwrap();
        db.with_conn(|conn| {
            for (number, title) in issues {
                conn.execute(
                    "INSERT INTO issues (number, title, created_at, updated_at)
                     VALUES (?1, ?2, '2026', '2026')",
                    params![*number as i64, title],
                )?;
            }
            Ok(())
        })
        .unwrap();
        db
    }

    #[test]
    fn search_text_accepts_anything_typed() {
        let db = db_with(&[
            (1, "Fix the README.md typo"),
            (2, "the rtk-rewrite hook"),
            (3, "CVE-2025-1234 in openssl"),
            (4, "crash in src/db/search.rs"),
            (5, "near and or not"),
        ]);
        for (input, expected) in [
            ("README.md", vec![1]),
            ("readme.m", vec![1]),
            ("rtk-rewrite", vec![2]),
            ("rtk-rew", vec![2]),
            ("cve-2025-", vec![3]),
            ("src/db/search.rs", vec![4]),
            ("db/search", vec![4]),
            ("crash src/", vec![4]),
            ("AND", vec![5]),
            ("OR NOT", vec![5]),
            ("NEAR(near and, 2)", vec![]),
            ("NEAR(near and)", vec![5]),
            ("\"rtk-rewrite\"", vec![2]),
            ("\"rtk", vec![2]),
            ("hoo*", vec![2]),
            ("title:hook", vec![]),
            ("^hook + {-", vec![2]),
            ("hook\0", vec![2]),
            ("", vec![]),
            ("\"\"", vec![]),
            ("*", vec![]),
        ] {
            let hits = db.search_text(input, 10).expect(input);
            let numbers: Vec<u64> = hits.iter().map(|h| h.number).collect();
            assert_eq!(numbers, expected, "{input:?}");
        }
    }

    #[test]
    fn search_text_lists_the_numbered_item_first() {
        let db = db_with(&[
            (1, "5586 5586 5586"),
            (5586, "crash of 5586"),
            (7, "see #5586"),
        ]);
        for input in ["5586", "#5586", " #5586 "] {
            let hits = db.search_text(input, 10).unwrap();
            assert_eq!(hits[0].number, 5586, "{input}");
            assert!(hits[0].rank < hits[1].rank);
            let mut numbers: Vec<u64> = hits.iter().map(|h| h.number).collect();
            numbers.sort_unstable();
            assert_eq!(numbers, [1, 7, 5586], "{input}");
        }
        assert_eq!(db.search_text("5586", 1).unwrap().len(), 1);
        assert!(db
            .search_text("99999999999999999999", 10)
            .unwrap()
            .is_empty());
    }

    /// `ai::related` keeps hyphens in its terms: one of them must not make
    /// the whole search fail.
    #[test]
    fn related_search_accepts_hyphens() {
        let db = db_with(&[(2, "the rtk-rewrite hook"), (3, "scheduler")]);
        let terms = ["rtk-rewrite".to_string(), "scheduler".to_string()];
        let hits = DatabaseBackend::search_related(&db, &terms, 10).unwrap();
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn search_fts_finds_issue_title() -> Result<()> {
        let db = Database::open_memory()?;
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO issues (number, title, body, state, labels, author,
                                     created_at, updated_at, reactions_plus1, reactions_total)
                 VALUES (42, 'Add hermes agent support', 'Could you wire it like Claude Code?',
                         'open', '[]', 'someone', '2026-05-06T12:00:00Z',
                         '2026-05-06T12:00:00Z', 0, 0)",
                [],
            )?;
            Ok(())
        })?;

        let q = sanitize_query("hermes").unwrap();
        let hits = db.search_fts(&q, 10)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].kind, "issue");
        assert_eq!(hits[0].number, 42);
        assert!(hits[0].snippet.contains("hermes") || hits[0].snippet.contains("<mark>"));
        Ok(())
    }
}
