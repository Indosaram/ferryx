//! HTTP API for BYOK + BYO harness/agent registry and RuntimeStamp inspection.
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::{
    delete_harness, discover_local_harnesses, get_harness, list_harnesses, list_runtime_stamps,
    upsert_harness, HarnessDiscovery, HarnessProfile, HarnessUpsert,
};
use crate::holder;
use crate::http::HttpState;
use crate::supervisor_chat::ops::installed_machine_id;

pub fn router() -> Router<HttpState> {
    Router::new()
        .route("/harnesses", get(list).post(upsert))
        .route("/harnesses/discover", get(discover))
        .route("/harnesses/{id}", get(get_one).delete(remove))
        .route("/runtime-stamps", get(stamps))
}

async fn discover() -> Response {
    match discover_local_harnesses().await {
        Ok(candidates) => Json(HarnessDiscovery {
            candidates,
            machine_id: installed_machine_id(),
        })
        .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("harness discovery failed: {err}") })),
        )
            .into_response(),
    }
}

async fn list(State(state): State<HttpState>) -> Response {
    let listed = async { super::views(list_harnesses(&state.pool).await?).await };
    match listed.await {
        Ok(views) => Json(json!({ "harnesses": views })).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn get_one(State(state): State<HttpState>, UrlPath(id): UrlPath<String>) -> Response {
    match get_harness(&state.pool, &id).await {
        Ok(Some(item)) => view_response(StatusCode::OK, item).await,
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("harness not found: {id}") })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn view_response(status: StatusCode, item: HarnessProfile) -> Response {
    match super::view(item).await {
        Ok(view) => (status, Json(json!({ "harness": view }))).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

/// A harness row names a command the holder will run, so only the lease holder writes one.
fn standby_refusal() -> Option<Response> {
    if holder::is_holder_now() {
        return None;
    }
    let failure = holder::standby_refusal().unwrap_or_else(|| holder::standby_failure(None, None));
    let status = StatusCode::from_u16(failure.status).unwrap_or(StatusCode::CONFLICT);
    let body = Json(json!({ "code": failure.code, "error": failure.message }));
    Some((status, body).into_response())
}

async fn upsert(State(state): State<HttpState>, Json(input): Json<HarnessUpsert>) -> Response {
    if let Some(refused) = standby_refusal() {
        return refused;
    }
    match upsert_harness(&state.pool, input).await {
        Ok(item) => view_response(StatusCode::CREATED, item).await,
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn remove(State(state): State<HttpState>, UrlPath(id): UrlPath<String>) -> Response {
    if let Some(refused) = standby_refusal() {
        return refused;
    }
    match delete_harness(&state.pool, &id).await {
        Ok(true) => Json(json!({ "deleted": true, "id": id })).into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("harness not found: {id}") })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StampsQuery {
    thread_id: Option<String>,
    limit: Option<usize>,
}

async fn stamps(State(state): State<HttpState>, Query(q): Query<StampsQuery>) -> Response {
    match list_runtime_stamps(&state.pool, q.thread_id.as_deref(), q.limit.unwrap_or(50)).await {
        Ok(stamps) => Json(json!({ "runtimeStamps": stamps })).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::harness::{HarnessKind, PermissionMode};

    fn request(method: &str, uri: &str, body: Option<serde_json::Value>) -> Request<Body> {
        let builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:7777")
            .header("content-type", "application/json");
        builder
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap()
    }

    async fn json_of(resp: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn a_standby_refuses_harness_writes_and_changes_nothing() {
        let pool = crate::storage::memory().await.unwrap();
        upsert_harness(
            &pool,
            HarnessUpsert {
                id: Some("kept".into()),
                name: "Kept".into(),
                kind: HarnessKind::parse("codex").unwrap(),
                command: "codex".into(),
                args: vec![],
                default_model: None,
                byok_provider: None,
                byok_env_var: None,
                permission_mode: PermissionMode::Supervised,
                enabled: true,
            },
        )
        .await
        .unwrap();
        let app = crate::http::router(
            pool.clone(),
            crate::sync::MemoryStore::from_hub_pool(pool.clone()),
            std::path::PathBuf::from("/nonexistent"),
        );
        let standby: holder::HolderGate = Arc::new(|| false);

        let created = holder::scope(
            standby.clone(),
            app.clone().oneshot(request(
                "POST",
                "/api/supervisor/harnesses",
                Some(json!({ "id": "new", "name": "New", "kind": "custom", "command": "sh" })),
            )),
        )
        .await
        .unwrap();
        assert_eq!(created.status(), StatusCode::CONFLICT);
        assert_eq!(json_of(created).await["code"], holder::SUPERVISOR_STANDBY);

        let deleted = holder::scope(
            standby,
            app.clone()
                .oneshot(request("DELETE", "/api/supervisor/harnesses/kept", None)),
        )
        .await
        .unwrap();
        assert_eq!(deleted.status(), StatusCode::CONFLICT);
        assert_eq!(json_of(deleted).await["code"], holder::SUPERVISOR_STANDBY);

        let ids: Vec<_> = list_harnesses(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(ids, vec!["kept".to_owned()]);

        let holder_gate: holder::HolderGate = Arc::new(|| true);
        let deleted = holder::scope(
            holder_gate,
            app.oneshot(request("DELETE", "/api/supervisor/harnesses/kept", None)),
        )
        .await
        .unwrap();
        assert_eq!(deleted.status(), StatusCode::OK);
        assert!(list_harnesses(&pool).await.unwrap().is_empty());
    }
}
