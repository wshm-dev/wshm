//! Encrypted secret store — application-managed secrets stored encrypted in
//! a SQLite database, decrypted in-memory when read.
//!
//! Distinct from the `crate::vault` module which integrates with EXTERNAL
//! vault providers (HashiCorp Vault, AWS Secrets Manager, …). This module
//! provides an INTERNAL store the user manages through the web UI: each
//! row is encrypted with AES-256-GCM under a master key loaded from the
//! `WSHM_MASTER_KEY` env var (hex-encoded 32 bytes).
//!
//! AAD (additional authenticated data) on every record binds the ciphertext
//! to its scope+slug+key triple, so an attacker who exfiltrates one row
//! cannot paste its ciphertext under another key without the AEAD tag
//! failing.

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock};

mod cipher;
mod store;

pub use cipher::{aad_for, aad_for_legacy, Cipher, MasterKey};
pub use store::{SecretRecord, SqliteSecretStore};

/// Backend-agnostic interface for the encrypted secret store.
///
/// OSS ships [`SqliteSecretStore`]; downstream binaries (e.g. wshm-pro)
/// can plug in their own backend (Postgres, etc.) by implementing this
/// trait and passing the boxed value through `DaemonExtensions.secrets`.
///
/// The cipher (AES-256-GCM) wraps every plaintext before it leaves the
/// process; persistence layers see only ciphertext + nonce + AAD.
#[async_trait]
pub trait SecretStore: Send + Sync {
    /// List all stored secrets, values masked.
    async fn list(&self) -> Result<Vec<SecretRecord>>;

    /// Insert or update a secret. Returns the row id.
    async fn put(
        &self,
        scope: Scope,
        slug: Option<&str>,
        key: &str,
        plaintext: &str,
        updated_by: Option<i64>,
    ) -> Result<i64>;

    /// Read & decrypt a secret by logical identity (scope+slug+key).
    /// Returns `None` if not present.
    async fn get(&self, scope: Scope, slug: Option<&str>, key: &str) -> Result<Option<String>>;

    /// Synchronous variant of [`Self::get`] usable from non-async daemon
    /// code (scheduler/poller). Implementations may share a connection
    /// pool but must NOT block the async runtime — use a separate sync
    /// connection or `block_in_place`.
    fn get_blocking(&self, scope: Scope, slug: Option<&str>, key: &str) -> Result<Option<String>>;

    /// Decrypt a secret by row id and write an audit row.
    async fn reveal(&self, id: i64, user_id: Option<i64>) -> Result<Option<String>>;

    /// Delete a secret by row id, with audit. Returns true if a row was
    /// deleted.
    async fn delete(&self, id: i64, user_id: Option<i64>) -> Result<bool>;
}

/// Where a secret applies — `Global` for daemon-wide values, `Repo` for
/// per-repository overrides keyed by `owner/repo` slug.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Global,
    Repo,
}

impl Scope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Scope::Global => "global",
            Scope::Repo => "repo",
        }
    }
    #[allow(clippy::should_implement_trait)] // returns anyhow::Result, not std FromStr's Err shape
    pub fn from_str(s: &str) -> Result<Self> {
        match s {
            "global" => Ok(Scope::Global),
            "repo" => Ok(Scope::Repo),
            other => Err(anyhow!("invalid scope: {other}")),
        }
    }
}

/// Resolve a secret value: look in `store` first (most specific scope wins),
/// then fall back to the named env var. Returns `None` if neither is found.
///
/// Lookup order for a per-repo lookup:
///   1. `secrets[scope=repo, slug=<slug>, key=<key>]`
///   2. `secrets[scope=global, key=<key>]`
///   3. `std::env::var(<env_name>)`
pub fn resolve(
    store: Option<&Arc<dyn SecretStore>>,
    repo_slug: Option<&str>,
    key: &str,
    env_name: &str,
) -> Option<String> {
    if let Some(s) = store {
        if let Some(slug) = repo_slug {
            if let Ok(Some(v)) = s.get_blocking(Scope::Repo, Some(slug), key) {
                return Some(v);
            }
        }
        if let Ok(Some(v)) = s.get_blocking(Scope::Global, None, key) {
            return Some(v);
        }
    }
    std::env::var(env_name).ok().filter(|v| !v.is_empty())
}

/// Synchronous [`SecretStore::list`] for non-async callers (`wshm login
/// --status`, `wshm doctor`). Only valid on a multi-thread Tokio runtime
/// (`#[tokio::main]` default): `block_in_place` would panic on a
/// current-thread runtime, so we bail instead of guessing.
pub fn list_blocking(store: &Arc<dyn SecretStore>) -> Result<Vec<SecretRecord>> {
    let handle = tokio::runtime::Handle::try_current().context("no Tokio runtime")?;
    if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
        bail!("secret store listing needs a multi-thread runtime");
    }
    tokio::task::block_in_place(|| handle.block_on(store.list()))
}

