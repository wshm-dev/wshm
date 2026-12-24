//! Step and route conditions (`when = { ... }`).
//!
//! Every listed condition must hold. An empty condition always holds. A
//! failing condition yields a human-readable reason, recorded as the skip
//! reason of the step.

use serde::{Deserialize, Serialize};

use super::{ItemKind, RunContext};

/// Forge ids accepted by `forges`.
pub const FORGES: &[&str] = &["github", "gitlab", "gitea", "forgejo", "azure-devops"];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    /// Only on issues, or only on PRs. On a step this is a scope: a step of
    /// the other item kind is left out of the run instead of being skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<ItemKind>,
    /// Repo toggles (`[repos.features]`) that must all be on, e.g.
    /// `["triage_issues"]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
    /// Apply the repo's `[repos.features.filters]`: skip_authors, and
    /// triage_only/skip_labels + triage_max_age_days on issues, or
    /// target_branches on PRs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub repo_filters: bool,
    /// The item carries at least one of these labels (case-insensitive).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels_any: Vec<String>,
    /// The item carries none of these labels (case-insensitive).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels_none: Vec<String>,
    /// The item author is one of these logins (case-insensitive).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<String>,
    /// The item author is none of these logins (case-insensitive).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip_authors: Vec<String>,
    /// The repo is on one of these forges.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forges: Vec<String>,
    /// PR only: at least one changed path matches one of these globs
    /// (`*` within a segment, `**` across segments, `?` one char).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// PR only: the risk tier (low, medium, high) is one of these: the tier
    /// of the run's `risk` step when it ran, else the PR analysis risk level.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub risk: Vec<String>,
    /// The repo slug (`owner/name`) matches one of these globs. Mostly
    /// useful on routes of a shared (global) config.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos: Vec<String>,
}

impl Condition {
    pub fn is_empty(&self) -> bool {
        *self == Condition::default()
    }
}

