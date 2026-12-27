//! The relay's side of the server mailbox watcher: it forwards a phone's sealed credentials
//! without storing or reading them, serves the watcher's internal channel, and turns watch state
//! changes and arrivals into signals.
//!
//! Configured by `FERRYX_MAIL_WATCH_URL` (HTTPS, or HTTP to loopback) and
//! `FERRYX_MAIL_WATCH_TOKEN_FILE`, the secret both sides present. Without them uploads answer
//! unavailable; removing a watch still works.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::routing::{post, put};
use axum::{Json, Router};
use ferryx_account::machine_requests::{requester_ip, Peer};
use ferryx_account::mail_alerts::auth::client_network;
use ferryx_account::mail_alerts::routes::authorize;
use ferryx_account::mail_alerts::storage::{
    list_pending_watcher_deletions, mailbox_delivery_target, set_watch_state,
};
use ferryx_account::mail_alerts::watch::{
    ack_watcher_deletions, begin_watch, end_watch, revoke_forwarded_watch, watched_mailboxes,
};
use ferryx_account::service::{AccountState, ApiError};
use ferryx_account::store::now_secs;
use ferryx_push::signal::{MailSignal, SubscriptionAction};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::mail_push::{MailSignalError, MailSignals};

const PHONE_PATH: &str = "/api/account/v1/mail-alerts/mailboxes";
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_ENVELOPE_BYTES: usize = 12 * 1024;
const FORWARD_TIMEOUT: Duration = Duration::from_secs(30);
/// The watcher retries an unaccepted signal itself.
const SIGNAL_DEADLINE_SECS: u64 = 30;
pub const HEARTBEAT_LOSS_SECS: u64 = 15 * 60;
const HEARTBEAT_CHECK: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Delivered,
    /// The mailbox or its device no longer exists.
    Gone,
    Failed,
}

pub type DeliveryFuture = Pin<Box<dyn Future<Output = Delivery> + Send>>;

/// Where watcher signals go.
pub trait Phones: Send + Sync {
    fn mailbox(&self, mailbox_handle: String, signal: MailSignal) -> DeliveryFuture;
    /// Signals the device that owns the mailbox with a kind that belongs to no mailbox.
    fn device_of(&self, mailbox_handle: String, signal: MailSignal) -> DeliveryFuture;
    /// Signals one device.
    fn device(&self, device_id: String, signal: MailSignal) -> DeliveryFuture;
}

fn delivery(result: Result<(), MailSignalError>) -> Delivery {
    match result {
        Ok(()) => Delivery::Delivered,
        Err(MailSignalError::Gone) => Delivery::Gone,
        Err(MailSignalError::Registry(error)) if error.status == StatusCode::NOT_FOUND => {
            Delivery::Gone
        }
        Err(error) => {
            tracing::warn!("mail watch signal was not delivered: {error:?}");
            Delivery::Failed
        }
    }
}

impl Phones for MailSignals {
    fn mailbox(&self, mailbox_handle: String, signal: MailSignal) -> DeliveryFuture {
        let signals = self.clone();
        Box::pin(async move {
            let deadline = now_secs().saturating_add(SIGNAL_DEADLINE_SECS);
            delivery(
                signals
                    .send_to_mailbox(&mailbox_handle, &signal, Some(deadline))
                    .await,
            )
        })
    }

    fn device(&self, device_id: String, signal: MailSignal) -> DeliveryFuture {
        let signals = self.clone();
        Box::pin(async move {
            let deadline = now_secs().saturating_add(SIGNAL_DEADLINE_SECS);
            delivery(
                signals
                    .send_to_device(&device_id, &signal, Some(deadline))
                    .await,
            )
        })
    }

    fn device_of(&self, mailbox_handle: String, signal: MailSignal) -> DeliveryFuture {
        let signals = self.clone();
        let dir = self.data_dir();
        Box::pin(async move {
            let target = blocking(move || mailbox_delivery_target(&dir, &mailbox_handle)).await;
            let deadline = now_secs().saturating_add(SIGNAL_DEADLINE_SECS);
            delivery(match target {
                Ok((device_id, _)) => {
                    signals
                        .send_to_device(&device_id, &signal, Some(deadline))
                        .await
                }
                Err(error) => Err(MailSignalError::Registry(error)),
            })
        })
    }
}

pub(crate) async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|_| unavailable("MAIL_WATCH_UNAVAILABLE", "registry task failed"))?
}

fn unavailable(code: &'static str, message: &'static str) -> ApiError {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, code, message)
}

