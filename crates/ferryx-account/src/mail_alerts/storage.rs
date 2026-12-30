use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::auth::{VerifiedSignature, MAX_TIMESTAMP_SKEW_SECS};
use super::crypto::{decrypt_push_token, encrypt_push_token, hmac_push_token, sha256_bytes};
use super::host_watch::{has_host_watcher, host_watcher_active};
use crate::service::ApiError;
use crate::store::store_sqlite::codec::table_exists;
use crate::store::store_sqlite::{lease_read, lease_transaction};
use axum::http::StatusCode;
use std::path::Path;

pub const MAX_MAILBOXES_PER_DEVICE: usize = 20;
pub const DEVICE_INACTIVITY_EXPIRY_SECS: u64 = 60 * 24 * 60 * 60;
pub const CHALLENGE_TTL_SECS: u64 = 600;
/// Server-side watch states of a mailbox.
pub const WATCH_STATES: [&str; 6] = [
    "active",
    "login-rejected",
    "provider-refused",
    "disabled",
    "unreachable",
    "missing",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PushPlatform {
    Apns,
    Fcm,
}

impl PushPlatform {
    pub fn as_str(self) -> &'static str {
        match self {
            PushPlatform::Apns => "apns",
            PushPlatform::Fcm => "fcm",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ApiError> {
        match raw {
            "apns" => Ok(PushPlatform::Apns),
            "fcm" => Ok(PushPlatform::Fcm),
            _ => Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "INVALID_PUSH_PLATFORM",
                "pushPlatform must be 'apns' or 'fcm'",
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApnsEnvironment {
    Sandbox,
    Production,
}

impl ApnsEnvironment {
    pub fn as_str(self) -> &'static str {
        match self {
            ApnsEnvironment::Sandbox => "sandbox",
            ApnsEnvironment::Production => "production",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ApiError> {
        match raw {
            "sandbox" => Ok(ApnsEnvironment::Sandbox),
            "production" => Ok(ApnsEnvironment::Production),
            _ => Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "INVALID_APNS_ENV",
                "apnsEnv must be 'sandbox' or 'production'",
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailboxRecord {
    pub mailbox_handle: String,
    pub device_id: String,
    pub provider: String,
    /// What the server-side watcher last reported; `None` until it reports.
    pub server_watch_state: Option<String>,
    /// Grows with every report, so a phone ignores a lower number.
    pub server_watch_state_num: i64,
    pub collapse_id: Option<String>,
    pub provider_subscription_id: Option<String>,
    pub expires_at: Option<u64>,
    pub pulse_flag: bool,
    pub created_at: u64,
    pub updated_at: u64,
    /// In a listing: whether another device also watches this Gmail account, so a phone that
    /// stops alerts must leave the account's Gmail watch running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_with_other_devices: Option<bool>,
}

/// One mailbox of a check-in answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailboxWatch {
    pub mailbox_handle: String,
    pub watch_state: Option<String>,
    pub watch_state_num: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingWatcherDeletion {
    pub deletion_id: String,
    pub mailbox_handle: String,
    pub watcher_capability_hash_hex: String,
    pub created_at: u64,
}

pub(super) fn tables_ready(conn: &Connection) -> Result<bool, ApiError> {
    Ok(table_exists(conn, "mail_alert_devices")?)
}

pub(super) fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "MAIL_ALERT_UNAVAILABLE",
        "mail alert registry tables are not available on this store",
    )
}

pub(super) fn sql_err(ctx: &'static str) -> impl Fn(rusqlite::Error) -> ApiError {
    move |err| ApiError::internal(format!("{ctx}: {err}"))
}

/// Records a pending registration. The device's confirmed identity and token stay untouched
/// until [`confirm_device_challenge`] proves the new token was reached.
pub fn register_device_challenge(
    dir: &Path,
    token_key: &[u8; 32],
    device_id: &str,
    public_key: &[u8; 32],
    platform: PushPlatform,
    push_token: &str,
    apns_env: Option<ApnsEnvironment>,
    nonce: &str,
    now: u64,
) -> Result<(), ApiError> {
    if platform == PushPlatform::Apns && apns_env.is_none() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "MISSING_APNS_ENV",
            "apnsEnv is required when pushPlatform is 'apns'",
        ));
    }
    let encrypted_token = encrypt_push_token(token_key, push_token.as_bytes());
    let token_hmac = hmac_push_token(token_key, platform.as_str(), push_token);
    let expires_at = now.saturating_add(CHALLENGE_TTL_SECS);

    lease_transaction(dir, |tx| {
        if !tables_ready(tx)? {
            return Err(unavailable());
        }
        tx.execute(
            "DELETE FROM mail_alert_challenges WHERE expires_at < ?1",
            params![now as i64],
        )
        .map_err(sql_err("failed to prune expired challenges"))?;
        tx.execute(
            r#"
            INSERT OR REPLACE INTO mail_alert_challenges (
                device_id, public_key, push_platform, push_token_enc, push_token_hmac,
                apns_env, nonce_hash, expires_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            "#,
            params![
                device_id,
                public_key.as_slice(),
                platform.as_str(),
                encrypted_token,
                token_hmac.as_slice(),
                apns_env.map(ApnsEnvironment::as_str),
                sha256_bytes(nonce.as_bytes()).as_slice(),
                expires_at as i64,
            ],
        )
        .map_err(sql_err("failed to record registration challenge"))?;
        Ok(())
    })
}

/// Turns the pending registration of this key into the confirmed device. An older identity
/// holding the same push token (a reinstall) is removed here and nowhere earlier.
pub fn confirm_device_challenge(
    dir: &Path,
    device_id: &str,
    challenge_nonce: &str,
    now: u64,
) -> Result<(), ApiError> {
    lease_transaction(dir, |tx| {
        if !tables_ready(tx)? {
            return Err(unavailable());
        }
        let row: Option<(Vec<u8>, i64, Vec<u8>)> = tx
            .query_row(
                "SELECT nonce_hash, expires_at, push_token_hmac FROM mail_alert_challenges WHERE device_id = ?1",
                params![device_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(sql_err("failed to query device challenge"))?;

        let (nonce_hash, expires_at, token_hmac) = row.ok_or_else(|| {
            ApiError::new(
                StatusCode::CONFLICT,
                "CHALLENGE_NOT_PENDING",
                "no pending challenge for this device",
            )
        })?;
        if expires_at < now as i64 {
            return Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "CHALLENGE_EXPIRED",
                "registration challenge expired",
            ));
        }
        if !ferryx_foundation::util::constant_time_eq(
            &nonce_hash,
            &sha256_bytes(challenge_nonce.as_bytes()),
        ) {
            return Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "INVALID_CHALLENGE",
                "challenge nonce mismatch",
            ));
        }

        for replaced in devices_with_token(tx, &token_hmac)? {
            if replaced != device_id {
                remove_device(tx, &replaced, now)?;
            }
        }
        tx.execute(
            r#"
            INSERT INTO mail_alert_devices (
                device_id, public_key, push_platform, push_token_enc, push_token_hmac,
                apns_env, last_checkin_at, created_at, updated_at
            )
            SELECT device_id, public_key, push_platform, push_token_enc, push_token_hmac,
                   apns_env, ?2, ?2, ?2
            FROM mail_alert_challenges WHERE device_id = ?1
            ON CONFLICT(device_id) DO UPDATE SET
                push_platform = excluded.push_platform,
                push_token_enc = excluded.push_token_enc,
                push_token_hmac = excluded.push_token_hmac,
                apns_env = excluded.apns_env,
                last_checkin_at = excluded.last_checkin_at,
                updated_at = excluded.updated_at
            "#,
            params![device_id, now as i64],
        )
        .map_err(sql_err("failed to confirm device"))?;
        tx.execute(
            "DELETE FROM mail_alert_challenges WHERE device_id = ?1",
            params![device_id],
        )
        .map_err(sql_err("failed to consume challenge"))?;
        Ok(())
    })
}

/// The push provider reports the challenged token as gone: forget the pending registration and
/// every device that still points at that token.
pub fn delete_gone_push_token(
    dir: &Path,
    token_key: &[u8; 32],
    platform: PushPlatform,
    push_token: &str,
    now: u64,
) -> Result<(), ApiError> {
    let token_hmac = hmac_push_token(token_key, platform.as_str(), push_token);
    lease_transaction(dir, |tx| {
        if !tables_ready(tx)? {
            return Err(unavailable());
        }
        tx.execute(
            "DELETE FROM mail_alert_challenges WHERE push_token_hmac = ?1",
            params![token_hmac.as_slice()],
        )
        .map_err(sql_err("failed to delete challenge for gone token"))?;
        for device_id in devices_with_token(tx, &token_hmac)? {
            remove_device(tx, &device_id, now)?;
        }
        Ok(())
    })
}

fn devices_with_token(
    tx: &rusqlite::Transaction<'_>,
    token_hmac: &[u8],
) -> Result<Vec<String>, ApiError> {
    let mut stmt = tx
        .prepare("SELECT device_id FROM mail_alert_devices WHERE push_token_hmac = ?1")
        .map_err(sql_err("failed to prepare token lookup"))?;
    let ids = stmt
        .query_map(params![token_hmac], |r| r.get(0))
        .and_then(|rows| rows.collect())
        .map_err(sql_err("failed to look up push token"))?;
    Ok(ids)
}

/// Every device removal goes through here so watcher deletions outlive the device record.
fn remove_device(
    tx: &rusqlite::Transaction<'_>,
    device_id: &str,
    now: u64,
) -> Result<bool, ApiError> {
    tx.execute(
        r#"
        INSERT INTO mail_alert_pending_watcher_deletions (
            deletion_id, mailbox_handle, watcher_capability_hash, created_at
        )
        SELECT lower(hex(randomblob(16))), mailbox_handle, watcher_capability_hash, ?2
        FROM mail_alert_mailboxes
        WHERE device_id = ?1 AND watcher_capability_hash IS NOT NULL
        "#,
        params![device_id, now as i64],
    )
    .map_err(sql_err("failed to preserve pending watcher deletions"))?;
    let deleted = tx
        .execute(
            "DELETE FROM mail_alert_devices WHERE device_id = ?1",
            params![device_id],
        )
        .map_err(sql_err("failed to delete device"))?;
    Ok(deleted > 0)
}

/// Accepts a signed request from a confirmed device exactly once.
pub(super) fn record_nonce_and_check_confirmed(
    tx: &rusqlite::Transaction<'_>,
    signed: &VerifiedSignature,
    now: u64,
) -> Result<(), ApiError> {
    if !tables_ready(tx)? {
        return Err(unavailable());
    }
    let (confirmed, pending): (bool, bool) = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM mail_alert_devices WHERE device_id = ?1),
                    EXISTS(SELECT 1 FROM mail_alert_challenges WHERE device_id = ?1)",
            params![signed.device_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(sql_err("failed to check device confirmation"))?;
    if !confirmed {
        return Err(if pending {
            ApiError::new(
                StatusCode::FORBIDDEN,
                "DEVICE_UNCONFIRMED",
                "device has not confirmed its registration challenge",
            )
        } else {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "DEVICE_NOT_FOUND",
                "device is not registered",
            )
        });
    }

    tx.execute(
        "DELETE FROM mail_alert_nonces WHERE expires_at < ?1",
        params![now as i64],
    )
    .map_err(sql_err("failed to prune expired nonces"))?;
    // Kept for as long as the signed timestamp itself stays acceptable.
    let inserted = tx
        .execute(
            "INSERT OR IGNORE INTO mail_alert_nonces (device_id, nonce, expires_at) VALUES (?1, ?2, ?3)",
            params![
                signed.device_id,
                signed.nonce,
                signed.timestamp.saturating_add(MAX_TIMESTAMP_SKEW_SECS) as i64
            ],
        )
        .map_err(sql_err("failed to record request nonce"))?;
    if inserted == 0 {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "NONCE_REPLAYED",
            "request nonce has already been used",
        ));
    }
    Ok(())
}

