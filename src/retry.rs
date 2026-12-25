//! Centralized, configurable retry for transient HTTP failures.
//!
//! A single helper, [`with_retry`], wraps any fallible async operation and
//! re-issues it on transient errors (premature connection EOF, resets,
//! timeouts, HTTP 5xx / 429) using exponential backoff with jitter.
//!
//! The policy is process-global and live-updatable: the daemon installs it
//! at startup via [`set_global`], and the Settings UI re-installs it on
//! every save, so a change takes effect without a daemon restart.

use std::future::Future;
use std::sync::RwLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::warn;

/// Retry policy. Persisted in the global config (`~/.wshm/global.toml`,
/// `[retry]` table) and editable live from Settings -> Reliability.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RetryConfig {
    /// Master switch. When false, [`with_retry`] runs the operation once.
    #[serde(default = "default_retry_enabled")]
    pub enabled: bool,

    /// Total attempts including the first one. Clamped to `1..=10`.
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,

    /// Delay before the first retry, in milliseconds. Doubles each attempt.
    #[serde(default = "default_initial_backoff_ms")]
    pub initial_backoff_ms: u64,

    /// Upper bound on any single backoff delay, in milliseconds.
    #[serde(default = "default_max_backoff_ms")]
    pub max_backoff_ms: u64,

    /// Longest wait asked by a rate limit (`Retry-After`, reset time) that is
    /// waited for, in seconds. The call fails at once beyond it.
    #[serde(default = "default_max_rate_limit_wait_secs")]
    pub max_rate_limit_wait_secs: u64,
}

fn default_retry_enabled() -> bool {
    true
}
fn default_max_attempts() -> u32 {
    3
}
fn default_initial_backoff_ms() -> u64 {
    500
}
fn default_max_backoff_ms() -> u64 {
    5_000
}
fn default_max_rate_limit_wait_secs() -> u64 {
    60
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            enabled: default_retry_enabled(),
            max_attempts: default_max_attempts(),
            initial_backoff_ms: default_initial_backoff_ms(),
            max_backoff_ms: default_max_backoff_ms(),
            max_rate_limit_wait_secs: default_max_rate_limit_wait_secs(),
        }
    }
}

impl RetryConfig {
    /// Clamp user-supplied values into safe ranges. Applied before the
    /// policy is installed so a bad Settings entry can never wedge the
    /// daemon (e.g. zero attempts, or an hours-long backoff).
    pub fn sanitized(&self) -> Self {
        Self {
            enabled: self.enabled,
            max_attempts: self.max_attempts.clamp(1, 10),
            initial_backoff_ms: self.initial_backoff_ms.clamp(50, 60_000),
            max_backoff_ms: self.max_backoff_ms.clamp(50, 120_000),
            max_rate_limit_wait_secs: self.max_rate_limit_wait_secs.min(3_600),
        }
    }
}

/// Process-wide policy. `None` until [`set_global`] runs; callers fall back
/// to [`RetryConfig::default`] so retry works even before the daemon boots.
static GLOBAL: RwLock<Option<RetryConfig>> = RwLock::new(None);

/// Install the process-wide retry policy. Called at daemon startup and
/// again whenever Settings -> Reliability is saved.
pub fn set_global(cfg: RetryConfig) {
    if let Ok(mut guard) = GLOBAL.write() {
        *guard = Some(cfg.sanitized());
    }
}

/// Current retry policy (sanitized defaults if never installed).
pub fn global() -> RetryConfig {
    GLOBAL
        .read()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_default()
}

/// A request refused for now (rate limit, overload), before it was processed:
/// sending it again is safe, a create included.
#[derive(Debug)]
pub struct RateLimited {
    /// Wait asked by the server. `None`: it says that a retry is pointless.
    pub wait: Option<Duration>,
}

/// Not "rate limit", which stops a whole batch
/// ([`is_usage_limit_error`](crate::pipelines::is_usage_limit_error)): the
/// caller says it when it is one.
impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.wait {
            Some(wait) if wait.is_zero() => f.write_str("refused for now"),
            Some(wait) => write!(f, "refused for {}s", wait.as_secs()),
            None => f.write_str("not to be retried"),
        }
    }
}

