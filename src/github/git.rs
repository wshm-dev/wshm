use anyhow::{Context, Result};
use std::path::Path;
use tracing::info;

/// Answers git's request for a credential from the environment.
///
/// `authtype` (git >= 2.46) forces Basic: with a password alone, git answers
/// the NTLM that Azure DevOps Server also proposes, and NTLM refuses tokens.
const CREDENTIAL_HELPER: &str = r#"!f() { test "$1" = get && printf '%s\n' 'capability[]=authtype' authtype=Basic "credential=$WSHM_GIT_BASIC" "username=$WSHM_GIT_USER" "password=$WSHM_GIT_TOKEN"; }; f"#;
const ORIGIN_ENV: &str = "WSHM_GIT_ORIGIN";

/// Environment for [`command`] that gives `token` to the host of `url` only.
/// Empty when `url` has no web host (local path, ssh).
///
/// Not an `Authorization` header: git would also give it to the target of a
/// redirect.
pub(crate) fn credential_env(url: &str, user: &str, token: &str) -> Vec<(String, String)> {
    use base64::Engine as _;
    let origin = reqwest::Url::parse(url).map(|u| u.origin());
    let Some(origin) = origin.ok().filter(|o| o.is_tuple() && !token.is_empty()) else {
        return Vec::new();
    };
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{token}"));
    vec![
        (ORIGIN_ENV.into(), origin.ascii_serialization()),
        ("WSHM_GIT_BASIC".into(), basic),
        ("WSHM_GIT_USER".into(), user.into()),
        ("WSHM_GIT_TOKEN".into(), token.into()),
    ]
}

/// Whether `env`, made by [`credential_env`], has a login for the host of `url`.
pub(crate) fn is_for(env: &[(String, String)], url: &str) -> bool {
    let origin = reqwest::Url::parse(url).map(|u| u.origin().ascii_serialization());
    let login = env.iter().find(|(k, _)| k == ORIGIN_ENV);
    login.is_some_and(|(_, o)| origin.is_ok_and(|origin| origin == *o))
}

/// The `git` command, hardened, with the credential of [`credential_env`]. The
/// token stays in the environment: it is neither on the command line nor in
/// `.git/config`.
pub(crate) fn command(env: &[(String, String)]) -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    cmd.args(crate::pipelines::repro::GIT_HARDENING);
    // An option too, and after GIT_HARDENING, which clears the helpers: git
    // reads the options after its environment (`GIT_CONFIG_COUNT`).
    if let Some((_, origin)) = env.iter().find(|(k, _)| k == ORIGIN_ENV) {
        cmd.arg("-c")
            .arg(format!("credential.{origin}.helper={CREDENTIAL_HELPER}"));
    }
    cmd.envs(env.iter().map(|(k, v)| (k, v)))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .stdin(std::process::Stdio::null());
    cmd
}

/// Clone a repository to a local path.
pub fn clone_repo(url: &str, path: &Path, token: &str) -> Result<git2::Repository> {
    clone_repo_as(url, path, "x-access-token", token)
}

