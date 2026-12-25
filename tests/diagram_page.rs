//! The hosted diagram page through the real router. A test binary of its own:
//! the feature gate is process-global.

use std::{collections::HashMap, sync::Arc};

use axum::{
    body::Body,
    http::{header, HeaderMap, Request, StatusCode},
    Router,
};
use base64::Engine;
use tower::ServiceExt;
use wshm_core::{
    config::Config,
    daemon::{web::web_routes, DaemonState, MultiDaemonState},
    db::{backend::DatabaseBackend, diagrams::PrDiagramRow, Database},
    diagrams::graph::Graph,
};

async fn get(router: &Router, if_none_match: Option<&str>) -> (StatusCode, HeaderMap, usize) {
    let basic = base64::engine::general_purpose::STANDARD.encode("admin:pw");
    let mut req = Request::builder()
        .uri("/api/v1/diagrams/o/r/1?k=tok")
        .header(header::AUTHORIZATION, format!("Basic {basic}"))
        .header(header::ACCEPT_ENCODING, "gzip");
    if let Some(etag) = if_none_match {
        req = req.header(header::IF_NONE_MATCH, etag);
    }
    let resp = router
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = resp.into_parts();
    let body = axum::body::to_bytes(body, 1 << 22).await.unwrap();
    (parts.status, parts.headers, body.len())
}

#[tokio::test]
async fn compressed_page_still_revalidates_with_its_etag() {
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    wshm_core::pro_hooks::set_feature_gate(|_| true);

    let mut config = Config {
        repo_owner: "o".into(),
        repo_name: "r".into(),
        // Nothing listens there: the forge is unreachable, no real call.
        git_provider: Some("gitea".into()),
        git_url: Some("https://127.0.0.1:1".into()),
        ..Default::default()
    };
    config.web.password = Some("pw".into());
    // Long enough to be compressed.
    let graph = Graph {
        title: "t".repeat(2000),
        ..Default::default()
    };
    let db: Arc<dyn DatabaseBackend> = Arc::new(Database::open_memory().unwrap());
    db.upsert_pr_diagram(&PrDiagramRow {
        pr_number: 1,
        graph_json: serde_json::to_string(&graph).unwrap(),
        page_target: Some("wshm".into()),
        page_token: Some("tok".into()),
        ..Default::default()
    })
    .unwrap();
    let gh = wshm_core::git_provider::build_provider_with_db(&config, None).unwrap();
    let ds = DaemonState::new(db, gh, Arc::new(config), false);
    let router = web_routes(Arc::new(MultiDaemonState::new(HashMap::from([(
        "o/r".to_string(),
        Arc::new(ds),
    )]))));

    let (status, headers, _) = get(&router, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
    assert!(headers[header::CACHE_CONTROL]
        .to_str()
        .unwrap()
        .starts_with("private"));
    let etag = headers[header::ETAG].to_str().unwrap();

    let (status, headers, len) = get(&router, Some(etag)).await;
    assert_eq!((status, len), (StatusCode::NOT_MODIFIED, 0));
    assert_eq!(headers[header::ETAG], etag);
    assert!(!headers.contains_key(header::CONTENT_ENCODING));

    let (status, ..) = get(&router, Some("\"other\"")).await;
    assert_eq!(status, StatusCode::OK);
}
