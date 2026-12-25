use crate::db::backend::DatabaseBackend;
use crate::db::pulls::PullRequest;
use anyhow::Result;
use futures::StreamExt;
use serde::Serialize;
use tracing::info;

use crate::ai::backend::AiBackend;
use crate::ai::choice::Task;
use crate::ai::prompts::inline_review;
use crate::ai::schemas::{InlineComment, InlineReviewResult, ReviewStats};
use crate::cli::ReviewArgs;
use crate::config::Config;
use crate::git_provider::Forge as GhClient;
use crate::pipelines::engine::state::fingerprints;
use crate::pipelines::{review_store, truncate};

#[derive(Serialize)]
struct ReviewOutput {
    pr_number: u64,
    title: String,
    applied: bool,
    additions: usize,
    deletions: usize,
    files_changed: usize,
    review: InlineReviewResult,
}

/// What the inline review did for one PR. A failure inside the review (diff
/// fetch, AI call) is reported here rather than as an `Err`, so callers
/// keep the historical "warn and continue" behaviour while still knowing
/// it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewOutcome {
    /// `posted`: the comments are on the PR, `known` of them since an
    /// earlier review.
    Reviewed {
        comments: u32,
        posted: bool,
        known: u32,
    },
    Skipped(String),
    Failed(String),
}

/// Minimum number of files to trigger per-file chunking instead of full-diff mode.
const CHUNK_THRESHOLD_FILES: usize = 2;

/// The review a person asks for: see [`run_with`], nothing reused.
pub async fn run(
    config: &Config,
    db: &dyn DatabaseBackend,
    gh: &GhClient,
    args: &ReviewArgs,
    json: bool,
) -> Result<Vec<(u64, ReviewOutcome)>> {
    run_with(config, db, gh, args, json, true).await
}

