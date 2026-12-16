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
    upsert_harness, HarnessDiscovery, HarnessUpsert,
};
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
    match tokio::task::spawn_blocking(discover_local_harnesses).await {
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
    match list_harnesses(&state.pool).await {
        Ok(items) => {
            let views: Vec<_> = items.iter().map(|h| h.to_view()).collect();
            Json(json!({ "harnesses": views })).into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn get_one(State(state): State<HttpState>, UrlPath(id): UrlPath<String>) -> Response {
    match get_harness(&state.pool, &id).await {
        Ok(Some(item)) => Json(json!({ "harness": item.to_view() })).into_response(),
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

async fn upsert(State(state): State<HttpState>, Json(input): Json<HarnessUpsert>) -> Response {
    match upsert_harness(&state.pool, input).await {
        Ok(item) => (
            StatusCode::CREATED,
            Json(json!({ "harness": item.to_view() })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn remove(State(state): State<HttpState>, UrlPath(id): UrlPath<String>) -> Response {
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
