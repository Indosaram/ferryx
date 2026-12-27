use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::auth::{
    device_id_from_public_key, parse_public_key_b64, verify_signed_request, VerifiedSignature,
};
use super::crypto::{hmac_gmail_address, normalize_gmail_address, sha256_bytes};
use super::google::verify_google_id_token;
use super::storage::{
    checkin_device, confirm_device_challenge, create_mailbox, delete_device,
    delete_gone_push_token, delete_mailbox, list_mailboxes, register_device_challenge,
    update_mailbox, ApnsEnvironment, CreateMailboxInput, MailboxRecord, MailboxWatch, PushPlatform,
    UpdateMailboxInput,
};
use super::{MailAlertConfig, MailAlertSendError};
use crate::machine_requests::{requester_ip, Peer};
use crate::service::{run_account_blocking, AccountState, ApiError};
use crate::store::now_secs;

const PROVIDERS: [&str; 4] = ["gmail", "outlook", "imap", "pop3"];
const MAX_PUSH_TOKEN_BYTES: usize = 4096;
const MAX_CLIENT_STATE_BYTES: usize = 256;
const MAX_SUBSCRIPTION_ID_BYTES: usize = 256;
/// APNs caps a collapse ID at 64 bytes; 32 leaves room for at least 128 random bits.
const COLLAPSE_ID_BYTES: std::ops::RangeInclusive<usize> = 32..=64;

fn bad_request(code: &'static str, message: &'static str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, code, message)
}

/// Unlike the shared parser this never echoes serde's message, which can quote body values.
fn parse_body<T: for<'de> Deserialize<'de>>(body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|_| bad_request("BAD_REQUEST", "invalid request body"))
}

fn limit_ip(state: &AccountState, headers: &HeaderMap, peer: Peer) -> Result<(), ApiError> {
    let ip = requester_ip(headers, peer, state.proxy_headers);
    state.mail_alerts.rate_limiter.check_ip("phone", &ip)
}

/// Rate limits and signature check shared by every signed route.
pub fn authorize(
    state: &AccountState,
    headers: &HeaderMap,
    peer: Peer,
    method: &str,
    path: &str,
    body: &[u8],
    now: u64,
) -> Result<VerifiedSignature, ApiError> {
    limit_ip(state, headers, peer)?;
    let verified = verify_signed_request(headers, method, path, body, now)?;
    state
        .mail_alerts
        .rate_limiter
        .check_device(&verified.device_id)?;
    Ok(verified)
}

/// Provider identifiers are opaque; an address must never be stored through them.
fn check_subscription_id(id: Option<&str>) -> Result<(), ApiError> {
    let valid = |id: &str| {
        !id.is_empty()
            && id.len() <= MAX_SUBSCRIPTION_ID_BYTES
            && id.bytes().all(|b| b.is_ascii_graphic() && b != b'@')
    };
    if id.is_some_and(|id| !valid(id)) {
        return Err(bad_request(
            "INVALID_SUBSCRIPTION_ID",
            "providerSubscriptionId is not an opaque identifier",
        ));
    }
    Ok(())
}

/// The collapse ID goes to the push provider in clear, so it must not be able to carry an address.
fn check_collapse_id(id: &str) -> Result<(), ApiError> {
    let opaque = COLLAPSE_ID_BYTES.contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !opaque {
        return Err(bad_request(
            "INVALID_COLLAPSE_ID",
            "collapseId must be 32 to 64 characters of A-Z, a-z, 0-9, '-' or '_'",
        ));
    }
    Ok(())
}

fn hash_client_state(raw: Option<&str>) -> Result<Option<[u8; 32]>, ApiError> {
    if raw.is_some_and(|s| s.len() > MAX_CLIENT_STATE_BYTES) {
        return Err(bad_request(
            "INVALID_CLIENT_STATE",
            "clientState is too long",
        ));
    }
    Ok(raw.map(|s| sha256_bytes(s.as_bytes())))
}

fn unavailable(msg: &'static str) -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "MAIL_ALERT_UNAVAILABLE",
        msg,
    )
}

fn require_config(state: &AccountState) -> Result<MailAlertConfig, ApiError> {
    state
        .mail_alerts
        .config
        .lock()
        .clone()
        .ok_or_else(|| unavailable("mail alert registry is not configured"))
}