/// Review the PR(s) of `args`. With `start_over`, every file is sent to the
/// model and every comment posted; without it (a push), the stored answers
/// that still apply are reused and only the comments not posted before are
/// posted.
///
/// Per-PR failures are logged and do not fail
/// the pass; they are returned as outcomes so the daemon's pipeline step
/// can record them.
pub async fn run_with(
    config: &Config,
    db: &dyn DatabaseBackend,
    gh: &GhClient,
    args: &ReviewArgs,
    json: bool,
    start_over: bool,
) -> Result<Vec<(u64, ReviewOutcome)>> {
    let ai = AiBackend::for_task(config, db, Task::Review).await?;
    let guard_cfg = crate::ai::guard::load(config, db);

    // Skills — standing instructions configured in Settings, same mechanism
    // triage/PR-analysis already use. Fetched once per run (constant across
    // every PR reviewed this pass) and appended to every prompt below.
    let skills = crate::config::load_skills(db);
    let skills_prompt = crate::config::skills_prompt(&skills, "review");

    let pulls = if let Some(number) = args.pr {
        match db.get_pull(number)? {
            Some(pr) => vec![pr],
            None => {
                if json {
                    println!("[]");
                } else {
                    println!("PR #{number} not found in cache. Run `wshm sync` first.");
                }
                return Ok(vec![(
                    number,
                    ReviewOutcome::Skipped("PR not found in cache".into()),
                )]);
            }
        }
    } else {
        db.get_open_pulls()?
    };

    if pulls.is_empty() {
        if json {
            println!("[]");
        } else {
            println!("No PRs to review.");
        }
        return Ok(Vec::new());
    }

    let mut results: Vec<ReviewOutput> = Vec::with_capacity(pulls.len());
    let mut outcomes: Vec<(u64, ReviewOutcome)> = Vec::with_capacity(pulls.len());

    for pr in &pulls {
        info!("Reviewing PR #{}: {}", pr.number, pr.title);

        // Fetch the raw diff
        let diff = match gh.fetch_pr_diff(pr.number).await {
            Ok(d) if !d.is_empty() => d,
            Ok(_) => {
                if !json {
                    println!("  PR #{}: empty diff, skipping.", pr.number);
                }
                outcomes.push((pr.number, ReviewOutcome::Skipped("empty diff".into())));
                continue;
            }
            Err(e) => {
                tracing::warn!("Could not fetch diff for PR #{}: {e}", pr.number);
                outcomes.push((
                    pr.number,
                    ReviewOutcome::Failed(format!("could not fetch the diff: {e}")),
                ));
                continue;
            }
        };

        // PR size warnings
        let size = compute_diff_size(&diff);
        if !json {
            print_size_warning(pr.number, &size);
        }

        let pr_body = pr.body.as_deref().unwrap_or("");
        let mut gaps = truncation_gaps(config, &diff);

        let result = if let Some(chunks) = review_chunks(config, &diff) {
            // Per-file review: better context, no truncation issues
            let files = FileReview::new(config, db, &ai, pr, &skills_prompt, chunks, start_over);
            Ok(files.run(&ai, usize::MAX, &mut gaps).await)
        } else {
            // Small PR: send full diff in one shot
            let mut user_prompt = inline_review::build_user_prompt(&pr.title, pr_body, &diff);
            if !skills_prompt.is_empty() {
                user_prompt.push_str(&skills_prompt);
            }
            ai.complete(inline_review::SYSTEM, &user_prompt).await
        };

        let mut result = match result {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("Failed to review PR #{}: {e:#}", pr.number);
                outcomes.push((pr.number, ReviewOutcome::Failed(format!("{e:#}"))));
                continue;
            }
        };

        // Output validation (#235): comments must target a line of the new
        // side of the diff; text loses mentions, links and HTML.
        let dropped = crate::ai::output::validate_review(&mut result, &diff);
        if dropped > 0 {
            info!(
                "PR #{}: {dropped} review comment(s) dropped (line not in the diff or invalid)",
                pr.number
            );
        }

        if !gaps.is_empty() {
            let gaps = crate::pipelines::engine::review_steps::gaps_note(&gaps);
            let gaps = crate::ai::output::sanitize_posted_text(&gaps, 300);
            result.summary = format!("Not fully reviewed: {gaps}\n\n{}", result.summary);
        }

        // Injection detection over the PR text and the added lines (#235).
        let pr_text = format!("{}\n\n{pr_body}", pr.title);
        let assessment = crate::ai::guard::assess_texts(
            &guard_cfg,
            &[
                ("pull request", pr_text.as_str()),
                ("pull request diff", diff.as_str()),
            ],
        );
        crate::ai::guard::record(db, "pull", pr.number, "review", &assessment);
        let note = if assessment.suspicious && guard_cfg.maintainer_note {
            format!(
                "\n\n{}",
                crate::ai::guard::maintainer_note("pull request", &assessment)
            )
        } else {
            String::new()
        };

        // Print results
        if !json {
            print_review(pr.number, &pr.title, &result, &size, args.apply);
        }

        // Apply: post review on GitHub
        let mut posted_to_github = false;
        let mut known = 0;
        let prints = fingerprints(&result.comments, &diff);
        // `None`: the store cannot be updated, so a push posts nothing
        // rather than risking the same comments again.
        let claimed = if args.apply {
            review_store::claim(db, pr.number, &prints)
        } else {
            None
        };
        let to_post = match &claimed {
            _ if !args.apply => Vec::new(),
            _ if start_over => (0..prints.len()).collect(),
            Some(new) => {
                known = prints.len() - new.len();
                posted_to_github = known > 0;
                new.clone()
            }
            None => {
                tracing::error!(
                    "PR #{}: posted comments not stored, review not posted",
                    pr.number
                );
                Vec::new()
            }
        };
        if !to_post.is_empty() {
            let comments: Vec<(String, u64, String)> = to_post
                .iter()
                .map(|&i| {
                    let c = &result.comments[i];
                    let body = truncate(&format_github_comment(c), 2000);
                    (c.path.clone(), c.line, body)
                })
                .collect();
            let earlier = if known > 0 {
                format!("\n\n{known} of them already commented by an earlier review.")
            } else {
                String::new()
            };

            let review_body = format!(
                "{}## Automated Code Review

{}

{}{earlier}

{}{note}

{}",
                config.branding.header(),
                truncate(&result.summary, 500),
                format_stats_summary(&result.stats),
                format_size_summary(&size),
                config.branding.footer("Reviewed"),
            );

            match gh.submit_review(pr.number, &review_body, &comments).await {
                Ok(()) => {
                    info!(
                        "Posted review on PR #{} ({} comments)",
                        pr.number,
                        comments.len()
                    );
                    posted_to_github = true;
                }
                Err(e) => {
                    tracing::error!("Failed to post review on PR #{}: {e:#}", pr.number);
                    posted_to_github = false;
                    if let Some(claimed) = &claimed {
                        review_store::release(db, pr.number, &prints, claimed);
                    }
                }
            }
        }

        // Store regardless of apply mode, so the /review page always
        // reflects the latest computed review even when it wasn't (or
        // couldn't be) posted to GitHub.
        if let Err(e) = db.upsert_pr_review(&crate::db::reviews::PrReviewRow {
            pr_number: pr.number,
            result: result.clone(),
            posted_to_github,
            content_hash: None,
            reviewed_at: chrono::Utc::now().to_rfc3339(),
        }) {
            tracing::warn!("Failed to store review for PR #{}: {e}", pr.number);
        }

        outcomes.push((
            pr.number,
            ReviewOutcome::Reviewed {
                comments: result.comments.len() as u32,
                posted: posted_to_github,
                known: known as u32,
            },
        ));
        results.push(ReviewOutput {
            pr_number: pr.number,
            title: pr.title.clone(),
            applied: args.apply,
            additions: size.additions,
            deletions: size.deletions,
            files_changed: size.files_changed,
            review: result,
        });
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&results)?);
    }

    Ok(outcomes)
}

