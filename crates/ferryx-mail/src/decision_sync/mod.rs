//! End-to-end encrypted sync of the owner's mail decisions between devices: snooze, reminders,
//! muted threads, sender decisions, rules, templates, signatures and alert settings. Mail, passwords, tokens and
//! the fast-alert switch are never part of it.
//!
//! [`journal`] records changes as they are made. [`sync`] turns them into records, merges them
//! with the account's store (per record, the latest change wins; a deletion is a tombstone kept
//! 90 days) and applies what other devices changed. The key is created by the first device and
//! given to each further one by its owner as a recovery code or QR code; the service only ever
//! sees ciphertext.

pub mod crypto;
pub mod journal;

mod client;
mod engine;

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::state::AppCtx;
use crypto::MailSyncKey;

pub const SIGNED_OUT: &str = "MAIL_SYNC_SIGNED_OUT";
pub const SESSION_EXPIRED: &str = "MAIL_SYNC_SESSION_EXPIRED";
pub const BAD_SESSION: &str = "MAIL_SYNC_BAD_SESSION";
pub const NOT_SET_UP: &str = "MAIL_SYNC_NOT_SET_UP";
pub const KEY_EXISTS: &str = "MAIL_SYNC_KEY_EXISTS";
pub const KEY_CHANGED: &str = "MAIL_SYNC_KEY_CHANGED";
pub const BAD_RECOVERY_CODE: &str = "MAIL_SYNC_BAD_RECOVERY_CODE";
pub const WRONG_KEY: &str = "MAIL_SYNC_WRONG_KEY";
pub const QUOTA_EXCEEDED: &str = "MAIL_SYNC_QUOTA_EXCEEDED";
pub const RECORD_TOO_LARGE: &str = "MAIL_SYNC_RECORD_TOO_LARGE";
pub const UNREACHABLE: &str = "MAIL_SYNC_UNREACHABLE";
pub const SERVER: &str = "MAIL_SYNC_SERVER";
pub const CORRUPT_RECORD: &str = "MAIL_SYNC_CORRUPT_RECORD";
pub const STORE: &str = "MAIL_SYNC_STORE";

/// Every code above, so a dispatcher failure keeps it.
pub(crate) const CODES: &[&str] = &[
    SIGNED_OUT,
    SESSION_EXPIRED,
    BAD_SESSION,
    NOT_SET_UP,
    KEY_EXISTS,
    KEY_CHANGED,
    BAD_RECOVERY_CODE,
    WRONG_KEY,
    QUOTA_EXCEEDED,
    RECORD_TOO_LARGE,
    UNREACHABLE,
    SERVER,
    CORRUPT_RECORD,
    STORE,
];

#[derive(Debug, thiserror::Error)]
#[error("{code}: {detail}")]
pub struct SyncError {
    pub code: &'static str,
    detail: String,
}

