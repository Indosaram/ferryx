//! A user's own computer as a mailbox watcher. The phone selects and revokes it with signed
//! requests; the computer presents its delivery capability to check in and to send
//! `push_seal` envelopes. Anything that is not a sealed envelope is refused, and the computer
//! needs no APNs or FCM credential.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::routing::{post, put};
use axum::{Json, Router};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use ferryx_account::machine_requests::{requester_ip, Peer};
use ferryx_account::mail_alerts::host_watch::{
    host_seen, register_host_watcher, remove_host_watcher, verify_host_capability,
};
use ferryx_account::mail_alerts::routes::authorize;
use ferryx_account::service::{AccountState, ApiError};
use ferryx_account::store::now_secs;
use ferryx_push::signal::{MailSignal, SealedMailEnvelope, SubscriptionAction};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::mail_watch::{blocking, Delivery, Phones};

const PHONE_PATH: &str = "/api/account/v1/mail-alerts/mailboxes";
const MAX_BODY_BYTES: usize = 8 * 1024;
/// The largest ciphertext a `push_seal` envelope can carry: 2048 bytes and the tag.
const MAX_CIPHERTEXT_BYTES: usize = 2048 + 16;

#[derive(Clone)]
pub struct MailHosts {
    pub account: Arc<AccountState>,
    pub phones: Option<Arc<dyn Phones>>,
}

/// Tells the phone about a lost or restored computer. A phone that misses it learns the same
/// state and number at its next check-in.
pub(crate) async fn announce_host(
    phones: &Arc<dyn Phones>,
    mailbox_handle: String,
    lost: bool,
    number: i64,
) -> Delivery {
    let action = if lost {
        SubscriptionAction::WatcherLost {
            reason: "unreachable".to_string(),
            state: number,
        }
    } else {
        SubscriptionAction::Resync {
            reason: "watcher-restored".to_string(),
            state: number,
        }
    };
    let signal = MailSignal::SubscriptionAction {
        mailbox: mailbox_handle.clone(),
        action,
    };
    phones.mailbox(mailbox_handle, signal).await
}

pub fn router(hosts: MailHosts) -> Router {
    Router::new()
        .route(
            "/api/account/v1/mail-alerts/mailboxes/{handle}/host-watcher",
            put(select).delete(revoke),
        )
        .route("/api/mail/v1/host-watch/{handle}/checkin", post(checkin))
        .route("/api/mail/v1/host-watch/{handle}/signal", post(signal))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(hosts)
}

fn require_registry(account: &AccountState) -> Result<(), ApiError> {
    if account.mail_alerts.config.lock().is_none() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "MAIL_ALERT_UNAVAILABLE",
            "mail alert registry is not configured",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SelectRequest {
    capability_hash: String,
}

async fn select(
    State(hosts): State<MailHosts>,
    AxumPath(handle): AxumPath<String>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    require_registry(&hosts.account)?;
    let now = now_secs();
    let path = format!("{PHONE_PATH}/{handle}/host-watcher");
    let signed = authorize(&hosts.account, &headers, peer, "PUT", &path, &body, now)?;
    let hash: [u8; 32] = serde_json::from_slice::<SelectRequest>(&body)
        .ok()
        .and_then(|request| STANDARD.decode(request.capability_hash).ok())
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "INVALID_HASH",
                "capabilityHash must be 32 bytes in base64",
            )
        })?;
    let dir = hosts.account.data_dir.clone();
    let number =
        blocking(move || register_host_watcher(&dir, &signed, &handle, &hash, now))
            .await?;
    Ok(Json(json!({ "watchState": "active", "watchStateNum": number })))
}

async fn revoke(
    State(hosts): State<MailHosts>,
    AxumPath(handle): AxumPath<String>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    require_registry(&hosts.account)?;
    let now = now_secs();
    let path = format!("{PHONE_PATH}/{handle}/host-watcher");
    let signed = authorize(&hosts.account, &headers, peer, "DELETE", &path, &body, now)?;
    let dir = hosts.account.data_dir.clone();
    blocking(move || remove_host_watcher(&dir, &signed, &handle, now)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Authenticates the capability, records the check-in and announces a restored computer.
async fn seen(
    hosts: &MailHosts,
    peer: Peer,
    headers: &HeaderMap,
    handle: &str,
) -> Result<(), ApiError> {
    require_registry(&hosts.account)?;
    // A bucket of its own, so a computer's alerts never spend the phone's signed requests.
    let ip = requester_ip(headers, peer, hosts.account.proxy_headers);
    let limiter = &hosts.account.mail_alerts.rate_limiter;
    limiter.check_ip(&format!("host:{ip}"))?;
    let capability = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or("");
    let hash: [u8; 32] = Sha256::digest(capability.as_bytes()).into();
    let (dir, watched) = (hosts.account.data_dir.clone(), handle.to_string());
    blocking(move || verify_host_capability(&dir, &watched, &hash)).await?;
    // Only the holder of the capability spends the mailbox's limit: a stranger who knows the
    // handle cannot block it.
    limiter.check_device(&format!("host:{handle}"))?;
    let (dir, watched) = (hosts.account.data_dir.clone(), handle.to_string());
    let restored =
        blocking(move || host_seen(&dir, &watched, &hash, now_secs())).await?;
    if let (Some(number), Some(phones)) = (restored, &hosts.phones) {
        announce_host(phones, handle.to_string(), false, number).await;
    }
    Ok(())
}

async fn checkin(
    State(hosts): State<MailHosts>,
    AxumPath(handle): AxumPath<String>,
    peer: Peer,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    seen(&hosts, peer, &headers, &handle).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Nothing outside the ciphertext may be able to carry mail content or an address.
fn sealed_envelope(body: &[u8]) -> Option<SealedMailEnvelope> {
    let envelope: SealedMailEnvelope = serde_json::from_slice(body).ok()?;
    let opaque = |value: &str, max: usize| {
        !value.is_empty()
            && value.len() <= max
            && value.bytes().all(|b| b.is_ascii_graphic() && b != b'@')
    };
    let nonce = URL_SAFE_NO_PAD.decode(&envelope.nonce).ok()?;
    let ciphertext = URL_SAFE_NO_PAD.decode(&envelope.ct).ok()?;
    (envelope.v == 1
        && envelope.kind == "new-mail"
        && opaque(&envelope.grant, 128)
        && opaque(&envelope.id, 64)
        && opaque(&envelope.structural_key, 160)
        && nonce.len() == 12
        && (17..=MAX_CIPHERTEXT_BYTES).contains(&ciphertext.len()))
    .then_some(envelope)
}

/// Answers `200` only when APNs or FCM accepted the message.
async fn signal(
    State(hosts): State<MailHosts>,
    AxumPath(handle): AxumPath<String>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    seen(&hosts, peer, &headers, &handle).await?;
    let envelope = sealed_envelope(&body).ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "UNSEALED_REJECTED",
            "only a sealed envelope can be delivered",
        )
    })?;
    let phones = hosts.phones.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "MAIL_ALERT_UNAVAILABLE",
            "no push sender is configured",
        )
    })?;
    Ok(
        match phones
            .device_of(handle, MailSignal::SealedEnvelope { envelope })
            .await
        {
            Delivery::Delivered => StatusCode::OK,
            Delivery::Gone => StatusCode::GONE,
            Delivery::Failed => StatusCode::BAD_GATEWAY,
        },
    )
}

#[cfg(test)]
#[path = "mail_hosts_tests.rs"]
mod tests;