/// What [`Plan::collect`] found.
pub struct Collected {
    pub result: InlineReviewResult,
    /// Files whose stored answer was reused.
    pub reused: usize,
    /// What the model was not shown, or did not answer about: diffs cut at
    /// the prompt limit, files left out or whose review failed. Not empty:
    /// the review does not cover the whole change.
    pub gaps: Vec<String>,
}

/// Files of `diff` the per-file review looks at, with the diff of each.
struct Chunks {
    files: Vec<(String, String)>,
    /// The part of the prompts that names every file of the change.
    all: String,
}

/// `None` when there are fewer than two files: all in one call.
fn review_chunks(config: &Config, diff: &str) -> Option<Chunks> {
    let mut files = inline_review::split_diff_by_file(diff);
    if files.len() < CHUNK_THRESHOLD_FILES {
        return None;
    }
    let all: Vec<&str> = files.iter().map(|(path, _)| path.as_str()).collect();
    let all = inline_review::changed_files(&all);
    files.retain(|(p, d)| !should_skip_file(p) && !is_large_minified(config, d));
    Some(Chunks { files, all })
}

/// Judged on the content: the author chooses the file name.
fn is_large_minified(config: &Config, file_diff: &str) -> bool {
    let limit = config.pr.minified_line_bytes;
    limit > 0
        && file_diff.len() > crate::ai::prompts::MAX_FILE_DIFF_BYTES
        && file_diff.len() / file_diff.lines().count().max(1) > limit
}

/// What a review of `diff` cannot show the model: each file's diff (or the
/// whole diff, for a PR reviewed in one call) is cut at a prompt limit, and
/// large minified files are left out.
pub fn truncation_gaps(config: &Config, diff: &str) -> Vec<String> {
    use crate::ai::prompts::{MAX_DIFF_BYTES, MAX_FILE_DIFF_BYTES};
    let chunks = inline_review::split_diff_by_file(diff);
    match (chunks.len() >= CHUNK_THRESHOLD_FILES).then_some(chunks) {
        Some(chunks) => chunks
            .iter()
            .filter(|(p, d)| !should_skip_file(p) && d.len() > MAX_FILE_DIFF_BYTES)
            .map(|(path, d)| {
                if is_large_minified(config, d) {
                    return format!("{path}: minified, not reviewed ({} bytes)", d.len());
                }
                format!(
                    "{path}: {MAX_FILE_DIFF_BYTES} of {} bytes of its diff reviewed",
                    d.len()
                )
            })
            .collect(),
        None if diff.len() > MAX_DIFF_BYTES => {
            vec![format!(
                "diff: {MAX_DIFF_BYTES} of {} bytes reviewed",
                diff.len()
            )]
        }
        None => Vec::new(),
    }
}

