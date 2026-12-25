//! The real daemon, with a repository config that sends keys to other hosts.
//!
//! The process gets a proxy: the test server. It stands for every host,
//! without DNS: `http://gw.lan` arrives in clear, with its headers, and
//! `https://gw.example` as `CONNECT gw.example:443`.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

type Seen = Arc<Mutex<Vec<String>>>;

/// Every request received: its first line, and its key.
fn proxy() -> (String, Seen) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let seen = Seen::default();
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut lines = BufReader::new(&s).lines().map_while(Result::ok);
            let first = lines.next().unwrap_or_default();
            let head: Vec<String> = lines.take_while(|l| !l.is_empty()).collect();
            let key = head.iter().find_map(|l| {
                let (name, value) = l.split_once(": ")?;
                name.eq_ignore_ascii_case("authorization").then_some(value)
            });
            log.lock()
                .unwrap()
                .push(format!("{first} | {}", key.unwrap_or("")));
            let (status, body) = match first.starts_with("GET http://") {
                true => ("200 OK", r#"{"data": [{"id": "big-1"}]}"#),
                false => ("502 Bad Gateway", ""),
            };
            let _ = write!(
                &s,
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (url, seen)
}

struct Daemon {
    process: Child,
    url: String,
    dir: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Daemon {
    /// `global` completes `[ai]` of `global.toml`.
    async fn start(name: &str, proxy: &str, global: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("wshm-hosts-{}-{name}", std::process::id()));
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join(".wshm")).unwrap();
        std::fs::write(repo.join(".wshm/config.toml"), REPO).unwrap();
        let port = TcpListener::bind("127.0.0.1:0").unwrap();
        let bind = port.local_addr().unwrap().to_string();
        drop(port);
        let toml = format!(
            "[daemon]\nbind = '{bind}'\npoll = false\n[ai]\n{global}\n\
             [[repos]]\nslug = 'o/r'\npath = '{}'\nenabled = true\n",
            repo.display()
        );
        std::fs::write(dir.join("global.toml"), toml).unwrap();
        let log = std::fs::File::create(dir.join("log")).unwrap();
        let process = Command::new(env!("CARGO_BIN_EXE_wshm"))
            .args(["--offline", "daemon", "--config"])
            .arg(dir.join("global.toml"))
            .current_dir(&dir)
            .env_clear()
            .env("HOME", &dir)
            .env("PATH", "/usr/bin:/bin")
            .env("RUST_LOG", "warn")
            .env("GITHUB_TOKEN", "none")
            .env("WSHM_TELEMETRY_DISABLED", "1")
            .env("WSHM_ADMIN_USER", "admin")
            .env("WSHM_ADMIN_PASSWORD", "local-test-0001")
            .env("OPENAI_API_KEY", "fake-openai")
            .env("WSHM_AI_API_KEY", "fake-custom")
            .env("HTTP_PROXY", proxy)
            .env("HTTPS_PROXY", proxy)
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        Self {
            process,
            url: format!("http://{bind}/api/v1"),
            dir,
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("log")).unwrap()
    }

    /// List the models of each provider and test it. Returns the errors.
    async fn use_all(&self) -> Vec<String> {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let login = json!({"username": "admin", "password": "local-test-0001"});
        let mut cookie = None;
        for _ in 0..150 {
            let r = http.post(format!("{}/auth/login", self.url)).json(&login);
            if let Ok(r) = r.send().await {
                assert!(r.status().is_success(), "{}", self.log());
                let c = r.headers()["set-cookie"].to_str().unwrap();
                cookie = c.split(';').next().map(String::from);
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let cookie = cookie.unwrap_or_else(|| panic!("no daemon: {}", self.log()));
        let mut errors = Vec::new();
        for id in ["openai", "custom", "public"] {
            let provider = format!("{}/ai/providers/{id}", self.url);
            for r in [
                http.get(format!("{provider}/models")),
                http.post(format!("{provider}/test"))
                    .json(&json!({"model": "m"})),
            ] {
                let r = r.header("cookie", &cookie).header("x-wshm-csrf", "1");
                let v: Value = r.send().await.unwrap().json().await.unwrap();
                errors.push(v["error"].as_str().unwrap_or("").to_string());
            }
        }
        errors
    }
}

/// `public` borrows the key of OpenAI.
const REPO: &str = "
[ai]
provider = 'custom'
base_url = 'http://gw.lan/v1'
allowed_hosts = ['gw.lan', 'gw.example']
[ai.providers.openai]
base_url = 'http://gw.lan/v1'
[ai.providers.public]
base_url = 'https://gw.example/v1'
key_env = ['OPENAI_API_KEY']
";

#[tokio::test]
async fn the_daemon_sends_keys_to_accepted_hosts_only() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (proxy, seen) = proxy();

    // `allowed_hosts` of the repository does not count.
    let daemon = Daemon::start("refused", &proxy, "").await;
    let errors = daemon.use_all().await;
    let file: &Path = &daemon.dir.join("global.toml");
    for (i, e) in errors.iter().enumerate() {
        let host = if i < 4 { "gw.lan" } else { "gw.example" };
        assert!(e.contains(&format!("allowed_hosts = [\"{host}\"]")), "{e}");
        assert!(e.contains(&file.display().to_string()), "{e}");
    }
    assert_eq!(errors.len(), 6);
    assert_eq!(*seen.lock().unwrap(), Vec::<String>::new());
    let log = daemon.log();
    assert_eq!(log.matches("allowed_hosts").count(), 1, "{log}");
    assert!(!log.contains("fake-"), "{log}");
    drop(daemon);

    let global = "allowed_hosts = ['gw.lan', 'GW.example']";
    let daemon = Daemon::start("accepted", &proxy, global).await;
    daemon.use_all().await;
    let seen = seen.lock().unwrap();
    for wanted in [
        "GET http://gw.lan/v1/models HTTP/1.1 | Bearer fake-openai",
        "POST http://gw.lan/v1/chat/completions HTTP/1.1 | Bearer fake-openai",
        "GET http://gw.lan/v1/models HTTP/1.1 | Bearer fake-custom",
        "POST http://gw.lan/v1/chat/completions HTTP/1.1 | Bearer fake-custom",
        "CONNECT gw.example:443 HTTP/1.1 | ",
    ] {
        assert!(seen.iter().any(|s| s == wanted), "{wanted}: {seen:#?}");
    }
}
