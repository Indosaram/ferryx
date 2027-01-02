//! Dashboard HTTP API on the tracker port. Routes match the omo-gateway dashboard
//! the cloudflared tunnel already calls.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path as UrlPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::dashboard_api as api;
use crate::readiness::classify_disk_pressure;
use crate::schedule::Delivery;
use crate::storage::now_rfc3339;
use crate::webhooks::{
    IncomingWebhookHeaders, WebhookError, WebhookKey, WebhookTargetKind, MAX_WEBHOOK_BODY_BYTES,
};

/// Daemon-side delivery callback wired into [`HttpState`] so loopback
/// `POST /api/cron/runs/{run_id}/deliver` routes through the daemon's delivery path
/// (with `DueDelivery.ack = None`).
#[async_trait::async_trait]
pub trait CronDeliverer: Send + Sync {
    /// Posts `item` to its targets and returns the ones it missed.
    async fn deliver(
        &self,
        item: crate::schedule::DueDelivery,
    ) -> Vec<crate::schedule::MissedTarget>;
}

#[derive(Clone)]
pub struct HttpState {
    pub pool: SqlitePool,
    /// The synced-memory store the memory and chat routes read and write (never `hub.sqlite`
    /// once lane 7 hands the daemon's per-machine store to each generation).
    pub memory: crate::sync::MemoryStore,
    pub web_root: PathBuf,
    pub webhook_key: Arc<WebhookKey>,
    pub cron_deliverer: Option<Arc<dyn CronDeliverer>>,
}

impl HttpState {
    pub fn new(pool: SqlitePool, memory: crate::sync::MemoryStore, web_root: PathBuf) -> Self {
        Self {
            pool,
            memory,
            web_root,
            webhook_key: Arc::new(crate::webhooks::load_default_key()),
            cron_deliverer: None,
        }
    }
}

#[derive(Clone)]
struct WebhookIngressState {
    pool: SqlitePool,
    memory: crate::sync::MemoryStore,
    webhook_key: Arc<WebhookKey>,
}

pub fn router(pool: SqlitePool, memory: crate::sync::MemoryStore, web_root: PathBuf) -> Router {
    router_with_webhook_key(
        pool,
        memory,
        web_root,
        Arc::new(crate::webhooks::load_default_key()),
    )
}

pub fn router_with_cron_deliverer(
    pool: SqlitePool,
    memory: crate::sync::MemoryStore,
    web_root: PathBuf,
    cron_deliverer: Arc<dyn CronDeliverer>,
) -> Router {
    router_with_options(
        pool,
        memory,
        web_root,
        Arc::new(crate::webhooks::load_default_key()),
        Some(cron_deliverer),
    )
}

pub fn router_with_webhook_key(
    pool: SqlitePool,
    memory: crate::sync::MemoryStore,
    web_root: PathBuf,
    webhook_key: Arc<WebhookKey>,
) -> Router {
    router_with_options(pool, memory, web_root, webhook_key, None)
}

fn router_with_options(
    pool: SqlitePool,
    memory: crate::sync::MemoryStore,
    web_root: PathBuf,
    webhook_key: Arc<WebhookKey>,
    cron_deliverer: Option<Arc<dyn CronDeliverer>>,
) -> Router {
    api::mark_started();
    let protected = Router::new()
        .route("/api/health", get(api::health))
        .route("/api/ready", get(ready))
        .route("/api/readiness", get(ready))
        .route("/api/status", get(api::status))
        .route("/api/sessions", get(api::list_sessions))
        .route(
            "/api/sessions/{id}",
            get(api::get_session).delete(api::delete_session),
        )
        .route("/api/sessions/{id}/messages", get(api::list_messages))
        .route("/api/sessions/{id}/chat", post(api::post_chat))
        .route("/api/sessions/{id}/stop", post(api::stop_session))
        .route("/api/sessions/{id}/ws", get(api::session_ws))
        .route("/api/cron/presets", get(api::list_cron_presets))
        .route(
            "/api/cron/presets/{preset_id}/install",
            post(api::install_cron_preset),
        )
        .route(
            "/api/cron/jobs",
            get(api::list_cron_jobs).post(api::create_cron_job),
        )
        .route(
            "/api/cron/jobs/{id}",
            get(api::get_cron_job)
                .put(api::update_cron_job)
                .delete(api::delete_cron_job),
        )
        .route("/api/cron/jobs/{id}/trigger", post(trigger_cron))
        .route("/api/cron/jobs/{id}/pause", post(api::pause_cron_job))
        .route(
            "/api/cron/jobs/{id}/model",
            axum::routing::put(api::set_cron_job_model),
        )
        .route("/api/cron/jobs/{id}/resume", post(api::resume_cron_job))
        .route("/api/cron/runs", get(api::list_cron_runs))
        .route("/api/cron/runs/{run_id}/deliver", post(deliver_cron_run))
        .route("/api/approvals/pending", get(api::pending_approvals))
        .route("/api/approvals/{id}/resolve", post(resolve_approval))
        .route("/api/approvals/allowlist", get(api::allowlist))
        .route("/api/autonomy/precedents", get(api::precedents))
        .route(
            crate::outbound_rate::DASHBOARD_ROUTE,
            get(api::outbound_overflow),
        )
        .route("/api/bots", get(api::list_bots).post(api::create_bot))
        .route(
            "/api/bots/{id}",
            get(api::get_bot)
                .put(api::update_bot)
                .delete(api::delete_bot),
        )
        .route(
            "/api/webhooks",
            get(api::list_webhooks).post(api::create_webhook),
        )
        .route("/api/webhooks/{hook_id}", delete(api::delete_webhook))
        .route(
            "/api/webhooks/{hook_id}/deliveries",
            get(api::list_webhook_deliveries),
        )
        .route("/api/memory", get(api::memory))
        .route("/api/usage", get(usage))
        .route("/api/usage/supervisor", get(supervisor_usage))
        .route("/api/tools", get(tools))
        .route("/api/skills", get(skills))
        .route("/api/config", get(config))
        .route("/api/logs", get(logs))
        .route("/api/logs/ws", get(logs_ws))
        .nest("/api/agent", crate::agent_api::router(pool.clone()))
        // The server-owned sidebar order and its lifecycle writes (T5). Nested with no pool of its
        // own: its handlers take `State<HttpState>`, the state this router already carries, exactly
        // as every other surface mounted here does.
        .nest("/api/lanes/lifecycle", crate::lanes_lifecycle_api::router())
        .nest("/api/supervisor", crate::harness_api::router())
        .nest("/api/supervisor/chat", crate::supervisor_chat_api::router())
        .nest("/api/sync", crate::sync_api::router())
        .fallback(static_or_missing)
        .layer(axum::middleware::from_fn(api::validate_host_and_origin))
        .with_state(HttpState {
            pool: pool.clone(),
            memory: memory.clone(),
            web_root,
            webhook_key: Arc::clone(&webhook_key),
            cron_deliverer,
        });

    // External HMAC-signed webhook ingress: mounted on a disjoint path and merged AFTER
    // `validate_host_and_origin` so public webhook senders (e.g. GitHub via tunnel) are
    // authenticated by HMAC-SHA256 + replay/timestamp checks instead of loopback Host checks.
    let webhook_ingress = Router::new()
        .route("/webhooks/{hook_id}", post(ingest_webhook))
        .layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY_BYTES))
        .with_state(WebhookIngressState {
            pool,
            memory,
            webhook_key,
        });

    protected.merge(webhook_ingress)
}

pub fn web_root() -> PathBuf {
    api::web_root_from(
        crate::hub_env::var_os("FERRYX_HUB_WEB_ROOT"),
        crate::hub_env::var_os("DASHBOARD_WEB_ROOT"),
        crate::hub_env::var_os("HOME"),
    )
}

#[derive(serde::Deserialize)]
struct UsageQuery {
    since: Option<String>,
    json: Option<String>,
}

