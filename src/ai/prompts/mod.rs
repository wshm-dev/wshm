pub mod check;
pub mod conflict_resolve;
pub mod discover_domains;
pub mod fix_check;
pub mod inline_review;
pub mod issue_classify;
pub mod issue_fix;
pub mod nightly_review;
pub mod pr_analyze;
pub mod pr_diagram;
pub mod security_review;
pub mod verify_findings;

/// Bytes of a whole PR diff sent in one review, security or verify prompt.
pub const MAX_DIFF_BYTES: usize = 30_000;
/// Bytes of one file's diff sent in a per-file review prompt.
pub const MAX_FILE_DIFF_BYTES: usize = 15_000;

/// Find the largest byte offset <= `max_bytes` that falls on a UTF-8 char boundary.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}
