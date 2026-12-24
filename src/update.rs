use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

const GITHUB_API: &str = "https://api.github.com";

/// Per-binary update configuration. Passed to all update functions so the
/// same code serves both the OSS binary and wshm-pro without duplication.
#[derive(Copy, Clone)]
pub struct UpdateConfig<'a> {
    /// Short binary name, e.g. `"wshm"` or `"wshm-pro"`.
    pub binary_name: &'static str,
    /// GitHub repo that hosts release assets, e.g. `"wshm-dev/wshm"`.
    pub repo: &'a str,
    /// Version suffix to strip before semver comparison, e.g. `Some("-pro")`.
    pub version_suffix: Option<&'static str>,
}

impl<'a> UpdateConfig<'a> {
    /// Update source of the running binary: its own releases, or `repo`
    /// (`[update] repo`). wshm-pro must never be replaced by the OSS binary.
    pub fn for_this_binary(repo: Option<&'a str>) -> Self {
        let mut cfg = match crate::pro_hooks::pro_version() {
            Some(_) => Self::pro(),
            None => Self::oss(),
        };
        if let Some(repo) = repo {
            cfg.repo = repo;
        }
        cfg
    }

    pub const fn oss() -> Self {
        Self {
            binary_name: "wshm",
            repo: "wshm-dev/wshm",
            version_suffix: None,
        }
    }

    pub const fn pro() -> Self {
        Self {
            binary_name: "wshm-pro",
            repo: "wshm-dev/homebrew-tap",
            version_suffix: Some("-pro"),
        }
    }
}

/// Current version from Cargo.toml
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// The installed binary that an update replaces.
struct Install {
    exe: PathBuf,
    version: String,
    container: bool,
    api: String,
}

impl Install {
    fn current() -> Result<Self> {
        Ok(Self {
            exe: std::env::current_exe().context("Cannot determine current executable path")?,
            version: current_version().to_string(),
            container: in_container(),
            api: GITHUB_API.to_string(),
        })
    }

    /// What to do instead, when the binary must not replace itself.
    fn other_way(&self, binary_name: &str) -> Option<String> {
        if self.container {
            return Some(
                "wshm runs in a container: pull the new image and recreate the container \
                 (`docker compose pull && docker compose up -d`)."
                    .to_string(),
            );
        }
        // Homebrew puts a symlink in the PATH.
        let real = self.exe.canonicalize().unwrap_or_else(|_| self.exe.clone());
        let path = real.to_string_lossy();
        (path.contains("/Cellar/") || path.contains("/homebrew/"))
            .then(|| format!("Installed with Homebrew: run `brew upgrade {binary_name}` instead."))
    }
}

/// Only the Docker image is built with musl, and no musl archive is released.
fn in_container() -> bool {
    cfg!(target_env = "musl")
        || std::path::Path::new("/.dockerenv").exists()
        || std::path::Path::new("/run/.containerenv").exists()
        || std::env::var_os("KUBERNETES_SERVICE_HOST").is_some()
}

fn asset_target(os: &str, arch: &str) -> Result<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("macos", "x86_64") => Ok("x86_64-apple-darwin"),
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Ok("aarch64-unknown-linux-gnu"),
        ("windows", "x86_64") => Ok("x86_64-pc-windows-msvc"),
        _ => anyhow::bail!("Unsupported platform: {os}/{arch}"),
    }
}

async fn fetch_latest_release(
    http: &reqwest::Client,
    api: &str,
    repo: &str,
    binary_name: &str,
    token: Option<&str>,
) -> Result<(String, String)> {
    let url = format!("{api}/repos/{repo}/releases/latest");

    let body = crate::retry::with_retry("update: fetch latest release", || async {
        let mut req = http
            .get(&url)
            .header("User-Agent", format!("{binary_name}-updater"))
            .header("Accept", "application/vnd.github+json");
        if let Some(t) = token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        let resp = req.send().await.context("Failed to fetch latest release")?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            let end = crate::ai::prompts::truncate_utf8(&body, 200);
            let safe_body = &body[..end];
            anyhow::bail!("GitHub API error ({status}): {safe_body}");
        }
        Ok::<_, anyhow::Error>(body)
    })
    .await?;

    let json: serde_json::Value = serde_json::from_str(&body)?;
    let tag = json["tag_name"]
        .as_str()
        .context("Missing tag_name in release")?
        .to_string();
    let html_url = json["html_url"].as_str().unwrap_or("").to_string();

    Ok((tag, html_url))
}