/// omo's `omon usage --since Nm|Nh|Nd [--json]` (default 24h).
async fn usage(
    State(state): State<HttpState>,
    axum::extract::Query(query): axum::extract::Query<UsageQuery>,
) -> Response {
    let since = query.since.as_deref().unwrap_or("24h");
    let json = query
        .json
        .as_deref()
        .is_some_and(|value| !matches!(value, "0" | "false"));
    match crate::usage::render(&state.pool, since, json, chrono::Utc::now()).await {
        Ok(body) if json => ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
        Ok(body) => body.into_response(),
        Err(error) => (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
    }
}

/// Supervisor engine calls of the last `since` (default 24h): cause, goal, wake turn, merged
/// event ids, prefix hash and usage per call; unknown counts are `null`.
async fn supervisor_usage(
    State(state): State<HttpState>,
    axum::extract::Query(query): axum::extract::Query<UsageQuery>,
) -> Response {
    let since = query.since.as_deref().unwrap_or("24h");
    match crate::usage::render_supervisor_calls(&state.pool, since, chrono::Utc::now()).await {
        Ok(body) => Json(body).into_response(),
        Err(error) => (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
    }
}

async fn ready(State(state): State<HttpState>) -> Json<Value> {
    let sample = std::ffi::CString::new("/")
        .ok()
        .and_then(|path| crate::readiness::disk_sample(&path));
    let (total, free) = sample.unzip();
    let disk = classify_disk_pressure(total, free);
    // `ok` stays the serving probe; `status` also counts pipelines that never complete.
    let liveness = crate::readiness::liveness(&state.pool, chrono::Utc::now()).await;
    let status = if disk == "ok" && liveness.is_empty() {
        "ok"
    } else {
        "degraded"
    };
    Json(json!({
        "ok": true,
        "status": status,
        "disk": disk,
        "liveness": liveness,
        "core": crate::supervisor::core_agent::status().await
    }))
}

async fn trigger_cron(State(state): State<HttpState>, UrlPath(id): UrlPath<String>) -> Response {
    // Same gate as the run-now socket: a publishing job is not rerun from the dashboard.
    let stored: Option<(String, i64)> =
        match sqlx::query_as("SELECT payload_json, enabled FROM scheduled_jobs WHERE id = ?")
            .bind(&id)
            .fetch_optional(&state.pool)
            .await
        {
            Ok(stored) => stored,
            Err(error) => {
                return (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response()
            }
        };
    let Some((payload_json, enabled)) = stored else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "cron job not found"})),
        )
            .into_response();
    };
    let payload: Value = serde_json::from_str(&payload_json).unwrap_or(Value::Null);
    match crate::cron_pin::refusal_for(&state.pool, &id).await {
        Ok(None) => {}
        Ok(Some(refusal)) => {
            return (StatusCode::CONFLICT, Json(json!({"error": refusal}))).into_response()
        }
        Err(error) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response()
        }
    }
    if crate::schedule::publishing(&id, &payload) {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": "publishing rerun requires owner approval through remediation"})),
        )
            .into_response();
    }
    // A paused job stays paused. Triggering it used to set enabled = 1, so one click
    // silently resumed its schedule for good. Resume it, or run it once on the cron
    // socket with {"id":...,"force":true}.
    if enabled != 1 {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": "cron job is paused; resume it first or run it once with force on the cron socket"})),
        )
            .into_response();
    }
    let now = now_rfc3339();
    let _ = sqlx::query(
        "UPDATE scheduled_jobs SET next_run_at = ?, updated_at = ? WHERE id = ? AND enabled = 1",
    )
    .bind(&now)
    .bind(&now)
    .bind(&id)
    .execute(&state.pool)
    .await;
    crate::schedule::poke_scheduler();
    Json(json!({"id": id, "next_run_at": now})).into_response()
}

#[derive(Debug, serde::Deserialize)]
struct DeliverCronRunBody {
    message: String,
    #[serde(default)]
    channels: Option<Vec<String>>,
}

fn cron_channel_matches(target: &Delivery, channels: &[String]) -> bool {
    let full_with_thread = target
        .thread_id
        .as_deref()
        .map(|thread| format!("{}:{}:{}", target.platform, target.chat_id, thread));
    let platform_chat = format!("{}:{}", target.platform, target.chat_id);
    channels.iter().any(|raw| {
        let ch = raw.trim();
        !ch.is_empty()
            && (ch.eq_ignore_ascii_case(&target.platform)
                || ch == target.chat_id
                || ch.eq_ignore_ascii_case(&platform_chat)
                || full_with_thread
                    .as_deref()
                    .is_some_and(|full| ch.eq_ignore_ascii_case(full)))
    })
}

/// Protected loopback endpoint (`POST /api/cron/runs/{run_id}/deliver`) for explicit once-only
/// cron output delivery backed by SQLite `cron_runs.delivered_at` CAS.
///
/// The claim is kept once a message may have arrived anywhere, and given back when the delivery
/// certainly reached nobody, so the run can try again or its end delivers the output.
async fn deliver_cron_run(
    State(state): State<HttpState>,
    UrlPath(run_id): UrlPath<String>,
    Json(body): Json<DeliverCronRunBody>,
) -> Response {
    // A task of its own: a caller that hangs up must not leave the claim undecided.
    let delivery = deliver_cron_run_once(state, run_id.trim().to_owned(), body);
    match crate::running_bot::spawn(crate::holder::carry_scope(delivery)).await {
        Ok(response) => response,
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": error.to_string()})),
        )
            .into_response(),
    }
}

async fn deliver_cron_run_once(
    state: HttpState,
    run_id: String,
    body: DeliverCronRunBody,
) -> Response {
    if body.message.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "code": "INVALID_REQUEST",
                "error": "message must not be empty",
            })),
        )
            .into_response();
    }
    // A delivery in flight may give the claim back; the claim below decides either way.
    if let Err(error) = crate::schedule::run_delivery(&state.pool, &run_id).await {
        tracing::warn!(%error, %run_id, "the run's earlier delivery was not read");
    }
    let claimed_at = chrono::Utc::now();
    let claimed =
        match crate::schedule::claim_cron_run_delivery(&state.pool, &run_id, claimed_at).await {
            Ok(outcome) => outcome,
            Err(error) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"ok": false, "error": error.to_string()})),
                )
                    .into_response();
            }
        };
    let release = || async {
        let released =
            crate::schedule::release_cron_run_delivery(&state.pool, &run_id, claimed_at).await;
        if let Err(error) = released {
            tracing::warn!(%error, %run_id, "an undelivered cron run stays marked delivered");
        }
    };
    let keep = |error: Option<String>| {
        let (pool, run_id) = (state.pool.clone(), run_id.clone());
        async move {
            let error = error.as_deref();
            let kept =
                crate::schedule::settle_cron_run_delivery(&pool, &run_id, claimed_at, error).await;
            if let Err(error) = kept {
                tracing::warn!(%error, %run_id, "a cron delivery outcome was not recorded");
            }
        }
    };
    let (job_id, payload_json) = match claimed {
        crate::schedule::DeliveryClaimOutcome::Claimed {
            job_id,
            payload_json,
        } => (job_id, payload_json),
        crate::schedule::DeliveryClaimOutcome::AlreadyDelivered => {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "ok": false,
                    "code": "ALREADY_DELIVERED",
                    "error": "cron run output was already delivered",
                })),
            )
                .into_response();
        }
        crate::schedule::DeliveryClaimOutcome::NotRunningOrMissing => {
            let status: Option<String> =
                sqlx::query_scalar("SELECT status FROM cron_runs WHERE id = ?")
                    .bind(&run_id)
                    .fetch_optional(&state.pool)
                    .await
                    .ok()
                    .flatten();
            return match status {
                Some(status) => (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "ok": false,
                        "code": "RUN_NOT_RUNNING",
                        "error": format!("cron run is not running (status: {status})"),
                    })),
                )
                    .into_response(),
                None => (
                    StatusCode::NOT_FOUND,
                    Json(json!({
                        "ok": false,
                        "code": "NOT_FOUND",
                        "error": "cron run not found",
                    })),
                )
                    .into_response(),
            };
        }
    };

    let payload: Value = serde_json::from_str(&payload_json).unwrap_or(Value::Null);
    let mut targets = match crate::schedule::targets_for_job(&state.pool, &job_id, &payload).await {
        Ok(targets) => targets,
        Err(error) => {
            release().await;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": error.to_string()})),
            )
                .into_response();
        }
    };
    if let Some(channels) = body.channels.as_ref().filter(|items| !items.is_empty()) {
        targets.retain(|target| cron_channel_matches(target, channels));
    }
    if targets.is_empty() {
        release().await;
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "delivered": false,
                "code": "NO_MATCHING_TARGET",
                "error": "the cron job has no delivery target that matches; nothing was sent",
            })),
        )
            .into_response();
    }

    let redacted = crate::outbound_redact::redact(&body.message);
    let posting = async {
        match &state.cron_deliverer {
            Some(deliverer) => {
                deliverer
                    .deliver(crate::schedule::DueDelivery {
                        job_id: job_id.clone(),
                        text: redacted.clone(),
                        targets: targets.clone(),
                        ack: None,
                    })
                    .await
            }
            None => crate::schedule::post_targets(&targets, &redacted).await,
        }
    };
    let missed = tokio::time::timeout(crate::schedule::CRON_DELIVERY_LIMIT, posting).await;
    let (code, error) = match missed {
        Ok(missed) if missed.is_empty() => {
            keep(None).await;
            let _ = crate::schedule::remember_delivery(&state.pool, &job_id, None).await;
            return (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "delivered": true,
                    "runId": run_id,
                    "jobId": job_id,
                })),
            )
                .into_response();
        }
        Ok(missed) => {
            let failures: Vec<String> = missed
                .iter()
                .map(|miss| {
                    let target = &miss.target;
                    format!("{}:{}: {}", target.platform, target.chat_id, miss.error)
                })
                .collect();
            let failures = failures.join("; ");
            if missed.len() == targets.len() && missed.iter().all(|miss| miss.unsent) {
                ("DELIVERY_FAILED", failures)
            } else {
                (
                    "DELIVERY_INCOMPLETE",
                    format!("not sent again, as a message may have arrived; failed: {failures}"),
                )
            }
        }
        Err(_) => (
            "DELIVERY_INCOMPLETE",
            "not sent again, as a message may have arrived; the delivery timed out".to_owned(),
        ),
    };
    // Recorded on the job first: a run that waits for the outcome writes there after it.
    let _ = crate::schedule::remember_delivery(&state.pool, &job_id, Some(&error)).await;
    if code == "DELIVERY_FAILED" {
        release().await;
    } else {
        keep(Some(error.clone())).await;
    }
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({
            "ok": false,
            "delivered": false,
            "code": code,
            "error": error,
        })),
    )
        .into_response()
}