/// Human-readable description of where a GitHub token would come from in
/// the encrypted store, or `None` when the store holds no `github_token`
/// at all. Used by `login --status` so the label reflects the real source
/// instead of the env var the token may have been hydrated into.
pub fn github_token_source(store: &Arc<dyn SecretStore>) -> Option<String> {
    let global = store
        .get_blocking(Scope::Global, None, "github_token")
        .ok()
        .flatten()
        .filter(|v| !v.trim().is_empty());
    let repo_scoped: Vec<String> = list_blocking(store)
        .map(|recs| {
            recs.into_iter()
                .filter(|r| r.key == "github_token" && r.scope == Scope::Repo.as_str())
                .filter_map(|r| r.slug)
                .collect()
        })
        .unwrap_or_default();
    let overrides = |slugs: &[String]| {
        let shown: Vec<&str> = slugs.iter().take(5).map(String::as_str).collect();
        let more = if slugs.len() > 5 { ", …" } else { "" };
        format!("{}{more}", shown.join(", "))
    };
    match (global.is_some(), repo_scoped.len()) {
        (false, 0) => None,
        (true, 0) => Some("secret store, scope=global".to_string()),
        (true, n) => Some(format!(
            "secret store, scope=global + {n} repo override(s): {}",
            overrides(&repo_scoped)
        )),
        (false, n) => Some(format!(
            "secret store, repo-scoped only ({n}): {}",
            overrides(&repo_scoped)
        )),
    }
}

/// Process-wide secret store handle, populated by the daemon at startup so
/// non-async callers (e.g. `Config::github_token`) can resolve secrets
/// without threading the store through every signature.
static GLOBAL: OnceLock<Arc<dyn SecretStore>> = OnceLock::new();

/// Install the process-wide secret store. Idempotent — subsequent calls are
/// no-ops so a `cargo test` calling `install_global` twice doesn't panic.
pub fn install_global(store: Arc<dyn SecretStore>) {
    let _ = GLOBAL.set(store);
}

/// Returns the process-wide secret store if [`install_global`] was called.
pub fn global() -> Option<Arc<dyn SecretStore>> {
    GLOBAL.get().cloned()
}

/// Install the store of this machine, `~/.wshm/secrets.db`, when
/// `WSHM_MASTER_KEY` is set and no other store is installed (wshm-pro brings
/// its own).
pub fn install_local() {
    let key = std::env::var("WSHM_MASTER_KEY").unwrap_or_default();
    if key.trim().is_empty() || global().is_some() {
        return;
    }
    let path = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".wshm")
        .join("secrets.db");
    match open_local(&path, &key) {
        Ok(store) => install_global(store),
        Err(e) => tracing::error!("Secret store not opened: {e:#}"),
    }
}

fn open_local(path: &std::path::Path, master_key: &str) -> Result<Arc<dyn SecretStore>> {
    let key = MasterKey::from_hex(master_key).context("WSHM_MASTER_KEY")?;
    Ok(Arc::new(SqliteSecretStore::open(path, &key)?))
}

/// Sanity check on the master key: must be exactly 32 bytes of hex.
pub fn validate_master_key(hex_str: &str) -> Result<()> {
    let bytes = hex::decode(hex_str.trim()).context("WSHM_MASTER_KEY is not valid hex")?;
    if bytes.len() != 32 {
        bail!(
            "WSHM_MASTER_KEY must be 32 bytes (64 hex chars), got {} bytes",
            bytes.len()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_local_store_needs_the_same_master_key() {
        let path = std::env::temp_dir().join(format!("wshm-secrets-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let (key, other) = ("11".repeat(32), "22".repeat(32));

        let store = open_local(&path, &key).unwrap();
        let saved = store.put(Scope::Global, None, "github_token", "tok-123", None);
        saved.await.unwrap();
        drop(store);
        assert!(!String::from_utf8_lossy(&std::fs::read(&path).unwrap()).contains("tok-123"));

        let read = |k: &str| {
            let store = open_local(&path, k).unwrap();
            store.get_blocking(Scope::Global, None, "github_token")
        };
        assert_eq!(read(&key).unwrap().as_deref(), Some("tok-123"));
        assert!(read(&other).is_err());
        let err = open_local(&path, "abc").err().unwrap();
        assert!(format!("{err:#}").contains("WSHM_MASTER_KEY"), "{err:#}");
        std::fs::remove_file(&path).unwrap();
    }
}