/// The inline review of one PR, computed but not posted (the pipeline
/// `review` step with `mode = "collect"`: the `verify` step posts the
/// confirmed findings). Same prompts and output validation as [`run`].
pub struct Plan<'a> {
    config: &'a Config,
    db: &'a dyn DatabaseBackend,
    pr: PullRequest,
    diff: &'a str,
    suffix: String,
    /// `None`: the whole diff in one call.
    files: Option<FileReview<'a>>,
}

/// Prepare the review of `diff`, or say why there is none. `extra_context`
/// (already wrapped as untrusted blocks, e.g. CLAUDE.md / REVIEW.md and the
/// code around the changed lines) goes in every prompt. `start_over`: see
/// [`run_with`].
pub fn plan<'a>(
    config: &'a Config,
    db: &'a dyn DatabaseBackend,
    ai: &AiBackend,
    number: u64,
    diff: &'a str,
    extra_context: &str,
    start_over: bool,
) -> Result<std::result::Result<Plan<'a>, String>> {
    let Some(pr) = db.get_pull(number)? else {
        return Ok(Err("PR not found in cache".into()));
    };
    let skills = crate::config::load_skills(db);
    let mut suffix = crate::config::skills_prompt(&skills, "review");
    suffix.push_str(extra_context);
    let chunks = review_chunks(config, diff);
    if chunks.as_ref().is_some_and(|c| c.files.is_empty()) {
        return Ok(Err(
            "no file to review (lockfiles, assets or minified files only)".into(),
        ));
    }
    let files = chunks.map(|c| FileReview::new(config, db, ai, &pr, &suffix, c, start_over));
    Ok(Ok(Plan {
        config,
        db,
        pr,
        diff,
        suffix,
        files,
    }))
}

impl Plan<'_> {
    /// AI calls [`Plan::collect`] makes without a limit.
    pub fn calls_needed(&self) -> u32 {
        self.files.as_ref().map_or(1, |f| f.to_ask().len() as u32)
    }

    /// Run the review with at most `max_calls` AI calls (per-file mode
    /// reviews the first files only).
    pub async fn collect(self, ai: &AiBackend, max_calls: u32) -> Result<Collected> {
        let (pr, number, diff) = (&self.pr, self.pr.number, self.diff);
        let pr_body = pr.body.as_deref().unwrap_or("");
        let mut gaps = truncation_gaps(self.config, diff);
        let mut reused = 0;
        let mut result = match self.files {
            Some(files) => {
                reused = files.files.len() - files.to_ask().len();
                files.run(ai, max_calls as usize, &mut gaps).await
            }
            None => {
                let mut user_prompt = inline_review::build_user_prompt(&pr.title, pr_body, diff);
                user_prompt.push_str(&self.suffix);
                ai.complete(inline_review::SYSTEM, &user_prompt).await?
            }
        };
        let dropped = crate::ai::output::validate_review(&mut result, diff);
        if dropped > 0 {
            info!(
                "PR #{number}: {dropped} review comment(s) dropped (line not in the diff or invalid)"
            );
        }
        let pr_text = format!("{}\n\n{pr_body}", pr.title);
        let assessment = crate::ai::guard::assess_texts(
            &crate::ai::guard::load(self.config, self.db),
            &[
                ("pull request", pr_text.as_str()),
                ("pull request diff", diff),
            ],
        );
        crate::ai::guard::record(self.db, "pull", number, "review", &assessment);
        Ok(Collected {
            result,
            reused,
            gaps,
        })
    }
}

/// Calls of one review sent side by side.
fn parallel_calls(config: &Config, ai: &AiBackend) -> usize {
    let default = if ai.is_hosted() { 4 } else { 1 };
    config.ai.parallel_calls.unwrap_or(default).max(1)
}