impl std::error::Error for RateLimited {}

/// Status of an error answer read by octocrab, whose text does not have it.
fn octocrab_status(err: &anyhow::Error) -> Option<u16> {
    err.chain().find_map(|e| match e.downcast_ref()? {
        octocrab::Error::GitHub { source, .. } => Some(source.status_code.as_u16()),
        _ => None,
    })
}

/// Decide whether an error is worth retrying.
///
/// Call sites hand us `anyhow::Error` that has already lost its concrete
/// `reqwest` / `octocrab` / `hyper` type, so we classify on the rendered
/// error chain. Only transport-level failures and server-side 5xx / 429
/// are retried; 4xx (auth, not-found, validation) and parse errors are not.
pub fn is_transient(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_lowercase();
    const TRANSIENT: &[&str] = &[
        // hyper: keep-alive connection closed by the peer mid-response.
        "end of file before message length reached",
        "incompletemessage",
        "connection closed before message completed",
        // transport-level resets and drops.
        "connection reset",
        "connection closed",
        "connection refused",
        "connection aborted",
        "broken pipe",
        "error sending request",
        "error reading a body",
        "tls handshake",
        // timeouts and name resolution.
        "timed out",
        "operation timed out",
        "dns error",
        "failed to lookup address",
        // retryable server-side responses.
        "(500 ",
        "(502 ",
        "(503 ",
        "(504 ",
        "(429 ",
        "500 internal server error",
        "502 bad gateway",
        "503 service unavailable",
        "504 gateway timeout",
        "429 too many requests",
    ];
    TRANSIENT.iter().any(|needle| msg.contains(needle))
        || octocrab_status(err).is_some_and(|s| s >= 500 || s == 429)
}

/// Connect-level subset of [`is_transient`]: errors that prove the request
/// never reached (or was never accepted by) the server, so re-issuing it
/// cannot duplicate a server-side effect.
///
/// This deliberately EXCLUDES post-send failures like
/// `"error reading a body"` / `"end of file before message length reached"`:
/// those frequently happen AFTER the server has fully processed a POST but
/// the response read failed. Retrying a non-idempotent create on those would
/// duplicate the issue/PR/review/comment, so write call sites must use
/// [`with_retry_connect_only`] instead of [`with_retry`].
pub fn is_transient_connect(err: &anyhow::Error) -> bool {
    // reqwest says a timeout after the request was sent the same way as a
    // failed connection: ask it which one it was.
    if let Some(e) = err.chain().find_map(|c| c.downcast_ref::<reqwest::Error>()) {
        return e.is_connect();
    }
    let msg = format!("{err:#}").to_lowercase();
    const CONNECT_TRANSIENT: &[&str] = &[
        "connection refused",
        "error sending request",
        "tls handshake",
        "dns error",
        "failed to lookup address",
        "timed out",
        "operation timed out",
    ];
    CONNECT_TRANSIENT.iter().any(|needle| msg.contains(needle))
}

/// A `429 Too Many Requests` answer: the server refused the request
/// before processing it, so re-issuing it (even a create) is safe.
pub fn is_throttled(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_lowercase();
    msg.contains("(429 ")
        || msg.contains("429 too many requests")
        || octocrab_status(err) == Some(429)
}

/// No connection was made, so the request was never sent. A timeout or a
/// reset on an open connection proves nothing: the server may have done the
/// work. The text is hyper's, under both octocrab and reqwest.
pub fn is_unsent(err: &anyhow::Error) -> bool {
    format!("{err:#}").contains("client error (Connect)")
}

/// For the writes sent to a forge and the AI completions, billed once
/// accepted: retried only when the server certainly did not process the
/// request ([`is_unsent`], [`is_throttled`], [`RateLimited`]).
pub async fn with_retry_writes<T, F, Fut>(label: &str, op: F) -> anyhow::Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    with_retry_classified(label, |e| is_unsent(e) || is_throttled(e), op).await
}

/// Run `op`, retrying transient failures per the global [`RetryConfig`].
///
/// `op` is a closure that returns a fresh future on each call, so a retry
/// genuinely re-issues the request (and picks a fresh pooled connection).
/// `label` names the operation for log lines.
pub async fn with_retry<T, F, Fut>(label: &str, op: F) -> anyhow::Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    with_retry_classified(label, is_transient, op).await
}

