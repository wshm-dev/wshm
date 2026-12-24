use anyhow::{Context, Result};
use std::path::Path;
use tracing::info;

/// Answers git's request for a credential from the environment.
const CREDENTIAL_HELPER: &str = r#"!f() { test "$1" = get && printf 'username=%s\npassword=%s\n' "$WSHM_GIT_USER" "$WSHM_GIT_TOKEN"; }; f"#;

/// Clone a repository to a local path.
pub fn clone_repo(url: &str, path: &Path, token: &str) -> Result<git2::Repository> {
    clone_repo_as(url, path, "x-access-token", token)
}

/// [`clone_repo`] with an explicit HTTP user name (GitLab: `oauth2`).
///
/// Runs the `git` command, which every user of the checkout needs anyway. The
/// token stays in the environment: it is neither on the command line nor in
/// `.git/config`.
pub fn clone_repo_as(url: &str, path: &Path, user: &str, token: &str) -> Result<git2::Repository> {
    info!("Cloning {url} to {}", path.display());

    let mut cmd = std::process::Command::new("git");
    cmd.args(crate::pipelines::repro::GIT_HARDENING);
    // A credential of this host only: with an `Authorization` header, git
    // would also give the token to the target of a redirect.
    let origin = reqwest::Url::parse(url).map(|u| u.origin());
    if let Some(origin) = origin.ok().filter(|o| o.is_tuple() && !token.is_empty()) {
        cmd.arg("-c")
            .arg(format!(
                "credential.{}.helper={CREDENTIAL_HELPER}",
                origin.ascii_serialization()
            ))
            .env("WSHM_GIT_USER", user)
            .env("WSHM_GIT_TOKEN", token);
    }
    cmd.args(["clone", "--quiet", "--", url])
        .arg(path)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .stdin(std::process::Stdio::null());
    let out = cmd
        .output()
        .context("Failed to run git (is it installed?)")?;
    if !out.status.success() {
        anyhow::bail!(
            "Failed to clone {url}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    git2::Repository::open(path).with_context(|| format!("Failed to open {}", path.display()))
}

/// Check if a branch has merge conflicts with the base branch.
pub fn has_conflicts(repo: &git2::Repository, head_ref: &str, base_ref: &str) -> Result<bool> {
    let head = repo
        .find_branch(head_ref, git2::BranchType::Local)
        .or_else(|_| repo.find_branch(&format!("origin/{head_ref}"), git2::BranchType::Remote))
        .context("Failed to find head branch")?;

    let base = repo
        .find_branch(base_ref, git2::BranchType::Local)
        .or_else(|_| repo.find_branch(&format!("origin/{base_ref}"), git2::BranchType::Remote))
        .context("Failed to find base branch")?;

    let head_commit = head.get().peel_to_commit()?;
    let base_commit = base.get().peel_to_commit()?;

    let ancestor = repo.merge_base(head_commit.id(), base_commit.id())?;
    let ancestor_commit = repo.find_commit(ancestor)?;

    let head_tree = head_commit.tree()?;
    let base_tree = base_commit.tree()?;
    let ancestor_tree = ancestor_commit.tree()?;

    let index = repo.merge_trees(&ancestor_tree, &base_tree, &head_tree, None)?;

    Ok(index.has_conflicts())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            ok.status.success(),
            "{}",
            String::from_utf8_lossy(&ok.stderr)
        );
    }

    #[test]
    fn clone_keeps_history_and_origin() {
        let tmp = tempdir("clone");
        let src = tmp.join("src");
        std::fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-q", "-b", "main"]);
        git(&src, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git(&src, &["commit", "-q", "--allow-empty", "-m", "two"]);
        let url = format!("file://{}", src.display());
        let repo = clone_repo(&url, &tmp.join("a/b"), "s3cr3t").unwrap();
        let config = std::fs::read_to_string(repo.path().join("config")).unwrap();
        assert!(
            !config.contains("credential") && !config.contains("s3cr3t"),
            "{config}"
        );
        let origin = repo.find_remote("origin").unwrap();
        assert_eq!(origin.url().unwrap(), url);
        let mut walk = repo.revwalk().unwrap();
        walk.push_head().unwrap();
        assert_eq!(walk.count(), 2);
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Answer one connection per response, and return the requests.
    fn serve(responses: Vec<String>) -> (u16, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = std::thread::spawn(move || {
            let answer = |response: String| {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = vec![0u8; 8192];
                let n = s.read(&mut buf).unwrap();
                let end = "Content-Length: 0\r\nConnection: close\r\n\r\n";
                s.write_all(format!("HTTP/1.1 {response}\r\n{end}").as_bytes())
                    .unwrap();
                String::from_utf8_lossy(&buf[..n]).to_string()
            };
            responses.into_iter().map(answer).collect()
        });
        (port, requests)
    }

    const LOGIN: &str = "401 Unauthorized\r\nWWW-Authenticate: Basic";

    /// The host gets the token when it asks for it; the error does not show it.
    #[test]
    fn clone_sends_the_token_to_its_host() {
        let (port, requests) = serve(vec![LOGIN.into(), "404 Not Found".into()]);
        let tmp = tempdir("auth");
        let url = format!("http://127.0.0.1:{port}/acme/app.git");
        let Err(err) = clone_repo_as(&url, &tmp.join("x"), "oauth2", "s3cr3t") else {
            panic!("clone should fail");
        };
        let basic = base64::engine::general_purpose::STANDARD.encode("oauth2:s3cr3t");
        let requests = requests.join().unwrap();
        assert!(!requests[0].contains("Authorization"));
        assert!(requests[1].contains(&format!("Authorization: Basic {basic}")));
        let err = format!("{err:#}");
        assert!(!err.contains("s3cr3t") && !err.contains(&basic), "{err}");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn clone_does_not_send_the_token_to_a_redirect_target() {
        let (other, requests) = serve(vec![LOGIN.into()]);
        let (port, _) = serve(vec![format!(
            "302 Found\r\nLocation: http://127.0.0.1:{other}/app.git/info/refs?service=git-upload-pack"
        )]);
        let tmp = tempdir("redirect");
        let url = format!("http://127.0.0.1:{port}/app.git");
        assert!(clone_repo_as(&url, &tmp.join("x"), "oauth2", "s3cr3t").is_err());
        let request = &requests.join().unwrap()[0];
        assert!(!request.contains("Authorization"), "{request}");
        std::fs::remove_dir_all(&tmp).ok();
    }

    fn tempdir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("wshm-git-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&d).ok();
        std::fs::create_dir_all(&d).unwrap();
        d
    }
}
