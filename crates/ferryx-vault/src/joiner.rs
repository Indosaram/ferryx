//! Joining-device client for `vaultSyncV1` enrollment.
//!
//! This is the missing half of the SAS ceremony. The host side (`owner_ipc::device.join`) stores a
//! pending join and answers with its **public** keys only. A joining device must then derive the
//! six-digit code itself, from its own join request and those host keys, and compare it with the
//! digits the host user reads on the other screen. Neither side is ever handed the value the other
//! compares against.
//!
//! Two invariants make the comparison mean something, and both are enforced here rather than left
//! to the caller:
//!
//! * **The joiner's keys are its own.** [`prepare_join`] builds the request from a live
//!   `keyferryx_core::identity::Identity`, which exists only inside the joining device's broker.
//!   Fabricating keys client-side would enroll a recipient the joiner cannot decrypt with, so the
//!   only entry point that produces a request requires the broker-owned identity.
//! * **The host never supplies the code.** [`HostJoinReply`] denies unknown fields, so a response
//!   carrying `sasCode` fails to parse; [`parse_host_reply`] additionally reports that case as
//!   [`JoinError::HostEchoedSas`] so the failure is named instead of silently retried.
//!
//! Independence, stated precisely: the host derives its code from `(join keys, host keys, nonce)`
//! using its own identity, and the joiner derives from the same triple using the host keys it
//! received. A relay that swaps either key pair changes exactly one side's inputs, so the two
//! screens disagree and the human catches it. What SAS cannot do is protect a user who confirms
//! without comparing, which is why [`confirm_join`] refuses an empty or mismatched entry instead
//! of treating "the user pressed approve" as evidence.

use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use keyferryx_core::identity::{DeviceId, Identity};
use keyferryx_core::store::{Device, Store, UnixSeconds};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::device_sync::{
    build_sync_batches_for_peer_with_lock, joiner_sas_code, normalize_sas, open_authorized_store,
    DevicePubkeys, DeviceSyncError, MergeResult, VaultDeviceJoinV1, VaultSyncV1,
};

const JOIN_RECOVERY_FILE: &str = "join-recovery.json";
const JOIN_CONFIRM_LOCK_FILE: &str = "join-confirm.lock";

/// Longest device name accepted from a joining device. The host echoes it into a presence prompt.
pub const MAX_JOIN_NAME_LEN: usize = 64;

/// Bytes of session nonce a join request carries.
pub const JOIN_NONCE_BYTES: usize = 32;

/// Body cap for the join response: two public keys and nothing bulkier.
pub const JOIN_REPLY_MAX_BYTES: usize = 16 * 1024;

pub const SNAPSHOT_REPLY_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Failures a joining device can report. Codes mirror [`DeviceSyncError`] where they mean the same
/// thing, so a UI can render one vocabulary across both sides of the ceremony.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JoinError {
    /// Nothing was typed, so no comparison happened.
    SasNotConfirmed,
    /// The typed digits disagree with the locally derived code. The join stays pending on the host.
    SasMismatch,
    /// The host answered with a code. That is an echo, not a comparison, and is refused.
    HostEchoedSas,
    /// The join response was missing, oversized, or not the documented shape.
    InvalidReply,
    /// The request or the host keys were malformed.
    InvalidRecord,
    /// The authenticated transport to the host failed.
    Transport,
}

impl JoinError {
    /// Stable wire code; no variant carries key material or a code the user did not type.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::SasNotConfirmed => "SAS_NOT_CONFIRMED",
            Self::SasMismatch => "SAS_MISMATCH",
            Self::HostEchoedSas => "SAS_ECHOED_BY_HOST",
            Self::InvalidReply => "INVALID_JOIN_REPLY",
            Self::InvalidRecord => "INVALID_SYNC_RECORD",
            Self::Transport => "JOIN_TRANSPORT_FAILED",
        }
    }
}

impl From<DeviceSyncError> for JoinError {
    fn from(error: DeviceSyncError) -> Self {
        match error {
            DeviceSyncError::SasNotConfirmed => Self::SasNotConfirmed,
            DeviceSyncError::SasMismatch => Self::SasMismatch,
            DeviceSyncError::InvalidRecord => Self::InvalidRecord,
            _ => Self::InvalidRecord,
        }
    }
}

/// The host's answer to a join request: its public keys, and nothing else.
///
/// `deny_unknown_fields` is the enforcement, not a style choice: a host that adds `sasCode` to
/// this object cannot deserialize it here, so an echoing host breaks loudly at the boundary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostJoinReply {
    pub host_pubkeys: DevicePubkeys,
}

/// A join the user has compared successfully.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinConfirmation {
    /// The joining device's own id, as sent in the request.
    pub device_id: String,
    /// The code this device derived. Returned for display and audit only; it is never compared
    /// against a host-supplied value because the host never supplies one.
    pub sas_code: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum JoinRecoveryPhase {
    HostBindIntent,
    PushingLocalBatches,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrebindDeviceState {
    same_keys: bool,
    revoked_at: Option<i64>,
    added_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JoinRecoveryRecord {
    phase: JoinRecoveryPhase,
    host_device_id: String,
    host_x25519_recipient: String,
    host_ed25519_pub_b64: String,
    host_name: String,
    host_added_at: i64,
    #[serde(default)]
    prebind: Option<PrebindDeviceState>,
}

impl JoinRecoveryRecord {
    fn bind_intent(
        host_device_id: String,
        host_pubkeys: &DevicePubkeys,
        host_name: String,
        host_added_at: i64,
        prebind: Option<PrebindDeviceState>,
    ) -> Self {
        Self {
            phase: JoinRecoveryPhase::HostBindIntent,
            host_device_id,
            host_x25519_recipient: host_pubkeys.x25519_recipient.clone(),
            host_ed25519_pub_b64: host_pubkeys.ed25519_pub_b64.clone(),
            host_name,
            host_added_at,
            prebind,
        }
    }

    fn pushing(host_device_id: String, host_pubkeys: &DevicePubkeys) -> Self {
        Self {
            phase: JoinRecoveryPhase::PushingLocalBatches,
            host_device_id,
            host_x25519_recipient: host_pubkeys.x25519_recipient.clone(),
            host_ed25519_pub_b64: host_pubkeys.ed25519_pub_b64.clone(),
            host_name: "host".to_owned(),
            host_added_at: 0,
            prebind: None,
        }
    }

    fn matches_host(&self, host_pubkeys: &DevicePubkeys) -> bool {
        self.host_x25519_recipient == host_pubkeys.x25519_recipient
            && self.host_ed25519_pub_b64 == host_pubkeys.ed25519_pub_b64
    }
}

fn join_recovery_path(home: &Path) -> PathBuf {
    home.join(JOIN_RECOVERY_FILE)
}

fn join_confirm_lock_path(home: &Path) -> PathBuf {
    home.join(JOIN_CONFIRM_LOCK_FILE)
}

fn sync_dir(path: &Path) {
    #[cfg(unix)]
    {
        if let Ok(dir) = std::fs::File::open(path) {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn read_join_recovery(home: &Path) -> Result<Option<JoinRecoveryRecord>, JoinError> {
    let path = join_recovery_path(home);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(JoinError::Transport),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| JoinError::InvalidRecord)
}

fn write_join_recovery(home: &Path, record: &JoinRecoveryRecord) -> Result<(), JoinError> {
    std::fs::create_dir_all(home).map_err(|_| JoinError::Transport)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700));
    }
    let bytes = serde_json::to_vec_pretty(record).map_err(|_| JoinError::InvalidRecord)?;
    let path = join_recovery_path(home);
    let tmp = path.with_extension("json.tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).map_err(|_| JoinError::Transport)?;
    file.write_all(&bytes).map_err(|_| JoinError::Transport)?;
    file.sync_all().map_err(|_| JoinError::Transport)?;
    drop(file);
    std::fs::rename(&tmp, &path).map_err(|_| JoinError::Transport)?;
    sync_dir(home);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn clear_join_recovery(home: &Path) -> Result<(), JoinError> {
    match std::fs::remove_file(join_recovery_path(home)) {
        Ok(()) => {
            sync_dir(home);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(JoinError::Transport),
    }
}

struct JoinConfirmGuard {
    _file: std::fs::File,
    _store: super::store_lock::VaultStoreLockGuard,
}

fn acquire_join_confirm_lock(home: &Path) -> Result<JoinConfirmGuard, JoinError> {
    // Global cross-process store mutation lock first: all vault.db mutators must share it.
    let store = super::store_lock::acquire(home).map_err(|_| JoinError::Transport)?;
    std::fs::create_dir_all(home).map_err(|_| JoinError::Transport)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700));
    }
    let path = join_confirm_lock_path(home);
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(&path).map_err(|_| JoinError::Transport)?;
    file.lock().map_err(|_| JoinError::Transport)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(JoinConfirmGuard {
        _file: file,
        _store: store,
    })
}

impl Drop for JoinConfirmGuard {
    fn drop(&mut self) {
        let _ = self._file.unlock();
        // _store drops after _file, releasing global store lock.
    }
}

fn with_join_confirm_lock<T>(
    home: &Path,
    f: impl FnOnce(&super::store_lock::VaultStoreLockGuard) -> Result<T, JoinError>,
) -> Result<T, JoinError> {
    let guard = acquire_join_confirm_lock(home)?;
    f(&guard._store)
}

/// Backward-compatible async wrapper for existing tests/callers; does local+push recovery.
/// Lock is never held across network awaits.
#[cfg(test)]
async fn reconcile_join_recovery(
    home: &Path,
    identity: &Arc<Identity>,
    host_pubkeys: &DevicePubkeys,
    transport: &dyn SyncTransport,
) -> Result<(), JoinError> {
    let home_pre = home.to_path_buf();
    let identity_pre = Arc::clone(identity);
    let host_pre = host_pubkeys.clone();
    tokio::task::spawn_blocking(move || {
        with_join_confirm_lock(&home_pre, |lock| {
            reconcile_join_recovery_local_with_lock(&home_pre, &identity_pre, &host_pre, lock)
        })
    })
    .await
    .map_err(|_| JoinError::Transport)??;
    push_pending_local_batches(home, identity, transport).await?;
    Ok(())
}

/// Builds a join request from the joining device's broker-owned identity.
///
/// The nonce is fresh per attempt and is the joiner's own choice: it is one of the three inputs
/// both sides hash, so reusing a nonce would let an earlier approval's code stand for a new join.
///
/// # Errors
/// Returns [`DeviceSyncError::InvalidRecord`] when `name` is empty after trimming or longer than
/// [`MAX_JOIN_NAME_LEN`], because the host renders it inside a presence prompt.
pub fn prepare_join(identity: &Identity, name: &str) -> Result<VaultDeviceJoinV1, DeviceSyncError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_JOIN_NAME_LEN {
        return Err(DeviceSyncError::InvalidRecord);
    }
    let pubkeys = DevicePubkeys::from_identity(identity);
    let mut nonce = [0_u8; JOIN_NONCE_BYTES];
    rand::RngCore::try_fill_bytes(&mut rand::rngs::OsRng, &mut nonce)
        .map_err(|_| DeviceSyncError::InvalidRecord)?;
    Ok(VaultDeviceJoinV1 {
        device_id: identity.device_id().to_string(),
        x25519_recipient: pubkeys.x25519_recipient,
        ed25519_pub_b64: pubkeys.ed25519_pub_b64,
        name: name.to_owned(),
        session_nonce_b64: BASE64.encode(nonce),
    })
}

