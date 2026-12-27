//! The API the relay calls. It listens on loopback behind the host's TLS proxy.

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use sha2::{Digest as _, Sha256};

use crate::engine::{Engine, Reject, Upload};

const MAX_BODY_BYTES: usize = 16 * 1024;

struct Api {
    engine: Arc<Engine>,
    token_hash: [u8; 32],
}

fn hash(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

pub fn router(engine: Arc<Engine>, token: &str) -> Router {
    Router::new()
        .route("/v1/watches", post(register))
        .route("/v1/metrics", get(metrics))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(Arc::new(Api {
            engine,
            token_hash: hash(token),
        }))
}

fn status(reject: Reject) -> StatusCode {
    match reject {
        Reject::RateLimited => StatusCode::TOO_MANY_REQUESTS,
        Reject::StaleVersion => StatusCode::CONFLICT,
        Reject::Disabled | Reject::Full => StatusCode::SERVICE_UNAVAILABLE,
        Reject::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::UNPROCESSABLE_ENTITY,
    }
}

fn authorized(api: &Api, headers: &HeaderMap) -> bool {
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    // Comparing digests leaks nothing about the token through timing.
    presented.map(hash) == Some(api.token_hash)
}

async fn metrics(State(api): State<Arc<Api>>, headers: HeaderMap) -> (StatusCode, String) {
    if !authorized(&api, &headers) {
        return (StatusCode::UNAUTHORIZED, String::new());
    }
    match api.engine.metrics_text().await {
        Ok(text) => (StatusCode::OK, text),
        Err(error) => {
            tracing::warn!("mail watch metrics: {error}");
            (StatusCode::INTERNAL_SERVER_ERROR, String::new())
        }
    }
}

/// Takes the body as text so that no parse error can quote it.
async fn register(
    State(api): State<Arc<Api>>,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, Json<serde_json::Value>) {
    if !authorized(&api, &headers) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({})));
    }
    let Ok(upload) = serde_json::from_str::<Upload>(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "code": Reject::BadEnvelope.code() })),
        );
    };
    match api.engine.register(upload).await {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({}))),
        Err(reject) => (
            status(reject),
            Json(serde_json::json!({ "code": reject.code() })),
        ),
    }
}