/// One file of a [`FileReview`].
struct FilePrompt {
    path: String,
    /// The end of its prompt.
    own: String,
    key: String,
    /// The stored answer to this very prompt.
    known: Option<InlineReviewResult>,
}

/// Review of each file separately, for better context and fewer truncation
/// issues.
struct FileReview<'a> {
    config: &'a Config,
    db: &'a dyn DatabaseBackend,
    number: u64,
    /// The start of every prompt, see [`inline_review::shared_part`].
    prefix: String,
    files: Vec<FilePrompt>,
}

impl<'a> FileReview<'a> {
    fn new(
        config: &'a Config,
        db: &'a dyn DatabaseBackend,
        ai: &AiBackend,
        pr: &PullRequest,
        suffix: &str,
        chunks: Chunks,
        start_over: bool,
    ) -> Self {
        let body = pr.body.as_deref().unwrap_or("");
        let mut prefix = inline_review::shared_part(&pr.title, body, suffix);
        let mut stored = if config.pr.reuse_review_answers && !start_over {
            review_store::load_answers(db, pr.number)
        } else {
            Default::default()
        };
        let model = ai.identity();
        let files = chunks
            .files
            .into_iter()
            .map(|(path, diff)| {
                let own = inline_review::file_part(&path, &diff);
                let key = review_store::answer_key(&model, inline_review::SYSTEM, &prefix, &own);
                FilePrompt {
                    known: stored.remove(&key),
                    path,
                    own,
                    key,
                }
            })
            .collect();
        // Not in the keys: a push that adds a file keeps the other answers.
        prefix.push_str(&chunks.all);
        Self {
            config,
            db,
            number: pr.number,
            prefix,
            files,
        }
    }

    /// Indexes of the files to send to the model.
    fn to_ask(&self) -> Vec<usize> {
        (0..self.files.len())
            .filter(|&i| self.files[i].known.is_none())
            .collect()
    }

    /// Ask the model about at most `max_calls` files, and merge the answers.
    /// The files left out or whose call failed are added to `gaps`.
    async fn run(
        mut self,
        ai: &AiBackend,
        max_calls: usize,
        gaps: &mut Vec<String>,
    ) -> InlineReviewResult {
        let mut to_ask = self.to_ask();
        let left_out = to_ask.len().saturating_sub(max_calls);
        to_ask.truncate(max_calls);
        if left_out > 0 {
            gaps.push(format!("{left_out} file(s) not reviewed (AI call budget)"));
        }

        // A single call has nobody to share its prefix with.
        let (shared, alone) = if to_ask.len() > 1 {
            (self.prefix.as_str(), "")
        } else {
            ("", self.prefix.as_str())
        };
        let mut calls = Vec::with_capacity(to_ask.len());
        for &i in &to_ask {
            let own = format!("{alone}{}", self.files[i].own);
            calls.push(async move {
                ai.complete_shared::<InlineReviewResult>(inline_review::SYSTEM, shared, &own)
                    .await
            });
        }
        // The first call goes alone: the others read the prompt cache it fills.
        let mut calls = calls.into_iter();
        let mut answers = Vec::with_capacity(to_ask.len());
        if let Some(first) = calls.next() {
            answers.push(first.await);
        }
        let mut rest = futures::stream::iter(calls).buffered(parallel_calls(self.config, ai));
        while let Some(answer) = rest.next().await {
            answers.push(answer);
        }
        drop(rest);

        for (i, answer) in to_ask.into_iter().zip(answers) {
            let file = &mut self.files[i];
            match answer {
                Ok(a) => file.known = Some(a),
                Err(e) => {
                    tracing::warn!("Failed to review {}: {e:#}", file.path);
                    gaps.push(format!("{}: review failed", file.path));
                }
            }
        }
        if self.config.pr.reuse_review_answers {
            let answers = self
                .files
                .iter()
                .filter_map(|f| Some((f.key.as_str(), f.known.as_ref()?)))
                .collect();
            review_store::save_answers(self.db, self.number, &answers);
        }
        merge(self.files)
    }
}

