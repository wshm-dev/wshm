//! What the web UI router compresses, and what browsers may cache.

use axum::{
    body::Body,
    extract::Request,
    http::{header, Extensions, HeaderMap, HeaderValue, StatusCode, Version},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    Router,
};
use tower_http::compression::{
    predicate::{DefaultPredicate, Predicate, SizeAbove},
    CompressionLayer,
};
use tower_http::CompressionLevel;

/// Never compressed: the size of a compressed response can leak a secret
/// that sits next to text an outsider chose (BREACH). `reveal` returns a
/// secret, and log lines quote forge users.
const UNCOMPRESSED: [&str; 2] = ["/api/v1/secrets", "/api/v1/logs"];

#[derive(Clone)]
struct Uncompressed;

/// Add gzip and the cache headers to every route of `router`.
pub(super) fn apply<S: Clone + Send + Sync + 'static>(router: Router<S>) -> Router<S> {
    let allowed = |_: StatusCode, _: Version, _: &HeaderMap, ext: &Extensions| {
        ext.get::<Uncompressed>().is_none()
    };
    // The default predicate leaves images and event streams alone.
    let when = DefaultPredicate::new()
        .and(SizeAbove::new(1024))
        .and(allowed);
    router.layer(middleware::from_fn(headers)).layer(
        CompressionLayer::new()
            .quality(CompressionLevel::Fastest)
            .compress_when(when),
    )
}

/// `/_app/immutable/*` files have a content hash in their name: cached for
/// good. A name this binary does not know (tab or pod of another version) must
/// be a 404, never the SPA's index.html, which would be cached under it. Other
/// SPA files are fetched again; API and diagram responses are left alone.
async fn headers(req: Request<Body>, next: Next) -> Response {
    let path = req.uri().path();
    let app_file = path.starts_with("/_app/");
    let immutable = path.starts_with("/_app/immutable/");
    let api = path.starts_with("/api/") || path.starts_with("/diagrams/");
    let uncompressed = UNCOMPRESSED.iter().any(|p| path.starts_with(p));

    let mut resp = next.run(req).await;
    if uncompressed {
        resp.extensions_mut().insert(Uncompressed);
    }
    if api || resp.status() != StatusCode::OK || resp.headers().contains_key(header::CACHE_CONTROL)
    {
        return resp;
    }
    let html = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"text/html"));
    if app_file && html {
        let no_store = [(header::CACHE_CONTROL, "no-store")];
        return (StatusCode::NOT_FOUND, no_store, "not found").into_response();
    }
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if immutable {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        }),
    );
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{response::Html, routing::get};
    use tower::ServiceExt;

    /// (status, cache-control, content-encoding) of a 4 kB answer.
    async fn fetch(uri: &str) -> (u16, String, String) {
        let big = || "x".repeat(4096);
        let typed = move |t: &'static str| async move { ([(header::CONTENT_TYPE, t)], big()) };
        let router = apply(
            Router::new()
                .route("/api/v1/issues", get(move || typed("application/json")))
                .route("/api/v1/logs", get(move || typed("application/json")))
                .route(
                    "/api/v1/secrets/{id}/reveal",
                    get(move || typed("application/json")),
                )
                .route("/api/v1/stream", get(move || typed("text/event-stream")))
                .route(
                    "/_app/immutable/chunks/a.js",
                    get(move || typed("text/javascript")),
                )
                .fallback(move || async move { Html(big()) }),
        );
        let req = Request::builder()
            .uri(uri)
            .header(header::ACCEPT_ENCODING, "gzip")
            .body(Body::empty())
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        let h = |n| {
            let v: Option<&HeaderValue> = resp.headers().get(n);
            v.map_or(String::new(), |v| v.to_str().unwrap().to_string())
        };
        (
            resp.status().as_u16(),
            h(header::CACHE_CONTROL),
            h(header::CONTENT_ENCODING),
        )
    }

    fn row(status: u16, cache: &str, encoding: &str) -> (u16, String, String) {
        (status, cache.into(), encoding.into())
    }

    #[tokio::test]
    async fn api_is_compressed_except_secrets_logs_and_streams() {
        assert_eq!(fetch("/api/v1/issues").await, row(200, "", "gzip"));
        for uri in ["/api/v1/logs", "/api/v1/secrets/1/reveal", "/api/v1/stream"] {
            assert_eq!(fetch(uri).await, row(200, "", ""), "{uri}");
        }
    }

    #[tokio::test]
    async fn only_known_hashed_files_are_cached_for_good() {
        assert_eq!(
            fetch("/_app/immutable/chunks/a.js").await,
            row(200, "public, max-age=31536000, immutable", "gzip")
        );
        for uri in ["/_app/immutable/chunks/gone.js", "/_app/gone.json"] {
            assert_eq!(fetch(uri).await, row(404, "no-store", ""), "{uri}");
        }
        assert_eq!(fetch("/issues/5").await, row(200, "no-cache", "gzip"));
    }
}