/// The watcher service and the secret shared with it.
pub struct Watcher {
    url: String,
    token: String,
    http: reqwest::Client,
}

impl Watcher {
    pub fn new(url: &str, token: String) -> Result<Self, String> {
        let parsed = url::Url::parse(url).map_err(|_| "invalid mail watcher URL".to_string())?;
        let loopback = matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        if parsed.scheme() != "https" && !(parsed.scheme() == "http" && loopback) {
            return Err("the mail watcher URL must use https".into());
        }
        if token.len() < 32 {
            return Err("the mail watcher token is shorter than 32 characters".into());
        }
        // A redirect would send the sealed upload somewhere else; plain HTTP stays on this host,
        // so no environment proxy may carry it off.
        let mut http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        if loopback {
            http = http.no_proxy();
        }
        Ok(Self {
            http: http
                .build()
                .map_err(|e| format!("mail watcher client: {e}"))?,
            url: url.trim_end_matches('/').to_string(),
            token,
        })
    }

    fn from_env() -> Option<Self> {
        let url = std::env::var("FERRYX_MAIL_WATCH_URL").ok()?;
        let file = std::env::var("FERRYX_MAIL_WATCH_TOKEN_FILE").ok()?;
        let configured = std::fs::read_to_string(file)
            .map_err(|e| format!("mail watcher token file: {e}"))
            .and_then(|token| Self::new(&url, token.trim().to_string()));
        match configured {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                tracing::warn!("mail watch disabled: {error}");
                None
            }
        }
    }
}

pub struct MailWatch {
    account: Arc<AccountState>,
    phones: Option<Arc<dyn Phones>>,
    watcher: Option<Watcher>,
    /// Unix seconds of the last heartbeat; the start time until the first one.
    heard: Mutex<u64>,
}

impl MailWatch {
    pub fn new(
        account: Arc<AccountState>,
        phones: Option<Arc<dyn Phones>>,
        watcher: Option<Watcher>,
        now: u64,
    ) -> Arc<Self> {
        Arc::new(Self {
            account,
            phones,
            watcher,
            heard: Mutex::new(now),
        })
    }

    pub fn from_env(account: Arc<AccountState>, signals: Option<MailSignals>) -> Arc<Self> {
        Self::new(
            account,
            signals.map(|s| Arc::new(s) as Arc<dyn Phones>),
            Watcher::from_env(),
            now_secs(),
        )
    }

    fn dir(&self) -> PathBuf {
        self.account.data_dir.clone()
    }

    /// Tells the phone about a new watch state. A phone that misses it learns the same state and
    /// number at its next check-in.
    async fn announce(&self, mailbox_handle: &str, state: &str, number: i64) -> Delivery {
        let lost = state != "active";
        if !lost && number <= 1 {
            return Delivery::Delivered;
        }
        let Some(phones) = &self.phones else {
            return Delivery::Failed;
        };
        let action = if lost {
            SubscriptionAction::WatcherLost {
                reason: state.to_string(),
                state: number,
            }
        } else {
            SubscriptionAction::Resync {
                reason: "watcher-restored".to_string(),
                state: number,
            }
        };
        let handle = mailbox_handle.to_string();
        let sent = phones
            .mailbox(
                handle.clone(),
                MailSignal::SubscriptionAction {
                    mailbox: handle.clone(),
                    action,
                },
            )
            .await;
        if sent == Delivery::Delivered
            && matches!(state, "login-rejected" | "provider-refused" | "disabled")
        {
            return phones.device_of(handle, MailSignal::AttentionNotice).await;
        }
        sent
    }

    async fn record_state(&self, mailbox_handle: &str, state: &str) -> Result<i64, ApiError> {
        let (dir, handle, state) = (self.dir(), mailbox_handle.to_string(), state.to_string());
        blocking(move || set_watch_state(&dir, &handle, &state, now_secs())).await
    }

    /// Marks every active mailbox unreachable after 15 minutes without a heartbeat.
    pub async fn check_heartbeat(self: &Arc<Self>, now: u64) {
        if self.watcher.is_none() || now.saturating_sub(*self.heard.lock()) < HEARTBEAT_LOSS_SECS {
            return;
        }
        let dir = self.dir();
        let watched = match blocking(move || watched_mailboxes(&dir)).await {
            Ok(watched) => watched,
            Err(error) => {
                tracing::warn!(code = error.code, "mail watch heartbeat check failed");
                return;
            }
        };
        let mut lost = tokio::task::JoinSet::new();
        for mailbox in watched.into_iter().filter(|m| m.watch_state == "active") {
            match self
                .record_state(&mailbox.mailbox_handle, "unreachable")
                .await
            {
                Ok(number) => {
                    let watch = self.clone();
                    lost.spawn(async move {
                        watch
                            .announce(&mailbox.mailbox_handle, "unreachable", number)
                            .await
                    });
                }
                Err(error) => {
                    tracing::warn!(code = error.code, "mail watch state was not recorded")
                }
            }
        }
        while lost.join_next().await.is_some() {}
    }