async fn fetch_release_assets(
    http: &reqwest::Client,
    api: &str,
    repo: &str,
    binary_name: &str,
    tag: &str,
    token: Option<&str>,
) -> Result<Vec<(String, String)>> {
    let url = format!("{api}/repos/{repo}/releases/tags/{tag}");

    let text = crate::retry::with_retry("update: fetch release assets", || async {
        let mut req = http
            .get(&url)
            .header("User-Agent", format!("{binary_name}-updater"))
            .header("Accept", "application/vnd.github+json");
        if let Some(t) = token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        let resp = req.send().await.context("Failed to fetch release assets")?;
        if !resp.status().is_success() {
            anyhow::bail!("Failed to fetch release {tag} ({})", resp.status());
        }
        Ok::<_, anyhow::Error>(resp.text().await?)
    })
    .await?;

    let json: serde_json::Value = serde_json::from_str(&text)?;
    let assets = json["assets"]
        .as_array()
        .context("Missing assets in release")?;

    let mut result = Vec::new();
    for asset in assets {
        let name = asset["name"].as_str().unwrap_or("").to_string();
        let download_url = asset["url"].as_str().unwrap_or("").to_string();
        if !name.is_empty() && !download_url.is_empty() {
            result.push((name, download_url));
        }
    }

    Ok(result)
}

async fn download_asset(
    http: &reqwest::Client,
    binary_name: &str,
    api_url: &str,
    token: Option<&str>,
) -> Result<Vec<u8>> {
    crate::retry::with_retry("update: download asset", || async {
        let mut req = http
            .get(api_url)
            .header("User-Agent", format!("{binary_name}-updater"))
            .header("Accept", "application/octet-stream");
        if let Some(t) = token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        let resp = req.send().await.context("Failed to download asset")?;
        if !resp.status().is_success() {
            anyhow::bail!("Failed to download asset ({})", resp.status());
        }
        Ok(resp.bytes().await?.to_vec())
    })
    .await
}

async fn fetch_checksums(
    http: &reqwest::Client,
    binary_name: &str,
    tag: &str,
    token: Option<&str>,
    assets: &[(String, String)],
) -> Result<String> {
    let checksums_name = format!("checksums-{tag}.sha256");
    let asset_url = assets
        .iter()
        .find(|(name, _)| name == &checksums_name || name == "checksums.txt")
        .map(|(_, url)| url.as_str())
        .with_context(|| format!("No checksums file found in release {tag}"))?;

    let data = download_asset(http, binary_name, asset_url, token).await?;
    String::from_utf8(data).context("Checksums file is not valid UTF-8")
}

/// Hash of `archive` in a `sha256sum` listing ("<hash>  <file name>").
fn parse_checksum(checksums: &str, archive: &str) -> Result<String> {
    for line in checksums.lines() {
        let mut fields = line.split_whitespace();
        if let (Some(hash), Some(name)) = (fields.next(), fields.next()) {
            if name.trim_start_matches('*') == archive {
                return Ok(hash.to_string());
            }
        }
    }
    anyhow::bail!(
        "This release has no verified {archive} yet, nothing was changed. Try again later."
    )
}

fn archive_name(binary_name: &str, target: &str) -> String {
    let ext = if target.contains("windows") {
        "zip"
    } else {
        "tar.gz"
    };
    format!("{binary_name}-{target}.{ext}")
}

async fn download_binary(
    http: &reqwest::Client,
    binary_name: &str,
    asset_name: &str,
    token: Option<&str>,
    assets: &[(String, String)],
) -> Result<Vec<u8>> {
    let asset_url = assets
        .iter()
        .find(|(name, _)| name == asset_name)
        .map(|(_, url)| url.as_str())
        .with_context(|| format!("Asset {asset_name} not found in release"))?;

    info!("Downloading {asset_name}...");
    download_asset(http, binary_name, asset_url, token).await
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

fn extract_from_targz(binary_name: &str, archive_data: &[u8]) -> Result<Vec<u8>> {
    use std::io::Read;
    let decoder = flate2::read::GzDecoder::new(archive_data);
    let mut archive = tar::Archive::new(decoder);

    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?;
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == binary_name {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            return Ok(buf);
        }
    }
    anyhow::bail!("{binary_name} binary not found in archive")
}