pub struct CreateMailboxInput {
    pub provider: String,
    /// Chosen by the phone, which matches delivered notifications against it.
    pub collapse_id: String,
    pub gmail_address_hmac: Option<[u8; 32]>,
    pub client_state_hash: Option<[u8; 32]>,
    pub watcher_capability_hash: Option<[u8; 32]>,
    pub provider_subscription_id: Option<String>,
    pub expires_at: Option<u64>,
    pub pulse_flag: bool,
}

pub fn create_mailbox(
    dir: &Path,
    signed: &VerifiedSignature,
    input: CreateMailboxInput,
    now: u64,
) -> Result<MailboxRecord, ApiError> {
    lease_transaction(dir, |tx| {
        record_nonce_and_check_confirmed(tx, signed, now)?;

        let count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM mail_alert_mailboxes WHERE device_id = ?1",
                params![signed.device_id],
                |r| r.get(0),
            )
            .map_err(sql_err("failed to count device mailboxes"))?;
        if count as usize >= MAX_MAILBOXES_PER_DEVICE {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "MAILBOX_LIMIT_EXCEEDED",
                "maximum of 20 mailboxes per device reached",
            ));
        }

        let handle = Uuid::new_v4().simple().to_string();
        tx.execute(
            r#"
            INSERT INTO mail_alert_mailboxes (
                mailbox_handle, device_id, provider, gmail_address_hmac,
                client_state_hash, watcher_capability_hash,
                collapse_id, provider_subscription_id, expires_at, pulse_flag,
                created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)
            "#,
            params![
                handle,
                signed.device_id,
                input.provider,
                input.gmail_address_hmac.as_ref().map(|b| b.as_slice()),
                input.client_state_hash.as_ref().map(|b| b.as_slice()),
                input.watcher_capability_hash.as_ref().map(|b| b.as_slice()),
                input.collapse_id,
                input.provider_subscription_id,
                input.expires_at.map(|v| v as i64),
                input.pulse_flag,
                now as i64,
            ],
        )
        .map_err(sql_err("failed to insert mailbox"))?;

        Ok(MailboxRecord {
            mailbox_handle: handle,
            device_id: signed.device_id.clone(),
            provider: input.provider,
            server_watch_state: None,
            server_watch_state_num: 0,
            collapse_id: Some(input.collapse_id),
            provider_subscription_id: input.provider_subscription_id,
            expires_at: input.expires_at,
            pulse_flag: input.pulse_flag,
            created_at: now,
            updated_at: now,
            shared_with_other_devices: None,
        })
    })
}