    /// Never start this on a read-only standby.
    pub fn spawn_heartbeat_monitor(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(HEARTBEAT_CHECK);
            loop {
                tick.tick().await;
                self.check_heartbeat(now_secs()).await;
            }
        })
    }

    fn internal(&self, headers: &HeaderMap) -> Result<(), ApiError> {
        let watcher = self.watcher.as_ref().ok_or_else(|| {
            unavailable("MAIL_WATCH_UNCONFIGURED", "no mail watcher is configured")
        })?;
        let presented = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        // Comparing digests leaks nothing about the token through timing.
        if presented.map(|t| Sha256::digest(t.as_bytes())) != Some(Sha256::digest(&watcher.token)) {
            return Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "MAIL_WATCH_UNAUTHORIZED",
                "unknown internal caller",
            ));
        }
        Ok(())
    }
}

pub fn router(watch: Arc<MailWatch>) -> Router {
    Router::new()
        .route(
            "/api/account/v1/mail-alerts/mailboxes/{handle}/watch",
            put(put_watch).delete(delete_watch),
        )
        .route("/api/account/v1/mail-alerts/watcher/sync", post(sync))
        .route("/api/account/v1/mail-alerts/watcher/signal", post(signal))
        .route(
            "/api/account/v1/mail-alerts/watcher/state",
            post(state_report),
        )
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(watch)
}

fn require_registry(account: &AccountState) -> Result<(), ApiError> {
    if account.mail_alerts.config.lock().is_none() {
        return Err(unavailable(
            "MAIL_ALERT_UNAVAILABLE",
            "mail alert registry is not configured",
        ));
    }
    Ok(())
}

/// The watcher's refusals a phone has to tell apart.
const WATCHER_CODES: [&str; 11] = [
    "MAIL_WATCH_DISABLED",
    "RATE_LIMITED",
    "UNKNOWN_KEY",
    "BAD_ENVELOPE",
    "STALE_VERSION",
    "PORT_NOT_ALLOWED",
    "ADDRESS_NOT_ALLOWED",
    "PROVIDER_UNCONFIRMED",
    "PROVIDER_REFUSED",
    "MAIL_WATCH_FULL",
    "MAIL_WATCH_FAILED",
];