/// External HMAC-SHA256 webhook ingress (`POST /webhooks/{hook_id}`).
///
/// Mounted on a disjoint router merged after `validate_host_and_origin` with a 256 KiB
/// body limit. Verifies provider-specific HMAC signatures, timestamp skew, and 7-day
/// replay protection before dispatching to either a strictly tainted lane event or a
/// cron job subject to the same paused/publishing gates as `trigger_cron`.
///
/// A refusal made before anything was dispatched records one of
/// [`crate::webhooks::UNDISPATCHED_STATUSES`], so the sender may deliver the same id again.
/// `dispatch_failed` is a turn that may have run; it stays closed.
async fn ingest_webhook(
    State(state): State<WebhookIngressState>,
    UrlPath(hook_id): UrlPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let hook = match crate::webhooks::get_webhook(&state.pool, &hook_id).await {
        Ok(Some(hook)) if hook.enabled => hook,
        Ok(Some(_)) | Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "webhook not found"})),
            )
                .into_response();
        }
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
                .into_response();
        }
    };

    let incoming = IncomingWebhookHeaders::from_header_map(hook.provider, &headers);
    let verified = match crate::webhooks::verify_and_record_delivery(
        &state.pool,
        &state.webhook_key,
        &hook_id,
        &incoming,
        &body,
    )
    .await
    {
        Ok(verified) => verified,
        Err(WebhookError::NotFound(_)) | Err(WebhookError::Disabled(_)) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "webhook not found"})),
            )
                .into_response();
        }
        Err(WebhookError::PayloadTooLarge { size, max }) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({
                    "error": format!(
                        "webhook payload too large: {size} bytes exceeds limit of {max} bytes"
                    )
                })),
            )
                .into_response();
        }
        Err(
            error @ (WebhookError::MissingHeader(_)
            | WebhookError::InvalidSignature
            | WebhookError::InvalidTimestamp(_)
            | WebhookError::StaleTimestamp { .. }),
        ) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": error.to_string()})),
            )
                .into_response();
        }
        Err(error @ WebhookError::Replay { .. }) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error": error.to_string()})),
            )
                .into_response();
        }
        Err(error @ WebhookError::InvalidInput(_)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": error.to_string()})),
            )
                .into_response();
        }
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
                .into_response();
        }
    };

    match verified.webhook.target_kind {
        WebhookTargetKind::Lane => {
            let lead: Option<String> =
                match sqlx::query_scalar("SELECT lead_session_key FROM lanes WHERE key = ?")
                    .bind(&verified.webhook.target_id)
                    .fetch_optional(&state.pool)
                    .await
                {
                    Ok(lead) => lead,
                    Err(error) => {
                        let _ = crate::webhooks::update_delivery_status(
                            &state.pool,
                            &verified.delivery_id,
                            "not_dispatched",
                        )
                        .await;
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({"error": error.to_string()})),
                        )
                            .into_response();
                    }
                };
            let Some(lead) = lead.filter(|value| !value.trim().is_empty()) else {
                let _ = crate::webhooks::update_delivery_status(
                    &state.pool,
                    &verified.delivery_id,
                    "target_not_found",
                )
                .await;
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": "target lane not found"})),
                )
                    .into_response();
            };
            match crate::lanes::dispatch::enqueue_tainted_webhook(
                &state.pool,
                &verified.webhook.target_id,
                &lead,
                &verified.webhook.id,
                verified.webhook.provider.as_str(),
                &verified.delivery_id,
                &body,
            )
            .await
            {
                Ok(event_id) => (
                    StatusCode::ACCEPTED,
                    Json(json!({
                        "ok": true,
                        "delivery_id": verified.delivery_id,
                        "hook_id": verified.webhook.id,
                        "target_kind": "lane",
                        "target_id": verified.webhook.target_id,
                        "lane_event_id": event_id,
                        "tainted": true,
                        "status": "accepted",
                    })),
                )
                    .into_response(),
                Err(error) => {
                    let _ = crate::webhooks::update_delivery_status(
                        &state.pool,
                        &verified.delivery_id,
                        "not_dispatched",
                    )
                    .await;
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": error.to_string()})),
                    )
                        .into_response()
                }
            }
        }
        WebhookTargetKind::Cron => {
            let stored: Option<(String, i64)> = match sqlx::query_as(
                "SELECT payload_json, enabled FROM scheduled_jobs WHERE id = ?",
            )
            .bind(&verified.webhook.target_id)
            .fetch_optional(&state.pool)
            .await
            {
                Ok(stored) => stored,
                Err(error) => {
                    let _ = crate::webhooks::update_delivery_status(
                        &state.pool,
                        &verified.delivery_id,
                        "not_dispatched",
                    )
                    .await;
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": error.to_string()})),
                    )
                        .into_response();
                }
            };
            let Some((payload_json, enabled)) = stored else {
                let _ = crate::webhooks::update_delivery_status(
                    &state.pool,
                    &verified.delivery_id,
                    "target_not_found",
                )
                .await;
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": "cron job not found"})),
                )
                    .into_response();
            };
            let payload: Value = serde_json::from_str(&payload_json).unwrap_or(Value::Null);
            match crate::cron_pin::refusal_for(&state.pool, &verified.webhook.target_id).await {
                Ok(None) => {}
                Ok(Some(reason)) => {
                    let _ = crate::webhooks::update_delivery_status(
                        &state.pool,
                        &verified.delivery_id,
                        "blocked_pinned",
                    )
                    .await;
                    return (StatusCode::CONFLICT, Json(json!({"error": reason}))).into_response();
                }
                Err(error) => {
                    let _ = crate::webhooks::update_delivery_status(
                        &state.pool,
                        &verified.delivery_id,
                        "not_dispatched",
                    )
                    .await;
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": error.to_string()})),
                    )
                        .into_response();
                }
            }
            if crate::schedule::publishing(&verified.webhook.target_id, &payload) {
                let _ = crate::webhooks::update_delivery_status(
                    &state.pool,
                    &verified.delivery_id,
                    "blocked_publishing",
                )
                .await;
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "publishing rerun requires owner approval through remediation"
                    })),
                )
                    .into_response();
            }
            if enabled != 1 {
                let _ = crate::webhooks::update_delivery_status(
                    &state.pool,
                    &verified.delivery_id,
                    "blocked_paused",
                )
                .await;
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "cron job is paused; resume it first or run it once with force on the cron socket"
                    })),
                )
                    .into_response();
            }
            let now = now_rfc3339();
            if let Err(error) = sqlx::query(
                "UPDATE scheduled_jobs SET next_run_at = ?, updated_at = ? WHERE id = ? AND enabled = 1",
            )
            .bind(&now)
            .bind(&now)
            .bind(&verified.webhook.target_id)
            .execute(&state.pool)
            .await
            {
                let _ = crate::webhooks::update_delivery_status(
                    &state.pool,
                    &verified.delivery_id,
                    "not_dispatched",
                )
                .await;
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": error.to_string()})),
                )
                    .into_response();
            }
            crate::schedule::poke_scheduler();
            (
                StatusCode::ACCEPTED,
                Json(json!({
                    "ok": true,
                    "delivery_id": verified.delivery_id,
                    "hook_id": verified.webhook.id,
                    "target_kind": "cron",
                    "target_id": verified.webhook.target_id,
                    "next_run_at": now,
                    "status": "accepted",
                })),
            )
                .into_response()
        }
        WebhookTargetKind::SupervisorThread => {
            if let Some(refusal) = crate::holder::standby_refusal() {
                let _ = crate::webhooks::update_delivery_status(
                    &state.pool,
                    &verified.delivery_id,
                    "blocked_standby",
                )
                .await;
                return (
                    StatusCode::CONFLICT,
                    Json(json!({"error": refusal.message, "code": refusal.code})),
                )
                    .into_response();
            }
            if !crate::holder::is_holder_now() {
                let refusal = crate::holder::standby_failure(None, None);
                let _ = crate::webhooks::update_delivery_status(
                    &state.pool,
                    &verified.delivery_id,
                    "blocked_standby",
                )
                .await;
                return (
                    StatusCode::CONFLICT,
                    Json(json!({"error": refusal.message, "code": refusal.code})),
                )
                    .into_response();
            }
            let exists: Option<i64> = match sqlx::query_scalar(
                "SELECT 1 FROM supervisor_chat_threads WHERE thread_id = ?",
            )
            .bind(&verified.webhook.target_id)
            .fetch_optional(&state.pool)
            .await
            {
                Ok(exists) => exists,
                Err(error) => {
                    let _ = crate::webhooks::update_delivery_status(
                        &state.pool,
                        &verified.delivery_id,
                        "not_dispatched",
                    )
                    .await;
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": error.to_string()})),
                    )
                        .into_response();
                }
            };
            if exists.is_none() {
                let _ = crate::webhooks::update_delivery_status(
                    &state.pool,
                    &verified.delivery_id,
                    "target_not_found",
                )
                .await;
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": "target supervisor thread not found"})),
                )
                    .into_response();
            }

            let raw_body_str = String::from_utf8_lossy(&body);
            let prompt = crate::webhooks::format_untrusted_event_payload(
                verified.webhook.provider.as_str(),
                &verified.webhook.name,
                &raw_body_str,
                crate::webhooks::DEFAULT_UNTRUSTED_MAX_CHARS,
            );
            let pool = state.pool.clone();
            let memory = state.memory.clone();
            let hook_id = verified.webhook.id.clone();
            let delivery_id = verified.delivery_id.clone();
            let thread_id = verified.webhook.target_id.clone();
            // A delivery accepted again after its turn was refused at the last lease check needs a
            // new id: the old one is bound to that refused turn.
            let received_at = &verified.received_at;
            let request_id = format!("webhook:{hook_id}:{delivery_id}:{received_at}");

            crate::running_bot::spawn(crate::holder::carry_scope(async move {
                let input = crate::supervisor_chat::SendTurnInput {
                    prompt,
                    request_id: Some(request_id),
                    harness_id: None,
                    core_harness: None,
                    model_override: None,
                    effort_override: None,
                    permission_override: Some(crate::harness::PermissionMode::Supervised),
                    system_context: None,
                    host_id: None,
                    timeout_secs: None,
                    recall_memories: true,
                    attachments: Vec::new(),
                };
                let op = crate::supervisor_chat::ops::ChatOp::SendTurn { thread_id, input };
                let caller = crate::supervisor_chat::ops::ChatCaller::Webhook { hook_id };
                match crate::supervisor_chat::ops::run_op(&pool, &memory, op, caller).await {
                    Ok(val) => {
                        if val.get("status").and_then(Value::as_str) == Some("error") {
                            let _ = crate::webhooks::update_delivery_status(
                                &pool,
                                &delivery_id,
                                "dispatch_failed",
                            )
                            .await;
                        }
                    }
                    Err(failure) => {
                        let status = if failure.code == crate::holder::SUPERVISOR_STANDBY {
                            "blocked_standby"
                        } else {
                            "dispatch_failed"
                        };
                        let _ =
                            crate::webhooks::update_delivery_status(&pool, &delivery_id, status)
                                .await;
                    }
                }
            }));

            (
                StatusCode::ACCEPTED,
                Json(json!({
                    "ok": true,
                    "deliveryId": verified.delivery_id,
                    "hookId": verified.webhook.id,
                    "targetKind": "supervisor_thread",
                    "targetId": verified.webhook.target_id,
                    "status": "accepted",
                })),
            )
                .into_response()
        }
    }
}