fn decode_32_byte_b64(raw: &str, field: &'static str) -> Result<[u8; 32], ApiError> {
    let bytes = BASE64.decode(raw.trim()).map_err(|_| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "INVALID_HASH",
            format!("{field} must be valid base64"),
        )
    })?;
    bytes.try_into().map_err(|_| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "INVALID_HASH",
            format!("{field} must be 32 bytes"),
        )
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterDeviceRequest {
    pub public_key: String,
    pub push_platform: String,
    pub push_token: String,
    #[serde(default)]
    pub apns_env: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterDeviceResponse {
    pub device_id: String,
    pub challenge_pending: bool,
}

pub async fn register_device(
    State(state): State<Arc<AccountState>>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<RegisterDeviceResponse>, ApiError> {
    limit_ip(&state, &headers, peer)?;
    let config = require_config(&state)?;
    let sender = state
        .mail_alerts
        .sender
        .lock()
        .clone()
        .ok_or_else(|| unavailable("mail alert push sender is not configured"))?;

    let req: RegisterDeviceRequest = parse_body(&body)?;
    if req.push_token.trim().is_empty() || req.push_token.len() > MAX_PUSH_TOKEN_BYTES {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "INVALID_PUSH_TOKEN",
            "pushToken must be 1..=4096 bytes",
        ));
    }

    let public_key = parse_public_key_b64(&req.public_key)?;
    let device_id = device_id_from_public_key(&public_key);
    // Its own bucket: knowing a public key must not exhaust that device's signed budget.
    state
        .mail_alerts
        .rate_limiter
        .check_device(&format!("register:{device_id}"))?;

    let platform = PushPlatform::parse(&req.push_platform)?;
    let apns_env = req
        .apns_env
        .as_deref()
        .map(ApnsEnvironment::parse)
        .transpose()?;

    let nonce = Uuid::new_v4().simple().to_string();
    let now = now_secs();
    let dir = state.data_dir.clone();
    let token_key = config.token_encryption_key;
    let push_token = req.push_token.clone();
    let device_id_db = device_id.clone();
    let nonce_db = nonce.clone();

    run_account_blocking(move || {
        register_device_challenge(
            &dir,
            &token_key,
            &device_id_db,
            &public_key,
            platform,
            &push_token,
            apns_env,
            &nonce_db,
            now,
        )
    })
    .await?;

    match sender
        .send_challenge(platform, apns_env, &req.push_token, &nonce)
        .await
    {
        Ok(()) => Ok(Json(RegisterDeviceResponse {
            device_id,
            challenge_pending: true,
        })),
        Err(MailAlertSendError::Unavailable(_)) => {
            Err(unavailable("mail alert push delivery is unavailable"))
        }
        Err(MailAlertSendError::PushTokenGone) => {
            let dir = state.data_dir.clone();
            let token = req.push_token.clone();
            run_account_blocking(move || {
                delete_gone_push_token(&dir, &token_key, platform, &token, now)
            })
            .await?;
            Err(ApiError::new(
                StatusCode::GONE,
                "PUSH_TOKEN_GONE",
                "push provider reported token is gone",
            ))
        }
        Err(MailAlertSendError::Failed(_)) => Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "PUSH_DELIVERY_FAILED",
            "failed to deliver registration challenge",
        )),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmDeviceRequest {
    pub nonce: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmDeviceResponse {
    pub device_id: String,
    pub confirmed: bool,
}

const BASE_PATH: &str = "/api/account/v1/mail-alerts";

pub async fn confirm_device(
    State(state): State<Arc<AccountState>>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<ConfirmDeviceResponse>, ApiError> {
    require_config(&state)?;
    let now = now_secs();
    let path = format!("{BASE_PATH}/confirm");
    let verified = authorize(&state, &headers, peer, "POST", &path, &body, now)?;
    let req: ConfirmDeviceRequest = parse_body(&body)?;
    let dir = state.data_dir.clone();
    let device_id = verified.device_id.clone();
    run_account_blocking(move || confirm_device_challenge(&dir, &device_id, &req.nonce, now))
        .await?;
    Ok(Json(ConfirmDeviceResponse {
        device_id: verified.device_id,
        confirmed: true,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMailboxRequest {
    pub provider: String,
    pub collapse_id: String,
    #[serde(default)]
    pub google_id_token: Option<String>,
    #[serde(default)]
    pub client_state: Option<String>,
    #[serde(default)]
    pub watcher_capability_hash: Option<String>,
    #[serde(default)]
    pub provider_subscription_id: Option<String>,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub pulse_flag: Option<bool>,
}

pub async fn create_mailbox_handler(
    State(state): State<Arc<AccountState>>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<MailboxRecord>), ApiError> {
    let config = require_config(&state)?;
    let now = now_secs();
    let path = format!("{BASE_PATH}/mailboxes");
    let verified = authorize(&state, &headers, peer, "POST", &path, &body, now)?;

    let req: CreateMailboxRequest = parse_body(&body)?;
    let provider = req.provider.trim().to_ascii_lowercase();
    if !PROVIDERS.contains(&provider.as_str()) {
        return Err(bad_request("INVALID_PROVIDER", "unknown mailbox provider"));
    }
    check_subscription_id(req.provider_subscription_id.as_deref())?;
    check_collapse_id(&req.collapse_id)?;

    let gmail_address_hmac = if provider == "gmail" {
        let id_token = req.google_id_token.as_deref().ok_or_else(|| {
            bad_request(
                "MISSING_GOOGLE_TOKEN",
                "googleIdToken is required for Gmail mailboxes",
            )
        })?;
        let google = verify_google_id_token(
            id_token,
            &state.mail_alerts.google_keys,
            &config.google_allowed_audiences,
            now,
        )
        .await?;
        let normalized = normalize_gmail_address(&google.email)
            .ok_or_else(|| bad_request("INVALID_EMAIL", "Google ID token email is invalid"))?;
        Some(hmac_gmail_address(&config.gmail_hmac_key, &normalized))
    } else {
        None
    };

    let input = CreateMailboxInput {
        provider,
        collapse_id: req.collapse_id,
        gmail_address_hmac,
        client_state_hash: hash_client_state(req.client_state.as_deref())?,
        watcher_capability_hash: req
            .watcher_capability_hash
            .as_deref()
            .map(|s| decode_32_byte_b64(s, "watcherCapabilityHash"))
            .transpose()?,
        provider_subscription_id: req.provider_subscription_id,
        expires_at: req.expires_at,
        pulse_flag: req.pulse_flag.unwrap_or(false),
    };

    let dir = state.data_dir.clone();
    let rec = run_account_blocking(move || create_mailbox(&dir, &verified, input, now)).await?;
    Ok((StatusCode::CREATED, Json(rec)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMailboxRequest {
    #[serde(default)]
    pub client_state: Option<String>,
    #[serde(default)]
    pub watcher_capability_hash: Option<String>,
    #[serde(default)]
    pub provider_subscription_id: Option<String>,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub pulse_flag: Option<bool>,
}

pub async fn update_mailbox_handler(
    State(state): State<Arc<AccountState>>,
    AxumPath(handle): AxumPath<String>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<MailboxRecord>, ApiError> {
    require_config(&state)?;
    let now = now_secs();
    let path = format!("{BASE_PATH}/mailboxes/{handle}");
    let verified = authorize(&state, &headers, peer, "PATCH", &path, &body, now)?;

    let req: UpdateMailboxRequest = parse_body(&body)?;
    check_subscription_id(req.provider_subscription_id.as_deref())?;
    let input = UpdateMailboxInput {
        client_state_hash: hash_client_state(req.client_state.as_deref())?,
        watcher_capability_hash: req
            .watcher_capability_hash
            .as_deref()
            .map(|s| decode_32_byte_b64(s, "watcherCapabilityHash"))
            .transpose()?,
        provider_subscription_id: req.provider_subscription_id,
        expires_at: req.expires_at,
        pulse_flag: req.pulse_flag,
    };

    let dir = state.data_dir.clone();
    let rec =
        run_account_blocking(move || update_mailbox(&dir, &verified, &handle, input, now)).await?;
    Ok(Json(rec))
}

pub async fn delete_mailbox_handler(
    State(state): State<Arc<AccountState>>,
    AxumPath(handle): AxumPath<String>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    require_config(&state)?;
    let now = now_secs();
    let path = format!("{BASE_PATH}/mailboxes/{handle}");
    let verified = authorize(&state, &headers, peer, "DELETE", &path, &body, now)?;
    let dir = state.data_dir.clone();
    let watcher_pending =
        run_account_blocking(move || delete_mailbox(&dir, &verified, &handle, now)).await?;
    Ok(if watcher_pending {
        StatusCode::ACCEPTED
    } else {
        StatusCode::NO_CONTENT
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListMailboxesResponse {
    pub mailboxes: Vec<MailboxRecord>,
}

pub async fn list_mailboxes_handler(
    State(state): State<Arc<AccountState>>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<ListMailboxesResponse>, ApiError> {
    require_config(&state)?;
    let now = now_secs();
    let path = format!("{BASE_PATH}/mailboxes");
    let verified = authorize(&state, &headers, peer, "GET", &path, &body, now)?;
    let dir = state.data_dir.clone();
    let mailboxes = run_account_blocking(move || list_mailboxes(&dir, &verified, now)).await?;
    Ok(Json(ListMailboxesResponse { mailboxes }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckinResponse {
    pub mailboxes: Vec<MailboxWatch>,
    /// This relay sends no signal now: it is switched off or has no push sender.
    pub alerts_off: bool,
}

pub async fn checkin_handler(
    State(state): State<Arc<AccountState>>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<CheckinResponse>, ApiError> {
    require_config(&state)?;
    let now = now_secs();
    let path = format!("{BASE_PATH}/checkin");
    let verified = authorize(&state, &headers, peer, "POST", &path, &body, now)?;
    let dir = state.data_dir.clone();
    let mailboxes = run_account_blocking(move || checkin_device(&dir, &verified, now)).await?;
    // Taken out of the lock before the await.
    let sender = state.mail_alerts.sender.lock().clone();
    let alerts_off = match sender {
        Some(sender) => sender.switched_off().await,
        None => true,
    };
    Ok(Json(CheckinResponse {
        mailboxes,
        alerts_off,
    }))
}

pub async fn delete_device_handler(
    State(state): State<Arc<AccountState>>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    require_config(&state)?;
    let now = now_secs();
    let path = format!("{BASE_PATH}/device");
    let verified = authorize(&state, &headers, peer, "DELETE", &path, &body, now)?;
    let dir = state.data_dir.clone();
    run_account_blocking(move || delete_device(&dir, &verified, now)).await?;
    Ok(StatusCode::NO_CONTENT)
}