/// Derives the code this device must display, from its own request and the host's public keys.
///
/// # Errors
/// Returns [`DeviceSyncError::InvalidRecord`] when either key pair or the nonce is malformed, and
/// also when the host returned a key that already belongs to this join request. A host that
/// echoes either half of the joiner's own key pair is not an independent party in the comparison,
/// so the code would no longer be evidence of two devices.
pub fn derive_join_sas(
    join: &VaultDeviceJoinV1,
    host_pubkeys: &DevicePubkeys,
) -> Result<String, DeviceSyncError> {
    if host_pubkeys.x25519_recipient == join.x25519_recipient
        || host_pubkeys.ed25519_pub_b64 == join.ed25519_pub_b64
    {
        return Err(DeviceSyncError::InvalidRecord);
    }
    joiner_sas_code(join, host_pubkeys)
}

/// Compares what the user read on the host screen with this device's own derivation.
///
/// A refusal never mutates anything: the host keeps the join pending, so the user can re-read the
/// codes and retry instead of starting enrollment over.
///
/// # Errors
/// Returns [`JoinError::SasNotConfirmed`] for an empty entry, [`JoinError::SasMismatch`] when the
/// digits differ, and [`JoinError::InvalidRecord`] for malformed inputs.
pub fn confirm_join(
    join: &VaultDeviceJoinV1,
    host_pubkeys: &DevicePubkeys,
    typed_code: &str,
) -> Result<JoinConfirmation, JoinError> {
    if typed_code.trim().is_empty() {
        return Err(JoinError::SasNotConfirmed);
    }
    let derived = derive_join_sas(join, host_pubkeys)?;
    if normalize_sas(&derived) != normalize_sas(typed_code) {
        return Err(JoinError::SasMismatch);
    }
    Ok(JoinConfirmation {
        device_id: join.device_id.clone(),
        sas_code: derived,
    })
}

/// Parses a host join response, refusing any body that carries a code.
///
/// # Errors
/// Returns [`JoinError::HostEchoedSas`] when a `sasCode` field is present at any depth,
/// [`JoinError::InvalidReply`] when the body is oversized or not `{hostPubkeys}`.
pub fn parse_host_reply(body: &[u8]) -> Result<HostJoinReply, JoinError> {
    if body.len() > JOIN_REPLY_MAX_BYTES {
        return Err(JoinError::InvalidReply);
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| JoinError::InvalidReply)?;
    if carries_sas_code(&value) {
        return Err(JoinError::HostEchoedSas);
    }
    serde_json::from_value(value).map_err(|_| JoinError::InvalidReply)
}

fn carries_sas_code(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            map.keys().any(|key| key == "sasCode" || key == "sas_code")
                || map.values().any(carries_sas_code)
        }
        Value::Array(items) => items.iter().any(carries_sas_code),
        _ => false,
    }
}

/// Authenticated transport to the host's `POST /api/v1/vault/join`.
///
/// Boxed futures keep this object-safe so tests and the daemon can share one call path; the
/// production implementation below is the only one that touches the network.
pub trait JoinTransport: Send + Sync {
    fn send_join<'a>(
        &'a self,
        join: &'a VaultDeviceJoinV1,
    ) -> Pin<Box<dyn Future<Output = Result<HostJoinReply, JoinError>> + Send + 'a>>;
}

/// HTTP transport for the host's machine gateway.
///
/// The bearer is the paired-host machine token; the join body is public keys only. Redirects are
/// disabled so a compromised host cannot bounce the join (and its device id) to a third party.
pub struct HttpJoinTransport {
    client: reqwest::Client,
    endpoint: String,
    bearer: String,
}

impl HttpJoinTransport {
    /// Builds a transport for one already-authenticated host endpoint.
    ///
    /// # Errors
    /// Returns [`JoinError::Transport`] when the HTTP client cannot be constructed.
    pub fn new(endpoint: impl Into<String>, bearer: impl Into<String>) -> Result<Self, JoinError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|_| JoinError::Transport)?;
        Ok(Self {
            client,
            endpoint: endpoint.into(),
            bearer: bearer.into(),
        })
    }
}

impl std::fmt::Debug for HttpJoinTransport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HttpJoinTransport")
            .field("endpoint", &self.endpoint)
            .field("bearer", &"[REDACTED]")
            .finish()
    }
}

impl JoinTransport for HttpJoinTransport {
    fn send_join<'a>(
        &'a self,
        join: &'a VaultDeviceJoinV1,
    ) -> Pin<Box<dyn Future<Output = Result<HostJoinReply, JoinError>> + Send + 'a>> {
        Box::pin(async move {
            let body = serde_json::to_vec(join).map_err(|_| JoinError::InvalidRecord)?;
            let response = self
                .client
                .post(&self.endpoint)
                .header(
                    reqwest::header::AUTHORIZATION,
                    format!("Bearer {}", self.bearer),
                )
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await
                .map_err(|_| JoinError::Transport)?;
            if !response.status().is_success() {
                return Err(JoinError::Transport);
            }
            let bytes = response.bytes().await.map_err(|_| JoinError::Transport)?;
            parse_host_reply(&bytes)
        })
    }
}

/// Authenticated transport for the host's sync routes.
///
/// Kept separate from [`JoinTransport`] because the two happen at different times: a joiner can
/// only pull a snapshot once the host has approved, which may be minutes after it read the code.
pub trait SyncTransport: Send + Sync {
    /// Whether the remote peer advertised `vaultCausalV1` and accepts sealed tombstones.
    /// Defaults to `false` so transports talking to older peers strip tombstones safely.
    fn supports_causal(&self) -> bool {
        false
    }

    fn snapshot<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<VaultSyncV1>, JoinError>> + Send + 'a>>;

    fn apply<'a>(
        &'a self,
        batch: &'a VaultSyncV1,
    ) -> Pin<Box<dyn Future<Output = Result<MergeResult, JoinError>> + Send + 'a>>;
}

/// HTTP transport for `GET /api/v1/vault/sync/snapshot` and `POST /api/v1/vault/sync/apply`.
pub struct HttpSyncTransport {
    client: reqwest::Client,
    base: String,
    bearer: String,
}

impl HttpSyncTransport {
    /// Builds a sync transport rooted at the host's API base, for example
    /// `http://127.0.0.1:8787/api/v1/vault`.
    ///
    /// # Errors
    /// Returns [`JoinError::Transport`] when the HTTP client cannot be constructed.
    pub fn new(base: impl Into<String>, bearer: impl Into<String>) -> Result<Self, JoinError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|_| JoinError::Transport)?;
        Ok(Self {
            client,
            base: base.into(),
            bearer: bearer.into(),
        })
    }
}