async fn resolve_approval(
    State(state): State<HttpState>,
    UrlPath(id): UrlPath<i64>,
    Json(body): Json<Value>,
) -> Response {
    let allow = body.get("decision").and_then(Value::as_str) != Some("deny");
    let origin: sqlx::Result<Option<String>> =
        sqlx::query_scalar("SELECT origin FROM action_proposals WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.pool)
            .await;
    match origin.as_ref().map(Option::as_deref) {
        Err(error) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response();
        }
        Ok(Some("inbox")) => return resolve_inbox_approval(&state.pool, id, allow).await,
        Ok(_) => {}
    }
    match crate::ledger::resolve(
        &state.pool,
        id,
        allow,
        body.get("words").and_then(Value::as_str),
    )
    .await
    {
        Ok(()) => Json(json!({"id": id, "state": if allow { "approved" } else { "declined" }}))
            .into_response(),
        Err(error) => (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
    }
}

/// An inbox proposal is answered the way its card's buttons answer it, so an approval is handed
/// to its lead from here too; its card may sit in a shared channel that never had the buttons.
async fn resolve_inbox_approval(pool: &SqlitePool, id: i64, allow: bool) -> Response {
    use crate::inbox_cards::approval::{resolve, Choice, Resolution};
    let choice = if allow { Choice::Once } else { Choice::Deny };
    match resolve(pool, id, choice, "app").await {
        Ok(Resolution::Approved { .. }) => {
            Json(json!({"id": id, "state": "approved"})).into_response()
        }
        Ok(Resolution::Declined) => Json(json!({"id": id, "state": "declined"})).into_response(),
        Ok(other) => (
            StatusCode::CONFLICT,
            Json(json!({"id": id, "resolution": format!("{other:?}")})),
        )
            .into_response(),
        Err(error) => (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
    }
}

pub fn public_settings(text: &str) -> Value {
    let mut value: Value = serde_json::from_str(text).unwrap_or_else(|_| json!({}));
    if let Some(object) = value.as_object_mut() {
        object.retain(|key, _| {
            let key = key.to_ascii_lowercase();
            !key.contains("token")
                && !key.contains("secret")
                && key != "api_key"
                && key != "password"
        });
    }
    value
}

async fn tools() -> Json<Value> {
    Json(json!({"tools": crate::context::TOOLS}))
}

async fn skills() -> Json<Value> {
    let names = crate::tools::list_skills(crate::tools::skills_root(&json!({})));
    Json(json!({"skills": names}))
}

pub use crate::runtime_signals::{log_bus, record_log};

async fn config() -> Json<Value> {
    Json(json!({"service": "ferryx-hub", "tracker": true}))
}

async fn logs(State(state): State<HttpState>) -> Response {
    let rows: Vec<(i64, String, String, String)> =
        sqlx::query_as("SELECT id, at, level, message FROM hub_log ORDER BY id DESC LIMIT 200")
            .fetch_all(&state.pool)
            .await
            .unwrap_or_default();
    Json(json!({
        "logs": rows.into_iter().map(|(id, at, level, message)| json!({
            "id": id, "at": at, "level": level, "message": message
        })).collect::<Vec<_>>()
    }))
    .into_response()
}

async fn logs_ws(ws: WebSocketUpgrade, State(state): State<HttpState>) -> Response {
    ws.on_upgrade(move |socket| handle_logs_socket(socket, state.pool))
}

async fn handle_logs_socket(mut socket: axum::extract::ws::WebSocket, pool: SqlitePool) {
    let mut receiver = log_bus().subscribe();
    if socket
        .send(Message::Text(r#"{"kind":"ready"}"#.into()))
        .await
        .is_err()
    {
        return;
    }
    let rows: Vec<(i64, String, String, String)> =
        sqlx::query_as("SELECT id, at, level, message FROM hub_log ORDER BY id DESC LIMIT 100")
            .fetch_all(&pool)
            .await
            .unwrap_or_default();
    let mut last_sent = 0_i64;
    for (id, at, level, message) in rows.into_iter().rev() {
        last_sent = id;
        let text =
            json!({"type":"log","entry":{"id": id, "at": at, "level": level, "message": message}})
                .to_string();
        if socket.send(Message::Text(text.into())).await.is_err() {
            return;
        }
    }
    loop {
        tokio::select! {
            entry = receiver.recv() => {
                match entry {
                    Ok(entry) => {
                        let parsed: Value = serde_json::from_str(&entry).unwrap_or(Value::String(entry));
                        let id = parsed.get("id").and_then(Value::as_i64).unwrap_or(0);
                        if id <= last_sent {
                            continue;
                        }
                        last_sent = id;
                        let text = json!({"type":"log","entry": parsed}).to_string();
                        if socket.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        let text = json!({"type":"warning","message": format!("skipped {skipped} log entries")}).to_string();
                        if socket.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Ping(payload))) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                }
            }
        }
    }
}

async fn static_or_missing(
    State(state): State<HttpState>,
    request: axum::extract::Request,
) -> Response {
    let path = request.uri().path();
    if path.starts_with("/api/") {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response();
    }
    match read_static(&state.web_root, path).await {
        Some((mime, bytes)) => ([(header::CONTENT_TYPE, mime)], bytes).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn safe_static_relative(path: &str) -> Option<PathBuf> {
    let trimmed = path.trim_start_matches('/');
    if trimmed.is_empty() {
        return Some(PathBuf::from("index.html"));
    }
    if trimmed.contains('\\') || trimmed.contains(':') || trimmed.contains('\0') {
        return None;
    }
    let mut rel = PathBuf::new();
    for component in Path::new(trimmed).components() {
        match component {
            std::path::Component::Normal(seg) => rel.push(seg),
            _ => return None,
        }
    }
    (!rel.as_os_str().is_empty()).then_some(rel)
}

async fn read_static(root: &Path, path: &str) -> Option<(&'static str, Vec<u8>)> {
    let relative = safe_static_relative(path)?;
    let is_root = path.trim_start_matches('/').is_empty();
    let file = root.join(&relative);
    let canonical_root = tokio::fs::canonicalize(root).await.ok()?;
    if let Ok(canonical_file) = tokio::fs::canonicalize(&file).await {
        if !canonical_file.starts_with(&canonical_root) {
            return None;
        }
        if let Ok(bytes) = tokio::fs::read(&canonical_file).await {
            return Some(file_with_mime(canonical_file, bytes));
        }
    }
    if !is_root {
        let index = root.join("index.html");
        let canonical_index = tokio::fs::canonicalize(&index).await.ok()?;
        if !canonical_index.starts_with(&canonical_root) {
            return None;
        }
        return tokio::fs::read(&canonical_index)
            .await
            .ok()
            .map(|bytes| ("text/html; charset=utf-8", bytes));
    }
    None
}

fn file_with_mime(path: PathBuf, bytes: Vec<u8>) -> (&'static str, Vec<u8>) {
    let mime = match path.extension().and_then(|ext| ext.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    };
    (mime, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    #[tokio::test]
    async fn health_cron_approvals_and_the_tracker_page() {
        let pool = crate::storage::memory().await.unwrap();
        let root = std::env::temp_dir().join(format!("ferryx-hub-web-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("index.html"), "<h1>tracker</h1>").unwrap();
        let app = router(
            pool.clone(),
            crate::sync::MemoryStore::from_hub_pool(pool.clone()),
            root.clone(),
        );
        let health = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("http://127.0.0.1/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);
        let ready = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("http://127.0.0.1/api/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ready.status(), StatusCode::OK);
        let created = app.clone().oneshot(
            Request::builder().method("POST").uri("http://127.0.0.1/api/cron/jobs").header("content-type", "application/json")
                .body(Body::from(r#"{"id":"daily","expression":"every 15m","payload":{"deliver":"slack:C1"}}"#)).unwrap(),
        ).await.unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        let jobs = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("http://127.0.0.1/api/cron/jobs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(jobs.into_body(), 64 * 1024)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("daily"));
        crate::ledger::propose(&pool, "loop", "s", "rm", "delete", true)
            .await
            .unwrap();
        let pending = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("http://127.0.0.1/api/approvals/pending")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let pending_body = axum::body::to_bytes(pending.into_body(), 64 * 1024)
            .await
            .unwrap();
        let pending_json: Value = serde_json::from_slice(&pending_body).unwrap();
        let id = pending_json["approvals"][0]["id"].as_i64().unwrap();
        let resolved = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("http://127.0.0.1/api/approvals/{id}/resolve"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"decision":"deny"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resolved.status(), StatusCode::OK);
        sqlx::query("INSERT INTO bot_profiles(bot_id, name, custom_settings_json) VALUES('b','one','{\"token\":\"x\",\"theme\":\"dark\"}')")
            .execute(&pool).await.unwrap();
        let bots = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("http://127.0.0.1/api/bots")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bots_body = String::from_utf8(
            axum::body::to_bytes(bots.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!bots_body.contains("\"token\""));
        assert!(bots_body.contains("dark"));
        let page = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("http://127.0.0.1/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        let page_body = axum::body::to_bytes(page.into_body(), 64 * 1024)
            .await
            .unwrap();
        assert!(page_body.windows(7).any(|window| window == b"tracker"));
        let tools = app
            .oneshot(
                Request::builder()
                    .uri("http://127.0.0.1/api/tools")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let tools_body = axum::body::to_bytes(tools.into_body(), 64 * 1024)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&tools_body).contains("message_context"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn profile_settings_drop_secrets() {
        let value = public_settings(r#"{"token":"xoxb-secret","theme":"dark"}"#);
        assert!(value.get("token").is_none());
        assert_eq!(value["theme"], "dark");
    }

    #[tokio::test]
    async fn the_dashboard_trigger_keeps_the_publishing_gate() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at) VALUES('omon-playstore-daily-publish','0 0 * * *','{}',0,'2099-01-01T00:00:00Z')")
            .execute(&pool).await.unwrap();
        let app = router(
            pool.clone(),
            crate::sync::MemoryStore::from_hub_pool(pool.clone()),
            std::env::temp_dir(),
        );
        for (id, want) in [
            ("omon-playstore-daily-publish", StatusCode::CONFLICT),
            ("missing", StatusCode::NOT_FOUND),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("http://127.0.0.1/api/cron/jobs/{id}/trigger"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), want, "{id}");
        }
        let (enabled, next): (i64, String) = sqlx::query_as("SELECT enabled, next_run_at FROM scheduled_jobs WHERE id = 'omon-playstore-daily-publish'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!((enabled, next.as_str()), (0, "2099-01-01T00:00:00Z"));
    }

    /// An inbox proposal answered in the app is handed to its lead exactly as its card's button
    /// would, so one whose card went to a shared channel without buttons is still fully answered.
    #[tokio::test]
    async fn the_app_approval_of_an_inbox_proposal_hands_it_to_its_lead() {
        let pool = crate::storage::memory().await.unwrap();
        let now = now_rfc3339();
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, link, received_at, raw_hash, collected_at)
             VALUES('item-1', 'mail', 'item-1', 'bob@example.com', 'notes', 'body', 'https://example.com/item', ?, 'item-1', ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO inbox_decisions(item_id, class, reason, proposed_action, status, decided_at)
             VALUES('item-1', 'bot', 'bot_can_handle', 'prepare summary note', 'proposed', ?)",
        )
        .bind(&now)
        .execute(&pool)
        .await
        .unwrap();
        let payload =
            json!({"item_id": "item-1", "action": {"kind": "draft"}, "lead": "lead-session"});
        let id = sqlx::query(
            "INSERT INTO action_proposals(origin, session_key, signature, effect, target, summary, payload_json, tainted, state, created_at)
             VALUES('inbox', 'C1', 'draft:inbox_draft:bob@example.com', 'draft', 'bob@example.com', 'prepare summary note', ?, 0, 'pending', ?)",
        )
        .bind(payload.to_string())
        .bind(&now)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let app = router(
            pool.clone(),
            crate::sync::MemoryStore::from_hub_pool(pool.clone()),
            std::env::temp_dir(),
        );
        let resolved = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("http://127.0.0.1/api/approvals/{id}/resolve"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"decision":"approve"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resolved.status(), StatusCode::OK);
        let handed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM lane_events WHERE kind = 'action_loop' AND lead_session_key = 'lead-session'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(handed, 1);
    }

    #[tokio::test]
    async fn the_dashboard_trigger_leaves_a_paused_job_paused() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at) VALUES('paused','0 0 * * *','{\"command\":\"true\"}',0,'2099-01-01T00:00:00Z'), ('live','0 0 * * *','{\"command\":\"true\"}',1,'2099-01-01T00:00:00Z')")
            .execute(&pool).await.unwrap();
        let app = router(
            pool.clone(),
            crate::sync::MemoryStore::from_hub_pool(pool.clone()),
            std::env::temp_dir(),
        );
        for (id, want) in [("paused", StatusCode::CONFLICT), ("live", StatusCode::OK)] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("http://127.0.0.1/api/cron/jobs/{id}/trigger"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), want, "{id}");
        }
        let rows: Vec<(String, i64, String)> =
            sqlx::query_as("SELECT id, enabled, next_run_at FROM scheduled_jobs ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            (rows[0].1, rows[0].2.as_str() < "2099"),
            (1, true),
            "live job is due now"
        );
        assert_eq!(
            (rows[1].1, rows[1].2.as_str()),
            (0, "2099-01-01T00:00:00Z"),
            "paused job untouched"
        );
    }

    #[tokio::test]
    async fn webhook_ingress_and_management_routes_enforce_host_hmac_replay_and_size_limits() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let pool = crate::storage::memory().await.unwrap();
        sqlx::query(
            "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals, last_activity_at)
             VALUES('hook-lane', 'Hook Lane', 'lead-session', '/tmp', 'sess-hook', 'working', '[]', '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Must build cleanly without Axum 0.8 Router::merge panic.
        let app = router(
            pool.clone(),
            crate::sync::MemoryStore::from_hub_pool(pool.clone()),
            std::env::temp_dir(),
        );

        // Management API rejects non-loopback Host header with 403 on GET, POST, and DELETE.
        let bad_host = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/webhooks")
                    .header("host", "hooks.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);

        let bad_host_post = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/webhooks")
                    .header("host", "hooks.example.com")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "name": "forged",
                            "provider": "github",
                            "target_kind": "lane",
                            "target_id": "hook-lane"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_host_post.status(), StatusCode::FORBIDDEN);

        let bad_host_delete = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/webhooks/any-id")
                    .header("host", "hooks.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_host_delete.status(), StatusCode::FORBIDDEN);

        // Create GitHub webhook via loopback management API.
        let created_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("http://127.0.0.1/api/webhooks")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "name": "github-pr",
                            "provider": "github",
                            "target_kind": "lane",
                            "target_id": "hook-lane"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created_resp.status(), StatusCode::CREATED);
        let created_bytes = axum::body::to_bytes(created_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let created_json: Value = serde_json::from_slice(&created_bytes).unwrap();
        let hook_id = created_json["webhook"]["id"].as_str().unwrap().to_string();
        let secret = created_json["secret"].as_str().unwrap().to_string();
        assert!(!secret.is_empty());

        // Listing webhooks never leaks the signing secret.
        let list_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("http://127.0.0.1/api/webhooks")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_bytes = axum::body::to_bytes(list_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let list_text = String::from_utf8(list_bytes.to_vec()).unwrap();
        assert!(list_text.contains(&hook_id));
        assert!(!list_text.contains(&secret));

        // Valid signed POST /webhooks/{id} with public Host succeeds, dispatches tainted lane
        // event, and logs `accepted` in webhook_deliveries.
        let payload = br#"{"action":"opened","number":42}"#;
        let sig = crate::webhooks::sign_github_payload(&secret, payload);
        let ok_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/webhooks/{hook_id}"))
                    .header("host", "hooks.example.com")
                    .header("content-type", "application/json")
                    .header("x-hub-signature-256", &sig)
                    .header("x-github-delivery", "deliv-001")
                    .body(Body::from(payload.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::ACCEPTED);

        let events = crate::lanes::dispatch::take_undelivered(&pool)
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].lane_key.as_deref(), Some("hook-lane"));
        assert_eq!(events[0].lead_session_key, "lead-session");
        assert_eq!(events[0].kind, crate::lanes::dispatch::WEBHOOK_TAINTED_KIND);
        assert!(crate::lanes::dispatch::is_tainted_event(
            &events[0].kind,
            &events[0].body
        ));
        assert!(events[0]
            .body
            .contains(crate::lanes::dispatch::WEBHOOK_TAINT_MARKER));
        assert!(events[0].body.contains("deliv-001"));
        assert!(events[0].body.contains("\"action\":\"opened\""));

        let deliveries_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "http://127.0.0.1/api/webhooks/{hook_id}/deliveries"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(deliveries_resp.status(), StatusCode::OK);
        let deliveries_bytes = axum::body::to_bytes(deliveries_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let deliveries_json: Value = serde_json::from_slice(&deliveries_bytes).unwrap();
        assert_eq!(
            deliveries_json["items"][0]["delivery_id"],
            json!("deliv-001")
        );
        assert_eq!(deliveries_json["items"][0]["status"], json!("accepted"));

        // Tampered body -> 401 Unauthorized.
        let tampered_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/webhooks/{hook_id}"))
                    .header("host", "hooks.example.com")
                    .header("x-hub-signature-256", &sig)
                    .header("x-github-delivery", "deliv-tampered")
                    .body(Body::from(br#"{"action":"tampered"}"#.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tampered_resp.status(), StatusCode::UNAUTHORIZED);

        // Replayed delivery id -> 409 Conflict.
        let replay_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/webhooks/{hook_id}"))
                    .header("host", "hooks.example.com")
                    .header("x-hub-signature-256", &sig)
                    .header("x-github-delivery", "deliv-001")
                    .body(Body::from(payload.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(replay_resp.status(), StatusCode::CONFLICT);

        // Body above 256 KiB -> 413 Payload Too Large.
        let oversized = vec![b'x'; MAX_WEBHOOK_BODY_BYTES + 1];
        let oversized_sig = crate::webhooks::sign_github_payload(&secret, &oversized);
        let too_large_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/webhooks/{hook_id}"))
                    .header("host", "hooks.example.com")
                    .header("x-hub-signature-256", &oversized_sig)
                    .header("x-github-delivery", "deliv-big")
                    .body(Body::from(oversized))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(too_large_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // Unknown hook id -> 404 Not Found.
        let missing_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/webhooks/does-not-exist")
                    .header("host", "hooks.example.com")
                    .header("x-hub-signature-256", &sig)
                    .header("x-github-delivery", "deliv-missing")
                    .body(Body::from(payload.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn webhook_ingress_cron_respects_paused_publishing_and_stale_timestamp_gates() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let pool = crate::storage::memory().await.unwrap();
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at)
             VALUES
               ('paused-job', '0 0 * * *', '{\"command\":\"true\"}', 0, '2099-01-01T00:00:00Z'),
               ('omon-playstore-daily-publish', '0 0 * * *', '{}', 1, '2099-01-01T00:00:00Z'),
               ('live-job', '0 0 * * *', '{\"command\":\"true\"}', 1, '2099-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let app = router(
            pool.clone(),
            crate::sync::MemoryStore::from_hub_pool(pool.clone()),
            std::env::temp_dir(),
        );
        let now_ts = chrono::Utc::now().timestamp();

        let create_cron_hook = |target_id: &str| {
            let app = app.clone();
            let target_id = target_id.to_string();
            async move {
                let resp = app
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("http://127.0.0.1/api/webhooks")
                            .header("content-type", "application/json")
                            .body(Body::from(
                                json!({
                                    "name": format!("cron-{target_id}"),
                                    "provider": "generic",
                                    "target_kind": "cron",
                                    "target_id": target_id
                                })
                                .to_string(),
                            ))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::CREATED);
                let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                (
                    body["webhook"]["id"].as_str().unwrap().to_string(),
                    body["secret"].as_str().unwrap().to_string(),
                )
            }
        };

        let (paused_hook, paused_secret) = create_cron_hook("paused-job").await;
        let (pub_hook, pub_secret) = create_cron_hook("omon-playstore-daily-publish").await;
        let (live_hook, live_secret) = create_cron_hook("live-job").await;

        let payload = br#"{"trigger":"manual"}"#;

        // Stale timestamp (>300s skew) -> 401 Unauthorized.
        let stale_ts = now_ts - 600;
        let stale_sig = crate::webhooks::sign_generic_payload(&live_secret, stale_ts, payload);
        let stale_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/webhooks/{live_hook}"))
                    .header("host", "hooks.example.com")
                    .header("x-ferryx-signature-256", &stale_sig)
                    .header("x-ferryx-timestamp", stale_ts.to_string())
                    .header("x-ferryx-delivery", "cron-stale")
                    .body(Body::from(payload.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stale_resp.status(), StatusCode::UNAUTHORIZED);

        // Paused cron job -> 409 Conflict, delivery marked blocked_paused.
        let paused_sig = crate::webhooks::sign_generic_payload(&paused_secret, now_ts, payload);
        let paused_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/webhooks/{paused_hook}"))
                    .header("host", "hooks.example.com")
                    .header("x-ferryx-signature-256", &paused_sig)
                    .header("x-ferryx-timestamp", now_ts.to_string())
                    .header("x-ferryx-delivery", "cron-paused")
                    .body(Body::from(payload.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(paused_resp.status(), StatusCode::CONFLICT);

        // Publishing cron job -> 409 Conflict, delivery marked blocked_publishing.
        let pub_sig = crate::webhooks::sign_generic_payload(&pub_secret, now_ts, payload);
        let pub_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/webhooks/{pub_hook}"))
                    .header("host", "hooks.example.com")
                    .header("x-ferryx-signature-256", &pub_sig)
                    .header("x-ferryx-timestamp", now_ts.to_string())
                    .header("x-ferryx-delivery", "cron-pub")
                    .body(Body::from(payload.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pub_resp.status(), StatusCode::CONFLICT);

        // Enabled non-publishing cron job -> 202 Accepted, next_run_at nudged to now.
        let live_sig = crate::webhooks::sign_generic_payload(&live_secret, now_ts, payload);
        let live_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/webhooks/{live_hook}"))
                    .header("host", "hooks.example.com")
                    .header("x-ferryx-signature-256", &live_sig)
                    .header("x-ferryx-timestamp", now_ts.to_string())
                    .header("x-ferryx-delivery", "cron-live")
                    .body(Body::from(payload.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(live_resp.status(), StatusCode::ACCEPTED);

        let next_run: String =
            sqlx::query_scalar("SELECT next_run_at FROM scheduled_jobs WHERE id = 'live-job'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(next_run.as_str() < "2099");

        // Pinned-to-unknown cron job -> 409 Conflict, delivery marked blocked_pinned.
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, machine_id) \
             VALUES('pinned-job', '0 0 * * *', '{\"command\":\"true\"}', 1, '2099-01-01T00:00:00Z', ?)",
        )
        .bind(crate::cron_pin::UNKNOWN_MACHINE)
        .execute(&pool)
        .await
        .unwrap();
        let (pinned_hook, pinned_secret) = create_cron_hook("pinned-job").await;
        let pinned_sig = crate::webhooks::sign_generic_payload(&pinned_secret, now_ts, payload);
        let pinned_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/webhooks/{pinned_hook}"))
                    .header("host", "hooks.example.com")
                    .header("x-ferryx-signature-256", &pinned_sig)
                    .header("x-ferryx-timestamp", now_ts.to_string())
                    .header("x-ferryx-delivery", "cron-pinned")
                    .body(Body::from(payload.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pinned_resp.status(), StatusCode::CONFLICT);
        let pinned_status: String = sqlx::query_scalar(
            "SELECT status FROM webhook_deliveries WHERE delivery_id = 'cron-pinned'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(pinned_status, "blocked_pinned");
    }

    #[tokio::test]
    async fn cron_run_deliver_endpoint_enforces_once_only_cas_filtering_and_redaction() {
        use axum::body::Body;
        use axum::http::Request;
        use std::sync::Mutex;
        use tower::ServiceExt;

        struct RecordingDeliverer {
            items: Mutex<Vec<crate::schedule::DueDelivery>>,
        }

        #[async_trait::async_trait]
        impl CronDeliverer for RecordingDeliverer {
            async fn deliver(
                &self,
                item: crate::schedule::DueDelivery,
            ) -> Vec<crate::schedule::MissedTarget> {
                self.items.lock().unwrap().push(item);
                Vec::new()
            }
        }

        let pool = crate::storage::memory().await.unwrap();
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at) \
             VALUES('report-job', 'every 10m', '{\"deliver\":\"slack:C1, telegram:4242\",\"ack_command\":\"echo ack\"}', 1, '2099-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO cron_runs(id, job_id, status, started_at) \
             VALUES('run-live', 'report-job', 'running', '2026-12-25T00:00:00Z'), \
                   ('run-done', 'report-job', 'succeeded', '2026-12-25T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let deliverer = Arc::new(RecordingDeliverer {
            items: Mutex::new(Vec::new()),
        });
        let app = router_with_cron_deliverer(
            pool.clone(),
            crate::sync::MemoryStore::from_hub_pool(pool.clone()),
            std::env::temp_dir(),
            deliverer.clone(),
        );

        // Non-loopback host is rejected by validate_host_and_origin.
        let bad_host = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/cron/runs/run-live/deliver")
                    .header("host", "evil.example.com")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"message":"hi"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);

        // First call delivers redacted text to filtered targets with ack: None.
        let first = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("http://127.0.0.1/api/cron/runs/run-live/deliver")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "message": "alert key=sk-ant-api03-secretsecretsecret123456",
                            "channels": ["telegram"]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let first_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(first.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(first_body["ok"], json!(true));
        assert_eq!(first_body["delivered"], json!(true));

        {
            let items = deliverer.items.lock().unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].job_id, "report-job");
            assert!(items[0].ack.is_none());
            assert!(!items[0].text.contains("sk-ant-api03-secret"));
            assert_eq!(items[0].targets.len(), 1);
            assert_eq!(items[0].targets[0].platform, "telegram");
            assert_eq!(items[0].targets[0].chat_id, "4242");
        }

        // Second call returns 409 ALREADY_DELIVERED without calling deliverer again.
        let second = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("http://127.0.0.1/api/cron/runs/run-live/deliver")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"message":"duplicate"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::CONFLICT);
        let second_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(second.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(second_body["ok"], json!(false));
        assert_eq!(second_body["code"], json!("ALREADY_DELIVERED"));
        assert_eq!(deliverer.items.lock().unwrap().len(), 1);

        // Missing run -> 404; non-running run -> 409.
        let missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("http://127.0.0.1/api/cron/runs/no-such/deliver")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"message":"hi"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let finished = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("http://127.0.0.1/api/cron/runs/run-done/deliver")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"message":"hi"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(finished.status(), StatusCode::CONFLICT);
    }

    /// The claim is given back while nothing was posted for certain, and kept as soon as one
    /// target may have the message.
    #[tokio::test]
    async fn a_cron_delivery_that_reached_nobody_can_be_sent_again() {
        use crate::schedule::{run_delivery, MissedTarget};
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        /// Fails the Slack target as often as scripted; `true` means nothing was posted.
        struct FailingSlack(std::sync::Mutex<Vec<bool>>);

        #[async_trait::async_trait]
        impl CronDeliverer for FailingSlack {
            async fn deliver(&self, item: crate::schedule::DueDelivery) -> Vec<MissedTarget> {
                let Some(unsent) = self.0.lock().unwrap().pop() else {
                    return Vec::new();
                };
                let slack = item.targets.iter().filter(|to| to.platform == "slack");
                slack
                    .map(|target| MissedTarget {
                        target: target.clone(),
                        error: "refused".into(),
                        unsent,
                    })
                    .collect()
            }
        }

        let pool = crate::storage::memory().await.unwrap();
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at) \
             VALUES('report-job', 'every 10m', '{\"deliver\":\"slack:C1, telegram:4242\"}', 1, '2099-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO cron_runs(id, job_id, status, started_at) \
             VALUES('retried', 'report-job', 'running', '2026-12-25T00:00:00Z'), \
                   ('unknown', 'report-job', 'running', '2026-12-25T00:00:00Z'), \
                   ('partial', 'report-job', 'running', '2026-12-25T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Popped from the end: a sure failure, an unknown outcome, a sure failure, then success.
        let app = router_with_cron_deliverer(
            pool.clone(),
            crate::sync::MemoryStore::from_hub_pool(pool.clone()),
            std::env::temp_dir(),
            Arc::new(FailingSlack(std::sync::Mutex::new(vec![true, false, true]))),
        );
        let deliver = |run: &'static str, channels: Value| {
            let app = app.clone();
            async move {
                let body = json!({"message": "report", "channels": channels}).to_string();
                let request = Request::builder()
                    .method("POST")
                    .uri(format!("http://127.0.0.1/api/cron/runs/{run}/deliver"))
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap();
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                (status, body["code"].as_str().unwrap_or("").to_owned())
            }
        };

        let (status, code) = deliver("retried", json!(["discord"])).await;
        assert_eq!(
            (status, code.as_str()),
            (StatusCode::BAD_REQUEST, "NO_MATCHING_TARGET")
        );
        assert_eq!(run_delivery(&pool, "retried").await.unwrap(), None);

        let (status, code) = deliver("retried", json!(["slack"])).await;
        assert_eq!(
            (status, code.as_str()),
            (StatusCode::BAD_GATEWAY, "DELIVERY_FAILED")
        );
        assert_eq!(run_delivery(&pool, "retried").await.unwrap(), None);

        for (run, channels) in [("unknown", json!(["slack"])), ("partial", json!([]))] {
            let (status, code) = deliver(run, channels.clone()).await;
            assert_eq!(
                (status, code.as_str()),
                (StatusCode::BAD_GATEWAY, "DELIVERY_INCOMPLETE"),
                "{run}"
            );
            let kept = run_delivery(&pool, run).await.unwrap();
            assert!(kept.is_some_and(|sent| sent.error.is_some()), "{run}");
            let (_, code) = deliver(run, channels).await;
            assert_eq!(code, "ALREADY_DELIVERED", "{run}");
        }

        let (status, _) = deliver("retried", json!(["slack"])).await;
        assert_eq!(status, StatusCode::OK);
        let kept = run_delivery(&pool, "retried").await.unwrap();
        assert!(kept.is_some_and(|sent| sent.error.is_none()));
    }

    #[tokio::test]
    async fn webhook_ingress_supervisor_thread_enforces_standby_missing_and_returns_202() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let pool = crate::storage::memory().await.unwrap();
        let app = router(
            pool.clone(),
            crate::sync::MemoryStore::from_hub_pool(pool.clone()),
            std::env::temp_dir(),
        );

        let create_hook = |target_id: &str| {
            let app = app.clone();
            let target_id = target_id.to_string();
            async move {
                let resp = app
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("http://127.0.0.1/api/webhooks")
                            .header("content-type", "application/json")
                            .body(Body::from(
                                json!({
                                    "name": format!("thr-{target_id}"),
                                    "provider": "github",
                                    "target_kind": "supervisor_thread",
                                    "target_id": target_id
                                })
                                .to_string(),
                            ))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::CREATED);
                let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                (
                    body["webhook"]["id"].as_str().unwrap().to_string(),
                    body["secret"].as_str().unwrap().to_string(),
                )
            }
        };

        let (missing_hook, missing_secret) = create_hook("missing-thread").await;
        let payload = br#"{"event":"issue_opened"}"#;
        let missing_sig = crate::webhooks::sign_github_payload(&missing_secret, payload);

        // Standby holder -> 409 Conflict + blocked_standby.
        let standby: crate::holder::HolderGate = Arc::new(|| false);
        let standby_resp = crate::holder::scope(
            standby,
            app.clone().oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/webhooks/{missing_hook}"))
                    .header("host", "hooks.example.com")
                    .header("x-hub-signature-256", &missing_sig)
                    .header("x-github-delivery", "thr-standby-1")
                    .body(Body::from(payload.to_vec()))
                    .unwrap(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(standby_resp.status(), StatusCode::CONFLICT);
        let status: String = sqlx::query_scalar(
            "SELECT status FROM webhook_deliveries WHERE delivery_id = 'thr-standby-1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "blocked_standby");

        // The refused delivery sent again while holder is processed, not refused as a replay:
        // missing thread -> 404 Not Found + target_not_found.
        let missing_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/webhooks/{missing_hook}"))
                    .header("host", "hooks.example.com")
                    .header("x-hub-signature-256", &missing_sig)
                    .header("x-github-delivery", "thr-standby-1")
                    .body(Body::from(payload.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
        let status: String = sqlx::query_scalar(
            "SELECT status FROM webhook_deliveries WHERE delivery_id = 'thr-standby-1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "target_not_found");

        // Existing thread -> 202 Accepted with expected camelCase body.
        crate::harness::upsert_harness(
            &pool,
            crate::harness::HarnessUpsert {
                id: Some("hook-test-harness".to_string()),
                name: "Webhook Test Harness".to_string(),
                kind: crate::harness::HarnessKind::Custom,
                command: "echo".to_string(),
                args: vec!["ok".to_string()],
                default_model: None,
                byok_provider: None,
                byok_env_var: None,
                permission_mode: crate::harness::PermissionMode::Supervised,
                enabled: true,
            },
        )
        .await
        .unwrap();
        let thread = crate::supervisor_chat::create_thread(
            &pool,
            crate::supervisor_chat::CreateThreadInput {
                thread_id: Some("thr-hook-ok".to_string()),
                title: Some("Webhook Target".to_string()),
                harness_id: Some("hook-test-harness".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let (ok_hook, ok_secret) = create_hook(&thread.thread_id).await;
        let ok_sig = crate::webhooks::sign_github_payload(&ok_secret, payload);
        let ok_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/webhooks/{ok_hook}"))
                    .header("host", "hooks.example.com")
                    .header("x-hub-signature-256", &ok_sig)
                    .header("x-github-delivery", "thr-ok-1")
                    .body(Body::from(payload.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::ACCEPTED);
        let ok_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(ok_resp.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ok_body["deliveryId"], json!("thr-ok-1"));
        assert_eq!(ok_body["hookId"], json!(ok_hook));
        assert_eq!(ok_body["targetKind"], json!("supervisor_thread"));
        assert_eq!(ok_body["targetId"], json!("thr-hook-ok"));
        assert_eq!(ok_body["status"], json!("accepted"));

        // The lease is lost ever later in a delivery, until its message is stored and then refused.
        // The route hands nothing over until stepped below.
        let scripted = crate::supervisor::scripted_pane::idle_route(&pool).await;
        crate::supervisor::messages::install(Some(Arc::clone(&scripted.route)));
        let late = crate::supervisor_chat::create_thread(
            &pool,
            crate::supervisor_chat::CreateThreadInput {
                thread_id: Some("thr-hook-late".to_string()),
                title: Some("Late Standby".to_string()),
                harness_id: Some("hook-test-harness".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let (late_hook, late_secret) = create_hook(&late.thread_id).await;
        let late_sig = crate::webhooks::sign_github_payload(&late_secret, payload);
        let deliver = |id: String, checks_passed: usize| {
            let request = Request::builder()
                .method("POST")
                .uri(format!("/webhooks/{late_hook}"))
                .header("host", "hooks.example.com")
                .header("x-hub-signature-256", &late_sig)
                .header("x-github-delivery", id)
                .body(Body::from(payload.to_vec()))
                .unwrap();
            let checks = std::sync::atomic::AtomicUsize::new(0);
            let gate: crate::holder::HolderGate = Arc::new(move || {
                checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < checks_passed
            });
            let response = crate::holder::scope(gate, app.clone().oneshot(request));
            async move { response.await.unwrap().status() }
        };
        let stored = |state: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM supervisor_messages
                      WHERE sender_kind = 'webhook' AND state = ?",
                )
                .bind(state)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        let mut refused_late = None;
        for passed in 0..8 {
            let id = format!("late-{passed}");
            if deliver(id.clone(), passed).await != StatusCode::ACCEPTED {
                continue;
            }
            let refused = async {
                loop {
                    let status: String = sqlx::query_scalar(
                        "SELECT status FROM webhook_deliveries WHERE delivery_id = ?",
                    )
                    .bind(&id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                    if status == "blocked_standby" {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(30), refused)
                .await
                .expect("the delivery ended as refused by a standby");
            assert_eq!(
                stored("accepted").await,
                0,
                "a refused delivery leaves nothing waiting"
            );
            if stored("cancelled").await == 1 {
                refused_late = Some(id);
                break;
            }
        }
        let id = refused_late.expect("a message was stored before its last lease check");
        assert_eq!(deliver(id, usize::MAX).await, StatusCode::ACCEPTED);
        let queued = async {
            while stored("accepted").await < 1 {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), queued)
            .await
            .expect("the delivery sent again stores a message of its own");
        scripted.route.tick().await.unwrap();
        scripted.route.tick().await.unwrap();
        crate::supervisor::messages::install(None);
        assert_eq!(
            scripted.pane.messages().len(),
            1,
            "exactly one turn, the refused one never"
        );
    }

    #[tokio::test]
    async fn static_handler_rejects_windows_drive_unc_and_traversal_paths() {
        assert!(safe_static_relative("/C:/Windows/win.ini").is_none());
        assert!(safe_static_relative("/c:/secret.txt").is_none());
        assert!(safe_static_relative(r"/\\server\share\file").is_none());
        assert!(safe_static_relative(r"/sub\..\escape").is_none());
        assert!(safe_static_relative("/../escape").is_none());
        assert_eq!(
            safe_static_relative("/assets/app.js"),
            Some(PathBuf::from("assets/app.js"))
        );
        assert_eq!(safe_static_relative("/"), Some(PathBuf::from("index.html")));

        let root =
            std::env::temp_dir().join(format!("ferryx-hub-static-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("index.html"), "<h1>ok</h1>").unwrap();
        assert!(read_static(&root, "/C:/Windows/win.ini").await.is_none());
        assert!(read_static(&root, "/../etc/passwd").await.is_none());
        let (mime, bytes) = read_static(&root, "/").await.unwrap();
        assert_eq!(mime, "text/html; charset=utf-8");
        assert_eq!(bytes, b"<h1>ok</h1>");
        let _ = std::fs::remove_dir_all(&root);
    }
}
