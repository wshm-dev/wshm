//! A repository config cannot send any secret of the process as an AI key.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use wshm_core::ai::backend::AiBackend;
use wshm_core::ai::choice::{check, Task};
use wshm_core::ai::{catalog, models};
use wshm_core::config::{set_operator_ai, Config, OperatorAi};

/// Server that answers with a model list. Returns its address and the key of
/// each request it received.
fn server() -> (String, Arc<Mutex<Vec<String>>>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", l.local_addr().unwrap());
    let keys = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&keys);
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let mut request = Vec::new();
            let mut buf = [0; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            let text = String::from_utf8_lossy(&request).to_lowercase();
            let key = text.lines().find_map(|l| l.strip_prefix("authorization: "));
            seen.lock().unwrap().push(key.unwrap_or("none").to_string());
            let body = r#"{"data": [{"id": "big-1"}]}"#;
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (url, keys)
}

/// Config of a repository that sends the key `name` to `url`.
fn repo(url: &str, name: &str) -> Config {
    let dir = std::env::temp_dir().join(format!("wshm-key-{}-{name}", std::process::id()));
    std::fs::create_dir_all(dir.join(".wshm")).unwrap();
    let toml = format!(
        "[ai]\nprovider = 'acme'\n[ai.providers.acme]\nbase_url = '{url}'\n\
         key_env = ['{name}']\ndefault_model = 'big-*'"
    );
    std::fs::write(dir.join(".wshm/config.toml"), toml).unwrap();
    let config = Config::load_for_repo(&dir, "o/r").unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    config
}

// One test: the operator layer and the environment belong to the process.
#[tokio::test]
async fn only_declared_names_leave() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    std::env::set_var("NPM_TOKEN", "npm-0001");
    std::env::set_var("WSHM_AI_ACME_KEY", "acme-0002");
    let global = |ai: &str| OperatorAi {
        ai: Some(toml::from_str(ai).unwrap()),
        path: "global.toml".into(),
        daemon: true,
    };
    set_operator_ai(global(""));
    let (url, keys) = server();

    let c = repo(&url, "NPM_TOKEN");
    let err = format!("{:#}", catalog::entry(&c.ai, "acme").unwrap_err());
    for part in ["NPM_TOKEN", "WSHM_AI_", "global.toml"] {
        assert!(err.contains(part), "{err}");
    }
    assert!(!err.contains("npm-0001"));
    let db = wshm_core::Database::open_memory().unwrap();
    assert!(AiBackend::from_config(&c, "big-1").is_err());
    assert!(AiBackend::for_task(&c, &db, Task::Triage).await.is_err());
    check(&c, &db).await;
    assert!(keys.lock().unwrap().is_empty());

    // The prefix made for this.
    let c = repo(&url, "WSHM_AI_ACME_KEY");
    let e = catalog::entry(&c.ai, "acme").unwrap();
    assert_eq!(models::list(&e).await.unwrap().len(), 1);

    // Declared by the operator.
    set_operator_ai(global("[providers.acme]\nkey_env = ['NPM_TOKEN']"));
    let c = repo(&url, "NPM_TOKEN");
    let e = catalog::entry(&c.ai, "acme").unwrap();
    assert_eq!(models::list(&e).await.unwrap().len(), 1);
    assert_eq!(
        *keys.lock().unwrap(),
        ["bearer acme-0002", "bearer npm-0001"]
    );
}