pub struct UpdateMailboxInput {
    pub client_state_hash: Option<[u8; 32]>,
    pub watcher_capability_hash: Option<[u8; 32]>,
    pub provider_subscription_id: Option<String>,
    pub expires_at: Option<u64>,
    pub pulse_flag: Option<bool>,
}

pub fn update_mailbox(
    dir: &Path,
    signed: &VerifiedSignature,
    mailbox_handle: &str,
    input: UpdateMailboxInput,
    now: u64,
) -> Result<MailboxRecord, ApiError> {
    lease_transaction(dir, |tx| {
        record_nonce_and_check_confirmed(tx, signed, now)?;
        // Only one side watches a mailbox.
        if input.watcher_capability_hash.is_some() && has_host_watcher(tx, mailbox_handle)? {
            return Err(host_watcher_active());
        }
        let changed = tx
            .execute(
                r#"
                UPDATE mail_alert_mailboxes
                SET client_state_hash = COALESCE(?3, client_state_hash),
                    watcher_capability_hash = COALESCE(?4, watcher_capability_hash),
                    provider_subscription_id = COALESCE(?5, provider_subscription_id),
                    expires_at = COALESCE(?6, expires_at),
                    pulse_flag = COALESCE(?7, pulse_flag),
                    updated_at = ?8
                WHERE mailbox_handle = ?1 AND device_id = ?2
                "#,
                params![
                    mailbox_handle,
                    signed.device_id,
                    input.client_state_hash.as_ref().map(|b| b.as_slice()),
                    input.watcher_capability_hash.as_ref().map(|b| b.as_slice()),
                    input.provider_subscription_id,
                    input.expires_at.map(|v| v as i64),
                    input.pulse_flag,
                    now as i64,
                ],
            )
            .map_err(sql_err("failed to update mailbox"))?;
        if changed == 0 {
            return Err(mailbox_not_found());
        }
        tx.query_row(
            "SELECT mailbox_handle, device_id, provider, server_watch_state,
                       server_watch_state_num, collapse_id, provider_subscription_id,
                       expires_at, pulse_flag, created_at, updated_at
             FROM mail_alert_mailboxes WHERE mailbox_handle = ?1",
            params![mailbox_handle],
            mailbox_from_row,
        )
        .map_err(sql_err("failed to load mailbox"))
    })
}

