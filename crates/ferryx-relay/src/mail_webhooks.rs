//! Provider webhooks: Gmail through an authenticated Pub/Sub push, Outlook through Microsoft
//! Graph change and lifecycle notifications. A webhook turns into content-free signals; the
//! address, history ID and resource it carries are dropped here and never logged.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use ferryx_account::mail_alerts::crypto::{
    hmac_gmail_address, normalize_gmail_address, sha256_bytes,
};
use ferryx_account::mail_alerts::google::verify_google_id_token;
use ferryx_account::mail_alerts::webhook_storage::{gmail_mailboxes, outlook_mailbox};
use ferryx_account::service::{AccountState, ApiError};
use ferryx_account::store::now_secs;
use ferryx_push::signal::{MailSignal, SubscriptionAction};
use serde::Deserialize;

use crate::mail_push::MailSignals;

/// Changes of one mailbox within this window reach the phone as one signal.
const COALESCE_WINDOW: Duration = Duration::from_secs(10);
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_VALIDATION_TOKEN_BYTES: usize = 2048;

pub type BoxFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The clock the coalescing window runs on.
pub trait CoalesceClock: Send + Sync {
    /// Resolves once `duration` has passed from this call.
    fn wait(&self, duration: Duration) -> BoxFuture;
}

pub struct TokioClock;

impl CoalesceClock for TokioClock {
    fn wait(&self, duration: Duration) -> BoxFuture {
        Box::pin(tokio::time::sleep(duration))
    }
}

/// Where a coalesced signal goes.
pub trait SignalSink: Send + Sync {
    fn signal(&self, mailbox: String, signal: MailSignal) -> BoxFuture;
}

impl SignalSink for MailSignals {
    fn signal(&self, mailbox: String, signal: MailSignal) -> BoxFuture {
        let signals = self.clone();
        Box::pin(async move {
            if let Err(error) = signals.send_to_mailbox(&mailbox, &signal, None).await {
                tracing::warn!("mail signal was not delivered: {error:?}");
            }
        })
    }
}

/// The Pub/Sub push subscription this relay accepts. All three names are deployment settings.
#[derive(Debug, Clone)]
pub struct PubsubConfig {
    pub audience: String,
    pub service_account: String,
    pub subscription: String,
}

impl PubsubConfig {
    /// `None` while any setting is missing: the Gmail webhook then answers unavailable.
    pub fn from_env() -> Option<Self> {
        let read = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        Some(Self {
            audience: read("FERRYX_MAIL_ALERT_PUBSUB_AUDIENCE")?,
            service_account: read("FERRYX_MAIL_ALERT_PUBSUB_SERVICE_ACCOUNT")?,
            subscription: read("FERRYX_MAIL_ALERT_PUBSUB_SUBSCRIPTION")?,
        })
    }
}

pub struct Webhooks {
    account: Arc<AccountState>,
    sink: Option<Arc<dyn SignalSink>>,
    clock: Arc<dyn CoalesceClock>,
    pubsub: Option<PubsubConfig>,
    /// Signals waiting for their window to end, by mailbox and signal.
    pending: Arc<Mutex<HashSet<String>>>,
}

impl Webhooks {
    pub fn new(
        account: Arc<AccountState>,
        sink: Option<Arc<dyn SignalSink>>,
        clock: Arc<dyn CoalesceClock>,
        pubsub: Option<PubsubConfig>,
    ) -> Self {
        Self {
            account,
            sink,
            clock,
            pubsub,
            pending: Arc::default(),
        }
    }

    /// Sends `signal` when the window that the first such change opened ends.
    fn schedule(&self, sink: &Arc<dyn SignalSink>, mailbox: String, signal: MailSignal) {
        let key = format!("{mailbox} {signal:?}");
        let pending = Arc::clone(&self.pending);
        if !pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone())
        {
            return;
        }
        let window = self.clock.wait(COALESCE_WINDOW);
        let sink = Arc::clone(sink);
        ferryx_foundation::task::spawn(async move {
            window.await;
            // Removed first: a change that arrives while sending opens a new window.
            pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&key);
            sink.signal(mailbox, signal).await;
        });
    }

    fn sink(&self) -> Result<&Arc<dyn SignalSink>, Response> {
        // A standby leaves the event with the provider, which retries it.
        match &self.sink {
            Some(sink) if !self.account.is_read_only() => Ok(sink),
            _ => Err(unavailable()),
        }
    }
}

fn unavailable() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, "MAIL_ALERT_UNAVAILABLE").into_response()
}

async fn registry<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, Response> {
    match tokio::task::spawn_blocking(operation).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => {
            tracing::warn!(code = error.code, "mail webhook lookup failed");
            Err(unavailable())
        }
        Err(error) => {
            tracing::warn!("mail webhook lookup task failed: {error}");
            Err(unavailable())
        }
    }
}

/// The webhook routes. Without push credentials (`signals` is `None`) they answer unavailable.
pub fn router(account: Arc<AccountState>, signals: Option<MailSignals>) -> Router {
    routes(Webhooks::new(
        account,
        signals.map(|signals| Arc::new(signals) as Arc<dyn SignalSink>),
        Arc::new(TokioClock),
        PubsubConfig::from_env(),
    ))
}

pub fn routes(webhooks: Webhooks) -> Router {
    Router::new()
        .route("/api/mail/v1/gmail/push", post(gmail_push))
        .route("/api/mail/v1/outlook/{handle}", post(outlook_notification))
        .route(
            "/api/mail/v1/outlook/{handle}/lifecycle",
            post(outlook_notification),
        )
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(Arc::new(webhooks))
}

#[derive(Deserialize)]
struct PubsubPush {
    message: PubsubMessage,
    subscription: String,
}

