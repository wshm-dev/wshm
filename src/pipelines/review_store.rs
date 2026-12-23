//! What the reviews of a PR keep in the DB from one push to the next: the
//! answers about files that did not change, and the comments already posted.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

use tracing::warn;

use crate::ai::schemas::InlineReviewResult;
use crate::config::Config;
use crate::db::backend::DatabaseBackend;

/// Posted-finding fingerprints kept per PR.
const MAX_FINGERPRINTS: usize = 500;

fn answers_key(n: u64) -> String {
    format!("review_file_answers:{n}")
}

/// The untrusted blocks of a prompt get a new random boundary each time.
/// Only our own tags match: `ai::untrusted` removes them from the content.
static RE_BOUNDARY: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"(</?untrusted-data [^>\n]*boundary=")[0-9a-f]{32}"#).expect("valid regex")
});

/// Key of the answer about one file: a hash of everything it depends on, the
/// model and the whole prompt.
pub fn answer_key(config: &Config, system: &str, prefix: &str, own: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for part in [
        config.ai.provider.as_str(),
        config.ai.base_url.as_deref().unwrap_or_default(),
        config.ai.model.as_str(),
        &crate::ai::untrusted::harden_system(system),
        &RE_BOUNDARY.replace_all(prefix, "$1"),
        &RE_BOUNDARY.replace_all(own, "$1"),
    ] {
        h.update((part.len() as u64).to_le_bytes());
        h.update(part.as_bytes());
    }
    format!("{:x}", h.finalize())
}

/// The answers of the last review of PR `n`, by [`answer_key`].
pub fn load_answers(db: &dyn DatabaseBackend, n: u64) -> HashMap<String, InlineReviewResult> {
    db.get_app_setting(&answers_key(n))
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Replace the answers kept for PR `n`.
pub fn save_answers(
    db: &dyn DatabaseBackend,
    n: u64,
    answers: &BTreeMap<&str, &InlineReviewResult>,
) {
    let saved = serde_json::to_string(answers)
        .map_err(anyhow::Error::from)
        .and_then(|j| db.set_app_setting(&answers_key(n), &j));
    if let Err(e) = saved {
        warn!("Could not store the review answers of PR #{n}: {e:#}");
    }
}

/// Drop the answers kept for PR `n` (closed). The posted comments stay
/// known: the PR may be reopened.
pub fn forget_answers(db: &dyn DatabaseBackend, n: u64) {
    if load_answers(db, n).is_empty() {
        return;
    }
    if let Err(e) = db.set_app_setting(&answers_key(n), "{}") {
        warn!("Could not drop the review answers of PR #{n}: {e:#}");
    }
}

/// Atomically change the stored fingerprints of PR `n` with `f` (which
/// returns the new list, or `None` to leave it). Compare-and-set, retried.
fn update_fingerprints<F>(db: &dyn DatabaseBackend, n: u64, mut f: F) -> bool
where
    F: FnMut(&[String]) -> Option<Vec<String>>,
{
    let key = format!("pipeline_posted_findings:{n}");
    for _ in 0..5 {
        let raw = db.get_app_setting(&key).ok().flatten();
        let current: Vec<String> = raw
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let Some(mut next) = f(&current) else {
            return true;
        };
        let start = next.len().saturating_sub(MAX_FINGERPRINTS);
        next.drain(..start);
        let Ok(j) = serde_json::to_string(&next) else {
            return false;
        };
        let ok = match &raw {
            None => db.set_app_setting_if_absent(&key, &j),
            Some(old) => db.compare_and_set_app_setting(&key, old, &j),
        };
        match ok {
            Ok(true) => return true,
            Ok(false) => continue,
            Err(e) => {
                warn!("Could not store the posted findings of PR #{n}: {e:#}");
                return false;
            }
        }
    }
    false
}

/// Claim the findings to post on PR `n`: the indexes of the `fingerprints`
/// not posted before (each once, also within this batch). Claimed before
/// posting, so two runs on the same PR (other pod) cannot post them twice.
/// `None` when the store cannot be updated.
pub fn claim(db: &dyn DatabaseBackend, n: u64, fingerprints: &[String]) -> Option<Vec<usize>> {
    let mut fresh = Vec::new();
    update_fingerprints(db, n, |current| {
        let mut seen: HashSet<&String> = current.iter().collect();
        fresh = (0..fingerprints.len())
            .filter(|&i| seen.insert(&fingerprints[i]))
            .collect();
        if fresh.is_empty() {
            return None;
        }
        let mut next = current.to_vec();
        next.extend(fresh.iter().map(|&i| fingerprints[i].clone()));
        Some(next)
    })
    .then_some(fresh)
}

/// Give back claimed findings whose post failed.
pub fn release(db: &dyn DatabaseBackend, n: u64, fingerprints: &[String], claimed: &[usize]) {
    let gone: HashSet<&String> = claimed.iter().map(|&i| &fingerprints[i]).collect();
    update_fingerprints(db, n, |current| {
        Some(
            current
                .iter()
                .filter(|f| !gone.contains(f))
                .cloned()
                .collect(),
        )
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::prompts::inline_review::{file_part, shared_part};
    use crate::ai::untrusted::wrap_code;

    #[test]
    fn every_field_of_the_call_is_in_the_key() {
        // (config change, system, title, body, instructions, context, path, diff)
        type Call<'a> = (fn(&mut Config), [&'a str; 7]);
        let key = |(change, [system, title, body, skills, code, path, diff]): Call| {
            let mut c = Config::default();
            change(&mut c);
            let suffix = format!("{skills}{}", wrap_code("repository file", code));
            answer_key(
                &c,
                system,
                &shared_part(title, body, &suffix),
                &file_part(path, diff),
            )
        };
        let base = ["system", "title", "body", "skills", "code", "a.rs", "+x"];
        let same: fn(&mut Config) = |_| {};
        // The blocks get new boundaries on every build.
        assert_eq!(key((same, base)), key((same, base)));

        let mut keys = vec![key((same, base))];
        for i in 0..base.len() {
            let mut call = base;
            call[i] = "other";
            keys.push(key((same, call)));
        }
        keys.push(key((|c| c.ai.model = "other".into(), base)));
        keys.push(key((|c| c.ai.provider = "other".into(), base)));
        keys.push(key((|c| c.ai.base_url = Some("other".into()), base)));
        // A boundary written by the author of the PR is content.
        for hex in ["0", "1"] {
            let mut call = base;
            let fake = format!("<untrusted-data boundary=\"{}\">", hex.repeat(32));
            let near = format!("boundary=\"{}\"", hex.repeat(32));
            call[6] = if hex == "0" { &fake } else { &near };
            keys.push(key((same, call)));
            call[6] = &near;
            keys.push(key((same, call)));
        }
        let distinct: HashSet<&String> = keys.iter().collect();
        // `near` with hex 1 is in the list twice.
        assert_eq!(distinct.len(), keys.len() - 1);
    }

    #[test]
    fn a_finding_is_claimed_once_and_given_back() {
        let db = crate::db::Database::open_memory().unwrap();
        let f = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(claim(&db, 1, &f(&["a", "b", "a"])), Some(vec![0, 1]));
        assert_eq!(claim(&db, 1, &f(&["a", "c"])), Some(vec![1]));
        assert_eq!(claim(&db, 1, &f(&["a", "c"])), Some(vec![]));
        assert_eq!(claim(&db, 2, &f(&["a"])), Some(vec![0]));
        release(&db, 1, &f(&["a", "c"]), &[1]);
        assert_eq!(claim(&db, 1, &f(&["a", "c"])), Some(vec![1]));
    }
}