/// Records what the server-side watcher observes. The number grows with every change, so a phone
/// can ignore an older state.
pub fn set_watch_state(
    dir: &Path,
    mailbox_handle: &str,
    state: &str,
    now: u64,
) -> Result<i64, ApiError> {
    if !WATCH_STATES.contains(&state) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "INVALID_WATCH_STATE",
            "unknown server watch state",
        ));
    }
    lease_transaction(dir, |tx| {
        if !tables_ready(tx)? {
            return Err(unavailable());
        }
        tx.query_row(
            "UPDATE mail_alert_mailboxes
             SET server_watch_state = ?2,
                 server_watch_state_num = server_watch_state_num + (server_watch_state IS NOT ?2),
                 updated_at = ?3
             WHERE mailbox_handle = ?1 AND watcher_capability_hash IS NOT NULL
             RETURNING server_watch_state_num",
            params![mailbox_handle, state, now as i64],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_err("failed to record watch state"))?
        .ok_or_else(mailbox_not_found)
    })
}

pub(super) fn mailbox_not_found() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "MAILBOX_NOT_FOUND",
        "mailbox not found",
    )
}

fn mailbox_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<MailboxRecord> {
    Ok(MailboxRecord {
        mailbox_handle: r.get(0)?,
        device_id: r.get(1)?,
        provider: r.get(2)?,
        server_watch_state: r.get(3)?,
        server_watch_state_num: r.get(4)?,
        collapse_id: r.get(5)?,
        provider_subscription_id: r.get(6)?,
        expires_at: r.get::<_, Option<i64>>(7)?.map(|v| v as u64),
        pulse_flag: r.get(8)?,
        created_at: r.get::<_, i64>(9)? as u64,
        updated_at: r.get::<_, i64>(10)? as u64,
        // Only the listing selects it.
        shared_with_other_devices: r.get::<_, Option<bool>>("shared").ok().flatten(),
    })
}