#[derive(Deserialize)]
struct PubsubMessage {
    data: String,
}

/// The only field of a Gmail notification that is read.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GmailNotification {
    email_address: String,
}

fn gmail_address(data: &str) -> Option<String> {
    let data = data.trim_end_matches('=');
    // Gmail documents base64url; Pub/Sub's JSON form of bytes is standard base64.
    let bytes = URL_SAFE_NO_PAD
        .decode(data)
        .or_else(|_| STANDARD.decode(format!("{data}{}", "=".repeat((4 - data.len() % 4) % 4))))
        .ok()?;
    let notification: GmailNotification = serde_json::from_slice(&bytes).ok()?;
    normalize_gmail_address(&notification.email_address)
}

async fn gmail_push(
    State(webhooks): State<Arc<Webhooks>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, Response> {
    let config = webhooks.account.mail_alerts.config.lock().clone();
    let (Some(pubsub), Some(config)) = (&webhooks.pubsub, config) else {
        return Err(unavailable());
    };
    let unauthorized = || StatusCode::UNAUTHORIZED.into_response();
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(unauthorized)?;
    let caller = verify_google_id_token(
        token,
        &webhooks.account.mail_alerts.google_keys,
        std::slice::from_ref(&pubsub.audience),
        now_secs(),
    )
    .await
    .map_err(|error| {
        if error.status == StatusCode::SERVICE_UNAVAILABLE {
            unavailable()
        } else {
            unauthorized()
        }
    })?;
    if caller.email != pubsub.service_account {
        return Err(unauthorized());
    }
    let push: PubsubPush = serde_json::from_slice(&body)
        .map_err(|_| StatusCode::BAD_REQUEST.into_response())?;
    if push.subscription != pubsub.subscription {
        return Err(StatusCode::FORBIDDEN.into_response());
    }
    let sink = webhooks.sink()?;
    // Unreadable data is acknowledged: redelivering it cannot help.
    let Some(address) = gmail_address(&push.message.data) else {
        return Ok(StatusCode::NO_CONTENT);
    };
    let hmac = hmac_gmail_address(&config.gmail_hmac_key, &address);
    let dir = webhooks.account.data_dir.clone();
    for mailbox in registry(move || gmail_mailboxes(&dir, &hmac)).await? {
        let signal = MailSignal::GmailChanged {
            mailbox: mailbox.clone(),
        };
        webhooks.schedule(sink, mailbox, signal);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ValidationQuery {
    #[serde(default)]
    validation_token: Option<String>,
}

#[derive(Deserialize)]
struct GraphNotifications {
    value: Vec<GraphNotification>,
}

/// Resource fields are not read.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphNotification {
    #[serde(default)]
    client_state: Option<String>,
    #[serde(default)]
    subscription_id: Option<String>,
    #[serde(default)]
    lifecycle_event: Option<String>,
}

fn outlook_signal(mailbox: &str, lifecycle_event: Option<&str>) -> Option<MailSignal> {
    let mailbox = mailbox.to_string();
    let action = match lifecycle_event {
        None => return Some(MailSignal::OutlookArrived { mailbox }),
        Some("reauthorizationRequired") => SubscriptionAction::Reauthorize,
        Some("subscriptionRemoved") => SubscriptionAction::Recreate,
        // The phone's normal sync picks up what was not delivered.
        Some("missed") => SubscriptionAction::Resync {
            reason: "missed".to_string(),
            state: 0,
        },
        Some(_) => return None,
    };
    Some(MailSignal::SubscriptionAction { mailbox, action })
}

/// Graph change and lifecycle notifications, and the validation of both URLs.
async fn outlook_notification(
    State(webhooks): State<Arc<Webhooks>>,
    Path(handle): Path<String>,
    Query(query): Query<ValidationQuery>,
    body: Bytes,
) -> Result<Response, Response> {
    if let Some(token) = query.validation_token {
        if token.len() > MAX_VALIDATION_TOKEN_BYTES {
            return Err(StatusCode::BAD_REQUEST.into_response());
        }
        return Ok((
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            token,
        )
            .into_response());
    }
    let notifications: GraphNotifications = serde_json::from_slice(&body)
        .map_err(|_| StatusCode::BAD_REQUEST.into_response())?;
    let sink = webhooks.sink()?;
    let dir = webhooks.account.data_dir.clone();
    let lookup = handle.clone();
    // An unknown mailbox or a wrong client state is acknowledged and sends nothing.
    let accepted = StatusCode::ACCEPTED.into_response();
    let Some(mailbox) = registry(move || outlook_mailbox(&dir, &lookup)).await? else {
        return Ok(accepted);
    };
    let Some(expected) = mailbox.client_state_hash else {
        return Ok(accepted);
    };
    let mut signals = HashMap::new();
    for notification in notifications.value {
        let authentic = notification.client_state.as_deref().is_some_and(|state| {
            ferryx_foundation::util::constant_time_eq(&sha256_bytes(state.as_bytes()), &expected)
        });
        if !authentic {
            continue;
        }
        let event = notification.lifecycle_event.as_deref();
        // A replaced subscription's removal must not replace its successor again.
        let superseded = event.is_some()
            && notification.subscription_id.is_some()
            && mailbox.subscription_id.is_some()
            && notification.subscription_id != mailbox.subscription_id;
        if superseded {
            continue;
        }
        if let Some(signal) = outlook_signal(&handle, event) {
            signals.insert(format!("{signal:?}"), signal);
        }
    }
    for signal in signals.into_values() {
        webhooks.schedule(sink, handle.clone(), signal);
    }
    Ok(accepted)
}

#[cfg(test)]
#[path = "mail_webhooks_tests.rs"]
mod tests;