fn extract_from_zip(binary_name: &str, archive_data: &[u8]) -> Result<Vec<u8>> {
    use std::io::Read;
    let cursor = std::io::Cursor::new(archive_data);
    let mut zip = zip::ZipArchive::new(cursor)?;

    let exe_name = format!("{binary_name}.exe");
    for i in 0..zip.len() {
        let mut file = zip.by_index(i)?;
        let file_name = file.name()?.to_string();
        if file_name.ends_with(&exe_name) || file_name == binary_name {
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)?;
            return Ok(buf);
        }
    }
    anyhow::bail!("{binary_name} binary not found in zip archive")
}

fn replace_binary(current_exe: &Path, binary_name: &str, new_binary: &[u8]) -> Result<()> {
    if current_exe.starts_with("/usr/bin/") {
        warn!(
            "{} may be managed by a package manager. Consider using your package manager to upgrade.",
            current_exe.display()
        );
    }

    let parent = current_exe
        .parent()
        .context("Cannot determine binary directory")?;

    let tmp_path = parent.join(format!(".{binary_name}-update.tmp"));
    let mut f = fs::File::create(&tmp_path)?;
    f.write_all(new_binary)?;
    f.flush()?;
    drop(f);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755))?;
    }

    // The release build may need a newer libc than this system has.
    let version = std::process::Command::new(&tmp_path)
        .arg("--version")
        .output();
    if !version.is_ok_and(|v| v.status.success()) {
        let _ = fs::remove_file(&tmp_path);
        anyhow::bail!("The new binary does not start on this system, nothing was changed.");
    }

    let bak_path = parent.join(format!(".{binary_name}-old.bak"));
    if bak_path.exists() {
        let _ = fs::remove_file(&bak_path);
    }
    fs::rename(current_exe, &bak_path)
        .with_context(|| format!("Failed to backup current binary to {}", bak_path.display()))?;

    if let Err(e) = fs::rename(&tmp_path, current_exe) {
        warn!("Failed to install new binary, rolling back: {e}");
        let _ = fs::rename(&bak_path, current_exe);
        anyhow::bail!("Update failed: {e}");
    }

    let _ = fs::remove_file(&bak_path);

    Ok(())
}

fn strip_version<'a>(s: &'a str, suffix: Option<&str>) -> &'a str {
    let s = s.strip_prefix('v').unwrap_or(s);
    if let Some(suf) = suffix {
        s.strip_suffix(suf).unwrap_or(s)
    } else {
        s
    }
}

fn parse_version(s: &str) -> (u64, u64, u64) {
    let parts: Vec<u64> = s.split('.').filter_map(|p| p.parse().ok()).collect();
    (
        parts.first().copied().unwrap_or(0),
        parts.get(1).copied().unwrap_or(0),
        parts.get(2).copied().unwrap_or(0),
    )
}

fn is_newer(cfg: &UpdateConfig<'_>, remote_tag: &str, local: &str) -> bool {
    parse_version(strip_version(remote_tag, cfg.version_suffix))
        > parse_version(strip_version(local, cfg.version_suffix))
}

fn integrity_path(exe: &Path, binary_name: &str) -> PathBuf {
    exe.with_file_name(format!(".{binary_name}-binary.sha256"))
}

fn store_binary_hash(exe: &Path, binary_name: &str) -> Result<()> {
    let data = fs::read(exe).context("Failed to read binary for hash")?;
    let hash = sha256_hex(&data);
    fs::write(
        integrity_path(exe, binary_name),
        format!("{hash}  {binary_name}\n"),
    )?;
    info!("Stored binary integrity hash: {hash}");
    Ok(())
}

/// Check for updates and optionally apply them.
/// Returns the tag of the newer release (applied when `apply`), `None` if
/// already up-to-date.
pub async fn check_and_update(
    cfg: &UpdateConfig<'_>,
    apply: bool,
    json: bool,
) -> Result<Option<String>> {
    update_install(cfg, &Install::current()?, apply, json).await
}

