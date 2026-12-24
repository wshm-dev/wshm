//! REST handlers of the `[autonomy]` pause switch (#268). Child module of
//! `daemon::web` so it can reuse the private auth helpers.

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

use super::repro_api::not_found;
use super::{require_admin, WebState};
use crate::pipelines::autonomy;

/// GET /api/v1/repos/{slug}/autonomy -- the pause switch, today's fixes and
/// merges and their limits.
pub(super) async fn api_repo_autonomy_get(
    State(state): State<Arc<WebState>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
) -> Response {
    let Some(ds) = state.multi.repos.read().await.get(&slug).cloned() else {
        return not_found(&slug);
    };
    Json(autonomy::status(&ds.config, ds.db.as_ref())).into_response()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AutonomyBody {
    paused: bool,
}

/// PUT /api/v1/repos/{slug}/autonomy -- `{"paused": true}` or
/// `{"paused": false}`. Stored in the DB, so every pod applies it at once.
pub(super) async fn api_repo_autonomy_put(
    State(state): State<Arc<WebState>>,
    user: axum::Extension<Option<crate::auth::User>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
    Json(body): Json<AutonomyBody>,
) -> Response {
    if state.users.is_some() {
        if let Err(e) = require_admin(&user) {
            return e;
        }
    }
    let Some(ds) = state.multi.repos.read().await.get(&slug).cloned() else {
        return not_found(&slug);
    };
    if let Err(e) = autonomy::set_paused(ds.db.as_ref(), body.paused) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response();
    }
    tracing::info!("[{slug}] fixes and merges paused: {}", body.paused);
    Json(autonomy::status(&ds.config, ds.db.as_ref())).into_response()
}

#[cfg(test)]
mod tests {
    use super::super::injection_api_tests::{body, state, user};
    use super::*;
    use crate::auth::Role;

    #[tokio::test]
    async fn everyone_reads_the_switch_and_only_admins_change_it() {
        let (st, slug) = state();
        let get = |slug: &str| {
            api_repo_autonomy_get(State(st.clone()), axum::extract::Path(slug.to_string()))
        };
        let put = |role, paused| {
            api_repo_autonomy_put(
                State(st.clone()),
                user(role),
                axum::extract::Path(slug.clone()),
                Json(AutonomyBody { paused }),
            )
        };
        let (s, v) = body(get(&slug).await).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["paused"], false);
        assert_eq!(v["fixes"], json!({"today": 0, "max_per_day": 0}));

        for role in [Role::Viewer, Role::Member, Role::Operator] {
            let (s, _) = body(put(role, true).await).await;
            assert_eq!(s, StatusCode::FORBIDDEN);
        }
        assert_eq!(body(get(&slug).await).await.1["paused"], false);

        let (s, v) = body(put(Role::Admin, true).await).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["paused"], true);
        assert!(v["paused_since"].is_string());
        assert_eq!(body(get(&slug).await).await.1["paused"], true);
        let (_, v) = body(put(Role::Admin, false).await).await;
        assert_eq!(v["paused"], false);

        assert_eq!(body(get("x/y").await).await.0, StatusCode::NOT_FOUND);
    }
}