impl std::fmt::Debug for HttpSyncTransport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HttpSyncTransport")
            .field("base", &self.base)
            .field("bearer", &"[REDACTED]")
            .finish()
    }
}

impl SyncTransport for HttpSyncTransport {
    fn snapshot<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<VaultSyncV1>, JoinError>> + Send + 'a>> {
        Box::pin(async move {
            let response = self
                .client
                .get(format!("{}/sync/snapshot", self.base))
                .header(
                    reqwest::header::AUTHORIZATION,
                    format!("Bearer {}", self.bearer),
                )
                .send()
                .await
                .map_err(|_| JoinError::Transport)?;
            if !response.status().is_success() {
                return Err(JoinError::Transport);
            }
            let bytes = response.bytes().await.map_err(|_| JoinError::Transport)?;
            if bytes.len() > SNAPSHOT_REPLY_MAX_BYTES {
                return Err(JoinError::InvalidReply);
            }
            let value: Value =
                serde_json::from_slice(&bytes).map_err(|_| JoinError::InvalidReply)?;
            let batches = value.get("batches").ok_or(JoinError::InvalidReply)?.clone();
            serde_json::from_value(batches).map_err(|_| JoinError::InvalidReply)
        })
    }

    fn apply<'a>(
        &'a self,
        batch: &'a VaultSyncV1,
    ) -> Pin<Box<dyn Future<Output = Result<MergeResult, JoinError>> + Send + 'a>> {
        Box::pin(async move {
            let body = serde_json::to_vec(batch).map_err(|_| JoinError::InvalidRecord)?;
            let response = self
                .client
                .post(format!("{}/sync/apply", self.base))
                .header(
                    reqwest::header::AUTHORIZATION,
                    format!("Bearer {}", self.bearer),
                )
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await
                .map_err(|_| JoinError::Transport)?;
            if !response.status().is_success() {
                return Err(JoinError::Transport);
            }
            let bytes = response.bytes().await.map_err(|_| JoinError::Transport)?;
            serde_json::from_slice(&bytes).map_err(|_| JoinError::InvalidReply)
        })
    }
}

/// Records the host as an enrolled device in the joiner's own store, keyed by the sender id its
/// batches carry.
///
/// The join reply carries public keys but no device id, so the id is taken from the signed batches
/// the host produces. Binding the two together is what makes the batch signature meaningful: the
/// merge verifies against exactly the keys the user compared the code over.
///
/// Every batch is verified against `host_pubkeys` before the sender id is trusted, because the
/// SAS covers keys and nonce but not the device id. A batch whose sender id or signature does not
/// match the compared host key is refused before any device row is written.
///
/// # Errors
/// Returns [`JoinError::InvalidRecord`] for a malformed key or id, [`JoinError::InvalidReply`] when
/// the batches disagree about their sender, and [`JoinError::Transport`] for store failures.
pub fn bind_host_device(
    store: &mut Store<'_>,
    host_pubkeys: &DevicePubkeys,
    batches: &[VaultSyncV1],
) -> Result<String, JoinError> {
    let sender = verified_single_sender(host_pubkeys, batches)?;
    let device_id: DeviceId = sender.parse().map_err(|_| JoinError::InvalidRecord)?;
    let recipient: age::x25519::Recipient = host_pubkeys
        .x25519_recipient
        .parse()
        .map_err(|_| JoinError::InvalidRecord)?;
    let ed25519_pub = <[u8; 32]>::try_from(
        BASE64
            .decode(&host_pubkeys.ed25519_pub_b64)
            .map_err(|_| JoinError::InvalidRecord)?,
    )
    .map_err(|_| JoinError::InvalidRecord)?;
    let existing = store
        .get_device(device_id)
        .map_err(|_| JoinError::Transport)?;
    let same_keys = existing.as_ref().is_some_and(|device| {
        device.ed25519_pub == ed25519_pub
            && device.x25519_recipient.to_string() == recipient.to_string()
            && device.revoked_at.is_none()
    });
    if !same_keys {
        store
            .add_device(&Device {
                device_id,
                x25519_recipient: recipient,
                ed25519_pub,
                name: "host".to_owned(),
                added_at: now_seconds(),
                revoked_at: None,
            })
            .map_err(|_| JoinError::Transport)?;
    }
    Ok(sender)
}

fn verified_single_sender(
    host_pubkeys: &DevicePubkeys,
    batches: &[VaultSyncV1],
) -> Result<String, JoinError> {
    let ed25519_pub = <[u8; 32]>::try_from(
        BASE64
            .decode(&host_pubkeys.ed25519_pub_b64)
            .map_err(|_| JoinError::InvalidRecord)?,
    )
    .map_err(|_| JoinError::InvalidRecord)?;
    let mut senders = batches.iter();
    let first = senders.next().ok_or(JoinError::InvalidReply)?;
    first
        .verify(&ed25519_pub)
        .map_err(|_| JoinError::InvalidReply)?;
    let sender = first.sender_device_id.clone();
    let _: DeviceId = sender.parse().map_err(|_| JoinError::InvalidRecord)?;
    for batch in senders {
        if batch.sender_device_id != sender {
            return Err(JoinError::InvalidReply);
        }
        batch
            .verify(&ed25519_pub)
            .map_err(|_| JoinError::InvalidReply)?;
    }
    Ok(sender)
}