async fn update_install(
    cfg: &UpdateConfig<'_>,
    install: &Install,
    apply: bool,
    json: bool,
) -> Result<Option<String>> {
    let http = reqwest::Client::new();
    let token = std::env::var("GITHUB_TOKEN").ok();
    let token_ref = token.as_deref();

    let (tag, url) =
        fetch_latest_release(&http, &install.api, cfg.repo, cfg.binary_name, token_ref).await?;
    let remote_version = tag.strip_prefix('v').unwrap_or(&tag);
    let local_version = install.version.as_str();
    let other_way = install.other_way(cfg.binary_name);

    if !is_newer(cfg, &tag, local_version) {
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "status": "up-to-date",
                    "current": local_version,
                    "latest": remote_version,
                })
            );
        } else {
            println!("Already up-to-date (v{local_version}).");
        }
        return Ok(None);
    }

    if json {
        println!(
            "{}",
            serde_json::json!({
                "status": if apply { "updating" } else { "update-available" },
                "current": local_version,
                "latest": remote_version,
                "url": url,
            })
        );
    } else {
        println!("Update available: v{local_version} → v{remote_version}");
        if !apply {
            match &other_way {
                Some(how) => println!("{how}"),
                None => println!(
                    "Run `{} update --apply` to install the update.",
                    cfg.binary_name
                ),
            }
        }
    }

    if !apply {
        return Ok(Some(tag));
    }
    if let Some(how) = other_way {
        anyhow::bail!(how);
    }

    let target = asset_target(std::env::consts::OS, std::env::consts::ARCH)?;
    let archive = archive_name(cfg.binary_name, target);
    let assets = fetch_release_assets(
        &http,
        &install.api,
        cfg.repo,
        cfg.binary_name,
        &tag,
        token_ref,
    )
    .await?;
    let checksums = fetch_checksums(&http, cfg.binary_name, &tag, token_ref, &assets).await?;
    let expected_hash = parse_checksum(&checksums, &archive)?;
    info!("Expected SHA256: {expected_hash}");

    let archive_data =
        download_binary(&http, cfg.binary_name, &archive, token_ref, &assets).await?;

    let actual_hash = sha256_hex(&archive_data);
    if actual_hash != expected_hash {
        anyhow::bail!(
            "Checksum mismatch!\n  Expected: {expected_hash}\n  Got:      {actual_hash}\n\nBinary may have been tampered with. Aborting update."
        );
    }
    info!("Checksum verified: {actual_hash}");

    let binary = if target.contains("windows") {
        extract_from_zip(cfg.binary_name, &archive_data)?
    } else {
        extract_from_targz(cfg.binary_name, &archive_data)?
    };

    replace_binary(&install.exe, cfg.binary_name, &binary)?;
    store_binary_hash(&install.exe, cfg.binary_name)?;

    if !json {
        println!("Updated to v{remote_version} ({})", install.exe.display());
        println!("SHA256: {actual_hash}");
    }

    Ok(Some(tag))
}

/// Background check of the daemon; installs only with `apply`. Returns
/// whether a new version was installed: it runs at the next start.
pub async fn auto_check_and_update(cfg: &UpdateConfig<'_>, apply: bool) -> bool {
    match check_and_update(cfg, apply, false).await {
        Ok(Some(tag)) if apply => {
            info!("Auto-updated {} to {tag}", cfg.binary_name);
            if std::env::var("INVOCATION_ID").is_ok() {
                info!("Exiting for systemd restart with new binary...");
                // Our unit has Restart=on-failure: after exit(0) the daemon
                // would stay stopped.
                std::process::exit(75);
            }
            warn!("Restart the daemon to run {tag}");
            return true;
        }
        Ok(Some(tag)) => info!("{} {tag} is available", cfg.binary_name),
        Ok(None) => info!("Auto-update check: {} already up-to-date", cfg.binary_name),
        Err(e) => warn!("Auto-update check failed: {e:#}"),
    }
    false
}

/// Return a JSON status object for the update check (used by web API).
pub async fn check_update_status(cfg: &UpdateConfig<'_>) -> Result<serde_json::Value> {
    let http = reqwest::Client::new();
    let token = std::env::var("GITHUB_TOKEN").ok();
    let token_ref = token.as_deref();

    let (tag, url) =
        fetch_latest_release(&http, GITHUB_API, cfg.repo, cfg.binary_name, token_ref).await?;
    let remote_version = tag.strip_prefix('v').unwrap_or(&tag);
    let local_version = current_version();

    let status = if is_newer(cfg, &tag, local_version) {
        "update-available"
    } else {
        "up-to-date"
    };

    Ok(serde_json::json!({
        "status": status,
        "current": local_version,
        "latest": remote_version,
        "url": url,
    }))
}

