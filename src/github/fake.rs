//! Test-only GitHub: a repo in memory behind an octocrab client. Answers the
//! list, item and search endpoints and logs every request.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::{json, Value};

use crate::git_provider::github::GitHubProvider;

#[derive(Clone)]
pub struct Item {
    pub number: u64,
    pub pr: bool,
    pub open: bool,
    pub title: String,
    pub updated: DateTime<Utc>,
    /// Review and CI buckets of the Search API.
    pub review: &'static str,
    pub ci: &'static str,
}

impl Item {
    fn json(&self) -> Value {
        let at = self.updated.to_rfc3339_opts(SecondsFormat::Secs, true);
        let mut v = json!({
            "number": self.number, "title": self.title, "body": "b",
            "state": if self.open { "open" } else { "closed" }, "labels": [],
            "user": {"login": "a"}, "created_at": at, "updated_at": at,
        });
        if self.pr {
            v["pull_request"] = json!({});
            v["head"] = json!({"sha": format!("sha{}", self.number), "ref": "h"});
            v["base"] = json!({"sha": "base", "ref": "main"});
        }
        v
    }
}

type Hook = Box<dyn FnOnce(&FakeGitHub) + Send>;

#[derive(Default)]
pub struct FakeGitHub {
    pub items: Mutex<Vec<Item>>,
    seen: Mutex<Vec<String>>,
    /// Status answered to the requests whose path starts with the key.
    pub refuse: Mutex<HashMap<&'static str, u16>>,
    /// Runs once, when the first PR list has been answered.
    pub after_pulls: Mutex<Option<Hook>>,
    /// Time taken by each answer, in milliseconds.
    pub delay_ms: u64,
}

impl FakeGitHub {
    /// Issues `1..=issues` then `prs` PRs, the last `open_prs` of them open,
    /// all a day old.
    pub fn new(issues: u64, prs: u64, open_prs: u64) -> Self {
        let updated = Utc::now() - Duration::days(1);
        let items = (1..=issues + prs)
            .map(|number| Item {
                number,
                pr: number > issues,
                open: number <= issues || number > issues + prs - open_prs,
                title: format!("t{number}"),
                updated,
                review: "approved",
                ci: "success",
            })
            .collect();
        Self {
            items: Mutex::new(items),
            ..Default::default()
        }
    }

    pub fn edit(&self, number: u64, title: &str) {
        let mut items = self.items.lock().unwrap();
        let item = items.iter_mut().find(|i| i.number == number).unwrap();
        item.title = title.into();
        item.updated = Utc::now();
    }

    /// Requests received since the last call, `METHOD /path`.
    pub fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut self.seen.lock().unwrap())
    }

    pub fn forge(self: &Arc<Self>) -> Arc<crate::git_provider::Forge> {
        self.forge_with(&Default::default())
    }

    pub fn forge_with(
        self: &Arc<Self>,
        config: &crate::config::Config,
    ) -> Arc<crate::git_provider::Forge> {
        let octocrab = octocrab::OctocrabBuilder::new_empty()
            .with_service(Service(Arc::clone(self)))
            .with_auth(octocrab::AuthState::None)
            .build()
            .unwrap();
        Arc::new(GitHubProvider::with_octocrab(config, octocrab))
    }

    fn answer(&self, path: &str, query: &HashMap<String, String>) -> (u16, Value, bool) {
        let refused = self.refuse.lock().unwrap();
        if let Some((_, code)) = refused.iter().find(|(p, _)| path.starts_with(**p)) {
            return (*code, json!({"message": "API rate limit exceeded"}), false);
        }
        drop(refused);
        let page: usize = query.get("page").map_or(1, |p| p.parse().unwrap());
        let per_page: usize = query.get("per_page").map_or(30, |p| p.parse().unwrap());
        let list = |keep: &dyn Fn(&Item) -> bool| {
            let items = self.items.lock().unwrap();
            let mut kept: Vec<&Item> = items.iter().filter(|i| keep(i)).collect();
            kept.sort_by_key(|i| std::cmp::Reverse(i.updated));
            let from = (page - 1) * per_page;
            let found = kept.iter().skip(from).take(per_page).map(|i| i.json());
            (
                json!(found.collect::<Vec<_>>()),
                kept.len() > page * per_page,
            )
        };
        match path.trim_start_matches("/repos/o/r") {
            "/issues" => {
                let since = query.get("since").map(|s| s.replace(' ', "+"));
                let since = since.map(|s| DateTime::parse_from_rfc3339(&s).unwrap());
                let (v, more) = list(&|i| since.is_none_or(|s| i.updated >= s));
                (200, v, more)
            }
            "/pulls" => {
                let (v, more) = list(&|i| i.pr);
                if let Some(hook) = self.after_pulls.lock().unwrap().take() {
                    hook(self);
                }
                (200, v, more)
            }
            "/search/issues" => {
                let q = &query["q"];
                let (v, _) = list(&|i| {
                    let review = i.review.replace('_', "-");
                    i.pr && i.open
                        && (!q.contains("review:") || q.ends_with(&format!("review:{review}")))
                        && (!q.contains("status:") || q.ends_with(&format!("status:{}", i.ci)))
                });
                (200, json!({"items": v}), false)
            }
            item => {
                let (kind, number) = item[1..].split_once('/').unwrap_or_default();
                let items = self.items.lock().unwrap();
                let found = items
                    .iter()
                    .find(|i| i.number.to_string() == number && (kind == "issues" || i.pr));
                match found {
                    Some(i) => {
                        let mut v = i.json();
                        if i.pr && i.open {
                            v["mergeable"] = json!(true);
                        }
                        (200, v, false)
                    }
                    None => (404, json!({"message": "Not Found"}), false),
                }
            }
        }
    }
}

#[derive(Clone)]
struct Service(Arc<FakeGitHub>);

impl<B: Send + 'static> tower::Service<http::Request<B>> for Service {
    type Response = http::Response<http_body_util::Full<axum::body::Bytes>>;
    type Error = std::io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: http::Request<B>) -> Self::Future {
        let gh = Arc::clone(&self.0);
        Box::pin(async move {
            let target = req.uri().path_and_query().unwrap().as_str();
            let mut url = reqwest::Url::parse("https://api.github.com").unwrap();
            url = url.join(target).unwrap();
            let line = format!("{} {}", req.method(), url.path());
            gh.seen.lock().unwrap().push(line);
            tokio::time::sleep(std::time::Duration::from_millis(gh.delay_ms)).await;
            let mut query: HashMap<String, String> = url.query_pairs().into_owned().collect();
            let (status, body, more) = gh.answer(url.path(), &query);
            let mut resp = http::Response::builder().status(status);
            if more {
                let page: u32 = query.get("page").map_or(1, |p| p.parse().unwrap());
                query.insert("page".into(), (page + 1).to_string());
                url.query_pairs_mut().clear().extend_pairs(query);
                resp = resp.header("link", format!("<{url}>; rel=\"next\""));
            }
            Ok(resp.body(body.to_string().into()).unwrap())
        })
    }
}