/// The answers about each file as one review.
fn merge(files: Vec<FilePrompt>) -> InlineReviewResult {
    let mut all_comments: Vec<InlineComment> = Vec::with_capacity(files.len() * 2);
    let mut summaries: Vec<String> = Vec::with_capacity(files.len());
    let mut stats = ReviewStats::default();

    for file in files {
        let Some(result) = file.known else { continue };
        stats.errors += result.stats.errors;
        stats.warnings += result.stats.warnings;
        stats.infos += result.stats.infos;

        if !result.summary.is_empty()
            && result.summary != "No issues found."
            && !result.comments.is_empty()
        {
            summaries.push(format!("**{}**: {}", file.path, result.summary));
        }

        all_comments.extend(result.comments);
    }

    // Recompute stats from actual comments if AI stats seem off
    if stats.errors + stats.warnings + stats.infos != all_comments.len() {
        stats = ReviewStats::default();
        for c in &all_comments {
            match c.severity.as_str() {
                "error" => stats.errors += 1,
                "warning" => stats.warnings += 1,
                _ => stats.infos += 1,
            }
        }
    }

    let summary = if summaries.is_empty() {
        "No issues found.".to_string()
    } else {
        summaries.join(
            "
",
        )
    };
    InlineReviewResult {
        comments: all_comments,
        summary,
        stats,
    }
}

/// Format an inline comment for GitHub, including suggestion blocks.
pub(crate) fn format_github_comment(c: &InlineComment) -> String {
    let severity_badge = match c.severity.as_str() {
        "error" => "🔴 **ERROR**",
        "warning" => "🟡 **WARNING**",
        _ => "🔵 **INFO**",
    };

    let category_badge = match c.category.as_str() {
        "security" => "🔒 Security",
        "bug" => "🐛 Bug",
        "perf" => "⚡ Performance",
        "race-condition" => "🏁 Race Condition",
        "resource-leak" => "💧 Resource Leak",
        "error-handling" => "⚠️ Error Handling",
        "logic" => "🧠 Logic",
        other => other,
    };

    let mut body = format!(
        "{severity_badge} | {category_badge}

{}",
        c.body
    );

    if let Some(ref suggestion) = c.suggestion {
        if !suggestion.is_empty() {
            body.push_str(&format!(
                "

```suggestion
{suggestion}
```"
            ));
        }
    }

    body
}

/// Files to skip during review (generated, config, non-code).
pub(crate) fn should_skip_file(path: &str) -> bool {
    let skip_extensions = [
        ".lock", ".sum", ".min.js", ".min.css", ".map", ".svg", ".png", ".jpg", ".ico", ".woff",
        ".woff2", ".ttf", ".eot", ".pdf",
    ];

    let skip_paths = [
        "package-lock.json",
        "yarn.lock",
        "pnpm-lock.yaml",
        "Cargo.lock",
        "go.sum",
        "composer.lock",
        "Gemfile.lock",
        "poetry.lock",
        "Pipfile.lock",
        ".gitignore",
        ".gitattributes",
    ];

    if skip_paths.iter().any(|p| path.ends_with(p)) {
        return true;
    }

    if skip_extensions.iter().any(|ext| path.ends_with(ext)) {
        return true;
    }

    false
}

// --- PR Size ---

pub struct DiffSize {
    pub additions: usize,
    pub deletions: usize,
    pub files_changed: usize,
    pub large_files: Vec<(String, usize)>,
}

impl DiffSize {
    pub fn total_lines(&self) -> usize {
        self.additions + self.deletions
    }

    pub fn is_large(&self) -> bool {
        self.total_lines() > 500 || self.files_changed > 20
    }

    pub fn is_huge(&self) -> bool {
        self.total_lines() > 1500 || self.files_changed > 50
    }
}

pub fn compute_diff_size(diff: &str) -> DiffSize {
    let mut additions = 0usize;
    let mut deletions = 0usize;
    let mut files: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut current_file = "";

    for line in diff.lines() {
        if line.starts_with("diff --git") {
            if let Some(b_path) = line.split(" b/").last() {
                current_file = b_path;
            }
        } else if line.starts_with('+') && !line.starts_with("+++") {
            additions += 1;
            *files.entry(current_file).or_default() += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            deletions += 1;
            *files.entry(current_file).or_default() += 1;
        }
    }

    let mut large_files: Vec<(String, usize)> = files
        .into_iter()
        .filter(|(_, lines)| *lines > 100)
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    large_files.sort_by_key(|b| std::cmp::Reverse(b.1));

    DiffSize {
        additions,
        deletions,
        files_changed: diff.lines().filter(|l| l.starts_with("diff --git")).count(),
        large_files,
    }
}