impl SyncError {
    pub(crate) fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl From<crate::error::MailFfiError> for SyncError {
    fn from(error: crate::error::MailFfiError) -> Self {
        Self::new(STORE, error.to_string())
    }
}

impl From<rusqlite::Error> for SyncError {
    fn from(error: rusqlite::Error) -> Self {
        Self::new(STORE, error.to_string())
    }
}

impl From<serde_json::Error> for SyncError {
    fn from(error: serde_json::Error) -> Self {
        Self::new(STORE, error.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum State {
    /// No Ferryx account session was handed to this device's mail.
    SignedOut,
    /// No device of the account created a key yet.
    NotSetUp,
    /// The account has a key this device does not hold.
    NeedsKey,
    On,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub state: State,
    /// Milliseconds since the epoch; 0 before the first sync.
    pub last_synced_at: i64,
    /// The code of the last failed sync.
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Recovery {
    pub code: String,
    /// The same code as a QR image.
    pub qr_svg: String,
}

/// One sync or setup step at a time.
fn gate() -> &'static tokio::sync::Mutex<()> {
    static GATE: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    GATE.get_or_init(Default::default)
}

/// Woken by the journal, so a change is sent without waiting for the next round.
pub(crate) fn wake() -> &'static Notify {
    static WAKE: OnceLock<Notify> = OnceLock::new();
    WAKE.get_or_init(Notify::new)
}

/// Takes the signed-in Ferryx account session from the app (desktop or phone). An empty token
/// means the app signed out. A session of another account drops this device's sync key.
pub async fn configure(ctx: &Arc<AppCtx>, origin: &str, token: &str) -> Result<Status, SyncError> {
    {
        let _gate = gate().lock().await;
        if token.trim().is_empty() {
            engine::blocking(ctx, |ctx| engine::save_session(ctx, None)).await?;
        } else {
            let origin = client::check_origin(origin)?;
            let token = token.trim().to_string();
            engine::blocking(ctx, move |ctx| {
                engine::save_session(ctx, Some((&origin, &token)))
            })
            .await?;
        }
    }
    status(ctx).await
}

pub async fn status(ctx: &Arc<AppCtx>) -> Result<Status, SyncError> {
    let config = engine::blocking(ctx, engine::load).await?;
    let state = match (&config.session, &config.key) {
        (None, _) => State::SignedOut,
        (Some(_), Some(_)) => State::On,
        (Some((origin, token)), None) => {
            let meta = client::Client::new(origin, token)?.meta().await?;
            if meta.key_id.is_some() {
                State::NeedsKey
            } else {
                State::NotSetUp
            }
        }
    };
    Ok(Status {
        state,
        last_synced_at: config.last_synced_at,
        error: config.last_error,
    })
}

/// Creates the account's key on the first device. Refused when another device was first: this
/// one then needs that device's recovery code.
pub async fn create(ctx: &Arc<AppCtx>) -> Result<Status, SyncError> {
    {
        let _gate = gate().lock().await;
        let (origin, token) = engine::session(ctx).await?;
        let client = client::Client::new(&origin, &token)?;
        if client.meta().await?.key_id.is_some() {
            return Err(SyncError::new(
                KEY_EXISTS,
                "the account already has a sync key",
            ));
        }
        let key = MailSyncKey::generate();
        let key_id = key.key_id();
        // Stored first: after a lost answer the next sync finds out whose key the server has.
        engine::blocking(ctx, move |ctx| engine::adopt_key(ctx, &key)).await?;
        if let Err(error) = client.create_key(&key_id).await {
            if error.code == KEY_EXISTS {
                engine::blocking(ctx, engine::forget_key).await?;
            }
            return Err(error);
        }
    }
    first_sync(ctx).await
}

/// Joins with the recovery code shown by a device that has the key. A wrong code changes
/// nothing.
pub async fn join(ctx: &Arc<AppCtx>, code: &str) -> Result<Status, SyncError> {
    let key = MailSyncKey::from_recovery_code(code)
        .ok_or_else(|| SyncError::new(BAD_RECOVERY_CODE, "this is not a recovery code"))?;
    {
        let _gate = gate().lock().await;
        let (origin, token) = engine::session(ctx).await?;
        let meta = client::Client::new(&origin, &token)?.meta().await?;
        let Some(key_id) = meta.key_id else {
            return Err(SyncError::new(NOT_SET_UP, "no device created a key yet"));
        };
        if key_id != key.key_id() {
            return Err(SyncError::new(
                WRONG_KEY,
                "the recovery code is of another key",
            ));
        }
        engine::blocking(ctx, move |ctx| engine::adopt_key(ctx, &key)).await?;
    }
    first_sync(ctx).await
}

/// The device joined even when its first sync fails; the status carries the reason.
async fn first_sync(ctx: &Arc<AppCtx>) -> Result<Status, SyncError> {
    if let Err(error) = sync(ctx).await {
        log::warn!("first mail sync failed: {error}");
    }
    status(ctx).await
}

/// Sends this device's changes and applies the other devices'.
pub async fn sync(ctx: &Arc<AppCtx>) -> Result<(), SyncError> {
    let _gate = gate().lock().await;
    let result = engine::sync(ctx).await;
    let code = result.as_ref().err().map(|error| error.code);
    engine::blocking(ctx, move |ctx| engine::finished(ctx, code)).await?;
    result
}

/// The key to give another device.
pub async fn recovery(ctx: &Arc<AppCtx>) -> Result<Recovery, SyncError> {
    let key = engine::blocking(ctx, engine::load)
        .await?
        .key
        .ok_or_else(|| SyncError::new(NOT_SET_UP, "this device holds no key"))?;
    let code = key.recovery_code();
    let qr_svg = qrcode::QrCode::new(code.as_bytes())
        .map_err(|error| SyncError::new(STORE, error.to_string()))?
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(224, 224)
        .build();
    Ok(Recovery { code, qr_svg })
}

/// Stops syncing on this device. Its mail decisions and the other devices stay as they are.
pub async fn disable(ctx: &Arc<AppCtx>) -> Result<Status, SyncError> {
    {
        let _gate = gate().lock().await;
        engine::blocking(ctx, engine::forget_key).await?;
    }
    status(ctx).await
}

/// Deletes the account's synced records and key, for a lost key. Every device keeps its own
/// decisions; one of them then creates a new key.
pub async fn reset(ctx: &Arc<AppCtx>) -> Result<Status, SyncError> {
    {
        let _gate = gate().lock().await;
        let (origin, token) = engine::session(ctx).await?;
        client::Client::new(&origin, &token)?.delete_all().await?;
        engine::blocking(ctx, engine::forget_key).await?;
    }
    status(ctx).await
}

const INTERVAL: Duration = Duration::from_secs(60);
/// Lets a burst of changes go out in one write.
const SETTLE: Duration = Duration::from_secs(2);

fn worker() -> std::sync::MutexGuard<'static, Option<CancellationToken>> {
    static WORKER: Mutex<Option<CancellationToken>> = Mutex::new(None);
    WORKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Syncs while the mail workers run. Idempotent.
pub(crate) fn start(ctx: Arc<AppCtx>) {
    let mut worker = worker();
    if worker.is_some() {
        return;
    }
    let Some(runtime) = crate::runtime::runtime() else {
        log::error!("mail decision sync did not start: no runtime");
        return;
    };
    let stop = CancellationToken::new();
    *worker = Some(stop.clone());
    runtime.spawn(async move {
        loop {
            let joined = engine::blocking(&ctx, engine::load)
                .await
                .is_ok_and(|config| config.session.is_some() && config.key.is_some());
            if joined {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    result = sync(&ctx) => {
                        if let Err(error) = result {
                            log::warn!("mail decision sync failed: {error}");
                        }
                    }
                }
            }
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(INTERVAL) => {}
                _ = wake().notified() => tokio::time::sleep(SETTLE).await,
            }
        }
    });
}

pub(crate) fn stop() {
    if let Some(token) = worker().take() {
        token.cancel();
    }
}

#[cfg(test)]
mod tests;