/// Signs and sends this device's own items to the host.
///
/// Builds batches under store lock in a blocking section, then sends over network with no lock
/// held. Used by join recovery/confirm; callers should ensure recovery record semantics cover
/// interrupted push.
///
/// # Errors
/// Returns [`JoinError::Transport`] for store or send failures and [`JoinError::InvalidRecord`]
/// when a batch cannot be built.
pub async fn push_local_batches(
    home: &std::path::Path,
    identity: &Arc<Identity>,
    transport: &dyn SyncTransport,
) -> Result<usize, JoinError> {
    let home_b = home.to_path_buf();
    let identity_b = Arc::clone(identity);
    let peer_supports_causal = transport.supports_causal();
    let batches = tokio::task::spawn_blocking(move || {
        let _lock = super::store_lock::acquire(&home_b).map_err(|_| JoinError::Transport)?;
        let mut store =
            open_authorized_store(&home_b, &identity_b).map_err(|_| JoinError::Transport)?;
        build_sync_batches_for_peer_with_lock(
            &mut store,
            &identity_b,
            peer_supports_causal,
            &_lock,
        )
        .map_err(JoinError::from)
    })
    .await
    .map_err(|_| JoinError::Transport)??;
    let mut sent = 0;
    for batch in &batches {
        transport.apply(batch).await?;
        sent += 1;
    }
    Ok(sent)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinOutcome {
    pub sas_code: String,
    pub host_device_id: String,
    pub pulled_items: usize,
    pub pushed_batches: usize,
}

/// The first half of the ceremony: ask to join and derive the code to display.
///
/// The returned code is this device's own derivation. Nothing here reads a host-supplied code,
/// because the reply type cannot carry one.
///
/// # Errors
/// Returns [`JoinError`] for a malformed request, a refused or echoing host, or a transport
/// failure.
pub async fn begin_join(
    identity: &Identity,
    name: &str,
    transport: &dyn JoinTransport,
) -> Result<(VaultDeviceJoinV1, HostJoinReply, String), JoinError> {
    let join = prepare_join(identity, name)?;
    let reply = transport.send_join(&join).await?;
    let sas_code = derive_join_sas(&join, &reply.host_pubkeys)?;
    Ok((join, reply, sas_code))
}

/// The second half: compare the code, then pull the host's items and push this device's own.
///
/// The comparison happens before any store write, so a wrong code changes nothing locally and
/// leaves the host's pending join intact for a retry.
///
/// Lock discipline: confirm/DB mutations run in blocking sections under join-confirm+store lock;
/// network awaits happen with no lock held. Durable recovery records cover crash/retry boundaries.
///
/// # Errors
/// Returns [`JoinError::SasNotConfirmed`] or [`JoinError::SasMismatch`] without touching the store,
/// and transport or record failures from the sync step.
pub async fn complete_join(
    home: &std::path::Path,
    identity: &Arc<Identity>,
    join: &VaultDeviceJoinV1,
    host_pubkeys: &DevicePubkeys,
    typed_code: &str,
    transport: &dyn SyncTransport,
) -> Result<JoinOutcome, JoinError> {
    let confirmation = confirm_join(join, host_pubkeys, typed_code)?;

    // Local-only preflight reconciliation (bind-intent rollback) under lock.
    let home_pre = home.to_path_buf();
    let identity_pre = Arc::clone(identity);
    let host_pre = host_pubkeys.clone();
    tokio::task::spawn_blocking(move || {
        with_join_confirm_lock(&home_pre, |lock| {
            reconcile_join_recovery_local_with_lock(&home_pre, &identity_pre, &host_pre, lock)
        })
    })
    .await
    .map_err(|_| JoinError::Transport)??;

    // If a pushing record exists, resume push before pulling new host state.
    push_pending_local_batches(home, identity, transport).await?;

    // Network pull: no local lock held.
    let batches = transport.snapshot().await?;

    // Apply pulled host batches under lock; writes bind-intent/pushing recovery records.
    let home_apply = home.to_path_buf();
    let identity_apply = Arc::clone(identity);
    let host_apply = host_pubkeys.clone();
    let batches_apply = batches.clone();
    let (host_device_id, pulled_items, _host_added) = tokio::task::spawn_blocking(move || {
        with_join_confirm_lock(&home_apply, |lock| {
            apply_host_batches_blocking_with_lock(
                &home_apply,
                &identity_apply,
                &host_apply,
                &batches_apply,
                lock,
            )
        })
    })
    .await
    .map_err(|_| JoinError::Transport)??;

    // Push local batches; lock is acquired only around local DB/recovery writes.
    let pushed_batches = push_local_batches(home, identity, transport).await?;

    let home_clear = home.to_path_buf();
    tokio::task::spawn_blocking(move || {
        with_join_confirm_lock(&home_clear, |_lock| clear_join_recovery(&home_clear))
    })
    .await
    .map_err(|_| JoinError::Transport)??;

    Ok(JoinOutcome {
        sas_code: confirmation.sas_code,
        host_device_id,
        pulled_items,
        pushed_batches,
    })
}

/// Joiner-side recovery reconciliation for durable join-confirm state.
///
/// Recovery only touches the host device row when the on-disk recovery record was written by
/// this joiner for the same compared host keys. It never deletes/revokes unrelated device rows.
/// A host-bind intent is identity-safe: same-key existing rows are not reactivated by recovery,
/// and only a row inserted by that intent is revoked.
pub async fn reconcile_pending_join_recovery(
    home: &Path,
    identity: &Arc<Identity>,
    host_pubkeys: &DevicePubkeys,
    transport: &dyn SyncTransport,
) -> Result<(), JoinError> {
    let home_pre = home.to_path_buf();
    let identity_pre = Arc::clone(identity);
    let host_pre = host_pubkeys.clone();
    tokio::task::spawn_blocking(move || {
        with_join_confirm_lock(&home_pre, |lock| {
            reconcile_join_recovery_local_with_lock(&home_pre, &identity_pre, &host_pre, lock)
        })
    })
    .await
    .map_err(|_| JoinError::Transport)??;
    push_pending_local_batches(home, identity, transport).await?;
    Ok(())
}

/// Reconciles any pending join recovery record without requiring caller-supplied host pubkeys.
///
/// Used at startup/daemon paths where parked join state may be absent but recovery intent is
/// present. Host-key verification happens against the recovery record itself; mutations are
/// identity-safe and only touch rows consistent with that record.
pub async fn reconcile_pending_join_recovery_any(
    home: &Path,
    identity: &Arc<Identity>,
    transport: &dyn SyncTransport,
) -> Result<bool, JoinError> {
    let home_pre = home.to_path_buf();
    let identity_pre = Arc::clone(identity);
    let record = tokio::task::spawn_blocking(move || {
        with_join_confirm_lock(&home_pre, |lock| {
            let Some(record) = read_join_recovery(&home_pre)? else {
                return Ok(None);
            };
            let host_pubkeys = DevicePubkeys {
                x25519_recipient: record.host_x25519_recipient.clone(),
                ed25519_pub_b64: record.host_ed25519_pub_b64.clone(),
            };
            reconcile_join_recovery_local_with_lock(&home_pre, &identity_pre, &host_pubkeys, lock)?;
            Ok(Some(record))
        })
    })
    .await
    .map_err(|_| JoinError::Transport)??;
    let Some(record) = record else {
        return Ok(false);
    };
    if record.phase == JoinRecoveryPhase::PushingLocalBatches {
        push_pending_local_batches(home, identity, transport).await?;
    }
    Ok(true)
}

/// Returns true when a durable join recovery record exists.
pub fn has_pending_join_recovery(home: &Path) -> Result<bool, JoinError> {
    Ok(read_join_recovery(home)?.is_some())
}

/// Compatibility wrapper for tests; local mutation only, no network.
#[cfg(test)]
fn apply_host_batches(
    home: &std::path::Path,
    identity: &Identity,
    host_pubkeys: &DevicePubkeys,
    batches: &[VaultSyncV1],
) -> Result<(String, usize, bool), JoinError> {
    with_join_confirm_lock(home, |lock| {
        apply_host_batches_blocking_with_lock(home, identity, host_pubkeys, batches, lock)
    })
}

/// Transport that refuses network access. Used for startup reconciliation where we can only
/// safely resolve host-bind-intent records (local idempotent rollback) and must not replay push.
pub struct NoopJoinTransport;

impl SyncTransport for NoopJoinTransport {
    fn snapshot<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<VaultSyncV1>, JoinError>> + Send + 'a>> {
        Box::pin(async { Err(JoinError::Transport) })
    }

    fn apply<'a>(
        &'a self,
        _batch: &'a VaultSyncV1,
    ) -> Pin<Box<dyn Future<Output = Result<super::device_sync::MergeResult, JoinError>> + Send + 'a>>
    {
        Box::pin(async { Err(JoinError::Transport) })
    }
}

/// Startup-safe reconciliation: resolves bind-intent recovery records without network.
/// PushingLocalBatches is left intact for explicit confirm retry (needs transport).
pub fn reconcile_pending_join_recovery_startup(
    home: &Path,
    identity: &Identity,
) -> Result<bool, JoinError> {
    // Held for the whole call: the record read and the bind-intent rollback must not interleave
    // with another joiner touching the same recovery file.
    let _confirm_lock = acquire_join_confirm_lock(home)?;
    let Some(record) = read_join_recovery(home)? else {
        return Ok(false);
    };
    match record.phase {
        JoinRecoveryPhase::HostBindIntent => {
            let mut store =
                open_authorized_store(home, identity).map_err(|_| JoinError::Transport)?;
            reconcile_bind_intent(&mut store, &record)?;
            clear_join_recovery(home)?;
            Ok(true)
        }
        JoinRecoveryPhase::PushingLocalBatches => Ok(false),
    }
}

/// Local-only recovery under an already-held join-confirm/store lock.
/// Caller must hold join-confirm lock (which holds store lock) for `home`.
fn reconcile_join_recovery_local_with_lock(
    home: &Path,
    identity: &Identity,
    host_pubkeys: &DevicePubkeys,
    _store_lock: &super::store_lock::VaultStoreLockGuard,
) -> Result<(), JoinError> {
    let Some(record) = read_join_recovery(home)? else {
        return Ok(());
    };
    if !record.matches_host(host_pubkeys) {
        return Err(JoinError::Transport);
    }
    match record.phase {
        JoinRecoveryPhase::HostBindIntent => {
            let mut store =
                open_authorized_store(home, identity).map_err(|_| JoinError::Transport)?;
            reconcile_bind_intent(&mut store, &record)?;
            clear_join_recovery(home)
        }
        JoinRecoveryPhase::PushingLocalBatches => Ok(()),
    }
}

async fn push_pending_local_batches(
    home: &Path,
    identity: &Arc<Identity>,
    transport: &dyn SyncTransport,
) -> Result<usize, JoinError> {
    let record = {
        let home = home.to_path_buf();
        tokio::task::spawn_blocking(move || read_join_recovery(&home))
            .await
            .map_err(|_| JoinError::Transport)??
    };
    let Some(record) = record else {
        return Ok(0);
    };
    if record.phase != JoinRecoveryPhase::PushingLocalBatches {
        return Ok(0);
    }
    let pushed = push_local_batches(home, identity, transport).await?;
    let home = home.to_path_buf();
    tokio::task::spawn_blocking(move || {
        with_join_confirm_lock(&home, |_lock| clear_join_recovery(&home))
    })
    .await
    .map_err(|_| JoinError::Transport)??;
    Ok(pushed)
}

fn apply_host_batches_blocking_with_lock(
    home: &std::path::Path,
    identity: &Identity,
    host_pubkeys: &DevicePubkeys,
    batches: &[VaultSyncV1],
    lock: &super::store_lock::VaultStoreLockGuard,
) -> Result<(String, usize, bool), JoinError> {
    let host_device_id = verified_single_sender(host_pubkeys, batches)?;
    let host_added_at = now_seconds().value();
    let mut store = open_authorized_store(home, identity).map_err(|_| JoinError::Transport)?;
    let prebind = observe_prebind_state(&store, &host_device_id, host_pubkeys)?;
    write_join_recovery(
        home,
        &JoinRecoveryRecord::bind_intent(
            host_device_id.clone(),
            host_pubkeys,
            "host".to_owned(),
            host_added_at,
            prebind.clone(),
        ),
    )?;
    let added = bind_verified_host_device(
        &mut store,
        host_pubkeys,
        &host_device_id,
        "host",
        host_added_at,
    )?;
    let local = identity.device_id().to_string();
    let mut pulled = 0;
    for batch in batches {
        match super::device_sync::apply_sync_batch_with_lock(&mut store, &local, batch, lock) {
            Ok(merge) => pulled += merge.written,
            Err(error) => {
                let cleanup = rollback_bind_mutation(
                    &mut store,
                    &host_device_id,
                    host_pubkeys,
                    added,
                    prebind.as_ref(),
                );
                match cleanup {
                    Ok(()) => {
                        let _ = clear_join_recovery(home);
                        return Err(JoinError::from(error));
                    }
                    Err(cleanup_error) => return Err(cleanup_error),
                }
            }
        }
    }
    write_join_recovery(
        home,
        &JoinRecoveryRecord::pushing(host_device_id.clone(), host_pubkeys),
    )?;
    Ok((host_device_id, pulled, added))
}