fn print_size_warning(number: u64, size: &DiffSize) {
    if size.is_huge() {
        println!(
            "  ⚠ PR #{number}: VERY LARGE — +{} -{} across {} files. Consider splitting.",
            size.additions, size.deletions, size.files_changed,
        );
    } else if size.is_large() {
        println!(
            "  ⚠ PR #{number}: Large PR — +{} -{} across {} files.",
            size.additions, size.deletions, size.files_changed,
        );
    }
    for (path, lines) in &size.large_files {
        println!("    └ {path}: {lines} lines changed");
    }
}

fn format_size_summary(size: &DiffSize) -> String {
    let label = if size.is_huge() {
        "🔴 **Very Large PR**"
    } else if size.is_large() {
        "🟡 **Large PR**"
    } else {
        "🟢 **Normal size**"
    };
    format!(
        "{label} — +{} -{} across {} files ({} total lines)",
        size.additions,
        size.deletions,
        size.files_changed,
        size.total_lines(),
    )
}

fn format_stats_summary(stats: &ReviewStats) -> String {
    let total = stats.errors + stats.warnings + stats.infos;
    if total == 0 {
        return "✅ **No issues found**".to_string();
    }

    let mut parts = Vec::new();
    if stats.errors > 0 {
        parts.push(format!(
            "🔴 {} error{}",
            stats.errors,
            if stats.errors > 1 { "s" } else { "" }
        ));
    }
    if stats.warnings > 0 {
        parts.push(format!(
            "🟡 {} warning{}",
            stats.warnings,
            if stats.warnings > 1 { "s" } else { "" }
        ));
    }
    if stats.infos > 0 {
        parts.push(format!(
            "🔵 {} info{}",
            stats.infos,
            if stats.infos > 1 { "s" } else { "" }
        ));
    }

    format!(
        "**{} issue{} found:** {}",
        total,
        if total > 1 { "s" } else { "" },
        parts.join(" · ")
    )
}

fn print_review(
    number: u64,
    title: &str,
    result: &InlineReviewResult,
    size: &DiffSize,
    applied: bool,
) {
    let status = if applied { "APPLIED" } else { "DRY-RUN" };
    let truncated_title = truncate(title, 50);

    println!(
        "  [{status}] #{number} {truncated_title} — {} comments, +{} -{} ({} files)",
        result.comments.len(),
        size.additions,
        size.deletions,
        size.files_changed,
    );

    if !result.comments.is_empty() {
        for c in &result.comments {
            let severity_icon = match c.severity.as_str() {
                "error" => "🔴",
                "warning" => "🟡",
                _ => "🔵",
            };
            let cat = match c.category.as_str() {
                "security" => "SEC",
                "bug" => "BUG",
                "perf" => "PERF",
                "race-condition" => "RACE",
                "resource-leak" => "LEAK",
                "error-handling" => "ERR",
                "logic" => "LOGIC",
                other => other,
            };
            println!(
                "    {} [{}] {}:{} — {}",
                severity_icon, cat, c.path, c.line, c.body
            );
            if let Some(ref suggestion) = c.suggestion {
                if !suggestion.is_empty() {
                    // Show first line of suggestion
                    let first_line = suggestion.lines().next().unwrap_or("");
                    println!("      💡 {first_line}");
                }
            }
        }
    }

    // Stats
    let stats = &result.stats;
    let total = stats.errors + stats.warnings + stats.infos;
    if total > 0 {
        println!(
            "  Stats: {} error(s), {} warning(s), {} info(s)",
            stats.errors, stats.warnings, stats.infos,
        );
    }

    if !result.summary.is_empty() && result.summary != "No issues found." {
        println!("  Summary: {}", result.summary);
    }
}