/// Like [`with_retry`] but only retries connect-level failures (see
/// [`is_transient_connect`]), not a `429` without a wait. Writes use
/// [`with_retry_writes`].
pub async fn with_retry_connect_only<T, F, Fut>(label: &str, op: F) -> anyhow::Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    with_retry_classified(label, is_transient_connect, op).await
}

/// The causes of `err` on one line. Those of octocrab print a backtrace, dozens
/// of lines for a lost connection.
pub fn one_line(err: &anyhow::Error) -> String {
    let text = |e: &(dyn std::error::Error + 'static)| {
        let e = e.to_string();
        let end = e.find("\nFound at ").unwrap_or(e.len());
        e[..end].split_whitespace().collect::<Vec<_>>().join(" ")
    };
    err.chain().map(text).collect::<Vec<_>>().join(": ")
}

/// Shared retry loop parameterized by the transient-error classifier.
async fn with_retry_classified<T, F, Fut>(
    label: &str,
    is_retryable: fn(&anyhow::Error) -> bool,
    op: F,
) -> anyhow::Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    let cfg = global();
    let max = if cfg.enabled {
        cfg.max_attempts.max(1)
    } else {
        1
    };

    let mut attempt: u32 = 1;
    loop {
        match op().await {
            Ok(value) => return Ok(value),
            Err(err) => {
                let refused = err.downcast_ref::<RateLimited>();
                let asked = refused.and_then(|r| r.wait);
                let retry = match refused {
                    Some(_) => asked.is_some_and(|w| w.as_secs() <= cfg.max_rate_limit_wait_secs),
                    None => is_retryable(&err),
                };
                if attempt >= max || !cfg.enabled || !retry {
                    return Err(err);
                }
                let backoff = asked.unwrap_or_default() + backoff_delay(&cfg, attempt);
                warn!(
                    "{label}: transient failure on attempt {attempt}/{max}, \
                     retrying in {}ms: {}",
                    backoff.as_millis(),
                    one_line(&err)
                );
                tokio::time::sleep(backoff).await;
                attempt += 1;
            }
        }
    }
}