fn rollback_bind_mutation(
    store: &mut Store<'_>,
    host_device_id: &str,
    host_pubkeys: &DevicePubkeys,
    added: bool,
    prebind: Option<&PrebindDeviceState>,
) -> Result<(), JoinError> {
    if added {
        return revoke_device_row(store, host_device_id);
    }
    let Some(prebind) = prebind else {
        return Ok(());
    };
    if !prebind.same_keys || prebind.revoked_at.is_none() {
        return Ok(());
    }
    let device_id: DeviceId = host_device_id
        .parse()
        .map_err(|_| JoinError::InvalidRecord)?;
    let Some(device) = store
        .get_device(device_id)
        .map_err(|_| JoinError::Transport)?
    else {
        return Ok(());
    };
    let recipient: age::x25519::Recipient = host_pubkeys
        .x25519_recipient
        .parse()
        .map_err(|_| JoinError::InvalidRecord)?;
    let ed25519_pub = <[u8; 32]>::try_from(
        BASE64
            .decode(&host_pubkeys.ed25519_pub_b64)
            .map_err(|_| JoinError::InvalidRecord)?,
    )
    .map_err(|_| JoinError::InvalidRecord)?;
    let same_keys = device.ed25519_pub == ed25519_pub
        && device.x25519_recipient.to_string() == recipient.to_string();
    if same_keys && device.revoked_at.is_none() && device.added_at.value() == prebind.added_at {
        store
            .update_device(&Device {
                revoked_at: prebind.revoked_at.map(UnixSeconds::new),
                ..device
            })
            .map_err(|_| JoinError::Transport)?;
    }
    Ok(())
}

fn observe_prebind_state(
    store: &Store<'_>,
    host_device_id: &str,
    host_pubkeys: &DevicePubkeys,
) -> Result<Option<PrebindDeviceState>, JoinError> {
    let device_id: DeviceId = host_device_id
        .parse()
        .map_err(|_| JoinError::InvalidRecord)?;
    let Some(device) = store
        .get_device(device_id)
        .map_err(|_| JoinError::Transport)?
    else {
        return Ok(None);
    };
    let recipient: age::x25519::Recipient = host_pubkeys
        .x25519_recipient
        .parse()
        .map_err(|_| JoinError::InvalidRecord)?;
    let ed25519_pub = <[u8; 32]>::try_from(
        BASE64
            .decode(&host_pubkeys.ed25519_pub_b64)
            .map_err(|_| JoinError::InvalidRecord)?,
    )
    .map_err(|_| JoinError::InvalidRecord)?;
    Ok(Some(PrebindDeviceState {
        same_keys: device.ed25519_pub == ed25519_pub
            && device.x25519_recipient.to_string() == recipient.to_string(),
        revoked_at: device.revoked_at.map(|value| value.value()),
        added_at: device.added_at.value(),
    }))
}

fn reconcile_bind_intent(
    store: &mut Store<'_>,
    record: &JoinRecoveryRecord,
) -> Result<(), JoinError> {
    let host_pubkeys = DevicePubkeys {
        x25519_recipient: record.host_x25519_recipient.clone(),
        ed25519_pub_b64: record.host_ed25519_pub_b64.clone(),
    };
    let device_id: DeviceId = record
        .host_device_id
        .parse()
        .map_err(|_| JoinError::InvalidRecord)?;
    let Some(device) = store
        .get_device(device_id)
        .map_err(|_| JoinError::Transport)?
    else {
        return Ok(());
    };
    let recipient: age::x25519::Recipient = host_pubkeys
        .x25519_recipient
        .parse()
        .map_err(|_| JoinError::InvalidRecord)?;
    let ed25519_pub = <[u8; 32]>::try_from(
        BASE64
            .decode(&host_pubkeys.ed25519_pub_b64)
            .map_err(|_| JoinError::InvalidRecord)?,
    )
    .map_err(|_| JoinError::InvalidRecord)?;
    let same_keys = device.ed25519_pub == ed25519_pub
        && device.x25519_recipient.to_string() == recipient.to_string();
    if !same_keys {
        return Ok(());
    }
    match &record.prebind {
        None => {
            let inserted_by_intent =
                device.revoked_at.is_none() && device.added_at.value() == record.host_added_at;
            if inserted_by_intent {
                revoke_device_row(store, &record.host_device_id)?;
            }
        }
        Some(prebind) if !prebind.same_keys => {}
        Some(prebind) => {
            let reactivated_by_intent = prebind.revoked_at.is_some()
                && device.revoked_at.is_none()
                && device.added_at.value() == prebind.added_at;
            if reactivated_by_intent {
                store
                    .update_device(&Device {
                        revoked_at: prebind.revoked_at.map(UnixSeconds::new),
                        ..device
                    })
                    .map_err(|_| JoinError::Transport)?;
            }
        }
    }
    Ok(())
}

fn bind_verified_host_device(
    store: &mut Store<'_>,
    host_pubkeys: &DevicePubkeys,
    sender: &str,
    host_name: &str,
    host_added_at: i64,
) -> Result<bool, JoinError> {
    let device_id: DeviceId = sender.parse().map_err(|_| JoinError::InvalidRecord)?;
    let recipient: age::x25519::Recipient = host_pubkeys
        .x25519_recipient
        .parse()
        .map_err(|_| JoinError::InvalidRecord)?;
    let ed25519_pub = <[u8; 32]>::try_from(
        BASE64
            .decode(&host_pubkeys.ed25519_pub_b64)
            .map_err(|_| JoinError::InvalidRecord)?,
    )
    .map_err(|_| JoinError::InvalidRecord)?;
    let existing = store
        .get_device(device_id)
        .map_err(|_| JoinError::Transport)?;
    let Some(device) = existing else {
        store
            .add_device(&Device {
                device_id,
                x25519_recipient: recipient,
                ed25519_pub,
                name: host_name.to_owned(),
                added_at: UnixSeconds::new(host_added_at),
                revoked_at: None,
            })
            .map_err(|_| JoinError::Transport)?;
        return Ok(true);
    };
    let same_keys = device.ed25519_pub == ed25519_pub
        && device.x25519_recipient.to_string() == recipient.to_string();
    if !same_keys {
        return Err(JoinError::InvalidRecord);
    }
    if device.revoked_at.is_some() {
        store
            .update_device(&Device {
                revoked_at: None,
                ..device
            })
            .map_err(|_| JoinError::Transport)?;
    }
    Ok(false)
}

fn revoke_device_row(store: &mut Store<'_>, device_id: &str) -> Result<(), JoinError> {
    let id: DeviceId = device_id.parse().map_err(|_| JoinError::InvalidRecord)?;
    let Some(device) = store.get_device(id).map_err(|_| JoinError::Transport)? else {
        return Ok(());
    };
    if device.revoked_at.is_some() {
        return Ok(());
    }
    store
        .update_device(&Device {
            revoked_at: Some(now_seconds()),
            ..device
        })
        .map_err(|_| JoinError::Transport)?;
    Ok(())
}