// ── Binary integrity ─────────────────────────────────────────

/// Verify the running binary hasn't been modified since last update.
/// Returns `Ok(true)` if valid, `Ok(false)` if tampered, `Err` if no hash stored.
pub fn verify_binary_integrity(cfg: &UpdateConfig<'_>) -> Result<bool> {
    let exe = std::env::current_exe().context("Cannot determine current exe")?;
    let integrity = integrity_path(&exe, cfg.binary_name);
    if !integrity.exists() {
        return Err(anyhow::anyhow!(
            "No integrity hash stored (first run or manual install)"
        ));
    }

    let stored = fs::read_to_string(&integrity)?;
    let expected = stored
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().next())
        .context("Invalid integrity file")?;

    let data = fs::read(&exe).context("Cannot read current binary")?;
    let actual = sha256_hex(&data);

    if actual == expected {
        Ok(true)
    } else {
        warn!(
            "Binary integrity check FAILED!\n  Expected: {expected}\n  Actual:   {actual}\n  Path: {}",
            exe.display()
        );
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_newer_oss() {
        let cfg = UpdateConfig::oss();
        assert!(is_newer(&cfg, "v0.2.0", "0.1.0"));
        assert!(is_newer(&cfg, "v1.0.0", "0.9.9"));
        assert!(is_newer(&cfg, "0.1.1", "0.1.0"));
        assert!(!is_newer(&cfg, "v0.1.0", "0.1.0"));
        assert!(!is_newer(&cfg, "v0.1.0", "0.2.0"));
    }

    #[test]
    fn test_is_newer_pro() {
        let cfg = UpdateConfig::pro();
        assert!(is_newer(&cfg, "v0.28.1-pro", "0.28.0-pro"));
        assert!(is_newer(&cfg, "v1.0.0-pro", "0.9.9-pro"));
        assert!(!is_newer(&cfg, "v0.28.1-pro", "0.28.1-pro"));
        assert!(!is_newer(&cfg, "v0.28.0-pro", "0.28.1-pro"));
    }

    #[test]
    fn test_parse_checksum() {
        let checksums = "bad  wshm-pro-x86_64-unknown-linux-gnu.tar.gz\nbad  wshm-x86_64-unknown-linux-gnu.tar.gz.sig\nabc123  wshm-x86_64-unknown-linux-gnu.tar.gz\ndef456 *wshm-aarch64-apple-darwin.tar.gz\n";
        let hash = |target| parse_checksum(checksums, &archive_name("wshm", target));
        assert_eq!(hash("x86_64-unknown-linux-gnu").unwrap(), "abc123");
        assert_eq!(hash("aarch64-apple-darwin").unwrap(), "def456");
        assert!(hash("x86_64-pc-windows-msvc").is_err());
    }

    #[test]
    fn test_sha256_hex() {
        let hash = sha256_hex(b"hello world");
        assert_eq!(
            hash,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }

    #[test]
    fn extract_from_zip_finds_the_binary() {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            w.start_file("README.txt", opts).unwrap();
            w.write_all(b"readme").unwrap();
            w.start_file("wshm.exe", opts).unwrap();
            w.write_all(b"binary-bytes").unwrap();
            w.finish().unwrap();
        }
        let out = extract_from_zip("wshm", buf.get_ref()).unwrap();
        assert_eq!(out, b"binary-bytes");
        assert!(extract_from_zip("other", buf.get_ref()).is_err());
    }

    #[test]
    fn every_released_archive_has_a_target() {
        for (os, arch, target) in [
            ("linux", "x86_64", "x86_64-unknown-linux-gnu"),
            ("linux", "aarch64", "aarch64-unknown-linux-gnu"),
            ("macos", "x86_64", "x86_64-apple-darwin"),
            ("macos", "aarch64", "aarch64-apple-darwin"),
            ("windows", "x86_64", "x86_64-pc-windows-msvc"),
        ] {
            assert_eq!(asset_target(os, arch).unwrap(), target);
        }
        assert!(asset_target("windows", "aarch64").is_err());
    }

    #[test]
    fn repo_can_be_configured() {
        assert_eq!(UpdateConfig::for_this_binary(None).repo, "wshm-dev/wshm");
        assert_eq!(
            UpdateConfig::for_this_binary(Some("me/fork")).repo,
            "me/fork"
        );
        let settings: crate::config::GlobalConfig =
            toml::from_str("[update]\nrepo = \"me/fork\"").unwrap();
        assert_eq!(settings.update.repo.as_deref(), Some("me/fork"));
        assert!(!settings.update.enabled && !settings.update.auto_apply);
    }

    /// An installed wshm 0.1.0, and a fake GitHub whose latest release is
    /// v9.9.9 with this binary and these checksums.
    #[cfg(unix)]
    async fn install(
        dir: &Path,
        new_binary: &str,
        checksums: impl Fn(&str, &str) -> String,
    ) -> Install {
        use axum::{routing::get, Json, Router};
        #[allow(deprecated)]
        rustls::crypto::ring::default_provider()
            .install_default()
            .ok();
        let target = asset_target(std::env::consts::OS, std::env::consts::ARCH).unwrap();
        let archive = archive_name("wshm", target);
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut header = tar::Header::new_gnu();
        header.set_size(new_binary.len() as u64);
        header.set_mode(0o755);
        tar.append_data(&mut header, "wshm", new_binary.as_bytes())
            .unwrap();
        let data = tar.into_inner().unwrap().finish().unwrap();
        let sums = checksums(&sha256_hex(&data), &archive);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let release = serde_json::json!({
            "tag_name": "v9.9.9",
            "html_url": "",
            "assets": [
                {"name": archive, "url": format!("{api}/archive")},
                {"name": "checksums.txt", "url": format!("{api}/checksums")},
            ],
        });
        let latest = release.clone();
        let app = Router::new()
            .route(
                "/repos/wshm-dev/wshm/releases/latest",
                get(|| async { Json(latest) }),
            )
            .route(
                "/repos/wshm-dev/wshm/releases/tags/v9.9.9",
                get(|| async { Json(release) }),
            )
            .route("/archive", get(|| async { data }))
            .route("/checksums", get(|| async { sums }));
        tokio::spawn(async move { axum::serve(listener, app).await });

        let exe = dir.join("wshm");
        fs::write(&exe, "old").unwrap();
        Install {
            exe,
            version: "0.1.0".into(),
            container: false,
            api,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn update_replaces_the_binary_only_when_it_is_safe() {
        const WORKS: &str = "#!/bin/sh\necho wshm 9.9.9\n";
        let cfg = UpdateConfig::oss();
        let dir = std::env::temp_dir().join(format!("wshm-update-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let sum = |hash: &str, archive: &str| format!("{hash}  {archive}\n");
        let on_disk = || fs::read_to_string(dir.join("wshm")).unwrap();

        // Check only.
        let mut wshm = install(&dir, WORKS, sum).await;
        let newer = update_install(&cfg, &wshm, false, false).await.unwrap();
        assert_eq!(
            (newer.as_deref(), on_disk().as_str()),
            (Some("v9.9.9"), "old")
        );

        // In a container, the image is updated instead.
        wshm.container = true;
        let err = update_install(&cfg, &wshm, true, false).await.unwrap_err();
        assert!(err.to_string().contains("pull the new image"), "{err}");
        assert_eq!(on_disk(), "old");

        wshm.container = false;
        wshm.exe = "/opt/homebrew/Cellar/wshm/9.9.8/bin/wshm".into();
        let how = wshm.other_way("wshm").unwrap();
        assert!(how.contains("brew upgrade wshm"), "{how}");

        // Only the archive of another binary has a checksum.
        let pro = |hash: &str, archive: &str| {
            format!("{hash}  {}\n", archive.replace("wshm", "wshm-pro"))
        };
        let wshm = install(&dir, WORKS, pro).await;
        let err = update_install(&cfg, &wshm, true, false).await.unwrap_err();
        assert!(err.to_string().contains("no verified"), "{err}");
        assert_eq!(on_disk(), "old");

        // The new binary does not start here.
        let wshm = install(&dir, "#!/bin/sh\nexit 1\n", sum).await;
        let err = update_install(&cfg, &wshm, true, false).await.unwrap_err();
        assert!(err.to_string().contains("does not start"), "{err}");
        assert_eq!(on_disk(), "old");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        let wshm = install(&dir, WORKS, sum).await;
        update_install(&cfg, &wshm, true, false).await.unwrap();
        assert_eq!(on_disk(), WORKS);
        fs::remove_dir_all(&dir).unwrap();
    }
}