/// Exponential backoff with full jitter, capped at `max_backoff_ms`.
///
/// `attempt` is 1-based: the first retry waits `initial_backoff_ms`, the
/// next `2x`, and so on. Jitter spreads the delay over `[half, full]` to
/// avoid a thundering herd when many calls fail at once.
fn backoff_delay(cfg: &RetryConfig, attempt: u32) -> Duration {
    let shift = (attempt - 1).min(16);
    let exp = cfg
        .initial_backoff_ms
        .saturating_mul(1_u64 << shift)
        .min(cfg.max_backoff_ms);
    let half = exp / 2;
    let jitter = if half > 0 {
        rand::random::<u64>() % half
    } else {
        0
    };
    Duration::from_millis(half + jitter)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn classifies_transient_vs_permanent() {
        let eof = anyhow::anyhow!(
            "error reading a body from connection: end of file before message length reached"
        );
        assert!(is_transient(&eof));
        let server = anyhow::anyhow!("GitLab API error (503 Service Unavailable): down");
        assert!(is_transient(&server));
        let throttled = anyhow::anyhow!("AI API error (429 Too Many Requests): slow down");
        assert!(is_transient(&throttled));

        let not_found = anyhow::anyhow!("GitLab API error (404 Not Found): missing");
        assert!(!is_transient(&not_found));
        let auth = anyhow::anyhow!("Anthropic API error (401 Unauthorized): bad key");
        assert!(!is_transient(&auth));
    }

    #[test]
    fn a_backtrace_stays_out_of_the_log() {
        let lost = anyhow::anyhow!("Service Error: reset\n\nFound at    0: <a>::b\n   at c.rs:1\n");
        let err = lost.context("github events").context("poller");
        assert_eq!(
            one_line(&err),
            "poller: github events: Service Error: reset"
        );
    }

    #[tokio::test]
    async fn retries_then_succeeds() {
        set_global(RetryConfig {
            enabled: true,
            max_attempts: 3,
            initial_backoff_ms: 50,
            max_backoff_ms: 100,
            ..Default::default()
        });
        let calls = AtomicU32::new(0);
        let result: anyhow::Result<u32> = with_retry("test", || async {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n < 3 {
                anyhow::bail!("connection reset by peer");
            }
            Ok(n)
        })
        .await;
        assert_eq!(result.unwrap(), 3);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn writes_retry_throttling_but_not_server_errors() {
        let throttled = anyhow::anyhow!("GitLab API error (429 Too Many Requests) on POST x: slow");
        assert!(is_throttled(&throttled));
        let server = anyhow::anyhow!("GitLab API error (502 Bad Gateway) on PUT x: oops");
        assert!(!is_throttled(&server));
        assert!(!is_unsent(&server));
    }

    #[tokio::test]
    async fn a_rate_limit_is_waited_for_within_the_bound() {
        for (wait, expected) in [(1, 2), (3_600, 1)] {
            let calls = AtomicU32::new(0);
            let start = std::time::Instant::now();
            let _ = with_retry_writes("test", || async {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    let wait = Some(Duration::from_secs(wait));
                    return Err(anyhow::Error::new(RateLimited { wait }).context("HTTP 403"));
                }
                Ok(())
            })
            .await;
            assert_eq!(calls.load(Ordering::SeqCst), expected);
            assert_eq!(start.elapsed().as_secs(), expected as u64 - 1);
        }
    }

    /// An overload (529) of the AI must not stop the rest of a batch.
    #[test]
    fn a_refusal_alone_is_not_a_usage_limit() {
        for wait in [None, Some(0), Some(7)] {
            let wait = wait.map(Duration::from_secs);
            let error = anyhow::Error::new(RateLimited { wait }).context("API error (529)");
            assert!(!crate::pipelines::is_usage_limit_error(&error));
        }
    }

    #[test]
    fn connect_only_excludes_post_send_eof() {
        // A response body-read EOF must NOT be retried for writes: the
        // server may have already processed the POST.
        let eof = anyhow::anyhow!(
            "error reading a body from connection: end of file before message length reached"
        );
        assert!(is_transient(&eof), "EOF is transient for idempotent reads");
        assert!(
            !is_transient_connect(&eof),
            "EOF must NOT be connect-transient (would duplicate a write)"
        );

        // Connect-level failures are safe to re-issue: the request never
        // reached the server.
        let refused = anyhow::anyhow!("error sending request: connection refused");
        assert!(is_transient_connect(&refused));
    }

    #[tokio::test]
    async fn a_refused_connection_is_told_from_a_timeout() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let http = |timeout| reqwest::Client::builder().timeout(timeout).build().unwrap();
        // The connection is accepted by the kernel, nobody answers.
        let timeout = http(Duration::from_millis(200)).get(&url).send().await;
        let timeout = anyhow::Error::from(timeout.unwrap_err());
        assert!(!is_transient_connect(&timeout.context("call")));
        // Windows takes about 2 s to refuse a local connection.
        let closed = "http://127.0.0.1:1";
        let refused = http(Duration::from_secs(20)).get(closed).send().await;
        let refused = anyhow::Error::from(refused.unwrap_err());
        assert!(is_transient_connect(&refused.context("call")));
    }

    #[tokio::test]
    async fn connect_only_does_not_retry_body_eof() {
        set_global(RetryConfig {
            enabled: true,
            max_attempts: 5,
            initial_backoff_ms: 50,
            max_backoff_ms: 100,
            ..Default::default()
        });
        let calls = AtomicU32::new(0);
        let result: anyhow::Result<u32> = with_retry_connect_only("test", || async {
            calls.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("error reading a body: end of file before message length reached")
        })
        .await;
        assert!(result.is_err());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a post-send EOF must not be retried for writes"
        );
    }

    #[tokio::test]
    async fn does_not_retry_permanent_errors() {
        set_global(RetryConfig {
            enabled: true,
            max_attempts: 5,
            initial_backoff_ms: 50,
            max_backoff_ms: 100,
            ..Default::default()
        });
        let calls = AtomicU32::new(0);
        let result: anyhow::Result<u32> = with_retry("test", || async {
            calls.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("AI API error (404 Not Found): missing")
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