/// Names of the boolean repo toggles, read from the serialized
/// `RepoFeatures` so a new toggle is usable here without code change.
pub fn known_features() -> Vec<String> {
    let v = serde_json::to_value(crate::config::RepoFeatures::default()).unwrap_or_default();
    let mut out: Vec<String> = v
        .as_object()
        .map(|o| {
            o.iter()
                .filter(|(_, v)| v.is_boolean())
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

fn feature_on(features: &crate::config::RepoFeatures, name: &str) -> bool {
    serde_json::to_value(features)
        .ok()
        .and_then(|v| v.get(name).and_then(|b| b.as_bool()))
        .unwrap_or(false)
}

/// Glob → anchored regex (`**` any depth, `*` one segment, `?` one char).
pub fn glob_regex(glob: &str) -> Result<regex::Regex, String> {
    if glob.trim().is_empty() {
        return Err("empty glob".into());
    }
    let mut re = String::from("^");
    let chars: Vec<char> = glob.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' if chars.get(i + 1) == Some(&'*') => {
                if chars.get(i + 2) == Some(&'/') {
                    re.push_str("(?:.*/)?");
                    i += 3;
                } else {
                    re.push_str(".*");
                    i += 2;
                }
                continue;
            }
            '*' => re.push_str("[^/]*"),
            '?' => re.push_str("[^/]"),
            c => re.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    re.push('$');
    regex::Regex::new(&re).map_err(|e| format!("invalid glob '{glob}': {e}"))
}

fn glob_any(globs: &[String], text: &str) -> bool {
    globs
        .iter()
        .filter_map(|g| glob_regex(g).ok())
        .any(|re| re.is_match(text))
}

/// Non-fatal problems: unknown toggles in `features`. They evaluate to
/// false (the step is skipped) instead of failing the config, so a toggle
/// renamed by an upgrade cannot stop a repo from booting.
pub fn warnings(c: &Condition) -> Vec<String> {
    let known = known_features();
    c.features
        .iter()
        .filter(|f| !known.contains(f))
        .map(|f| {
            format!(
                "unknown feature '{f}' in when.features, evaluates to false (known: {})",
                known.join(", ")
            )
        })
        .collect()
}

/// Static validation of a condition (forge ids, globs, empty values).
/// Unknown feature names are only [`warnings`].
pub fn validate(c: &Condition) -> Result<(), String> {
    for f in &c.forges {
        if !FORGES.contains(&f.as_str()) {
            return Err(format!(
                "unknown forge '{f}' in when.forges (known: {})",
                FORGES.join(", ")
            ));
        }
    }
    for g in c.paths.iter().chain(&c.repos) {
        glob_regex(g)?;
    }
    if c.item == Some(ItemKind::Issue) && (!c.paths.is_empty() || !c.risk.is_empty()) {
        return Err("when.paths and when.risk only apply to PRs".into());
    }
    let empty = |v: &[String]| v.iter().any(|s| s.trim().is_empty());
    if empty(&c.labels_any)
        || empty(&c.labels_none)
        || empty(&c.authors)
        || empty(&c.skip_authors)
        || empty(&c.risk)
    {
        return Err("empty value in a when list".into());
    }
    Ok(())
}

fn has_label(labels: &[String], wanted: &str) -> bool {
    labels.iter().any(|l| l.eq_ignore_ascii_case(wanted))
}

/// Whether what `c` reads about the item is known. When it is not, an unmet
/// condition says nothing about the item.
pub async fn facts_known(c: &Condition, ctx: &RunContext) -> bool {
    let item = !c.labels_any.is_empty()
        || !c.labels_none.is_empty()
        || !c.authors.is_empty()
        || !c.skip_authors.is_empty();
    if item && ctx.item_info().await.is_none() {
        return false;
    }
    if !c.paths.is_empty() && ctx.changed_paths().await.is_err() {
        return false;
    }
    if c.risk.is_empty() || ctx.state().risk.is_some() {
        return true;
    }
    ctx.item
        .number
        .is_some_and(|n| matches!(ctx.db.get_pr_analysis(n), Ok(Some(_))))
}

/// Evaluate `c` for the run's item. `Ok(())` when every condition holds,
/// `Err(reason)` with the first one that does not.
pub async fn evaluate(c: &Condition, ctx: &RunContext) -> Result<(), String> {
    if let Some(item) = c.item {
        if item != ctx.item.kind {
            return Err(format!("only runs on {}", item.as_str()));
        }
    }
    if !c.repos.is_empty() && !glob_any(&c.repos, &ctx.config.repo_slug()) {
        return Err(format!("repo {} not in when.repos", ctx.config.repo_slug()));
    }
    if !c.forges.is_empty() {
        let forge = crate::git_provider::provider_id(&ctx.config);
        if !c.forges.iter().any(|f| f == forge) {
            return Err(format!("forge {forge} not in when.forges"));
        }
    }
    if !c.features.is_empty() {
        let known = known_features();
        for f in &c.features {
            if !known.contains(f) {
                return Err(format!("unknown feature '{f}' (treated as off)"));
            }
            if !feature_on(&ctx.features, f) {
                return Err(format!("{f} disabled"));
            }
        }
    }
    if c.repo_filters {
        repo_filters(ctx)?;
    }

    let needs_item = !c.labels_any.is_empty()
        || !c.labels_none.is_empty()
        || !c.authors.is_empty()
        || !c.skip_authors.is_empty();
    if needs_item {
        let info = ctx
            .item_info()
            .await
            .ok_or_else(|| format!("{} not found", ctx.item))?;
        if !c.labels_any.is_empty() && !c.labels_any.iter().any(|w| has_label(&info.labels, w)) {
            return Err(format!(
                "none of the labels {} on {}",
                c.labels_any.join(", "),
                ctx.item
            ));
        }
        if let Some(l) = c.labels_none.iter().find(|w| has_label(&info.labels, w)) {
            return Err(format!("label '{l}' on {}", ctx.item));
        }
        let author = info.author.as_deref().unwrap_or("");
        if !c.authors.is_empty() && !c.authors.iter().any(|a| a.eq_ignore_ascii_case(author)) {
            return Err(format!("author '{author}' not in when.authors"));
        }
        if c.skip_authors
            .iter()
            .any(|a| a.eq_ignore_ascii_case(author))
        {
            return Err(format!("author '{author}' in when.skip_authors"));
        }
    }

    if !c.risk.is_empty() || !c.paths.is_empty() {
        if ctx.item.kind != ItemKind::Pr {
            return Err("when.paths / when.risk only apply to PRs".into());
        }
        let n = ctx.item.number.ok_or("no PR number")?;
        if !c.risk.is_empty() {
            let from_step = ctx
                .state()
                .risk
                .as_ref()
                .map(|r| r.tier.as_str().to_string());
            let risk = match from_step {
                Some(r) => r,
                None => ctx
                    .db
                    .get_pr_analysis(n)
                    .ok()
                    .flatten()
                    .map(|a| a.risk_level)
                    .ok_or("no risk level yet (PR not analyzed, no risk step)")?,
            };
            if !c.risk.iter().any(|r| r.eq_ignore_ascii_case(&risk)) {
                return Err(format!("risk '{risk}' not in when.risk"));
            }
        }
        if !c.paths.is_empty() {
            let paths = ctx.changed_paths().await?;
            if !paths.iter().any(|p| glob_any(&c.paths, p)) {
                return Err("no changed path matches when.paths".into());
            }
        }
    }
    Ok(())
}

/// The repo filters as the event processor applied them before the engine:
/// read from the DB copy of the item (refreshed by the sync step), and only
/// when the item is cached.
fn repo_filters(ctx: &RunContext) -> Result<(), String> {
    let Some(n) = ctx.item.number else {
        return Ok(());
    };
    let f = &ctx.features.filters;
    match ctx.item.kind {
        ItemKind::Issue => {
            if let Ok(Some(issue)) = ctx.db.get_issue(n) {
                if f.is_author_skipped(issue.author.as_deref()) {
                    return Err(format!(
                        "author '{}' in skip_authors",
                        issue.author.as_deref().unwrap_or("?")
                    ));
                }
                if !f.issue_labels_pass_triage(&issue.labels) {
                    return Err("labels filter".into());
                }
                if !f.issue_age_ok(&issue.created_at) {
                    return Err(format!("older than {} days", f.triage_max_age_days));
                }
            }
        }
        ItemKind::Pr => {
            if let Ok(Some(pr)) = ctx.db.get_pull(n) {
                if f.is_author_skipped(pr.author.as_deref()) {
                    return Err(format!(
                        "author '{}' in skip_authors",
                        pr.author.as_deref().unwrap_or("?")
                    ));
                }
                if !f.branch_allowed(pr.base_ref.as_deref()) {
                    return Err(format!(
                        "base '{}' not in target_branches",
                        pr.base_ref.as_deref().unwrap_or("?")
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Every path a unified diff touches: the new path of each file, then its
/// old one when it differs (rename, copy). Both sides count: a rule on a
/// path (risk tier, `always_human`, `when.paths`) must see a file leaving
/// that path as well as one arriving, or renaming a protected file out of
/// its directory would look like a change to the destination only.
///
/// Read from the `diff --git` header and from the `rename` / `copy` /
/// `---` / `+++` lines that follow it. Paths git quotes (non-ASCII,
/// special characters) are unquoted. A header that cannot be read yields
/// its raw text, so the file still counts as changed.
pub fn diff_paths(diff: &str) -> Vec<String> {
    fn push(out: &mut Vec<String>, p: &str) {
        if !p.is_empty() && p != "/dev/null" && !out.iter().any(|x| x == p) {
            out.push(p.to_string());
        }
    }
    let mut out = Vec::new();
    // Between a `diff --git` line and the first hunk: the only place where
    // the header lines below are not file content.
    let mut in_header = false;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            in_header = true;
            match header_paths(rest) {
                Some((old, new)) => {
                    push(&mut out, &new);
                    push(&mut out, &old);
                }
                None => push(&mut out, rest.trim()),
            }
        } else if line.starts_with("@@") {
            in_header = false;
        } else if in_header {
            for prefix in ["rename from ", "rename to ", "copy from ", "copy to "] {
                if let Some(p) = line.strip_prefix(prefix) {
                    push(&mut out, &unquote_git_path(p.trim()));
                }
            }
            for (prefix, side) in [("--- ", "a/"), ("+++ ", "b/")] {
                if let Some(p) = line.strip_prefix(prefix) {
                    if let Some(p) = unquote_git_path(p.trim()).strip_prefix(side) {
                        push(&mut out, p);
                    }
                }
            }
        }
    }
    out
}

/// `(old, new)` paths of the text after `diff --git `: `a/x b/y`, each side
/// possibly quoted.
fn header_paths(rest: &str) -> Option<(String, String)> {
    let rest = rest.trim();
    let (a, b) = if rest.starts_with('"') {
        // The closing quote of the first path: the first one not escaped.
        let mut end = None;
        let mut escaped = false;
        for (i, c) in rest.char_indices().skip(1) {
            match c {
                '\\' if !escaped => escaped = true,
                '"' if !escaped => {
                    end = Some(i);
                    break;
                }
                _ => escaped = false,
            }
        }
        let end = end?;
        (&rest[..=end], rest[end + 1..].trim_start())
    } else {
        // The old path ends where the new one (` b/`, or ` "b/`) starts.
        let cut = rest.find(" \"b/").or_else(|| rest.find(" b/"))?;
        (&rest[..cut], &rest[cut + 1..])
    };
    let a = unquote_git_path(a.trim());
    let b = unquote_git_path(b.trim());
    Some((
        a.strip_prefix("a/")?.to_string(),
        b.strip_prefix("b/")?.to_string(),
    ))
}

/// A path as git prints it in a diff: as is, or between double quotes
/// with C escapes (`\303\251` for the bytes of a non-ASCII character).
fn unquote_git_path(s: &str) -> String {
    let Some(inner) = s.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return s.to_string();
    };
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' || i + 1 == bytes.len() {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
        match bytes[i] {
            b'0'..=b'7' => {
                let mut v = 0u32;
                let mut n = 0;
                while n < 3 && i < bytes.len() && (b'0'..=b'7').contains(&bytes[i]) {
                    v = v * 8 + u32::from(bytes[i] - b'0');
                    i += 1;
                    n += 1;
                }
                out.push(v as u8);
                continue;
            }
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'a' => out.push(7),
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'v' => out.push(11),
            other => out.push(other),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipelines::engine::tests_support::{ctx_with, seed_issue, seed_pull};

    #[test]
    fn globs() {
        let m = |g: &str, t: &str| glob_regex(g).unwrap().is_match(t);
        assert!(m("docs/**", "docs/a/b.md"));
        assert!(m("**/*.md", "README.md"));
        assert!(m("**/*.md", "a/b/c.md"));
        assert!(m("*.md", "README.md"));
        assert!(!m("*.md", "docs/README.md"));
        assert!(m("src/?.rs", "src/a.rs"));
        assert!(!m("src/?.rs", "src/ab.rs"));
        assert!(m("wshm-dev/*", "wshm-dev/wshm"));
        assert!(!m("a.b", "axb"), "dots are literal");
        assert!(glob_regex("").is_err());
    }

    #[test]
    fn diff_paths_parsing() {
        let diff = "diff --git a/src/x.rs b/src/x.rs\n+a\ndiff --git a/old.md b/new.md\n";
        assert_eq!(diff_paths(diff), ["src/x.rs", "new.md", "old.md"]);
    }

    #[test]
    fn diff_paths_keep_both_sides_and_read_quoted_paths() {
        // A pure rename has no hunk: the path left behind still counts.
        let rename = "diff --git a/.github/CODEOWNERS b/docs/CODEOWNERS.md\n\
                      similarity index 100%\n\
                      rename from .github/CODEOWNERS\n\
                      rename to docs/CODEOWNERS.md\n";
        assert_eq!(
            diff_paths(rename),
            ["docs/CODEOWNERS.md", ".github/CODEOWNERS"]
        );
        let copy = "diff --git a/src/a.rs b/docs/a.txt\ncopy from src/a.rs\ncopy to docs/a.txt\n";
        assert_eq!(diff_paths(copy), ["docs/a.txt", "src/a.rs"]);
        let deleted = "diff --git a/gone.rs b/gone.rs\ndeleted file mode 100644\n\
                       --- a/gone.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n";
        assert_eq!(diff_paths(deleted), ["gone.rs"]);
        // Quoted by git: non-ASCII bytes as octal escapes, on both sides or
        // on one, and in the rename lines.
        let quoted = "diff --git \"a/caf\\303\\251.txt\" \"b/caf\\303\\251.txt\"\n\
                      --- \"a/caf\\303\\251.txt\"\n+++ \"b/caf\\303\\251.txt\"\n\
                      @@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(diff_paths(quoted), ["café.txt"]);
        let moved = "diff --git a/src/auth/key.rs \"b/docs/cl\\303\\251 \\\"x\\\".txt\"\n\
                     rename from src/auth/key.rs\n\
                     rename to \"docs/cl\\303\\251 \\\"x\\\".txt\"\n";
        assert_eq!(diff_paths(moved), ["docs/clé \"x\".txt", "src/auth/key.rs"]);
        // File content that looks like a header line is not a path.
        let content = "diff --git a/a.md b/a.md\n--- a/a.md\n+++ b/a.md\n@@ -1,3 +1,3 @@\n\
                       -rename from .github/CODEOWNERS\n+rename to x\n\
                       rename to y\n--- a/z\n";
        assert_eq!(diff_paths(content), ["a.md"]);
        // A header that cannot be read still counts as a changed file.
        assert_eq!(diff_paths("diff --git something odd\n"), ["something odd"]);
    }

    #[test]
    fn known_features_lists_toggles() {
        let k = known_features();
        for f in [
            "collect_issues",
            "collect_prs",
            "triage_issues",
            "analyze_prs",
            "review_prs",
            "auto_pr",
            "auto_merge",
        ] {
            assert!(k.contains(&f.to_string()), "{f}");
        }
        assert!(!k.contains(&"filters".to_string()));
    }

    #[tokio::test]
    async fn evaluate_features_item_and_labels() {
        let features = crate::config::RepoFeatures {
            triage_issues: true,
            ..Default::default()
        };
        let ctx = ctx_with(ItemKind::Issue, Some(7), features);
        seed_issue(&ctx, 7, &["Bug", "area/x"], "alice");

        let ok = |c: Condition| {
            let ctx = &ctx;
            async move { evaluate(&c, ctx).await }
        };
        assert!(ok(Condition::default()).await.is_ok());
        assert!(ok(Condition {
            features: vec!["triage_issues".into()],
            ..Default::default()
        })
        .await
        .is_ok());
        assert_eq!(
            ok(Condition {
                features: vec!["analyze_prs".into()],
                ..Default::default()
            })
            .await
            .unwrap_err(),
            "analyze_prs disabled"
        );
        assert!(ok(Condition {
            item: Some(ItemKind::Pr),
            ..Default::default()
        })
        .await
        .is_err());
        assert!(ok(Condition {
            labels_any: vec!["bug".into()],
            ..Default::default()
        })
        .await
        .is_ok());
        assert!(ok(Condition {
            labels_none: vec!["BUG".into()],
            ..Default::default()
        })
        .await
        .is_err());
        assert!(ok(Condition {
            authors: vec!["bob".into()],
            ..Default::default()
        })
        .await
        .is_err());
        assert!(ok(Condition {
            skip_authors: vec!["Alice".into()],
            ..Default::default()
        })
        .await
        .is_err());
        assert!(ok(Condition {
            forges: vec!["github".into()],
            ..Default::default()
        })
        .await
        .is_ok());
        assert!(ok(Condition {
            forges: vec!["gitlab".into()],
            ..Default::default()
        })
        .await
        .is_err());
        assert!(ok(Condition {
            risk: vec!["high".into()],
            ..Default::default()
        })
        .await
        .is_err());
    }

    #[tokio::test]
    async fn repo_filters_match_legacy_gates() {
        let mut features = crate::config::RepoFeatures::default();
        features.filters.skip_authors = vec!["bot".into()];
        features.filters.target_branches = vec!["main".into()];
        let c = Condition {
            repo_filters: true,
            ..Default::default()
        };

        let ctx = ctx_with(ItemKind::Issue, Some(1), features.clone());
        // Not cached: passes (the legacy gate only ran on a cached item).
        assert!(evaluate(&c, &ctx).await.is_ok());
        seed_issue(&ctx, 1, &[], "bot");
        assert!(evaluate(&c, &ctx)
            .await
            .unwrap_err()
            .contains("skip_authors"));

        let ctx = ctx_with(ItemKind::Pr, Some(2), features);
        seed_pull(&ctx, 2, "human", "dev");
        assert!(evaluate(&c, &ctx)
            .await
            .unwrap_err()
            .contains("target_branches"));
        seed_pull(&ctx, 2, "human", "main");
        assert!(evaluate(&c, &ctx).await.is_ok());
    }

    #[tokio::test]
    async fn risk_condition_reads_analysis() {
        let ctx = ctx_with(ItemKind::Pr, Some(3), Default::default());
        seed_pull(&ctx, 3, "a", "main");
        let c = Condition {
            risk: vec!["high".into()],
            ..Default::default()
        };
        assert!(evaluate(&c, &ctx)
            .await
            .unwrap_err()
            .contains("not analyzed"));
        ctx.db
            .upsert_pr_analysis(&crate::db::pulls::PrAnalysisRow {
                pr_number: 3,
                summary: "s".into(),
                risk_level: "high".into(),
                pr_type: "feature".into(),
                review_notes: None,
                domains: Vec::new(),
                analyzed_at: chrono::Utc::now().to_rfc3339(),
                content_hash: None,
            })
            .unwrap();
        assert!(evaluate(&c, &ctx).await.is_ok());
    }

    #[test]
    fn validate_rejects_bad_values() {
        assert!(validate(&Condition {
            forges: vec!["svn".into()],
            ..Default::default()
        })
        .is_err());
        assert!(validate(&Condition {
            item: Some(ItemKind::Issue),
            paths: vec!["a".into()],
            ..Default::default()
        })
        .is_err());
        assert!(validate(&Condition {
            labels_any: vec![" ".into()],
            ..Default::default()
        })
        .is_err());
    }
}