/// Returns whether the watcher has yet to delete its record of the mailbox. Repeating the request
/// for a deleted mailbox keeps answering that until the watcher acknowledged.
pub fn delete_mailbox(
    dir: &Path,
    signed: &VerifiedSignature,
    mailbox_handle: &str,
    now: u64,
) -> Result<bool, ApiError> {
    lease_transaction(dir, |tx| {
        record_nonce_and_check_confirmed(tx, signed, now)?;
        let device_id = signed.device_id.as_str();

        let cap_hash: Option<Option<Vec<u8>>> = tx
            .query_row(
                "SELECT watcher_capability_hash FROM mail_alert_mailboxes WHERE mailbox_handle = ?1 AND device_id = ?2",
                params![mailbox_handle, device_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err("failed to query mailbox for deletion"))?;

        let Some(maybe_cap) = cap_hash else {
            let pending: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM mail_alert_pending_watcher_deletions WHERE mailbox_handle = ?1)",
                    params![mailbox_handle],
                    |r| r.get(0),
                )
                .map_err(sql_err("failed to query pending watcher deletion"))?;
            return if pending {
                Ok(true)
            } else {
                Err(mailbox_not_found())
            };
        };
        // A watch removed earlier may still await the watcher.
        let watched = maybe_cap.is_some()
            || tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM mail_alert_pending_watcher_deletions WHERE mailbox_handle = ?1)",
                    params![mailbox_handle],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(sql_err("failed to query pending watcher deletion"))?;

        if let Some(cap) = maybe_cap {
            tx.execute(
                r#"
                INSERT INTO mail_alert_pending_watcher_deletions (
                    deletion_id, mailbox_handle, watcher_capability_hash, created_at
                ) VALUES (?1, ?2, ?3, ?4)
                "#,
                params![
                    Uuid::new_v4().simple().to_string(),
                    mailbox_handle,
                    cap,
                    now as i64
                ],
            )
            .map_err(sql_err("failed to record pending watcher deletion"))?;
        }

        tx.execute(
            "DELETE FROM mail_alert_mailboxes WHERE mailbox_handle = ?1 AND device_id = ?2",
            params![mailbox_handle, device_id],
        )
        .map_err(sql_err("failed to delete mailbox"))?;

        Ok(watched)
    })
}