fn now_seconds() -> UnixSeconds {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    UnixSeconds::new(i64::try_from(seconds).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device_sync::compute_sas_code;
    use crate::device_sync::SyncItemRecord;
    use keyferryx_core::identity::{load_for_broker, DeviceId, MemoryStore};
    use std::sync::Arc;

    fn identity() -> Identity {
        load_for_broker(&MemoryStore::default(), DeviceId::new()).expect("identity")
    }

    fn join_for(identity: &Identity, nonce: u8) -> VaultDeviceJoinV1 {
        let pubkeys = DevicePubkeys::from_identity(identity);
        VaultDeviceJoinV1 {
            device_id: identity.device_id().to_string(),
            x25519_recipient: pubkeys.x25519_recipient,
            ed25519_pub_b64: pubkeys.ed25519_pub_b64,
            name: "joining laptop".to_owned(),
            session_nonce_b64: BASE64.encode([nonce; JOIN_NONCE_BYTES]),
        }
    }

    /// The whole point: both sides reach the same digits from public inputs alone, without either
    /// being told the other's answer.
    #[test]
    fn joiner_and_host_derive_the_same_code_independently() {
        let joiner = identity();
        let host = identity();
        let join = join_for(&joiner, 7);
        let host_pubkeys = DevicePubkeys::from_identity(&host);
        let nonce = BASE64.decode(&join.session_nonce_b64).unwrap();

        let joiner_code = derive_join_sas(&join, &host_pubkeys).unwrap();
        let host_code = compute_sas_code(&join.pubkeys(), &host_pubkeys, &nonce).unwrap();

        assert_eq!(joiner_code, host_code);
        assert_eq!(joiner_code.len(), 7, "XXX-XXX");
        assert_eq!(joiner_code.as_bytes()[3], b'-');
    }

    #[test]
    fn a_different_nonce_changes_the_code() {
        let joiner = identity();
        let host = identity();
        let host_pubkeys = DevicePubkeys::from_identity(&host);
        let first = derive_join_sas(&join_for(&joiner, 1), &host_pubkeys).unwrap();
        let second = derive_join_sas(&join_for(&joiner, 2), &host_pubkeys).unwrap();
        assert_ne!(first, second);
    }

    /// A relay substituting host keys changes only the joiner's inputs, so the digits diverge and
    /// the user's comparison fails. This is the property the ceremony depends on.
    #[test]
    fn substituted_host_keys_produce_a_different_code() {
        let joiner = identity();
        let real_host = identity();
        let attacker = identity();
        let join = join_for(&joiner, 9);
        let honest = derive_join_sas(&join, &DevicePubkeys::from_identity(&real_host)).unwrap();
        let substituted = derive_join_sas(&join, &DevicePubkeys::from_identity(&attacker)).unwrap();
        assert_ne!(honest, substituted);
    }

    #[test]
    fn a_host_echoing_one_joiner_key_half_is_refused() {
        let joiner = identity();
        let host = identity();
        let join = join_for(&joiner, 4);
        let mut mixed = DevicePubkeys::from_identity(&host);
        mixed.ed25519_pub_b64 = join.ed25519_pub_b64.clone();
        assert_eq!(
            derive_join_sas(&join, &mixed),
            Err(DeviceSyncError::InvalidRecord)
        );
    }

    #[test]
    fn a_host_echoing_the_joiners_own_keys_is_refused() {
        let joiner = identity();
        let join = join_for(&joiner, 3);
        let same = join.pubkeys();
        assert_eq!(
            derive_join_sas(&join, &same),
            Err(DeviceSyncError::InvalidRecord)
        );
    }

    #[test]
    fn confirmation_requires_the_matching_digits_and_never_echoes() {
        let joiner = identity();
        let host = identity();
        let join = join_for(&joiner, 5);
        let host_pubkeys = DevicePubkeys::from_identity(&host);
        let code = derive_join_sas(&join, &host_pubkeys).unwrap();

        assert_eq!(
            confirm_join(&join, &host_pubkeys, "   "),
            Err(JoinError::SasNotConfirmed)
        );
        let wrong = if code == "000-000" {
            "111-111"
        } else {
            "000-000"
        };
        assert_eq!(
            confirm_join(&join, &host_pubkeys, wrong),
            Err(JoinError::SasMismatch)
        );
        let digits: String = code.chars().filter(char::is_ascii_digit).collect();
        let confirmed = confirm_join(&join, &host_pubkeys, &digits).unwrap();
        assert_eq!(confirmed.sas_code, code);
        assert_eq!(confirmed.device_id, join.device_id);
    }

    #[test]
    fn a_host_response_carrying_a_code_is_a_hard_failure() {
        let body = serde_json::json!({
            "hostPubkeys": { "x25519Recipient": "age1x", "ed25519PubB64": "AA==" },
            "sasCode": "123-456"
        });
        assert_eq!(
            parse_host_reply(serde_json::to_vec(&body).unwrap().as_slice()),
            Err(JoinError::HostEchoedSas)
        );
        let nested = serde_json::json!({
            "hostPubkeys": { "x25519Recipient": "age1x", "ed25519PubB64": "AA==", "sas_code": "1" }
        });
        assert_eq!(
            parse_host_reply(serde_json::to_vec(&nested).unwrap().as_slice()),
            Err(JoinError::HostEchoedSas)
        );
    }

    #[test]
    fn bind_host_device_rejects_a_batch_signed_by_a_different_key() {
        let host = identity();
        let attacker = identity();
        let home = tempfile::tempdir().unwrap();
        let mut store =
            Store::open(home.path(), &attacker, &[attacker.recipient()]).expect("store");
        let mut batch = VaultSyncV1 {
            sender_device_id: host.device_id().to_string(),
            items: Vec::new(),
            batch_index: 0,
            total_batches: 1,
            signature_b64: String::new(),
        };
        batch.sign(&attacker).expect("signed by attacker");
        let err = bind_host_device(&mut store, &DevicePubkeys::from_identity(&host), &[batch])
            .unwrap_err();
        assert_eq!(err, JoinError::InvalidReply);
        assert!(store.get_device(host.device_id()).unwrap().is_none());
    }

    #[test]
    fn recovery_record_roundtrip_and_host_binding() {
        let home = tempfile::tempdir().unwrap();
        let host = identity();
        let host_pubkeys = DevicePubkeys::from_identity(&host);
        let record = JoinRecoveryRecord::bind_intent(
            host.device_id().to_string(),
            &host_pubkeys,
            "host".to_owned(),
            1,
            None,
        );
        write_join_recovery(home.path(), &record).unwrap();
        let read = read_join_recovery(home.path()).unwrap().unwrap();
        assert_eq!(read, record);
        assert!(read.matches_host(&host_pubkeys));
        let mut other = DevicePubkeys::from_identity(&identity());
        other.x25519_recipient = host_pubkeys.x25519_recipient.clone();
        assert!(!read.matches_host(&other));
    }

    #[tokio::test]
    async fn reconcile_join_recovery_resumes_pushing_phase() {
        let joiner = Arc::new(identity());
        let host = identity();
        let home = tempfile::tempdir().unwrap();
        Store::open(home.path(), &joiner, &[joiner.recipient()]).expect("joiner store");
        let host_pubkeys = DevicePubkeys::from_identity(&host);
        write_join_recovery(
            home.path(),
            &JoinRecoveryRecord::pushing(host.device_id().to_string(), &host_pubkeys),
        )
        .unwrap();

        #[derive(Default)]
        struct CountingTransport(std::sync::Mutex<usize>);
        impl SyncTransport for CountingTransport {
            fn snapshot<'a>(
                &'a self,
            ) -> Pin<Box<dyn Future<Output = Result<Vec<VaultSyncV1>, JoinError>> + Send + 'a>>
            {
                Box::pin(async { Ok(Vec::new()) })
            }
            fn apply<'a>(
                &'a self,
                _batch: &'a VaultSyncV1,
            ) -> Pin<Box<dyn Future<Output = Result<MergeResult, JoinError>> + Send + 'a>>
            {
                *self.0.lock().unwrap() += 1;
                Box::pin(async {
                    Ok(MergeResult {
                        written: 0,
                        skipped: 0,
                    })
                })
            }
        }

        let transport = CountingTransport::default();
        reconcile_join_recovery(home.path(), &joiner, &host_pubkeys, &transport)
            .await
            .unwrap();
        assert!(read_join_recovery(home.path()).unwrap().is_none());
    }

    #[tokio::test]
    async fn reconcile_join_recovery_rolls_back_new_host_for_bind_intent_phase() {
        let joiner = Arc::new(identity());
        let host = identity();
        let home = tempfile::tempdir().unwrap();
        let mut store =
            Store::open(home.path(), &joiner, &[joiner.recipient()]).expect("joiner store");
        let host_pubkeys = DevicePubkeys::from_identity(&host);
        let _ = bind_verified_host_device(
            &mut store,
            &host_pubkeys,
            &host.device_id().to_string(),
            "host",
            1,
        )
        .unwrap();
        drop(store);
        write_join_recovery(
            home.path(),
            &JoinRecoveryRecord::bind_intent(
                host.device_id().to_string(),
                &host_pubkeys,
                "host".to_owned(),
                1,
                None,
            ),
        )
        .unwrap();

        struct NoopTransport;
        impl SyncTransport for NoopTransport {
            fn snapshot<'a>(
                &'a self,
            ) -> Pin<Box<dyn Future<Output = Result<Vec<VaultSyncV1>, JoinError>> + Send + 'a>>
            {
                Box::pin(async { Ok(Vec::new()) })
            }
            fn apply<'a>(
                &'a self,
                _batch: &'a VaultSyncV1,
            ) -> Pin<Box<dyn Future<Output = Result<MergeResult, JoinError>> + Send + 'a>>
            {
                Box::pin(async {
                    Ok(MergeResult {
                        written: 0,
                        skipped: 0,
                    })
                })
            }
        }

        reconcile_join_recovery(home.path(), &joiner, &host_pubkeys, &NoopTransport)
            .await
            .unwrap();
        let store = Store::open(home.path(), &joiner, &[joiner.recipient()]).expect("reopen");
        let row = store.get_device(host.device_id()).unwrap();
        assert!(
            row.is_none() || row.as_ref().and_then(|device| device.revoked_at).is_some(),
            "bind-intent recovery must not leave an active phantom host"
        );
        assert!(read_join_recovery(home.path()).unwrap().is_none());
    }

    #[tokio::test]
    async fn reconcile_join_recovery_revokes_host_inserted_after_bind_intent_without_prebind() {
        let joiner = Arc::new(identity());
        let host = identity();
        let home = tempfile::tempdir().unwrap();
        Store::open(home.path(), &joiner, &[joiner.recipient()]).expect("joiner store");
        let host_pubkeys = DevicePubkeys::from_identity(&host);
        write_join_recovery(
            home.path(),
            &JoinRecoveryRecord::bind_intent(
                host.device_id().to_string(),
                &host_pubkeys,
                "host".to_owned(),
                42,
                None,
            ),
        )
        .unwrap();
        let mut store =
            Store::open(home.path(), &joiner, &[joiner.recipient()]).expect("reopen store");
        let _ = bind_verified_host_device(
            &mut store,
            &host_pubkeys,
            &host.device_id().to_string(),
            "host",
            42,
        )
        .unwrap();
        drop(store);

        struct NoopTransport;
        impl SyncTransport for NoopTransport {
            fn snapshot<'a>(
                &'a self,
            ) -> Pin<Box<dyn Future<Output = Result<Vec<VaultSyncV1>, JoinError>> + Send + 'a>>
            {
                Box::pin(async { Ok(Vec::new()) })
            }
            fn apply<'a>(
                &'a self,
                _batch: &'a VaultSyncV1,
            ) -> Pin<Box<dyn Future<Output = Result<MergeResult, JoinError>> + Send + 'a>>
            {
                Box::pin(async {
                    Ok(MergeResult {
                        written: 0,
                        skipped: 0,
                    })
                })
            }
        }

        reconcile_join_recovery(home.path(), &joiner, &host_pubkeys, &NoopTransport)
            .await
            .unwrap();
        let store = Store::open(home.path(), &joiner, &[joiner.recipient()]).expect("reopen");
        let row = store.get_device(host.device_id()).unwrap().expect("device");
        assert!(
            row.revoked_at.is_some(),
            "post-intent inserted host must not remain active after recovery"
        );
        assert!(read_join_recovery(home.path()).unwrap().is_none());
    }

    #[tokio::test]
    async fn reconcile_join_recovery_revokes_host_reactivated_after_bind_intent_with_prebind() {
        let joiner = Arc::new(identity());
        let host = identity();
        let home = tempfile::tempdir().unwrap();
        let mut store =
            Store::open(home.path(), &joiner, &[joiner.recipient()]).expect("joiner store");
        let host_pubkeys = DevicePubkeys::from_identity(&host);
        store
            .add_device(&Device {
                device_id: host.device_id(),
                x25519_recipient: host_pubkeys.x25519_recipient.parse().unwrap(),
                ed25519_pub: BASE64
                    .decode(&host_pubkeys.ed25519_pub_b64)
                    .unwrap()
                    .try_into()
                    .unwrap(),
                name: "host".to_owned(),
                added_at: UnixSeconds::new(7),
                revoked_at: Some(UnixSeconds::new(8)),
            })
            .unwrap();
        drop(store);
        write_join_recovery(
            home.path(),
            &JoinRecoveryRecord::bind_intent(
                host.device_id().to_string(),
                &host_pubkeys,
                "host".to_owned(),
                99,
                Some(PrebindDeviceState {
                    same_keys: true,
                    revoked_at: Some(8),
                    added_at: 7,
                }),
            ),
        )
        .unwrap();
        let mut store =
            Store::open(home.path(), &joiner, &[joiner.recipient()]).expect("reopen store");
        let existing = store.get_device(host.device_id()).unwrap().unwrap();
        store
            .update_device(&Device {
                revoked_at: None,
                ..existing
            })
            .unwrap();
        drop(store);

        struct NoopTransport;
        impl SyncTransport for NoopTransport {
            fn snapshot<'a>(
                &'a self,
            ) -> Pin<Box<dyn Future<Output = Result<Vec<VaultSyncV1>, JoinError>> + Send + 'a>>
            {
                Box::pin(async { Ok(Vec::new()) })
            }
            fn apply<'a>(
                &'a self,
                _batch: &'a VaultSyncV1,
            ) -> Pin<Box<dyn Future<Output = Result<MergeResult, JoinError>> + Send + 'a>>
            {
                Box::pin(async {
                    Ok(MergeResult {
                        written: 0,
                        skipped: 0,
                    })
                })
            }
        }

        reconcile_join_recovery(home.path(), &joiner, &host_pubkeys, &NoopTransport)
            .await
            .unwrap();
        let store = Store::open(home.path(), &joiner, &[joiner.recipient()]).expect("reopen");
        let row = store.get_device(host.device_id()).unwrap().expect("device");
        assert_eq!(row.revoked_at.map(|value| value.value()), Some(8));
        assert!(read_join_recovery(home.path()).unwrap().is_none());
    }

    #[tokio::test]
    async fn reconcile_join_recovery_bind_intent_is_idempotent_for_existing_same_key_host() {
        let joiner = Arc::new(identity());
        let host = identity();
        let home = tempfile::tempdir().unwrap();
        let mut store =
            Store::open(home.path(), &joiner, &[joiner.recipient()]).expect("joiner store");
        let host_pubkeys = DevicePubkeys::from_identity(&host);
        store
            .add_device(&Device {
                device_id: host.device_id(),
                x25519_recipient: host_pubkeys.x25519_recipient.parse().unwrap(),
                ed25519_pub: BASE64
                    .decode(&host_pubkeys.ed25519_pub_b64)
                    .unwrap()
                    .try_into()
                    .unwrap(),
                name: "host".to_owned(),
                added_at: UnixSeconds::new(1),
                revoked_at: Some(UnixSeconds::new(2)),
            })
            .unwrap();
        drop(store);
        write_join_recovery(
            home.path(),
            &JoinRecoveryRecord::bind_intent(
                host.device_id().to_string(),
                &host_pubkeys,
                "host".to_owned(),
                1,
                Some(PrebindDeviceState {
                    same_keys: true,
                    revoked_at: Some(2),
                    added_at: 1,
                }),
            ),
        )
        .unwrap();

        struct NoopTransport;
        impl SyncTransport for NoopTransport {
            fn snapshot<'a>(
                &'a self,
            ) -> Pin<Box<dyn Future<Output = Result<Vec<VaultSyncV1>, JoinError>> + Send + 'a>>
            {
                Box::pin(async { Ok(Vec::new()) })
            }
            fn apply<'a>(
                &'a self,
                _batch: &'a VaultSyncV1,
            ) -> Pin<Box<dyn Future<Output = Result<MergeResult, JoinError>> + Send + 'a>>
            {
                Box::pin(async {
                    Ok(MergeResult {
                        written: 0,
                        skipped: 0,
                    })
                })
            }
        }

        reconcile_join_recovery(home.path(), &joiner, &host_pubkeys, &NoopTransport)
            .await
            .unwrap();
        let store = Store::open(home.path(), &joiner, &[joiner.recipient()]).expect("reopen");
        let row = store.get_device(host.device_id()).unwrap().expect("device");
        assert!(
            row.revoked_at.is_some(),
            "recovery must not reactivate an existing same-key host row"
        );
        assert!(read_join_recovery(home.path()).unwrap().is_none());
    }

    #[tokio::test]
    async fn reconcile_join_recovery_refuses_mismatched_host_keys() {
        let joiner = Arc::new(identity());
        let host = identity();
        let other = identity();
        let home = tempfile::tempdir().unwrap();
        Store::open(home.path(), &joiner, &[joiner.recipient()]).expect("joiner store");
        let host_pubkeys = DevicePubkeys::from_identity(&host);
        let other_pubkeys = DevicePubkeys::from_identity(&other);
        write_join_recovery(
            home.path(),
            &JoinRecoveryRecord::pushing(host.device_id().to_string(), &host_pubkeys),
        )
        .unwrap();

        struct NoopTransport;
        impl SyncTransport for NoopTransport {
            fn snapshot<'a>(
                &'a self,
            ) -> Pin<Box<dyn Future<Output = Result<Vec<VaultSyncV1>, JoinError>> + Send + 'a>>
            {
                Box::pin(async { Ok(Vec::new()) })
            }
            fn apply<'a>(
                &'a self,
                _batch: &'a VaultSyncV1,
            ) -> Pin<Box<dyn Future<Output = Result<MergeResult, JoinError>> + Send + 'a>>
            {
                Box::pin(async {
                    Ok(MergeResult {
                        written: 0,
                        skipped: 0,
                    })
                })
            }
        }

        let err = reconcile_join_recovery(home.path(), &joiner, &other_pubkeys, &NoopTransport)
            .await
            .unwrap_err();
        assert_eq!(err, JoinError::Transport);
        assert!(read_join_recovery(home.path()).unwrap().is_some());
    }

    #[test]
    fn apply_host_batches_rolls_back_a_newly_added_host_on_apply_failure() {
        let joiner = identity();
        let host = identity();
        let home = tempfile::tempdir().unwrap();
        let host_pubkeys = DevicePubkeys::from_identity(&host);
        Store::open(home.path(), &joiner, &[joiner.recipient()]).expect("joiner store");
        let mut batch = VaultSyncV1 {
            sender_device_id: host.device_id().to_string(),
            items: vec![SyncItemRecord {
                id: "not-a-uuid".to_owned(),
                version: 1,
                updated_at: 1,
                deleted: false,
                blob_b64: BASE64.encode([1, 2, 3]),
                writer_device_id: host.device_id().to_string(),
                signature_b64: String::new(),
                tombstone_blob_b64: None,
                tombstone_signature_b64: None,
            }],
            batch_index: 0,
            total_batches: 1,
            signature_b64: String::new(),
        };
        batch.sign(&host).expect("signed by host");
        let err = apply_host_batches(home.path(), &joiner, &host_pubkeys, &[batch]).unwrap_err();
        assert_eq!(err, JoinError::InvalidRecord);
        let store = Store::open(home.path(), &joiner, &[joiner.recipient()]).expect("reopen");
        let row = store.get_device(host.device_id()).unwrap();
        assert!(
            row.is_none() || row.as_ref().and_then(|device| device.revoked_at).is_some(),
            "a failed apply must not leave an active phantom host"
        );
    }

    #[tokio::test]
    async fn complete_join_records_recovery_when_push_fails() {
        let joiner = Arc::new(identity());
        let host = identity();
        let home = tempfile::tempdir().unwrap();
        let host_pubkeys = DevicePubkeys::from_identity(&host);
        // The joiner owns one item, so completing the join has something to push. With an empty
        // vault there is no batch to send and the failing push transport is never called.
        Store::open(home.path(), &joiner, &[joiner.recipient()])
            .expect("joiner store")
            .add(&keyferryx_core::store::Item {
                id: keyferryx_core::store::ItemId::new(),
                kind: keyferryx_core::store::ItemKind::ApiKey,
                title: "joiner-local".to_owned(),
                username: None,
                secret: keyferryx_core::store::SecretString::new("joiner-secret".to_owned()),
                origin: None,
                fields: std::collections::BTreeMap::new(),
                tags: Vec::new(),
                totp: None,
            })
            .expect("joiner item");
        let join = join_for(&joiner, 21);
        let code = derive_join_sas(&join, &host_pubkeys).unwrap();
        let mut batch = VaultSyncV1 {
            sender_device_id: host.device_id().to_string(),
            items: Vec::new(),
            batch_index: 0,
            total_batches: 1,
            signature_b64: String::new(),
        };
        batch.sign(&host).expect("signed");

        struct SnapshotThenFailPush {
            batches: Vec<VaultSyncV1>,
        }
        impl SyncTransport for SnapshotThenFailPush {
            fn snapshot<'a>(
                &'a self,
            ) -> Pin<Box<dyn Future<Output = Result<Vec<VaultSyncV1>, JoinError>> + Send + 'a>>
            {
                let batches = self.batches.clone();
                Box::pin(async move { Ok(batches) })
            }
            fn apply<'a>(
                &'a self,
                _batch: &'a VaultSyncV1,
            ) -> Pin<Box<dyn Future<Output = Result<MergeResult, JoinError>> + Send + 'a>>
            {
                Box::pin(async { Err(JoinError::Transport) })
            }
        }

        let err = complete_join(
            home.path(),
            &joiner,
            &join,
            &host_pubkeys,
            &code,
            &SnapshotThenFailPush {
                batches: vec![batch],
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err, JoinError::Transport);
        let recovery = read_join_recovery(home.path())
            .unwrap()
            .expect("recovery record");
        assert_eq!(recovery.phase, JoinRecoveryPhase::PushingLocalBatches);
        assert_eq!(recovery.host_device_id, host.device_id().to_string());
        assert!(recovery.matches_host(&host_pubkeys));
    }

    #[test]
    fn a_host_response_with_only_public_keys_parses() {
        let host = identity();
        let pubkeys = DevicePubkeys::from_identity(&host);
        let body = serde_json::to_vec(&serde_json::json!({ "hostPubkeys": pubkeys })).unwrap();
        let reply = parse_host_reply(&body).unwrap();
        assert_eq!(reply.host_pubkeys, pubkeys);
    }

    #[test]
    fn an_oversized_or_malformed_reply_is_refused_before_parsing() {
        let big = vec![b'{'; JOIN_REPLY_MAX_BYTES + 1];
        assert_eq!(parse_host_reply(&big), Err(JoinError::InvalidReply));
        assert_eq!(parse_host_reply(b"not json"), Err(JoinError::InvalidReply));
        assert_eq!(
            parse_host_reply(br#"{"hostPubkeys":{}}"#),
            Err(JoinError::InvalidReply)
        );
    }

    #[test]
    fn names_are_bounded_before_they_reach_a_presence_prompt() {
        let joiner = identity();
        assert_eq!(
            prepare_join(&joiner, "   "),
            Err(DeviceSyncError::InvalidRecord)
        );
        assert_eq!(
            prepare_join(&joiner, &"x".repeat(MAX_JOIN_NAME_LEN + 1)),
            Err(DeviceSyncError::InvalidRecord)
        );
        let prepared = prepare_join(&joiner, "  MacBook  ").unwrap();
        assert_eq!(prepared.name, "MacBook");
        assert_eq!(prepared.device_id, joiner.device_id().to_string());
        assert_eq!(
            BASE64.decode(&prepared.session_nonce_b64).unwrap().len(),
            JOIN_NONCE_BYTES
        );
    }

    /// A transport that records what it was asked to send, so the send path is exercised without
    /// a socket. It answers the documented shape and nothing else.
    struct RecordingTransport {
        reply: HostJoinReply,
        sent: std::sync::Mutex<Vec<VaultDeviceJoinV1>>,
    }

    impl JoinTransport for RecordingTransport {
        fn send_join<'a>(
            &'a self,
            join: &'a VaultDeviceJoinV1,
        ) -> Pin<Box<dyn Future<Output = Result<HostJoinReply, JoinError>> + Send + 'a>> {
            Box::pin(async move {
                self.sent.lock().unwrap().push(join.clone());
                Ok(self.reply.clone())
            })
        }
    }

    #[tokio::test]
    async fn the_send_path_derives_locally_from_what_the_host_answered() {
        let joiner = identity();
        let host = identity();
        let host_pubkeys = DevicePubkeys::from_identity(&host);
        let join = join_for(&joiner, 11);
        let transport = Arc::new(RecordingTransport {
            reply: HostJoinReply {
                host_pubkeys: host_pubkeys.clone(),
            },
            sent: std::sync::Mutex::new(Vec::new()),
        });

        let reply = transport.send_join(&join).await.unwrap();
        assert_eq!(reply.host_pubkeys, host_pubkeys);
        assert_eq!(
            transport.sent.lock().unwrap().as_slice(),
            std::slice::from_ref(&join)
        );

        let code = derive_join_sas(&join, &reply.host_pubkeys).unwrap();
        let nonce = BASE64.decode(&join.session_nonce_b64).unwrap();
        assert_eq!(
            code,
            compute_sas_code(&join.pubkeys(), &host_pubkeys, &nonce).unwrap()
        );
    }

    /// The decisive check: drive the *real* host path (`request_device_join` stores the join and
    /// derives the code the host screen would show), then confirm the joiner's own derivation is
    /// the same digits. Neither side is given the other's answer.
    #[test]
    fn the_real_host_path_and_the_joiner_agree_on_the_digits() {
        use crate::device_sync::{pending_device_join, request_device_join};
        use keyferryx_core::store::Store;

        let joiner = identity();
        let host = identity();
        let home = tempfile::tempdir().unwrap();
        let host_pubkeys = DevicePubkeys::from_identity(&host);

        let mut store = Store::open(home.path(), &host, &[host.recipient()]).expect("host store");
        let join = prepare_join(&joiner, "iPhone").unwrap();
        let host_derived =
            request_device_join(home.path(), &mut store, join.clone(), &host_pubkeys)
                .expect("host records the join");
        let stored = pending_device_join(&store)
            .expect("pending join readable")
            .expect("a join is pending");

        let joiner_derived = derive_join_sas(&join, &host_pubkeys).unwrap();
        assert_eq!(joiner_derived, host_derived);
        assert_eq!(stored.sas_code, host_derived);

        let confirmed = confirm_join(&join, &host_pubkeys, &host_derived).unwrap();
        assert_eq!(confirmed.sas_code, joiner_derived);
        assert_eq!(
            confirm_join(&join, &host_pubkeys, "not-the-code"),
            Err(JoinError::SasMismatch)
        );
    }
}