/// The body is the phone's envelope. It is forwarded and then dropped.
async fn put_watch(
    State(watch): State<Arc<MailWatch>>,
    AxumPath(handle): AxumPath<String>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    require_registry(&watch.account)?;
    let now = now_secs();
    let path = format!("{PHONE_PATH}/{handle}/watch");
    let signed = authorize(
        &watch.account,
        &headers,
        peer.clone(),
        "PUT",
        &path,
        &body,
        now,
    )?;
    let watcher = watch
        .watcher
        .as_ref()
        .ok_or_else(|| unavailable("MAIL_WATCH_UNCONFIGURED", "no mail watcher is configured"))?;
    let envelope: Value = Some(&body)
        .filter(|body| body.len() <= MAX_ENVELOPE_BYTES)
        .and_then(|body| serde_json::from_slice(body).ok())
        .ok_or_else(|| {
            ApiError::new(StatusCode::BAD_REQUEST, "BAD_ENVELOPE", "invalid envelope")
        })?;
    let device_id = signed.device_id.clone();
    let client_ip = requester_ip(&headers, peer, watch.account.proxy_headers);
    let (dir, watched) = (watch.dir(), handle.clone());
    blocking(move || begin_watch(&dir, &signed, &watched, now)).await?;

    let not_reached = || unavailable("MAIL_WATCH_UNAVAILABLE", "the mail watcher did not answer");
    let answer = watcher
        .http
        .post(format!("{}/v1/watches", watcher.url))
        .timeout(FORWARD_TIMEOUT)
        .bearer_auth(&watcher.token)
        .json(&json!({
            "deviceId": device_id,
            "mailboxHandle": handle,
            // The watcher only counts registrations and failed logins by it.
            "clientIp": client_network(&client_ip),
            "envelope": envelope,
        }))
        .send()
        .await
        .map_err(|_| not_reached())?;
    let status = answer.status().as_u16();
    if status != 200 {
        let body: Value = answer.json().await.unwrap_or_default();
        let code = WATCHER_CODES
            .iter()
            .find(|code| body["code"].as_str() == Some(**code))
            .copied()
            .ok_or_else(not_reached)?;
        let status = StatusCode::from_u16(status).map_err(|_| not_reached())?;
        return Err(ApiError::new(
            status,
            code,
            "the mail watcher refused the mailbox",
        ));
    }
    let number = match watch.record_state(&handle, "active").await {
        Ok(number) => number,
        // The watch was removed while the upload was on its way, so the watcher may have stored
        // it after it acknowledged that removal.
        Err(error) if error.status == StatusCode::NOT_FOUND => {
            let (dir, gone) = (watch.dir(), handle.clone());
            blocking(move || revoke_forwarded_watch(&dir, &gone, now_secs())).await?;
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    watch.announce(&handle, "active", number).await;
    Ok(Json(
        json!({ "watchState": "active", "watchStateNum": number }),
    ))
}

async fn delete_watch(
    State(watch): State<Arc<MailWatch>>,
    AxumPath(handle): AxumPath<String>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    require_registry(&watch.account)?;
    let now = now_secs();
    let path = format!("{PHONE_PATH}/{handle}/watch");
    let signed = authorize(&watch.account, &headers, peer, "DELETE", &path, &body, now)?;
    let dir = watch.dir();
    let pending = blocking(move || end_watch(&dir, &signed, &handle, now)).await?;
    Ok(if pending {
        StatusCode::ACCEPTED
    } else {
        StatusCode::NO_CONTENT
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncRequest {
    #[serde(default)]
    acked_deletions: Vec<String>,
}

/// The heartbeat. Deletions stay pending until a later call names them.
async fn sync(
    State(watch): State<Arc<MailWatch>>,
    headers: HeaderMap,
    Json(request): Json<SyncRequest>,
) -> Result<Json<Value>, ApiError> {
    watch.internal(&headers)?;
    *watch.heard.lock() = now_secs();
    let dir = watch.dir();
    let (deletions, checkins) = blocking(move || {
        if !request.acked_deletions.is_empty() {
            ack_watcher_deletions(&dir, &request.acked_deletions)?;
        }
        Ok((
            list_pending_watcher_deletions(&dir)?,
            watched_mailboxes(&dir)?,
        ))
    })
    .await?;
    let deletions: Vec<Value> = deletions
        .iter()
        .map(|d| json!({ "deletionId": d.deletion_id, "mailboxHandle": d.mailbox_handle }))
        .collect();
    Ok(Json(
        json!({ "deletions": deletions, "checkins": checkins }),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SignalRequest {
    mailbox_handle: String,
}

fn status_of(delivery: Delivery) -> StatusCode {
    match delivery {
        Delivery::Delivered => StatusCode::OK,
        Delivery::Gone => StatusCode::GONE,
        Delivery::Failed => StatusCode::BAD_GATEWAY,
    }
}

/// Answers `200` only when APNs or FCM accepted the message.
async fn signal(
    State(watch): State<Arc<MailWatch>>,
    headers: HeaderMap,
    Json(request): Json<SignalRequest>,
) -> Result<StatusCode, ApiError> {
    watch.internal(&headers)?;
    let phones = watch
        .phones
        .as_ref()
        .ok_or_else(|| unavailable("MAIL_ALERT_UNAVAILABLE", "no push sender is configured"))?;
    let handle = request.mailbox_handle;
    let sent = phones
        .mailbox(
            handle.clone(),
            MailSignal::WatchedArrived { mailbox: handle },
        )
        .await;
    Ok(status_of(sent))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StateRequest {
    mailbox_handle: String,
    state: String,
}

async fn state_report(
    State(watch): State<Arc<MailWatch>>,
    headers: HeaderMap,
    Json(request): Json<StateRequest>,
) -> Result<StatusCode, ApiError> {
    watch.internal(&headers)?;
    let number = match watch
        .record_state(&request.mailbox_handle, &request.state)
        .await
    {
        Ok(number) => number,
        Err(error) if error.status == StatusCode::NOT_FOUND => return Ok(StatusCode::GONE),
        Err(error) => return Err(error),
    };
    let sent = watch
        .announce(&request.mailbox_handle, &request.state, number)
        .await;
    Ok(status_of(sent))
}

#[cfg(test)]
#[path = "mail_watch_tests.rs"]
mod tests;