pub fn list_mailboxes(
    dir: &Path,
    signed: &VerifiedSignature,
    now: u64,
) -> Result<Vec<MailboxRecord>, ApiError> {
    lease_transaction(dir, |tx| {
        record_nonce_and_check_confirmed(tx, signed, now)?;
        let mut stmt = tx
            .prepare(
                "SELECT mailbox_handle, device_id, provider, server_watch_state,
                       server_watch_state_num, collapse_id, provider_subscription_id,
                       expires_at, pulse_flag, created_at, updated_at,
                       EXISTS(SELECT 1 FROM mail_alert_mailboxes AS other
                              WHERE other.gmail_address_hmac = own.gmail_address_hmac
                                AND other.device_id <> own.device_id) AS shared
                 FROM mail_alert_mailboxes AS own WHERE device_id = ?1 ORDER BY created_at ASC",
            )
            .map_err(sql_err("failed to prepare mailbox list"))?;
        let mailboxes = stmt
            .query_map(params![signed.device_id], mailbox_from_row)
            .and_then(|rows| rows.collect())
            .map_err(sql_err("failed to query mailboxes"))?;
        Ok(mailboxes)
    })
}

/// Keeps the device alive and returns every mailbox's watch state. A rotated push token is
/// registered and confirmed again instead.
pub fn checkin_device(
    dir: &Path,
    signed: &VerifiedSignature,
    now: u64,
) -> Result<Vec<MailboxWatch>, ApiError> {
    lease_transaction(dir, |tx| {
        record_nonce_and_check_confirmed(tx, signed, now)?;
        tx.execute(
            "UPDATE mail_alert_devices SET last_checkin_at = ?2, updated_at = ?2 WHERE device_id = ?1",
            params![signed.device_id, now as i64],
        )
        .map_err(sql_err("failed to check in device"))?;
        let mut stmt = tx
            .prepare(
                "SELECT mailbox_handle, server_watch_state, server_watch_state_num
                 FROM mail_alert_mailboxes WHERE device_id = ?1 ORDER BY created_at ASC",
            )
            .map_err(sql_err("failed to prepare watch state list"))?;
        let watches = stmt
            .query_map(params![signed.device_id], |r| {
                Ok(MailboxWatch {
                    mailbox_handle: r.get(0)?,
                    watch_state: r.get(1)?,
                    watch_state_num: r.get(2)?,
                })
            })
            .and_then(|rows| rows.collect())
            .map_err(sql_err("failed to query watch states"))?;
        Ok(watches)
    })
}

/// Removes a device on its own signed request.
pub fn delete_device(dir: &Path, signed: &VerifiedSignature, now: u64) -> Result<(), ApiError> {
    lease_transaction(dir, |tx| {
        record_nonce_and_check_confirmed(tx, signed, now)?;
        remove_device(tx, &signed.device_id, now)?;
        Ok(())
    })
}

pub fn prune_expired_devices(dir: &Path, now: u64) -> Result<usize, ApiError> {
    let cutoff = now.saturating_sub(DEVICE_INACTIVITY_EXPIRY_SECS);
    lease_transaction(dir, |tx| {
        if !tables_ready(tx)? {
            return Err(unavailable());
        }
        tx.execute(
            "DELETE FROM mail_alert_challenges WHERE expires_at < ?1",
            params![now as i64],
        )
        .map_err(sql_err("failed to prune expired challenges"))?;
        let expired: Vec<String> = tx
            .prepare("SELECT device_id FROM mail_alert_devices WHERE last_checkin_at < ?1")
            .map_err(sql_err("failed to prepare expiry query"))?
            .query_map(params![cutoff as i64], |r| r.get(0))
            .and_then(|rows| rows.collect())
            .map_err(sql_err("failed to query expired devices"))?;
        for device_id in &expired {
            remove_device(tx, device_id, now)?;
        }
        Ok(expired.len())
    })
}

/// Deletions one answer lists. The watcher gets the next ones by acknowledging these.
const MAX_LISTED_DELETIONS: i64 = 500;