/// [`clone_repo`] with an explicit HTTP user name (GitLab: `oauth2`).
///
/// Runs the `git` command, which every user of the checkout needs anyway.
pub fn clone_repo_as(url: &str, path: &Path, user: &str, token: &str) -> Result<git2::Repository> {
    info!("Cloning {url} to {}", path.display());

    let out = command(&credential_env(url, user, token))
        .args(["clone", "--quiet", "--", url])
        .arg(path)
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
pub(crate) mod tests {
    use super::*;
    use base64::Engine;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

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

    const END: &str = "Connection: close\r\n\r\n";

    fn login_page(methods: &[&str]) -> String {
        let methods: String = methods
            .iter()
            .map(|m| format!("WWW-Authenticate: {m}\r\n"))
            .collect();
        format!("401 Unauthorized\r\n{methods}Content-Length: 0\r\n{END}")
    }

    /// Requests received by a fake forge.
    #[derive(Clone, Default)]
    pub struct Requests(Arc<Mutex<Vec<String>>>);

    impl Requests {
        /// `user:password` of each request that has one.
        pub fn logins(&self) -> Vec<String> {
            let requests = self.0.lock().unwrap();
            assert!(!requests.is_empty(), "no request received");
            let login = |r: &String| {
                let basic = r.split("Authorization: Basic ").nth(1)?.lines().next()?;
                let login = base64::engine::general_purpose::STANDARD.decode(basic);
                Some(String::from_utf8(login.unwrap()).unwrap())
            };
            requests.iter().filter_map(login).collect()
        }
    }

    /// `answer` gives the status, the headers, an empty line and the body for a
    /// request. Returns the port.
    fn forge(answer: impl Fn(&str) -> String + Send + 'static) -> (u16, Requests) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Requests::default();
        let received = requests.clone();
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let mut buf = vec![0u8; 8192];
                let n = s.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let response = format!("HTTP/1.1 {}", answer(&request));
                received.0.lock().unwrap().push(request);
                s.write_all(response.as_bytes()).ok();
            }
        });
        (port, requests)
    }

    /// Asks for a login, then says that the repository does not exist.
    pub fn private_forge(methods: &'static [&'static str]) -> (u16, Requests) {
        forge(|request| match request.contains("Authorization: Basic") {
            true => format!("404 Not Found\r\nContent-Length: 0\r\n{END}"),
            false => login_page(methods),
        })
    }

    /// Lists a branch without a login, so that git goes on with more requests.
    pub fn public_forge() -> (u16, Requests) {
        forge(|request| {
            let body = match request.contains("/info/refs") {
                true => format!("{}\trefs/heads/main\n", "1".repeat(40)),
                false => String::new(),
            };
            format!("200 OK\r\nContent-Length: {}\r\n{END}{body}", body.len())
        })
    }

    /// Sends every request to `other`, on another host.
    pub fn moved_forge(other: u16, asks_login: bool) -> (u16, Requests) {
        forge(move |request| {
            if asks_login && !request.contains("Authorization") {
                return login_page(&["Basic"]);
            }
            let path = request.split(' ').nth(1).unwrap_or("/");
            format!("302 Found\r\nLocation: http://localhost:{other}{path}\r\nContent-Length: 0\r\n{END}")
        })
    }

    #[test]
    fn token_is_not_on_the_command_line() {
        let cmd = command(&credential_env("https://a.test/o/r.git", "u", "s3cr3t"));
        let args = format!("{:?}", cmd.get_args());
        assert!(args.contains("credential.https://a.test.helper"), "{args}");
        assert!(!args.contains("s3cr3t"), "{args}");
    }

    /// The host gets the token; the error does not show it.
    #[test]
    fn clone_sends_the_token_to_its_host() {
        let (port, requests) = private_forge(&["Basic"]);
        let tmp = tempdir("auth");
        let url = format!("http://127.0.0.1:{port}/acme/app.git");
        let Err(err) = clone_repo_as(&url, &tmp.join("x"), "oauth2", "s3cr3t") else {
            panic!("clone should fail");
        };
        assert_eq!(requests.logins(), ["oauth2:s3cr3t"]);
        let basic = base64::engine::general_purpose::STANDARD.encode("oauth2:s3cr3t");
        let err = format!("{err:#}");
        assert!(!err.contains("s3cr3t") && !err.contains(&basic), "{err}");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn clone_does_not_send_the_token_to_a_redirect_target() {
        for asks_login in [false, true] {
            for (other, requests) in [public_forge(), private_forge(&["Basic"])] {
                let (port, _) = moved_forge(other, asks_login);
                let tmp = tempdir("redirect");
                let url = format!("http://127.0.0.1:{port}/app.git");
                assert!(clone_repo_as(&url, &tmp.join("x"), "oauth2", "s3cr3t").is_err());
                assert_eq!(requests.logins(), Vec::<String>::new());
                std::fs::remove_dir_all(&tmp).ok();
            }
        }
    }

    fn tempdir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("wshm-git-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&d).ok();
        std::fs::create_dir_all(&d).unwrap();
        d
    }
}