/// The oldest deletions the watcher has not acknowledged yet.
pub fn list_pending_watcher_deletions(dir: &Path) -> Result<Vec<PendingWatcherDeletion>, ApiError> {
    lease_read(dir, |conn| {
        if !tables_ready(conn)? {
            return Err(unavailable());
        }
        let mut stmt = conn
            .prepare(
                r#"
                SELECT deletion_id, mailbox_handle, watcher_capability_hash, created_at
                FROM mail_alert_pending_watcher_deletions
                ORDER BY created_at ASC, deletion_id ASC
                LIMIT ?1
                "#,
            )
            .map_err(sql_err("failed to prepare pending watcher deletions query"))?;

        let rows = stmt
            .query_map(params![MAX_LISTED_DELETIONS], |r| {
                let hash_bytes: Vec<u8> = r.get(2)?;
                let mut hex = String::with_capacity(hash_bytes.len() * 2);
                for b in hash_bytes {
                    use std::fmt::Write as _;
                    let _ = write!(&mut hex, "{b:02x}");
                }
                Ok(PendingWatcherDeletion {
                    deletion_id: r.get(0)?,
                    mailbox_handle: r.get(1)?,
                    watcher_capability_hash_hex: hex,
                    created_at: r.get::<_, i64>(3)? as u64,
                })
            })
            .map_err(sql_err("failed to query pending watcher deletions"))?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sql_err("failed to read pending watcher deletion"))?);
        }
        Ok(out)
    })
}

/// The device a mailbox signals and the collapse ID its notifications share.
pub fn mailbox_delivery_target(
    dir: &Path,
    mailbox_handle: &str,
) -> Result<(String, Option<String>), ApiError> {
    lease_read(dir, |conn| {
        if !tables_ready(conn)? {
            return Err(unavailable());
        }
        conn.query_row(
            "SELECT device_id, collapse_id FROM mail_alert_mailboxes WHERE mailbox_handle = ?1",
            params![mailbox_handle],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(sql_err("failed to query mailbox delivery target"))?
        .ok_or_else(mailbox_not_found)
    })
}

pub fn decrypt_device_push_token_for_delivery(
    dir: &Path,
    token_key: &[u8; 32],
    device_id: &str,
) -> Result<(PushPlatform, Option<ApnsEnvironment>, String), ApiError> {
    lease_read(dir, |conn| {
        if !tables_ready(conn)? {
            return Err(unavailable());
        }
        let row: Option<(String, Vec<u8>, Option<String>)> = conn
            .query_row(
                "SELECT push_platform, push_token_enc, apns_env FROM mail_alert_devices WHERE device_id = ?1",
                params![device_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(sql_err("failed to query device push token"))?;

        let (plat_raw, enc, env_raw) = row.ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "DEVICE_NOT_FOUND",
                "device not found",
            )
        })?;

        let platform = PushPlatform::parse(&plat_raw)?;
        let apns_env = env_raw.as_deref().map(ApnsEnvironment::parse).transpose()?;
        let pt_bytes = decrypt_push_token(token_key, &enc)
            .map_err(|_| ApiError::internal("failed to decrypt stored push token"))?;
        let token = String::from_utf8(pt_bytes)
            .map_err(|_| ApiError::internal("stored push token is not valid UTF-8"))?;
        Ok((platform, apns_env, token))
    })
}

/// Resolves a mailbox's owning device push token and collapse ID in a single SQLite read.
pub fn decrypt_mailbox_delivery_target(
    dir: &Path,
    token_key: &[u8; 32],
    mailbox_handle: &str,
) -> Result<
    (
        PushPlatform,
        Option<ApnsEnvironment>,
        String,
        Option<String>,
    ),
    ApiError,
> {
    lease_read(dir, |conn| {
        if !tables_ready(conn)? {
            return Err(unavailable());
        }
        let row: Option<(String, Vec<u8>, Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT d.push_platform, d.push_token_enc, d.apns_env, m.collapse_id
                 FROM mail_alert_mailboxes m
                 JOIN mail_alert_devices d ON d.device_id = m.device_id
                 WHERE m.mailbox_handle = ?1",
                params![mailbox_handle],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(sql_err("failed to query mailbox delivery target"))?;

        let (plat_raw, enc, env_raw, collapse_id) = row.ok_or_else(mailbox_not_found)?;
        let platform = PushPlatform::parse(&plat_raw)?;
        let apns_env = env_raw.as_deref().map(ApnsEnvironment::parse).transpose()?;
        let pt_bytes = decrypt_push_token(token_key, &enc)
            .map_err(|_| ApiError::internal("failed to decrypt stored push token"))?;
        let token = String::from_utf8(pt_bytes)
            .map_err(|_| ApiError::internal("stored push token is not valid UTF-8"))?;
        Ok((platform, apns_env, token, collapse_id))
    })
}
