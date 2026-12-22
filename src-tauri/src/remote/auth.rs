use base64::{engine::general_purpose::STANDARD, Engine as _};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use parking_lot::{Mutex, MutexGuard, RwLock};
use rand::{distributions::Alphanumeric, Rng};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineIdentity {
    pub machine_id: String,
    pub display_name: String,
    /// Standard base64 encoded 32-byte verifying key.
    pub public_key: String,
    /// Standard base64 encoded 32-byte signing key seed; never send to the relay.
    pub private_key: String,
}

/// The one directory holding this machine's remote identity.
///
/// The GUI/daemon gateway and the `ferryx pair` CLI must resolve the SAME file, or
/// the machine presents two different Ed25519 keypairs depending on which entry
/// point ran first, and the relay sees them as competing owners of one machine ID.
/// This previously returned `FERRYX_DATA_DIR` itself while every other resolver
/// (main.rs `remote_state_dir`/`remote_auth_manager`, state.rs
/// `resolve_remote_data_dir`) appended `remote`, so the identity split into
/// `<data>/identity.json` and `<data>/remote/identity.json`. It also skipped the
/// Windows `LOCALAPPDATA` location those resolvers use.
pub(crate) fn canonical_identity_dir() -> Result<PathBuf, String> {
    canonical_remote_dir().ok_or_else(|| "Cannot resolve machine identity directory".to_string())
}

#[cfg(test)]
thread_local! {
    /// Replaces the remote-state directory on the current test thread.
    pub(crate) static TEST_REMOTE_DIR: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Shared `<data>/remote` resolution used by every remote-state path.
pub(crate) fn canonical_remote_dir() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(dir) = TEST_REMOTE_DIR.with(|dir| dir.borrow().clone()) {
        return Some(dir);
    }
    resolve_canonical_remote_dir(|variable| std::env::var_os(variable))
}

/// Environment-injectable form of [`canonical_remote_dir`] so the resolution can be
/// asserted without mutating process-wide environment state from tests.
pub(crate) fn resolve_canonical_remote_dir<F>(lookup: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<std::ffi::OsString>,
{
    if let Some(base) = lookup("FERRYX_DATA_DIR") {
        return Some(PathBuf::from(base).join("remote"));
    }
    #[cfg(windows)]
    {
        lookup("LOCALAPPDATA")
            .map(|base| PathBuf::from(base).join("Ferryx").join("remote"))
            .or_else(|| {
                lookup("USERPROFILE").map(|base| PathBuf::from(base).join(".ferryx").join("remote"))
            })
    }
    #[cfg(not(windows))]
    {
        lookup("HOME")
            .or_else(|| lookup("USERPROFILE"))
            .map(|base| PathBuf::from(base).join(".ferryx").join("remote"))
    }
}

/// The pairing auth store, resolved through the same directory as the identity.
///
/// This previously duplicated the resolution and omitted the Windows LOCALAPPDATA
/// location the gateway and CLI use, so on Windows PairingCoordinator's auth store
/// (`relay_client.rs`) diverged from the state directory everything else reads.
pub(crate) fn canonical_auth_path() -> Option<PathBuf> {
    canonical_remote_dir().map(|base| base.join("remote-auth.json"))
}

pub fn load_or_generate_machine_identity(base_dir: &Path) -> Result<MachineIdentity, String> {
    let path = base_dir.join("identity.json");
    match std::fs::read(&path) {
        Ok(bytes) => {
            return serde_json::from_slice(&bytes)
                .map_err(|error| format!("Failed to parse machine identity: {error}"));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Failed to read machine identity: {error}")),
    }

    let key = SigningKey::generate(&mut rand::rngs::OsRng);
    let mut hostname = std::process::Command::new("hostname");
    // Also compiled into the push harness, which has no `crate::util`.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut hostname, 0x0800_0000); // CREATE_NO_WINDOW
    let display_name = hostname
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|name| name.trim().to_string())
        // Linux `hostname` prints "(none)" when no hostname was ever set (containers, bare VMs).
        .filter(|name| !name.is_empty() && name != "(none)")
        .unwrap_or_else(|| "Ferryx machine".to_string());
    let identity = MachineIdentity {
        machine_id: uuid::Uuid::new_v4().to_string(),
        display_name,
        public_key: STANDARD.encode(key.verifying_key().to_bytes()),
        private_key: STANDARD.encode(key.to_bytes()),
    };
    write_private_json(&path, &identity)
        .map_err(|error| format!("Failed to persist machine identity: {error}"))?;
    Ok(identity)
}

pub fn sign_challenge(
    identity: &MachineIdentity,
    nonce: &str,
    timestamp: u64,
) -> Result<String, String> {
    sign_message(identity, &format!("{nonce}:{timestamp}"))
}

pub fn sign_control_challenge(
    identity: &MachineIdentity,
    audience: &str,
    nonce: &str,
    timestamp: u64,
) -> Result<String, String> {
    sign_message(
        identity,
        &format!(
            "ferryx-control-v1:{}:{audience}:{nonce}:{timestamp}",
            identity.machine_id
        ),
    )
}

pub const ACCOUNT_ENROLL_DOMAIN: &str = "ferryx-account-enroll-v1";

pub fn enrollment_code_hash(code: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(code.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn sign_account_enrollment(
    identity: &MachineIdentity,
    account_origin: &str,
    enrollment_code_hash: &str,
    nonce: &str,
    timestamp: u64,
) -> Result<String, String> {
    sign_message(
        identity,
        &account_enrollment_message(
            &identity.machine_id,
            account_origin,
            enrollment_code_hash,
            nonce,
            timestamp,
        ),
    )
}

pub fn verify_account_enrollment(
    public_key: &str,
    machine_id: &str,
    account_origin: &str,
    enrollment_code_hash: &str,
    nonce: &str,
    timestamp: u64,
    signature: &str,
) -> bool {
    verify_message(
        public_key,
        &account_enrollment_message(
            machine_id,
            account_origin,
            enrollment_code_hash,
            nonce,
            timestamp,
        ),
        signature,
    )
}

fn account_enrollment_message(
    machine_id: &str,
    account_origin: &str,
    enrollment_code_hash: &str,
    nonce: &str,
    timestamp: u64,
) -> String {
    format!(
        "{ACCOUNT_ENROLL_DOMAIN}:{machine_id}:{account_origin}:{enrollment_code_hash}:{nonce}:{timestamp}"
    )
}

pub fn verify_control_challenge(
    public_key: &str,
    machine_id: &str,
    audience: &str,
    nonce: &str,
    timestamp: u64,
    signature: &str,
) -> bool {
    verify_message(
        public_key,
        &format!("ferryx-control-v1:{machine_id}:{audience}:{nonce}:{timestamp}"),
        signature,
    )
}

fn sign_message(identity: &MachineIdentity, message: &str) -> Result<String, String> {
    let seed: [u8; 32] = STANDARD
        .decode(&identity.private_key)
        .map_err(|error| format!("Invalid machine private key encoding: {error}"))?
        .try_into()
        .map_err(|_| "Machine private key must contain 32 bytes".to_string())?;
    let signature = SigningKey::from_bytes(&seed).sign(message.as_bytes());
    Ok(STANDARD.encode(signature.to_bytes()))
}

pub fn verify_machine_signature(
    public_key_b64: &str,
    nonce: &str,
    timestamp: u64,
    signature_b64: &str,
) -> bool {
    verify_message(
        public_key_b64,
        &format!("{nonce}:{timestamp}"),
        signature_b64,
    )
}

/// True when `public_key_b64` is a usable base64 Ed25519 verifying key. Used to reject
/// a persisted ownership record that could never authenticate anything.
pub(crate) fn is_valid_public_key(public_key_b64: &str) -> bool {
    STANDARD
        .decode(public_key_b64)
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .is_some_and(|bytes| VerifyingKey::from_bytes(&bytes).is_ok())
}

fn verify_message(public_key_b64: &str, message: &str, signature_b64: &str) -> bool {
    let Ok(bytes) = STANDARD.decode(public_key_b64) else {
        return false;
    };
    let Ok(bytes) = <[u8; 32]>::try_from(bytes) else {
        return false;
    };
    let Ok(key) = VerifyingKey::from_bytes(&bytes) else {
        return false;
    };
    let Ok(bytes) = STANDARD.decode(signature_b64) else {
        return false;
    };
    let Ok(signature) = Signature::from_slice(&bytes) else {
        return false;
    };
    key.verify_strict(message.as_bytes(), &signature).is_ok()
}

const PAIRING_EXPIRY: Duration = Duration::from_secs(60);

fn pairing_code_default_lifetime() -> Duration {
    PAIRING_EXPIRY
}

fn pairing_code_lifetime(access_scope: DeviceAccessScope) -> Duration {
    if matches!(access_scope, DeviceAccessScope::Machine) {
        Duration::from_secs(600)
    } else {
        PAIRING_EXPIRY
    }
}
/// Failed attempts one source may spend while its budget window is open.
const PAIRING_FAILURE_BUDGET: u32 = 5;
/// Failed attempts all sources together may spend while the window is open, so
/// rotating source addresses cannot multiply the guesses against one code.
const PAIRING_GLOBAL_FAILURE_CEILING: u32 = 50;
/// The longest lifetime any pairing code can have (machine scope).
const LONGEST_PAIRING_LIFETIME: Duration = Duration::from_secs(600);
/// Budget key for in-process callers that have no network peer (CLI approval, tests).
const LOCAL_PAIRING_SOURCE: &str = "local";
const LAST_SEEN_PERSIST_INTERVAL: Duration = Duration::from_secs(60);
pub const DEVICE_IDLE_EXPIRY_SECS: u64 = 30 * 24 * 60 * 60;
/// Absolute lifetime of one device bearer token, on top of the idle expiry above.
pub const TOKEN_ABSOLUTE_LIFETIME_SECS: u64 = 90 * 24 * 60 * 60;
/// A token used within this window before its absolute expiry is rotated transparently.
pub const TOKEN_ROTATION_WINDOW_SECS: u64 = 7 * 24 * 60 * 60;
/// How long an expired token is kept so it can still be refused with `TokenExpired` rather than
/// an indistinguishable `Unauthorized`; after that it is pruned with the rest of the store.
const EXPIRED_TOKEN_RETENTION_SECS: u64 = 30 * 24 * 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DevicePermission {
    View,
    Control,
}

/// Owner-issued authority, independent of mirror input permission.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DeviceAccessScope {
    #[default]
    Mirror,
    Machine,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub permission: DevicePermission,
    #[serde(default)]
    pub access_scope: DeviceAccessScope,
    pub created_at: u64,
    pub last_seen_at: u64,
    /// Always `false` for a live device: revoking deletes the device outright.
    /// Retained so stores written by older builds, which tombstoned devices
    /// instead of removing them, can be pruned on load.
    #[serde(default)]
    pub revoked: bool,
    #[serde(default)]
    pub installation_id: Option<String>,
    #[serde(default)]
    pub attach_public_key: Option<String>,
    /// Machine id of an enrolled machine of this account that this credential was issued to,
    /// as the account service vouched in the sealed grant offer (the requester signed the
    /// grant request with its enrolled machine key). `None` for every phone, web and
    /// manually paired device. Read only through the same-account peer rule
    /// (`agent_control_service::machine_peer_permitted`): the machine-to-machine supervisor routes
    /// (`agent_control_service::http_machine_peer`), the owner frames of the machine events socket
    /// (`/api/v1/events`) and the driver lease calls of paired browser commands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_machine_id: Option<String>,
    /// Set only when this device was created by exchanging an SSH login grant
    /// (`AuthManager::issue_ssh_login_grant`). Absent in older files, which read as false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ssh_login_grant: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(from = "PersistedPairingCode")]
struct PairingCode {
    _code: String,
    #[serde(serialize_with = "persisted_instant::serialize")]
    created_at: Instant,
    default_permission: DevicePermission,
    #[serde(default)]
    access_scope: DeviceAccessScope,
    #[serde(default = "pairing_code_default_lifetime")]
    lifetime: Duration,
    #[serde(default)]
    approved_token: Option<String>,
    #[serde(default)]
    attach_public_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account_machine_id: Option<String>,
    /// An SSH login grant; its exchanged device carries `DeviceInfo::ssh_login_grant`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ssh_login_grant: bool,
}

/// Issue time of one bearer token and the token it was rotated to, if any.
///
/// Stores written before tokens carried an issue time have no entry; such a token is stamped on
/// its first use after upgrade, so already-paired devices start their 90-day lifetime then
/// instead of being refused.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenMeta {
    issued_at: u64,
    #[serde(default)]
    successor: Option<String>,
}

impl TokenMeta {
    fn issued(now: u64) -> Self {
        Self {
            issued_at: now,
            successor: None,
        }
    }
}

fn token_expired(issued_at: u64, now: u64) -> bool {
    now.saturating_sub(issued_at) >= TOKEN_ABSOLUTE_LIFETIME_SECS
}

fn token_in_rotation_window(issued_at: u64, now: u64) -> bool {
    let age = now.saturating_sub(issued_at);
    (TOKEN_ABSOLUTE_LIFETIME_SECS - TOKEN_ROTATION_WINDOW_SECS..TOKEN_ABSOLUTE_LIFETIME_SECS)
        .contains(&age)
}

fn mint_bearer_token() -> String {
    rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(64)
        .map(char::from)
        .collect()
}

/// On-disk form of a [`PairingCode`]: `created_at` is wall-clock time since the unix epoch.
#[derive(Deserialize)]
struct PersistedPairingCode {
    _code: String,
    created_at: Duration,
    default_permission: DevicePermission,
    #[serde(default)]
    access_scope: DeviceAccessScope,
    #[serde(default = "pairing_code_default_lifetime")]
    lifetime: Duration,
    #[serde(default)]
    approved_token: Option<String>,
    #[serde(default)]
    attach_public_key: Option<String>,
    #[serde(default)]
    account_machine_id: Option<String>,
    #[serde(default)]
    ssh_login_grant: bool,
}

impl From<PersistedPairingCode> for PairingCode {
    /// Re-anchors a loaded code at the load instant with only its remaining lifetime, so its
    /// wall-clock deadline is kept exactly: a code already past it (or stamped in the future
    /// by a skewed clock) loads expired. No `Instant` is subtracted, so a fresh boot whose
    /// monotonic clock is younger than the code cannot underflow.
    fn from(persisted: PersistedPairingCode) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let remaining = now
            .checked_sub(persisted.created_at)
            .map_or(Duration::ZERO, |age| persisted.lifetime.saturating_sub(age));
        Self {
            _code: persisted._code,
            created_at: Instant::now(),
            default_permission: persisted.default_permission,
            access_scope: persisted.access_scope,
            lifetime: remaining,
            approved_token: persisted.approved_token,
            attach_public_key: persisted.attach_public_key,
            account_machine_id: persisted.account_machine_id,
            ssh_login_grant: persisted.ssh_login_grant,
        }
    }
}

// Preserve monotonic expiry in-process while storing portable wall-clock timestamps.
mod persisted_instant {
    use super::*;

    pub fn serialize<S: serde::Serializer>(
        instant: &Instant,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let created = std::time::SystemTime::now()
            .checked_sub(instant.elapsed())
            .unwrap_or(std::time::UNIX_EPOCH)
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        created.serialize(serializer)
    }
}

// Stores a monotonic deadline as a wall-clock one so it survives a daemon restart.
mod persisted_deadline {
    use super::*;

    fn unix_now() -> Duration {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
    }

    pub fn serialize<S: serde::Serializer>(
        deadline: &Option<Instant>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        deadline
            .map(|deadline| unix_now() + deadline.saturating_duration_since(Instant::now()))
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Instant>, D::Error> {
        let deadline = Option::<Duration>::deserialize(deserializer)?;
        let now = unix_now();
        Ok(deadline.map(|deadline| {
            Instant::now() + deadline.saturating_sub(now).min(LONGEST_PAIRING_LIFETIME)
        }))
    }
}

/// Failed pairing attempts, counted per source and in total.
///
/// The window stays open until every code that was live while it was open has
/// expired, so a 600 s machine code is covered for its whole lifetime instead of
/// getting a fresh budget every 60 s. It is persisted with the pairing codes so a
/// daemon restart does not reset it.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairingFailureBudget {
    #[serde(default, with = "persisted_deadline")]
    closes_at: Option<Instant>,
    #[serde(default)]
    per_source: HashMap<String, u32>,
    #[serde(default)]
    total: u32,
}

impl PairingFailureBudget {
    fn expire(&mut self, now: Instant) {
        if self.closes_at.is_none_or(|closes_at| now >= closes_at) {
            *self = Self::default();
        }
    }

    /// Failed attempts `source` may still spend before it is rate limited: its own
    /// budget, capped by what the global ceiling has left.
    fn remaining(&self, source: &str, now: Instant) -> u32 {
        if self.closes_at.is_none_or(|closes_at| now >= closes_at) {
            return PAIRING_FAILURE_BUDGET;
        }
        let own = self.per_source.get(source).copied().unwrap_or(0);
        PAIRING_FAILURE_BUDGET
            .saturating_sub(own)
            .min(PAIRING_GLOBAL_FAILURE_CEILING.saturating_sub(self.total))
    }

    fn admits(&self, source: &str) -> bool {
        self.total < PAIRING_GLOBAL_FAILURE_CEILING
            && self.per_source.get(source).copied().unwrap_or(0) < PAIRING_FAILURE_BUDGET
    }

    /// Combines two views of the same budget (memory and disk) without losing a
    /// failure either one recorded, e.g. when a persist failed.
    fn merge(&mut self, mut other: Self, now: Instant) {
        self.expire(now);
        other.expire(now);
        self.closes_at = self.closes_at.max(other.closes_at);
        self.total = self.total.max(other.total);
        for (source, count) in other.per_source {
            let entry = self.per_source.entry(source).or_default();
            *entry = (*entry).max(count);
        }
    }
}

#[derive(Default)]
struct PairingWindow {
    codes: HashMap<String, PairingCode>,
    /// When expired codes were last pruned; pruning runs at most every 60 s.
    started_at: Option<Instant>,
    failures: PairingFailureBudget,
}

impl PairingWindow {
    fn refresh(&mut self, now: Instant) {
        if self
            .started_at
            .is_none_or(|start| now.saturating_duration_since(start) >= PAIRING_EXPIRY)
        {
            self.codes.retain(|_, pairing| {
                now.saturating_duration_since(pairing.created_at) < pairing.lifetime
            });
            self.started_at = Some(now);
        }
        self.failures.expire(now);
    }

    /// Keeps an open budget window open until every currently live code expires.
    fn extend_budget(&mut self, now: Instant) {
        let latest = self
            .codes
            .values()
            .map(|pairing| pairing.created_at + pairing.lifetime)
            .filter(|expiry| *expiry > now)
            .max()
            .unwrap_or(now + PAIRING_EXPIRY);
        self.failures.closes_at = Some(self.failures.closes_at.map_or(latest, |c| c.max(latest)));
    }

    /// A code issued while the budget is open joins the window instead of resetting it.
    fn note_issued(&mut self, now: Instant) {
        if self.failures.total > 0 {
            self.extend_budget(now);
        }
    }

    fn record_failure(&mut self, source: &str, now: Instant) {
        self.extend_budget(now);
        *self
            .failures
            .per_source
            .entry(source.to_owned())
            .or_default() += 1;
        self.failures.total += 1;
    }

    /// Lookup, failure accounting and single-use consumption share one lock, so
    /// no concurrent request can spend the same budget slot or the same code.
    fn take_code(
        &mut self,
        code: &str,
        source: &str,
        now: Instant,
    ) -> Result<PairingCode, AuthError> {
        // Look the code up before pruning, so a known code past its lifetime is reported as
        // expired rather than as an unknown code.
        let known_expired = self.codes.get(code).is_some_and(|pairing| {
            now.saturating_duration_since(pairing.created_at) >= pairing.lifetime
        });
        self.refresh(now);
        if !self.failures.admits(source) {
            return Err(AuthError::PairingRateLimited);
        }
        let Some(pairing) = self.codes.remove(code) else {
            self.record_failure(source, now);
            return Err(if known_expired {
                AuthError::ExpiredPairingCode
            } else {
                AuthError::InvalidPairingCode
            });
        };
        if now.saturating_duration_since(pairing.created_at) >= pairing.lifetime {
            self.record_failure(source, now);
            return Err(AuthError::ExpiredPairingCode);
        }
        Ok(pairing)
    }
}

/// The failure-budget key for a pairing attempt from `source`.
///
/// IPv6 peers are grouped by /64, the smallest block one client typically controls.
fn pairing_source_key(source: Option<IpAddr>) -> String {
    match source.map(|ip| ip.to_canonical()) {
        None => LOCAL_PAIRING_SOURCE.to_owned(),
        Some(IpAddr::V4(ip)) => ip.to_string(),
        Some(IpAddr::V6(ip)) => {
            let s = ip.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedAuthState {
    devices: HashMap<String, DeviceInfo>,
    tokens: HashMap<String, String>,
    #[serde(default)]
    pairing_codes: HashMap<String, PairingCode>,
    #[serde(default)]
    token_meta: HashMap<String, TokenMeta>,
    #[serde(default)]
    pairing_failures: PairingFailureBudget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FileFingerprint {
    Missing,
    Present {
        len: u64,
        modified: SystemTime,
        #[cfg(unix)]
        dev: u64,
        #[cfg(unix)]
        ino: u64,
        #[cfg(unix)]
        changed: (i64, i64),
    },
}

impl FileFingerprint {
    fn read(path: &Path) -> std::io::Result<Self> {
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::Missing),
            Err(error) => return Err(error),
        };
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        Ok(Self::Present {
            len: metadata.len(),
            modified: metadata.modified()?,
            #[cfg(unix)]
            dev: metadata.dev(),
            #[cfg(unix)]
            ino: metadata.ino(),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    fn reusable(&self) -> bool {
        // Without inode identity, allow coarse filesystem timestamps to settle.
        #[cfg(not(unix))]
        if let Self::Present { modified, .. } = self {
            return modified
                .elapsed()
                .is_ok_and(|age| age >= Duration::from_secs(1));
        }
        true
    }
}

#[derive(Clone)]
pub struct AuthManager {
    pairing_window: Arc<RwLock<PairingWindow>>,
    transaction: Arc<Mutex<()>>,
    validation: Arc<RwLock<()>>,
    devices: Arc<RwLock<HashMap<String, DeviceInfo>>>,
    /// Device Bearer Tokens: long-lived credentials issued to paired remote
    /// control clients. Maps token -> owning device id.
    tokens: Arc<RwLock<HashMap<String, String>>>,
    /// Issue time and rotation successor per device bearer token.
    token_meta: Arc<RwLock<HashMap<String, TokenMeta>>>,
    /// Machine Tokens: credentials used by the local daemon to authenticate
    /// its reverse tunnel connection to the relay. Distinct tier from device
    /// bearer tokens; a machine token identifies the host, not a paired
    /// remote-control device, and is never handed out via pairing.
    machine_tokens: Arc<RwLock<std::collections::HashSet<String>>>,
    revocations: Arc<RwLock<HashMap<String, tokio::sync::watch::Sender<bool>>>>,
    /// Called with the device id after a revocation is durable, so stores keyed by device id
    /// (push subscriptions) drop that device's records too.
    revocation_hooks: Arc<RwLock<Vec<RevocationHook>>>,
    persistence_path: Option<PathBuf>,
    loaded_fingerprint: Arc<RwLock<Option<FileFingerprint>>>,
    last_persisted_at: Arc<RwLock<Instant>>,
    #[cfg(test)]
    reload_count: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    injected_snapshot_failure: Arc<std::sync::atomic::AtomicBool>,
    /// Test clock in unix seconds; zero means the real clock.
    #[cfg(test)]
    clock: Arc<std::sync::atomic::AtomicU64>,
}

pub type RevocationHook = Arc<dyn Fn(&str) + Send + Sync>;

impl Default for AuthManager {
    fn default() -> Self {
        Self::new()
    }
}

impl AuthManager {
    pub fn new() -> Self {
        Self::with_persistence(None)
    }

    pub fn with_persistence(persistence_path: Option<PathBuf>) -> Self {
        let before = persistence_path
            .as_deref()
            .and_then(|path| FileFingerprint::read(path).ok());
        let mut loaded_fingerprint = None;
        let mut persisted = match persistence_path.as_deref().map(load_persisted_auth) {
            Some(Ok(state)) => {
                let after = persistence_path
                    .as_deref()
                    .and_then(|path| FileFingerprint::read(path).ok());
                if before == after {
                    loaded_fingerprint = after;
                }
                state.unwrap_or_default()
            }
            Some(Err(err)) => {
                tracing::error!("failed to load persisted auth state: {err}");
                PersistedAuthState::default()
            }
            None => PersistedAuthState::default(),
        };
        prune_revoked_and_idle_devices(&mut persisted, unix_now());
        Self {
            pairing_window: Arc::new(RwLock::new(PairingWindow {
                codes: persisted.pairing_codes,
                failures: persisted.pairing_failures,
                ..PairingWindow::default()
            })),
            transaction: Arc::new(Mutex::new(())),
            validation: Arc::new(RwLock::new(())),
            devices: Arc::new(RwLock::new(persisted.devices)),
            tokens: Arc::new(RwLock::new(persisted.tokens)),
            token_meta: Arc::new(RwLock::new(persisted.token_meta)),
            machine_tokens: Arc::new(RwLock::new(std::collections::HashSet::new())),
            revocations: Arc::new(RwLock::new(HashMap::new())),
            revocation_hooks: Arc::new(RwLock::new(Vec::new())),
            persistence_path,
            loaded_fingerprint: Arc::new(RwLock::new(loaded_fingerprint)),
            last_persisted_at: Arc::new(RwLock::new(Instant::now())),
            #[cfg(test)]
            reload_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            injected_snapshot_failure: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(test)]
            clock: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// Wall-clock unix seconds, overridable in tests.
    fn now(&self) -> u64 {
        #[cfg(test)]
        {
            let injected = self.clock.load(std::sync::atomic::Ordering::SeqCst);
            if injected != 0 {
                return injected;
            }
        }
        unix_now()
    }

    #[cfg(test)]
    pub(crate) fn set_test_clock(&self, unix_secs: u64) {
        self.clock
            .store(unix_secs, std::sync::atomic::Ordering::SeqCst);
    }

    /// Generates a new Machine Token authenticating this daemon's reverse
    /// tunnel connection to the relay. Distinct from Device Bearer Tokens:
    /// it identifies the machine itself, not a paired remote-control device,
    /// and is not subject to pairing-code exchange or device revocation.
    pub fn generate_machine_token(&self) -> String {
        let token: String = rand::thread_rng()
            .sample_iter(&Alphanumeric)
            .take(64)
            .map(char::from)
            .collect();
        self.machine_tokens.write().insert(token.clone());
        token
    }

    /// Validates a Machine Token presented by the daemon when establishing
    /// a reverse tunnel to the relay. Never matches Device Bearer Tokens or
    /// Pairing PINs; each credential tier is checked against its own store.
    pub fn validate_machine_token(&self, token: &str) -> Result<(), AuthError> {
        if self.machine_tokens.read().contains(token) {
            Ok(())
        } else {
            Err(AuthError::Unauthorized)
        }
    }

    /// Revokes a previously generated Machine Token so it can no longer
    /// authenticate reverse tunnel connections.
    pub fn revoke_machine_token(&self, token: &str) -> bool {
        self.machine_tokens.write().remove(token)
    }

    pub fn create_pairing_code(&self, default_permission: DevicePermission) -> String {
        self.issue_pairing_code(default_permission, DeviceAccessScope::Mirror)
    }

    pub(crate) fn create_scoped_pairing_code(
        &self,
        default_permission: DevicePermission,
        access_scope: DeviceAccessScope,
    ) -> Result<String, MachineGrantError> {
        validate_machine_grant(default_permission, access_scope)?;
        Ok(self.issue_pairing_code(default_permission, access_scope))
    }

    fn issue_pairing_code(
        &self,
        default_permission: DevicePermission,
        access_scope: DeviceAccessScope,
    ) -> String {
        let _transaction = self.begin_transaction().ok();
        let pin: u32 = rand::thread_rng().gen_range(100_000..=999_999);
        let code = format!("{pin:06}");

        let mut window = self.pairing_window.write();
        let now = Instant::now();
        window.refresh(now);
        window.codes.insert(
            code.clone(),
            PairingCode {
                _code: code.clone(),
                created_at: now,
                default_permission,
                access_scope,
                lifetime: pairing_code_lifetime(access_scope),
                approved_token: None,
                attach_public_key: None,
                account_machine_id: None,
                ssh_login_grant: false,
            },
        );
        window.note_issued(now);
        drop(window);
        self.persist_best_effort();
        code
    }

    /// Installs the relay capability in the same single-use authority as local PINs.
    #[cfg(test)]
    pub(crate) fn register_pairing_capability(&self, token: &str) {
        self.register_pairing_capability_with_permission(token, DevicePermission::Control);
    }

    /// Registers a relay pairing capability that issues exactly `permission`.
    ///
    /// The permission must travel with the capability: `exchange_pairing_code` copies
    /// it onto the issued device, so defaulting to Control here would silently upgrade
    /// a caller that asked for View.
    #[cfg(test)]
    pub(crate) fn register_pairing_capability_with_permission(
        &self,
        token: &str,
        permission: DevicePermission,
    ) {
        self.issue_pairing_capability(
            token,
            permission,
            DeviceAccessScope::Mirror,
            None,
            None,
            false,
        );
    }

    pub(crate) fn register_scoped_pairing_capability(
        &self,
        token: &str,
        permission: DevicePermission,
        access_scope: DeviceAccessScope,
    ) -> Result<(), MachineGrantError> {
        validate_machine_grant(permission, access_scope)?;
        self.issue_pairing_capability(token, permission, access_scope, None, None, false);
        Ok(())
    }

    /// Test form of [`Self::register_account_machine_capability`] with no account machine.
    #[cfg(test)]
    pub(crate) fn register_scoped_pairing_capability_with_attach(
        &self,
        token: &str,
        permission: DevicePermission,
        access_scope: DeviceAccessScope,
        attach_public_key: Option<String>,
    ) -> Result<(), MachineGrantError> {
        validate_machine_grant(permission, access_scope)?;
        self.issue_pairing_capability(
            token,
            permission,
            access_scope,
            attach_public_key,
            None,
            false,
        );
        Ok(())
    }

    /// [`Self::register_scoped_pairing_capability`] with an attach key, for an account grant the
    /// account service vouched was requested by `account_machine_id`, an enrolled machine of
    /// this account. The device it issues carries that id in [`DeviceInfo::account_machine_id`].
    pub(crate) fn register_account_machine_capability(
        &self,
        token: &str,
        permission: DevicePermission,
        access_scope: DeviceAccessScope,
        attach_public_key: Option<String>,
        account_machine_id: Option<String>,
    ) -> Result<(), MachineGrantError> {
        validate_machine_grant(permission, access_scope)?;
        self.issue_pairing_capability(
            token,
            permission,
            access_scope,
            attach_public_key,
            account_machine_id,
            false,
        );
        Ok(())
    }

    fn issue_pairing_capability(
        &self,
        token: &str,
        permission: DevicePermission,
        access_scope: DeviceAccessScope,
        attach_public_key: Option<String>,
        account_machine_id: Option<String>,
        ssh_login_grant: bool,
    ) {
        let _transaction = self.begin_transaction().ok();
        let mut window = self.pairing_window.write();
        let now = Instant::now();
        window.refresh(now);
        window.codes.insert(
            token.to_owned(),
            PairingCode {
                _code: token.to_owned(),
                created_at: now,
                default_permission: permission,
                access_scope,
                lifetime: pairing_code_lifetime(access_scope),
                approved_token: None,
                attach_public_key,
                account_machine_id,
                ssh_login_grant,
            },
        );
        window.note_issued(now);
        drop(window);
        self.persist_best_effort();
    }

    /// Mints the machine grant a caller earns by logging in to this machine over SSH.
    ///
    /// The SSH login is the credential: only a process of this OS user reaches the daemon's owner
    /// socket (0700 runtime dir, uid-checked by the client before connecting), and the daemon
    /// serves this only on that local transport. The grant is the same single-use, 600 s
    /// machine-scope capability an account grant issues, bound to `attach_public_key`, so the
    /// gateway's Noise IK attach admits exactly that client key until the capability is exchanged
    /// or expires. Returns the capability token.
    pub(crate) fn issue_ssh_login_grant(
        &self,
        attach_public_key: &str,
    ) -> Result<String, InvalidAttachKey> {
        let attach_public_key = attach_public_key.trim();
        if !STANDARD
            .decode(attach_public_key)
            .is_ok_and(|bytes| bytes.len() == 32)
        {
            return Err(InvalidAttachKey);
        }
        let token = mint_bearer_token();
        self.issue_pairing_capability(
            &token,
            DevicePermission::Control,
            DeviceAccessScope::Machine,
            Some(attach_public_key.to_owned()),
            None,
            true,
        );
        Ok(token)
    }

    pub(crate) fn cancel_pairing_capability(&self, token: &str) {
        let _transaction = self.begin_transaction().ok();
        self.pairing_window.write().codes.remove(token);
        self.persist_best_effort();
    }

    pub fn exchange_pairing_code(
        &self,
        code: &str,
        device_name: &str,
    ) -> Result<(String, DeviceInfo), AuthError> {
        self.exchange_pairing_code_with_installation(code, device_name, None)
    }

    pub fn exchange_pairing_code_with_installation(
        &self,
        code: &str,
        device_name: &str,
        installation_id: Option<&str>,
    ) -> Result<(String, DeviceInfo), AuthError> {
        self.exchange_pairing_code_from(code, device_name, installation_id, None, None)
    }

    /// Exchanges a pairing code on behalf of the network peer `source`.
    ///
    /// Each source spends its own failure budget, so one guessing client cannot
    /// lock out another; a global ceiling still caps all sources together.
    /// `None` is an in-process caller without a peer.
    ///
    /// `attach_public_key` is the client's attach key. It is kept only for a machine-scope code
    /// that does not already carry one (an account grant binds its own), and only when it is a
    /// well-formed 32-byte key.
    pub fn exchange_pairing_code_from(
        &self,
        code: &str,
        device_name: &str,
        installation_id: Option<&str>,
        attach_public_key: Option<&str>,
        source: Option<IpAddr>,
    ) -> Result<(String, DeviceInfo), AuthError> {
        self.exchange_pairing_code_at(
            code,
            device_name,
            installation_id,
            attach_public_key,
            &pairing_source_key(source),
            Instant::now(),
        )
    }

    /// Failed pairing attempts the network peer `source` may still make before it
    /// is rate limited, so a client can tell its user how many guesses are left.
    pub fn pairing_attempts_remaining_from(&self, source: Option<IpAddr>) -> u32 {
        self.pairing_window
            .read()
            .failures
            .remaining(&pairing_source_key(source), Instant::now())
    }

    /// The device a re-pair with this `installationId` may take over: only one whose bound
    /// attach key equals the new pairing's (both absent included). A device id carries remote vault
    /// pins and sealed-lease addressing, so a fresh PIN with a guessed installation id must not
    /// inherit a device bound to another key, or bind a key to a keyless one; that exchange gets a
    /// new device instead. Requiring the exact key also makes the match unique among duplicates.
    fn reusable_installation_device(
        &self,
        installation_id: Option<&str>,
        attach_public_key: Option<&str>,
    ) -> Option<DeviceInfo> {
        let installation_id = installation_id?;
        self.devices
            .read()
            .values()
            .find(|device| {
                device.installation_id.as_deref() == Some(installation_id)
                    && device.attach_public_key.as_deref() == attach_public_key
            })
            .cloned()
    }

    /// Spends one attempt from `source` against the budget, persisting any failure
    /// so a restart cannot reset it.
    fn take_pairing_code(
        &self,
        code: &str,
        source: &str,
        now: Instant,
    ) -> Result<PairingCode, AuthError> {
        let taken = self.pairing_window.write().take_code(code, source, now);
        if matches!(
            taken,
            Err(AuthError::InvalidPairingCode | AuthError::ExpiredPairingCode)
        ) {
            self.persist_best_effort();
        }
        taken
    }

    fn exchange_pairing_code_at(
        &self,
        code: &str,
        device_name: &str,
        installation_id: Option<&str>,
        attach_public_key: Option<&str>,
        source: &str,
        now: Instant,
    ) -> Result<(String, DeviceInfo), AuthError> {
        let _transaction = self.begin_transaction()?;
        let mut pairing = self.take_pairing_code(code, source, now)?;
        if pairing.attach_public_key.is_none() && pairing.access_scope == DeviceAccessScope::Machine
        {
            pairing.attach_public_key = attach_public_key
                .map(str::trim)
                .filter(|key| STANDARD.decode(key).is_ok_and(|bytes| bytes.len() == 32))
                .map(str::to_owned);
        }

        let trimmed_name = device_name.trim();
        let effective_name = if trimmed_name.is_empty() {
            "Remote Device".to_string()
        } else {
            trimmed_name.chars().take(100).collect()
        };

        let effective_installation_id = installation_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        let now = self.now();

        if let Some(token) = pairing.approved_token.clone() {
            let existing_device = self.reusable_installation_device(
                effective_installation_id.as_deref(),
                pairing.attach_public_key.as_deref(),
            );

            let info = if let Some(existing) = existing_device {
                if let Some(cli_dev_id) = self.tokens.read().get(&token).cloned() {
                    if cli_dev_id != existing.id {
                        self.devices.write().remove(&cli_dev_id);
                    }
                }
                self.tokens.write().retain(|_, owner| owner != &existing.id);
                self.tokens
                    .write()
                    .insert(token.clone(), existing.id.clone());

                let updated = DeviceInfo {
                    id: existing.id.clone(),
                    name: effective_name,
                    permission: pairing.default_permission,
                    created_at: existing.created_at,
                    access_scope: pairing.access_scope,
                    last_seen_at: now,
                    revoked: false,
                    installation_id: effective_installation_id,
                    attach_public_key: pairing.attach_public_key.clone(),
                    account_machine_id: pairing.account_machine_id.clone(),
                    ssh_login_grant: pairing.ssh_login_grant,
                };
                self.devices
                    .write()
                    .insert(existing.id.clone(), updated.clone());
                updated
            } else {
                let dev_id = self.tokens.read().get(&token).cloned();
                if let Some(dev_id) = dev_id {
                    let mut devices = self.devices.write();
                    if let Some(dev) = devices.get_mut(&dev_id) {
                        dev.name = effective_name;
                        dev.installation_id = effective_installation_id;
                        dev.last_seen_at = now;
                        dev.clone()
                    } else {
                        drop(devices);
                        return Err(AuthError::Unauthorized);
                    }
                } else {
                    return Err(AuthError::Unauthorized);
                }
            };

            if let Err(err) = self.persist_durable() {
                if let Some(path) = self.persistence_path.as_deref() {
                    if let Ok(Some(mut state)) = load_persisted_auth(path) {
                        prune_revoked_and_idle_devices(&mut state, self.now());
                        *self.devices.write() = state.devices;
                        *self.tokens.write() = state.tokens;
                        *self.token_meta.write() = state.token_meta;
                    }
                }
                self.pairing_window
                    .write()
                    .codes
                    .insert(code.to_string(), pairing);
                return Err(err);
            }
            return Ok((token, info));
        }

        let existing_device = self.reusable_installation_device(
            effective_installation_id.as_deref(),
            pairing.attach_public_key.as_deref(),
        );

        let token = mint_bearer_token();

        let (device_id, created_at) = match &existing_device {
            Some(existing) => (existing.id.clone(), existing.created_at),
            None => (uuid::Uuid::new_v4().to_string(), now),
        };

        if existing_device.is_some() {
            self.tokens.write().retain(|_, owner| owner != &device_id);
        }

        let info = DeviceInfo {
            id: device_id.clone(),
            name: effective_name,
            permission: pairing.default_permission,
            created_at,
            access_scope: pairing.access_scope,
            last_seen_at: now,
            revoked: false,
            installation_id: effective_installation_id,
            attach_public_key: pairing.attach_public_key.clone(),
            account_machine_id: pairing.account_machine_id.clone(),
            ssh_login_grant: pairing.ssh_login_grant,
        };

        self.devices.write().insert(device_id.clone(), info.clone());
        self.tokens.write().insert(token.clone(), device_id.clone());
        self.token_meta
            .write()
            .insert(token.clone(), TokenMeta::issued(now));
        if let Err(err) = self.persist_durable() {
            self.devices.write().remove(&device_id);
            self.tokens.write().remove(&token);
            self.token_meta.write().remove(&token);
            if let Some(path) = self.persistence_path.as_deref() {
                if let Ok(Some(mut state)) = load_persisted_auth(path) {
                    prune_revoked_and_idle_devices(&mut state, self.now());
                    *self.devices.write() = state.devices;
                    *self.tokens.write() = state.tokens;
                    *self.token_meta.write() = state.token_meta;
                }
            }
            self.pairing_window
                .write()
                .codes
                .insert(code.to_string(), pairing);
            return Err(err);
        }
        Ok((token, info))
    }

    /// Approves a pairing PIN from a headless/CLI context (e.g. `ferryx pair approve <pin>`).
    /// Persists an approved device and its bearer token with the PIN so a remote
    /// client can retrieve that same token in a single-use exchange.
    pub fn approve_pairing_code_cli(&self, code: &str) -> Result<DeviceInfo, AuthError> {
        if code.len() != 6 || !code.chars().all(|c| c.is_ascii_digit()) {
            return Err(AuthError::InvalidPairingCode);
        }

        let _transaction = self.begin_transaction()?;
        // The CLI operator is local; it spends the in-process budget.
        let mut pairing = self.take_pairing_code(code, LOCAL_PAIRING_SOURCE, Instant::now())?;

        if let Some(token) = &pairing.approved_token {
            let device_id = self.tokens.read().get(token).cloned();
            let info = device_id.and_then(|id| self.devices.read().get(&id).cloned());
            self.pairing_window
                .write()
                .codes
                .insert(code.to_string(), pairing);
            return info.ok_or(AuthError::Unauthorized);
        }

        let device_id = uuid::Uuid::new_v4().to_string();
        let token = mint_bearer_token();

        let now = self.now();
        let info = DeviceInfo {
            id: device_id.clone(),
            name: "cli-paired-device".to_string(),
            permission: pairing.default_permission,
            created_at: now,
            access_scope: pairing.access_scope,
            last_seen_at: now,
            revoked: false,
            installation_id: None,
            attach_public_key: pairing.attach_public_key.clone(),
            account_machine_id: pairing.account_machine_id.clone(),
            ssh_login_grant: pairing.ssh_login_grant,
        };

        self.devices.write().insert(device_id.clone(), info.clone());
        self.tokens.write().insert(token.clone(), device_id.clone());
        self.token_meta
            .write()
            .insert(token.clone(), TokenMeta::issued(now));
        pairing.approved_token = Some(token.clone());
        self.pairing_window
            .write()
            .codes
            .insert(code.to_string(), pairing.clone());
        if let Err(err) = self.persist_durable() {
            self.devices.write().remove(&device_id);
            self.tokens.write().remove(&token);
            self.token_meta.write().remove(&token);
            if let Some(path) = self.persistence_path.as_deref() {
                if let Ok(Some(mut state)) = load_persisted_auth(path) {
                    prune_revoked_and_idle_devices(&mut state, self.now());
                    *self.devices.write() = state.devices;
                    *self.tokens.write() = state.tokens;
                    *self.token_meta.write() = state.token_meta;
                }
            }
            pairing.approved_token = None;
            self.pairing_window
                .write()
                .codes
                .insert(code.to_string(), pairing);
            return Err(err);
        }
        Ok(info)
    }

    pub fn validate_token(&self, token: &str) -> Result<DeviceInfo, AuthError> {
        // Keep transactions from changing the maps during a fast validation.
        let validation = self.validation.read();
        let loaded = self.loaded_fingerprint.read();
        let unchanged = match self.persistence_path.as_deref() {
            None => true,
            Some(path) => loaded.as_ref().is_some_and(|fingerprint| {
                fingerprint.reusable()
                    && FileFingerprint::read(path).as_ref().ok() == Some(fingerprint)
                    // A failed snapshot write can leave a durable revocation without
                    // changing the JSON file. Never bypass that fail-closed journal.
                    && matches!(std::fs::metadata(revocation_journal_path(path)),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            }),
        };
        if unchanged && self.last_persisted_at.read().elapsed() < LAST_SEEN_PERSIST_INTERVAL {
            let tokens = self.tokens.read();
            let device_id = tokens.get(token).ok_or(AuthError::Unauthorized)?;
            let issued_at = self.token_meta.read().get(token).map(|meta| meta.issued_at);
            if let Some(issued_at) = issued_at {
                let now = self.now();
                if token_expired(issued_at, now) {
                    return Err(AuthError::TokenExpired);
                }
                let devices = self.devices.read();
                let device = devices.get(device_id).ok_or(AuthError::Unauthorized)?;
                if device.revoked
                    || now.saturating_sub(device.last_seen_at) > DEVICE_IDLE_EXPIRY_SECS
                {
                    return Err(AuthError::Unauthorized);
                }
                if now <= device.last_seen_at {
                    return Ok(device.clone());
                }
                drop(devices);
                let mut devices = self.devices.write();
                let device = devices.get_mut(device_id).ok_or(AuthError::Unauthorized)?;
                if now > device.last_seen_at {
                    device.last_seen_at = now;
                }
                return Ok(device.clone());
            }
        }
        drop(loaded);
        drop(validation);
        let transaction = self.begin_transaction()?;
        let Some(device_id) = self.tokens.read().get(token).cloned() else {
            *self.loaded_fingerprint.write() = transaction.reloaded_fingerprint;
            return Err(AuthError::Unauthorized);
        };

        let now = self.now();
        let issued_at = self.token_meta.read().get(token).map(|meta| meta.issued_at);
        if issued_at.is_some_and(|issued_at| token_expired(issued_at, now)) {
            *self.loaded_fingerprint.write() = transaction.reloaded_fingerprint;
            return Err(AuthError::TokenExpired);
        }
        let result = {
            let mut devices = self.devices.write();
            devices.get_mut(&device_id).and_then(|device| {
                if now.saturating_sub(device.last_seen_at) > DEVICE_IDLE_EXPIRY_SECS {
                    return None;
                }
                device.last_seen_at = now;
                Some(device.clone())
            })
        };
        let Some(result) = result else {
            *self.loaded_fingerprint.write() = transaction.reloaded_fingerprint;
            return Err(AuthError::Unauthorized);
        };

        // A token from a store that predates issue times starts its lifetime now, durably.
        let stamped = issued_at.is_none();
        if stamped {
            self.token_meta
                .write()
                .insert(token.to_owned(), TokenMeta::issued(now));
        }
        let should_persist =
            stamped || self.last_persisted_at.read().elapsed() >= LAST_SEEN_PERSIST_INTERVAL;
        if should_persist {
            self.persist_best_effort();
        } else {
            *self.loaded_fingerprint.write() = transaction.reloaded_fingerprint;
        }

        Ok(result)
    }

    /// Persistent validation includes filesystem metadata even on the fast path.
    pub async fn validate_token_async(
        self: &Arc<Self>,
        token: &str,
    ) -> Result<DeviceInfo, AuthError> {
        if self.persistence_path.is_none() {
            return self.validate_token(token);
        }
        let manager = Arc::clone(self);
        let token = token.to_owned();
        tokio::task::spawn_blocking(move || manager.validate_token(&token))
            .await
            .map_err(|error| {
                AuthError::Storage(format!("auth validation worker failed: {error}"))
            })?
    }

    /// Cheap in-memory check: is this token inside the last week of its absolute lifetime?
    /// No store transaction is taken, so callers can ask on every request.
    pub fn token_near_expiry(&self, token: &str) -> bool {
        let now = self.now();
        self.token_meta
            .read()
            .get(token)
            .is_some_and(|meta| token_in_rotation_window(meta.issued_at, now))
    }

    /// Cheap in-memory check: is this a device token this manager issued and still holds?
    pub fn token_is_known(&self, token: &str) -> bool {
        self.tokens.read().contains_key(token)
    }

    /// Cheap in-memory check: has this known token reached its absolute lifetime?
    pub fn token_is_expired(&self, token: &str) -> bool {
        let now = self.now();
        self.token_meta
            .read()
            .get(token)
            .is_some_and(|meta| token_expired(meta.issued_at, now))
    }

    /// Rotates a live token that is inside the rotation window and returns the token the client
    /// should switch to. The presented token stays valid until its own absolute expiry, so a
    /// client that misses the answer can retry; a repeated call returns the same successor rather
    /// than minting another. `None` when the token is not eligible (unknown, idle, outside the
    /// window, or already expired, which `validate_token` refuses on its own).
    pub fn rotate_if_near_expiry(&self, token: &str) -> Result<Option<String>, AuthError> {
        if !self.token_near_expiry(token) {
            return Ok(None);
        }
        let _transaction = self.begin_transaction()?;
        let now = self.now();
        let Some(meta) = self.token_meta.read().get(token).cloned() else {
            return Ok(None);
        };
        if !token_in_rotation_window(meta.issued_at, now) {
            return Ok(None);
        }
        let Some(device_id) = self.tokens.read().get(token).cloned() else {
            return Ok(None);
        };
        let live = self.devices.read().get(&device_id).is_some_and(|device| {
            !device.revoked && now.saturating_sub(device.last_seen_at) <= DEVICE_IDLE_EXPIRY_SECS
        });
        if !live {
            return Ok(None);
        }
        if let Some(successor) = meta
            .successor
            .filter(|successor| self.tokens.read().get(successor) == Some(&device_id))
        {
            return Ok(Some(successor));
        }
        let fresh = mint_bearer_token();
        self.tokens.write().insert(fresh.clone(), device_id);
        {
            let mut metas = self.token_meta.write();
            metas.insert(fresh.clone(), TokenMeta::issued(now));
            if let Some(presented) = metas.get_mut(token) {
                presented.successor = Some(fresh.clone());
            }
        }
        if let Err(err) = self.persist_durable() {
            self.tokens.write().remove(&fresh);
            let mut metas = self.token_meta.write();
            metas.remove(&fresh);
            if let Some(presented) = metas.get_mut(token) {
                presented.successor = None;
            }
            return Err(err);
        }
        Ok(Some(fresh))
    }

    pub fn device_for_attach_key(&self, attach_public_key: &str) -> Option<DeviceInfo> {
        let key = attach_public_key.trim();
        if key.is_empty() {
            return None;
        }
        let now = unix_now();
        self.devices
            .read()
            .values()
            .find(|device| {
                !device.revoked
                    && now.saturating_sub(device.last_seen_at) <= DEVICE_IDLE_EXPIRY_SECS
                    && device.attach_public_key.as_deref() == Some(key)
            })
            .cloned()
    }

    pub fn device_for_attach_key_bytes(&self, attach_public_key: &[u8]) -> Option<DeviceInfo> {
        self.device_for_attach_key(&STANDARD.encode(attach_public_key))
    }

    pub fn live_pairing_capability_accepts_attach_key(&self, attach_public_key_b64: &str) -> bool {
        let key = attach_public_key_b64.trim();
        if key.is_empty() {
            return false;
        }
        let mut window = self.pairing_window.write();
        let now = Instant::now();
        window.refresh(now);
        window.codes.values().any(|pairing| {
            now.saturating_duration_since(pairing.created_at) < pairing.lifetime
                && pairing.attach_public_key.as_deref().map(str::trim) == Some(key)
        })
    }

    pub fn live_pairing_capability_accepts_attach_key_bytes(
        &self,
        attach_public_key: &[u8],
    ) -> bool {
        self.live_pairing_capability_accepts_attach_key(&STANDARD.encode(attach_public_key))
    }

    pub fn authorizes_attach_key(&self, attach_public_key_b64: &str) -> bool {
        self.device_for_attach_key(attach_public_key_b64).is_some()
            || self.live_pairing_capability_accepts_attach_key(attach_public_key_b64)
    }

    pub fn authorizes_attach_key_bytes(&self, attach_public_key: &[u8]) -> bool {
        if self.touch_attach_key(&STANDARD.encode(attach_public_key)) {
            return true;
        }
        self.live_pairing_capability_accepts_attach_key_bytes(attach_public_key)
    }

    /// Accepts `attach_public_key` when a live device holds it, and counts the attach as that
    /// device being seen. A paired machine that only ever attaches (never presents a bearer
    /// token) otherwise ages past `DEVICE_IDLE_EXPIRY_SECS` and every later attach is refused
    /// with ATTACH_KEY_NOT_BOUND even though nothing about the pairing changed.
    fn touch_attach_key(&self, attach_public_key_b64: &str) -> bool {
        let key = attach_public_key_b64.trim();
        if key.is_empty() {
            return false;
        }
        let now = unix_now();
        let touched = {
            let mut devices = self.devices.write();
            match devices.values_mut().find(|device| {
                !device.revoked
                    && now.saturating_sub(device.last_seen_at) <= DEVICE_IDLE_EXPIRY_SECS
                    && device.attach_public_key.as_deref() == Some(key)
            }) {
                Some(device) => {
                    device.last_seen_at = now;
                    true
                }
                None => false,
            }
        };
        if touched && self.last_persisted_at.read().elapsed() >= LAST_SEEN_PERSIST_INTERVAL {
            // Called from the attach handshake on an async worker: the snapshot write is
            // synchronous disk IO, so it goes to a blocking thread instead of stalling the worker.
            // Stamping first keeps a burst of attaches from queueing a write each.
            *self.last_persisted_at.write() = Instant::now();
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => {
                    let manager = self.clone();
                    drop(runtime.spawn_blocking(move || manager.persist_best_effort()));
                }
                Err(_) => self.persist_best_effort(),
            }
        }
        touched
    }

    /// Whether a live (unrevoked, not idle-expired) device was created by exchanging an SSH
    /// login grant: its holder reattaches through an SSH forward to this machine's loopback
    /// gateway. PIN, relay and account pairings never count.
    pub(crate) fn holds_live_ssh_login_grant_device(&self) -> bool {
        self.list_devices()
            .iter()
            .any(|device| device.ssh_login_grant)
    }

    pub fn list_devices(&self) -> Vec<DeviceInfo> {
        let now = unix_now();
        self.devices
            .read()
            .values()
            .filter(|d| !d.revoked && now.saturating_sub(d.last_seen_at) <= DEVICE_IDLE_EXPIRY_SECS)
            .cloned()
            .collect()
    }

    /// The device when it is still paired: present, not revoked and not idle-expired.
    pub fn live_device(&self, device_id: &str) -> Option<DeviceInfo> {
        let now = self.now();
        self.devices
            .read()
            .get(device_id)
            .filter(|d| !d.revoked && now.saturating_sub(d.last_seen_at) <= DEVICE_IDLE_EXPIRY_SECS)
            .cloned()
    }

    /// Registration and revocation both hold the devices lock before the
    /// signal registry lock. A caller validated just before revocation either
    /// gets its latched signal or is rejected here; there is no subscribe gap.
    pub(crate) fn device_revocation(
        &self,
        device_id: &str,
    ) -> Result<tokio::sync::watch::Receiver<bool>, AuthError> {
        let devices = self.devices.read();
        if !devices.contains_key(device_id) {
            return Err(AuthError::Unauthorized);
        }
        let mut revocations = self.revocations.write();
        Ok(revocations
            .entry(device_id.to_owned())
            .or_insert_with(|| tokio::sync::watch::channel(false).0)
            .subscribe())
    }

    /// Deletes the device and every token issued to it. The device disappears
    /// from [`Self::list_devices`] immediately instead of lingering as a
    /// revoked entry.
    pub fn revoke_device(&self, device_id: &str) -> Result<bool, AuthError> {
        let _transaction = self.begin_transaction()?;
        let changed = {
            let mut devices = self.devices.write();
            if devices.remove(device_id).is_some() {
                self.tokens.write().retain(|_, owner| owner != device_id);
                if let Some(signal) = self.revocations.write().remove(device_id) {
                    // Retain cancellation even if on_upgrade has not started.
                    signal.send_replace(true);
                }
                true
            } else {
                false
            }
        };
        if changed {
            if let Some(path) = self.persistence_path.as_deref() {
                // Fail-closed durable write: append to revocation journal first
                append_revocation_journal(path, device_id)?;
                // Atomically persist snapshot; if this fails, error is propagated and journal record remains
                self.persist_durable()?;
                // Once snapshot is durable, clear journal entry
                let _ = clear_revocation_journal(path, device_id);
            }
            let hooks = self.revocation_hooks.read().clone();
            for hook in hooks {
                hook(device_id);
            }
        }
        Ok(changed)
    }

    /// Changes what a paired device may do. The caller is the owner (desktop IPC) or an
    /// already-authorized Control device; this method does not authorize.
    ///
    /// A real change ends the device's live sockets (the same latched signal revocation uses), so
    /// a terminal socket admitted as Control cannot keep typing after a downgrade; the device
    /// stays paired and reconnects under its new role. A Machine-scope device must keep Control.
    pub fn set_device_permission(
        &self,
        device_id: &str,
        permission: DevicePermission,
    ) -> Result<DeviceInfo, PermissionChangeError> {
        let transaction = self.begin_transaction()?;
        let (device, previous_permission, changed) = {
            let mut devices = self.devices.write();
            let device = devices
                .get_mut(device_id)
                .ok_or(PermissionChangeError::NotFound)?;
            validate_machine_grant(permission, device.access_scope)
                .map_err(|_| PermissionChangeError::MachineRequiresControl)?;
            let previous_permission = device.permission;
            let changed = previous_permission != permission;
            device.permission = permission;
            (device.clone(), previous_permission, changed)
        };
        if changed {
            if let Err(err) = self.persist_durable() {
                if let Some(device) = self.devices.write().get_mut(device_id) {
                    device.permission = previous_permission;
                }
                return Err(err.into());
            }
            if let Some(signal) = self.revocations.write().remove(device_id) {
                signal.send_replace(true);
            }
        } else {
            *self.loaded_fingerprint.write() = transaction.reloaded_fingerprint;
        }
        Ok(device)
    }

    /// Whether a pairing code is live now and how long the longest-lived one has left.
    pub fn pairing_window_status(&self) -> PairingWindowStatus {
        let now = Instant::now();
        let seconds_left = self
            .pairing_window
            .read()
            .codes
            .values()
            .map(|pairing| {
                pairing
                    .lifetime
                    .saturating_sub(now.saturating_duration_since(pairing.created_at))
            })
            .max()
            .unwrap_or_default();
        let seconds_left = u32::try_from(seconds_left.as_secs()).unwrap_or(u32::MAX);
        PairingWindowStatus {
            open: seconds_left > 0,
            seconds_left,
        }
    }

    /// Registers a callback run with the device id after each successful revocation.
    pub fn on_device_revoked(&self, hook: RevocationHook) {
        self.revocation_hooks.write().push(hook);
    }

    #[cfg(test)]
    pub(crate) fn set_injected_snapshot_failure(&self, fail: bool) {
        self.injected_snapshot_failure
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn set_last_persisted_at(&self, instant: Instant) {
        *self.last_persisted_at.write() = instant;
    }

    /// Test-only hook: sets a device's permission without the machine-grant rule, modelling a
    /// view-only machine device (e.g. persisted by an older build) that pairing cannot issue.
    #[cfg(test)]
    pub(crate) fn force_device_permission(&self, device_id: &str, permission: DevicePermission) {
        // Through a transaction, so the change survives the reload every token check does.
        let _tx = self.begin_transaction().expect("begin auth transaction");
        if let Some(device) = self.devices.write().get_mut(device_id) {
            device.permission = permission;
        }
        self.persist_durable()
            .expect("persist forced device permission");
    }

    /// Test-only hook: backdates an active pairing PIN's creation time so
    /// expiration logic can be exercised deterministically, without a real
    /// 60-second sleep in the test suite.
    #[cfg(test)]
    pub(crate) fn backdate_pairing_code(&self, code: &str, age: Duration) {
        let mut window = self.pairing_window.write();
        if let Some(pairing) = window.codes.get_mut(code) {
            pairing.created_at = Instant::now()
                .checked_sub(age)
                .expect("instant subtraction");
        }
    }

    // A separate transaction lock file survives atomic replacement of the JSON inode
    // and serializes reload/mutation/save across both clones and independent processes.
    // It uses a distinct sidecar extension ("tx.lock") so holding a transaction does not
    // deadlock with the low-level store lock ("lock") acquired during write_private_json.
    fn begin_transaction(&self) -> Result<AuthTransaction<'_>, AuthError> {
        let guard = self.transaction.lock();
        let validation = self.validation.write();
        *self.loaded_fingerprint.write() = None;
        let (file, reloaded_fingerprint) = if let Some(path) = self.persistence_path.as_deref() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    AuthError::Storage(format!("create remote auth directory: {e}"))
                })?;
            }
            let mut open_opts = std::fs::OpenOptions::new();
            open_opts
                .create(true)
                .truncate(false)
                .read(true)
                .write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                open_opts.mode(0o600);
            }
            let file = open_opts
                .open(path.with_extension("tx.lock"))
                .map_err(|e| AuthError::Storage(format!("open remote auth lock: {e}")))?;
            file.lock()
                .map_err(|e| AuthError::Storage(format!("lock remote auth state: {e}")))?;
            let before = FileFingerprint::read(path).ok();
            #[cfg(test)]
            self.reload_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(mut state) = load_persisted_auth(path)? {
                prune_revoked_and_idle_devices(&mut state, self.now());
                {
                    let mut window = self.pairing_window.write();
                    window.codes = state.pairing_codes;
                    window
                        .failures
                        .merge(state.pairing_failures, Instant::now());
                }
                *self.devices.write() = state.devices;
                *self.tokens.write() = state.tokens;
                *self.token_meta.write() = state.token_meta;
            }
            let after = FileFingerprint::read(path).ok();
            let reloaded_fingerprint = if before == after { after } else { None };
            (Some(file), reloaded_fingerprint)
        } else {
            (None, None)
        };
        Ok(AuthTransaction {
            _guard: guard,
            _validation: validation,
            _file: file,
            reloaded_fingerprint,
        })
    }

    fn persist_durable(&self) -> Result<(), AuthError> {
        let Some(path) = self.persistence_path.as_deref() else {
            return Ok(());
        };
        let tokens = self.tokens.read().clone();
        let token_meta = self
            .token_meta
            .read()
            .iter()
            .filter(|(token, _)| tokens.contains_key(*token))
            .map(|(token, meta)| (token.clone(), meta.clone()))
            .collect();
        let snapshot = PersistedAuthState {
            devices: self.devices.read().clone(),
            tokens,
            pairing_codes: self.pairing_window.read().codes.clone(),
            token_meta,
            pairing_failures: self.pairing_window.read().failures.clone(),
        };
        #[cfg(test)]
        if self
            .injected_snapshot_failure
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(AuthError::Storage(
                "Injected disk-full error during snapshot write".to_string(),
            ));
        }
        write_private_json(path, &snapshot).map_err(|error| {
            AuthError::Storage(format!("failed to persist remote auth state: {error}"))
        })?;
        *self.loaded_fingerprint.write() = FileFingerprint::read(path).ok();
        *self.last_persisted_at.write() = Instant::now();
        Ok(())
    }

    fn persist_best_effort(&self) {
        if let Err(error) = self.persist_durable() {
            tracing::warn!("failed to persist remote auth state: {error}");
        }
    }
}

struct AuthTransaction<'a> {
    _guard: MutexGuard<'a, ()>,
    _validation: parking_lot::RwLockWriteGuard<'a, ()>,
    _file: Option<std::fs::File>,
    reloaded_fingerprint: Option<FileFingerprint>,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn revocation_journal_path(auth_path: &Path) -> PathBuf {
    auth_path.with_extension("revocations")
}

fn append_revocation_journal(path: &Path, device_id: &str) -> Result<(), AuthError> {
    let journal_path = revocation_journal_path(path);
    if let Some(parent) = journal_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            AuthError::Storage(format!("create auth directory for revocation journal: {e}"))
        })?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(&journal_path)
        .map_err(|e| AuthError::Storage(format!("open revocation journal: {e}")))?;
    use std::io::Write as _;
    writeln!(file, "{device_id}")
        .map_err(|e| AuthError::Storage(format!("write to revocation journal: {e}")))?;
    file.sync_all()
        .map_err(|e| AuthError::Storage(format!("sync revocation journal: {e}")))?;
    if let Some(parent) = journal_path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

fn load_revocation_journal(path: &Path) -> Result<std::collections::HashSet<String>, AuthError> {
    let journal_path = revocation_journal_path(path);
    let mut set = std::collections::HashSet::new();
    match std::fs::read_to_string(&journal_path) {
        Ok(content) => {
            for line in content.lines() {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    set.insert(trimmed.to_string());
                }
            }
            Ok(set)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(set),
        Err(e) => Err(AuthError::Storage(format!(
            "failed to read revocation journal: {e}"
        ))),
    }
}

fn clear_revocation_journal(path: &Path, device_id: &str) -> Result<(), AuthError> {
    let journal_path = revocation_journal_path(path);
    let content = match std::fs::read_to_string(&journal_path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(AuthError::Storage(format!(
                "failed to read revocation journal for clear: {e}"
            )))
        }
    };
    let remaining: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|id| !id.is_empty() && *id != device_id)
        .collect();
    if remaining.is_empty() {
        let _ = std::fs::remove_file(&journal_path);
    } else {
        let temp = journal_path.with_extension(format!("tmp.{}", std::process::id()));
        std::fs::write(&temp, remaining.join("\n") + "\n").map_err(|e| {
            AuthError::Storage(format!("failed to write updated revocation journal: {e}"))
        })?;
        std::fs::rename(&temp, &journal_path).map_err(|e| {
            AuthError::Storage(format!("failed to rename updated revocation journal: {e}"))
        })?;
    }
    Ok(())
}

fn load_persisted_auth(path: &Path) -> Result<Option<PersistedAuthState>, AuthError> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(AuthError::Storage(format!(
                "failed to read persisted auth: {e}"
            )))
        }
    };
    let mut state: PersistedAuthState = serde_json::from_slice(&bytes)
        .map_err(|e| AuthError::Storage(format!("failed to parse persisted auth: {e}")))?;
    apply_revocation_journal(&mut state, path)?;
    Ok(Some(state))
}

fn apply_revocation_journal(state: &mut PersistedAuthState, path: &Path) -> Result<(), AuthError> {
    let revocations = load_revocation_journal(path)?;
    if !revocations.is_empty() {
        state.devices.retain(|id, _| !revocations.contains(id));
        state
            .tokens
            .retain(|_, device_id| !revocations.contains(device_id));
    }
    Ok(())
}

/// Drops devices that older builds tombstoned with `revoked: true` or devices
/// that have been idle longer than `DEVICE_IDLE_EXPIRY_SECS`, together with their tokens, and
/// tokens long past their absolute lifetime.
fn prune_revoked_and_idle_devices(state: &mut PersistedAuthState, now: u64) {
    let PersistedAuthState {
        devices,
        tokens,
        token_meta,
        ..
    } = state;
    devices.retain(|_, device| {
        !device.revoked && now.saturating_sub(device.last_seen_at) <= DEVICE_IDLE_EXPIRY_SECS
    });
    tokens.retain(|token, device_id| {
        devices.contains_key(device_id)
            && token_meta.get(token).is_none_or(|meta| {
                now.saturating_sub(meta.issued_at)
                    < TOKEN_ABSOLUTE_LIFETIME_SECS + EXPIRED_TOKEN_RETENTION_SECS
            })
    });
    token_meta.retain(|token, _| tokens.contains_key(token));
}

/// Holds an advisory exclusive lock for the lifetime of a store write.
///
/// The daemon, the GUI and the CLI are separate PROCESSES writing the same file, so
/// an in-process mutex cannot order them: two writers could each read, modify and
/// rename, and the later rename would silently discard the earlier writer's change.
/// `std::fs::File::lock` on a sidecar file serializes them across processes on every
/// platform. Gating this to Unix left Windows with no cross-process lock at all, so
/// the daemon, the GUI and the CLI could each rename over the others' tokens.
///
/// The lock is advisory and only effective between participants that take it, which
/// is every writer that goes through [`write_private_json`]. It is released when the
/// file descriptor closes, including on process death, so a crash cannot wedge it.
struct StoreLock {
    _file: std::fs::File,
}

impl StoreLock {
    fn acquire(path: &Path) -> std::io::Result<Self> {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(false).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let file = options.open(path.with_extension("lock"))?;
        // Blocking: a concurrent writer is expected and should be waited for, not
        // raced with or skipped.
        file.lock()?;
        Ok(Self { _file: file })
    }
}

/// Writes `value` as JSON, restricting access to the current user.
///
/// On Unix the owner-only modes are applied explicitly, and the file is written to a temporary
/// path first so it is never briefly visible with the default umask under its final name.
/// On Windows the enclosing per-user directory (`LOCALAPPDATA`, chosen by
/// `remote::state::resolve_remote_data_dir`) already carries an ACL that excludes other standard
/// users, and both the temporary and final file inherit it.
/// Atomically writes `value` as an owner-only JSON file.
///
/// This store holds authorization state, so two properties are enforced rather than
/// attempted:
///
/// - **Confidentiality.** A failure to restrict the file or its directory is
///   returned. Previously both `set_permissions` calls were discarded with `let _`,
///   so a store left readable by others was reported as a successful write.
/// - **Durability.** The temp file and its directory are fsynced. `rename` is atomic
///   with respect to readers, but without fsync the rename can reach disk while the
///   contents have not, so a crash can leave an empty or truncated store where a
///   valid one is expected.
pub(crate) fn write_private_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let lock = lock_private_json(path)?;
    write_private_json_locked(path, value, &lock)
}

/// The cross-process writer lock [`write_private_json`] takes for `path`.
///
/// A store that must compare the file with its own copy before replacing it holds this across
/// the read, the compare and [`write_private_json_locked`], so another participating process
/// cannot rename a newer file in between and have it silently overwritten.
pub(crate) struct PrivateJsonLock {
    _store: StoreLock,
}

/// Creates the owner-only parent directory and takes the writer lock for `path`.
pub(crate) fn lock_private_json(path: &Path) -> std::io::Result<PrivateJsonLock> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    // Serialize concurrent writers across processes before touching the store, so a
    // second process cannot interleave its own temp-write-and-rename with this one.
    Ok(PrivateJsonLock {
        _store: StoreLock::acquire(path)?,
    })
}

/// [`write_private_json`] for a caller that already holds `path`'s writer lock.
pub(crate) fn write_private_json_locked<T: Serialize>(
    path: &Path,
    value: &T,
    _lock: &PrivateJsonLock,
) -> std::io::Result<()> {
    // The temp file is per-process, so two writers cannot clobber each other's
    // staging file even if one of them is not a participant in the lock.
    let temp = path.with_extension(format!("tmp.{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;

    // Create the file already restricted, so the contents are never briefly visible
    // to another user between the write and a later permission change.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        use std::io::Write as _;
        let mut file = options.open(&temp)?;
        file.write_all(&bytes)?;
        // Flush the bytes before the rename publishes the new name.
        file.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&temp, path)?;

    // Persist the directory entry itself, so the rename survives a crash.
    if let Some(parent) = path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("Machine access requires Control permission")]
pub struct MachineGrantError;

#[derive(Debug, thiserror::Error)]
#[error("attach public key must be standard base64 of 32 bytes")]
pub struct InvalidAttachKey;

/// What `ferryx-cli remote ssh-grant` prints for the SSH client that asked for it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshLoginGrant {
    pub pairing_token: String,
    pub machine_id: String,
    pub machine_attach_public_key: String,
    pub enrollment_epoch: String,
    pub gateway_port: u16,
}

impl std::fmt::Debug for SshLoginGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshLoginGrant")
            .field("pairing_token", &"<redacted>")
            .field("machine_id", &self.machine_id)
            .field("machine_attach_public_key", &self.machine_attach_public_key)
            .field("enrollment_epoch", &self.enrollment_epoch)
            .field("gateway_port", &self.gateway_port)
            .finish()
    }
}

fn validate_machine_grant(
    permission: DevicePermission,
    scope: DeviceAccessScope,
) -> Result<(), MachineGrantError> {
    if scope == DeviceAccessScope::Machine && permission != DevicePermission::Control {
        return Err(MachineGrantError);
    }
    Ok(())
}

/// Live pairing state as the desktop's Access facts show it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingWindowStatus {
    pub open: bool,
    pub seconds_left: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum PermissionChangeError {
    #[error("Device not found")]
    NotFound,
    #[error("Machine access requires Control permission")]
    MachineRequiresControl,
    #[error(transparent)]
    Auth(#[from] AuthError),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("Invalid pairing code")]
    InvalidPairingCode,
    #[error("Pairing code has expired")]
    ExpiredPairingCode,
    #[error("Pairing attempt limit reached; wait for a new pairing window")]
    PairingRateLimited,
    #[error("Unauthorized access")]
    Unauthorized,
    #[error("Device token has reached its absolute lifetime")]
    TokenExpired,
    #[error("Auth storage error: {0}")]
    Storage(String),
}

#[cfg(test)]
#[path = "auth_security_tests.rs"]
mod security_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_identity_dir_matches_the_shared_remote_state_dir() {
        // The GUI/daemon gateway and the `ferryx pair` CLI must load the SAME identity
        // file. canonical_identity_dir previously returned FERRYX_DATA_DIR itself while
        // every other resolver appended "remote", so one machine ended up with two
        // Ed25519 keypairs depending on which entry point created one first.
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            move |variable: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == variable)
                    .map(|(_, value)| std::ffi::OsString::from(*value))
            }
        };

        // This mirrors main.rs remote_state_dir() and state.rs resolve_remote_data_dir():
        // FERRYX_DATA_DIR is joined with "remote".
        assert_eq!(
            resolve_canonical_remote_dir(lookup(&[("FERRYX_DATA_DIR", "/data/ferryx")])).unwrap(),
            PathBuf::from("/data/ferryx").join("remote"),
            "identity must live under the same <data>/remote the CLI and gateway use"
        );

        // And the per-user fallback resolves rather than returning None, so the CLI does
        // not silently create a second identity when FERRYX_DATA_DIR is unset.
        #[cfg(not(windows))]
        assert_eq!(
            resolve_canonical_remote_dir(lookup(&[("HOME", "/home/user")])).unwrap(),
            PathBuf::from("/home/user").join(".ferryx").join("remote")
        );
        #[cfg(windows)]
        assert_eq!(
            resolve_canonical_remote_dir(lookup(&[("LOCALAPPDATA", r"C:\Users\u\AppData\Local")]))
                .unwrap(),
            PathBuf::from(r"C:\Users\u\AppData\Local")
                .join("Ferryx")
                .join("remote"),
            "the Windows data location used by the other resolvers must be honored"
        );

        assert!(resolve_canonical_remote_dir(lookup(&[("UNRELATED", "/x")])).is_none());
    }

    #[test]
    fn test_auth_store_resolves_under_the_same_dir_as_the_identity() {
        // PairingCoordinator's auth store and the gateway/CLI state directory must be
        // the same place. canonical_auth_path used to duplicate the resolution and skip
        // the Windows LOCALAPPDATA location, splitting them on Windows.
        // Asserted against a literal expected path, not against the resolver itself,
        // so this cannot pass tautologically.
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            move |variable: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == variable)
                    .map(|(_, value)| std::ffi::OsString::from(*value))
            }
        };
        let auth_path_for = |pairs: &'static [(&'static str, &'static str)]| {
            resolve_canonical_remote_dir(lookup(pairs)).map(|base| base.join("remote-auth.json"))
        };

        assert_eq!(
            auth_path_for(&[("FERRYX_DATA_DIR", "/data/ferryx")]).unwrap(),
            PathBuf::from("/data/ferryx")
                .join("remote")
                .join("remote-auth.json")
        );

        // The Windows location the gateway and CLI use must be honored here too; the
        // old canonical_auth_path only consulted HOME/USERPROFILE.
        #[cfg(windows)]
        assert_eq!(
            auth_path_for(&[
                ("LOCALAPPDATA", r"C:\Users\u\AppData\Local"),
                ("USERPROFILE", r"C:\Users\u")
            ])
            .unwrap(),
            PathBuf::from(r"C:\Users\u\AppData\Local")
                .join("Ferryx")
                .join("remote")
                .join("remote-auth.json"),
            "on Windows the auth store must follow LOCALAPPDATA, not USERPROFILE"
        );
        #[cfg(not(windows))]
        assert_eq!(
            auth_path_for(&[("HOME", "/home/user")]).unwrap(),
            PathBuf::from("/home/user")
                .join(".ferryx")
                .join("remote")
                .join("remote-auth.json")
        );
    }

    #[test]
    fn test_machine_identity_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("machine");
        let identity = load_or_generate_machine_identity(&base).unwrap();
        assert!(base.join("identity.json").is_file());
        assert!(uuid::Uuid::parse_str(&identity.machine_id).is_ok());
        assert!(!identity.display_name.is_empty());
        assert_eq!(STANDARD.decode(&identity.public_key).unwrap().len(), 32);
        assert_eq!(STANDARD.decode(&identity.private_key).unwrap().len(), 32);
        let reloaded = load_or_generate_machine_identity(&base).unwrap();
        assert_eq!(identity.machine_id, reloaded.machine_id);
        assert_eq!(identity.display_name, reloaded.display_name);
        assert_eq!(identity.public_key, reloaded.public_key);
        assert_eq!(identity.private_key, reloaded.private_key);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(base.join("identity.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::write(base.join("identity.json"), b"invalid json").unwrap();
        assert!(load_or_generate_machine_identity(&base).is_err());
    }

    #[test]
    fn test_machine_identity_sign_and_verify() {
        let dir = tempfile::tempdir().unwrap();
        let identity = load_or_generate_machine_identity(dir.path()).unwrap();
        let nonce = "challenge-nonce";
        let timestamp = 1_700_000_000;
        let signature = sign_challenge(&identity, nonce, timestamp).unwrap();
        assert!(verify_machine_signature(
            &identity.public_key,
            nonce,
            timestamp,
            &signature
        ));
        assert!(!verify_machine_signature(
            &identity.public_key,
            "wrong-nonce",
            timestamp,
            &signature
        ));
        assert!(!verify_machine_signature(
            &identity.public_key,
            nonce,
            timestamp + 1,
            &signature
        ));
        assert!(!verify_machine_signature(
            &identity.public_key,
            nonce,
            timestamp,
            "invalid!"
        ));
        assert!(!verify_machine_signature(
            &identity.public_key,
            nonce,
            timestamp,
            &STANDARD.encode([0u8; 64])
        ));
        assert!(!verify_machine_signature(
            "invalid!", nonce, timestamp, &signature
        ));
        assert!(!verify_machine_signature(
            &STANDARD.encode([0u8; 31]),
            nonce,
            timestamp,
            &signature
        ));
        let mut invalid = identity.clone();
        invalid.private_key = "invalid!".into();
        assert!(sign_challenge(&invalid, nonce, timestamp).is_err());
        invalid.private_key = STANDARD.encode([0u8; 31]);
        assert!(sign_challenge(&invalid, nonce, timestamp).is_err());
    }

    #[test]
    fn relay_capability_is_single_use_persisted_and_cancellable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-auth.json");
        let gateway = AuthManager::with_persistence(Some(path.clone()));
        let coordinator = AuthManager::with_persistence(Some(path));
        coordinator.register_pairing_capability("capability");
        let (token, device) = gateway
            .exchange_pairing_code("capability", "browser")
            .unwrap();
        assert_eq!(gateway.validate_token(&token).unwrap().id, device.id);
        assert!(gateway
            .exchange_pairing_code("capability", "replay")
            .is_err());
        coordinator.register_pairing_capability("cancelled");
        coordinator.cancel_pairing_capability("cancelled");
        assert!(gateway
            .exchange_pairing_code("cancelled", "browser")
            .is_err());
    }

    #[test]
    fn ssh_login_grant_is_single_use_bound_to_its_key_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-auth.json");
        let key = STANDARD.encode([7u8; 32]);
        let issuer = AuthManager::with_persistence(Some(path.clone()));
        assert!(issuer.issue_ssh_login_grant("not-a-key").is_err());
        assert!(issuer
            .issue_ssh_login_grant(&STANDARD.encode([7u8; 31]))
            .is_err());
        let token = issuer.issue_ssh_login_grant(&key).unwrap();
        drop(issuer);

        // A restarted daemon reloads the grant and admits the bound key's attach.
        let gateway = AuthManager::with_persistence(Some(path.clone()));
        assert!(gateway.authorizes_attach_key_bytes(&[7u8; 32]));
        assert!(!gateway.authorizes_attach_key_bytes(&[8u8; 32]));
        let (device_token, device) = gateway
            .exchange_pairing_code_from(&token, "Air", None, None, None)
            .unwrap();
        assert_eq!(device.access_scope, DeviceAccessScope::Machine);
        assert_eq!(device.permission, DevicePermission::Control);
        assert_eq!(device.attach_public_key.as_deref(), Some(key.as_str()));
        assert!(matches!(
            gateway.exchange_pairing_code_from(&token, "Replay", None, Some(&key), None),
            Err(AuthError::InvalidPairingCode)
        ));
        drop(gateway);

        // The issued device, not the spent grant, survives the next restart.
        let reopened = AuthManager::with_persistence(Some(path));
        assert_eq!(
            reopened.validate_token(&device_token).unwrap().id,
            device.id
        );
        assert!(matches!(
            reopened.exchange_pairing_code(&token, "Replay"),
            Err(AuthError::InvalidPairingCode)
        ));
    }

    #[test]
    fn test_cli_pair_cross_process_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-auth.json");
        let gateway = AuthManager::with_persistence(Some(path.clone()));
        let generator = AuthManager::with_persistence(Some(path.clone()));
        let code = generator.create_pairing_code(DevicePermission::View);
        drop(generator);
        let approver = AuthManager::with_persistence(Some(path.clone()));
        let approved = approver.approve_pairing_code_cli(&code).unwrap();
        let issued_token = load_persisted_auth(&path).unwrap().unwrap().pairing_codes[&code]
            .approved_token
            .clone()
            .unwrap();
        assert_eq!(
            approver.approve_pairing_code_cli(&code).unwrap().id,
            approved.id
        );
        drop(approver);
        let (token, device) = gateway.exchange_pairing_code(&code, "Phone").unwrap();
        assert_eq!(token, issued_token);
        assert_eq!(device.id, approved.id);
        assert_eq!(device.permission, DevicePermission::View);
        assert_eq!(gateway.validate_token(&token).unwrap().id, approved.id);
        let reopened = AuthManager::with_persistence(Some(path.clone()));
        assert!(matches!(
            reopened.exchange_pairing_code(&code, "Replay"),
            Err(AuthError::InvalidPairingCode)
        ));
        assert_eq!(reopened.validate_token(&token).unwrap().id, approved.id);
        let expired = gateway.create_pairing_code(DevicePermission::Control);
        let mut state = load_persisted_auth(&path).unwrap().unwrap();
        state.pairing_codes.get_mut(&expired).unwrap().created_at = Instant::now() - PAIRING_EXPIRY;
        write_private_json(&path, &state).unwrap();
        assert!(matches!(
            reopened.approve_pairing_code_cli(&expired),
            Err(AuthError::ExpiredPairingCode)
        ));
        assert!(gateway.exchange_pairing_code(&expired, "Expired").is_err());
    }

    /// Writes one pairing code of `scope` to a fresh store, rewrites its on-disk issue time to
    /// `ago` before now, and returns a gateway that reloads that store.
    fn reloaded_with_code_issued(
        scope: DeviceAccessScope,
        ago: Duration,
    ) -> (tempfile::TempDir, AuthManager, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-auth.json");
        let issuer = AuthManager::with_persistence(Some(path.clone()));
        let code = match scope {
            DeviceAccessScope::Mirror => issuer.create_pairing_code(DevicePermission::View),
            DeviceAccessScope::Machine => issuer
                .create_scoped_pairing_code(DevicePermission::Control, scope)
                .unwrap(),
        };
        drop(issuer);
        let issued = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .saturating_sub(ago);
        let mut raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        raw["pairingCodes"][code.as_str()]["created_at"] = serde_json::to_value(issued).unwrap();
        std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        (dir, AuthManager::with_persistence(Some(path)), code)
    }

    /// A code persisted by another process (or before a restart) that is already past its
    /// lifetime must load expired, however long ago it was issued.
    #[test]
    fn a_reloaded_code_past_its_lifetime_is_refused_as_expired() {
        let (_dir, gateway, code) = reloaded_with_code_issued(
            DeviceAccessScope::Mirror,
            PAIRING_EXPIRY + Duration::from_secs(10),
        );
        let result = gateway.exchange_pairing_code_from(&code, "late phone", None, None, None);
        assert!(
            matches!(result, Err(AuthError::ExpiredPairingCode)),
            "expired mirror code: {:?}",
            result.map(|(_, device)| device.id)
        );
        assert!(gateway.list_devices().is_empty());
    }

    #[test]
    fn a_reloaded_machine_code_past_its_lifetime_is_refused_as_expired() {
        let (_dir, gateway, code) = reloaded_with_code_issued(
            DeviceAccessScope::Machine,
            LONGEST_PAIRING_LIFETIME + Duration::from_secs(10),
        );
        let result = gateway.exchange_pairing_code_from(&code, "late machine", None, None, None);
        assert!(
            matches!(result, Err(AuthError::ExpiredPairingCode)),
            "expired machine code: {:?}",
            result.map(|(_, device)| device.id)
        );
        assert!(gateway.list_devices().is_empty());
    }

    /// A reloaded code keeps exactly its remaining lifetime rather than a fresh one.
    #[test]
    fn a_reloaded_live_code_keeps_only_its_remaining_lifetime() {
        let (_dir, gateway, code) =
            reloaded_with_code_issued(DeviceAccessScope::Machine, Duration::from_secs(300));
        let lifetime = gateway.pairing_window.read().codes[&code].lifetime;
        assert!(
            lifetime <= Duration::from_secs(300) && lifetime > Duration::from_secs(290),
            "remaining lifetime {lifetime:?}"
        );
        assert!(gateway
            .exchange_pairing_code_from(&code, "in time", None, None, None)
            .is_ok());
    }

    /// A machine-scope PIN exchange binds the client's well-formed attach key to the device, so a
    /// later sealed lease can be addressed to it; a mirror PIN or a malformed key binds nothing.
    #[test]
    fn a_machine_pin_exchange_binds_the_clients_attach_key() {
        let key = STANDARD.encode([7_u8; 32]);
        let manager = AuthManager::new();
        let machine = manager
            .create_scoped_pairing_code(DevicePermission::Control, DeviceAccessScope::Machine)
            .expect("machine code");
        let (_, device) = manager
            .exchange_pairing_code_from(&machine, "remote", None, Some(&key), None)
            .expect("machine exchange");
        assert_eq!(device.attach_public_key.as_deref(), Some(key.as_str()));
        assert!(manager.authorizes_attach_key(&key));

        let mirror = manager.create_pairing_code(DevicePermission::Control);
        let (_, phone) = manager
            .exchange_pairing_code_from(
                &mirror,
                "phone",
                None,
                Some(&STANDARD.encode([8_u8; 32])),
                None,
            )
            .expect("mirror exchange");
        assert_eq!(
            phone.attach_public_key, None,
            "a mirror device is never addressable for leases"
        );

        let malformed = manager
            .create_scoped_pairing_code(DevicePermission::Control, DeviceAccessScope::Machine)
            .expect("machine code");
        let (_, short) = manager
            .exchange_pairing_code_from(&malformed, "short key", None, Some("AAAA"), None)
            .expect("exchange with a malformed key");
        assert_eq!(short.attach_public_key, None);
    }

    #[test]
    fn a_re_pair_with_another_attach_key_never_takes_over_the_installations_device() {
        let key_a = STANDARD.encode([7_u8; 32]);
        let key_b = STANDARD.encode([9_u8; 32]);
        let manager = AuthManager::new();
        let pair = |key: Option<&str>| {
            let code = manager
                .create_scoped_pairing_code(DevicePermission::Control, DeviceAccessScope::Machine)
                .expect("machine code");
            manager
                .exchange_pairing_code_from(&code, "remote", Some("install-1"), key, None)
                .expect("machine exchange")
                .1
        };
        let victim = pair(Some(&key_a));
        let again = pair(Some(&key_a));
        assert_eq!(
            again.id, victim.id,
            "the same key re-pairs onto its own device"
        );

        let attacker = pair(Some(&key_b));
        assert_ne!(attacker.id, victim.id);
        let keyless = pair(None);
        assert_ne!(
            keyless.id, victim.id,
            "dropping the key must not unbind the victim"
        );
        let devices = manager.list_devices();
        let kept = devices
            .iter()
            .find(|d| d.id == victim.id)
            .expect("victim kept");
        assert_eq!(kept.attach_public_key.as_deref(), Some(key_a.as_str()));
        assert_eq!(
            pair(Some(&key_a)).id,
            victim.id,
            "duplicates never capture the victim's re-pair"
        );

        let legacy = manager
            .create_scoped_pairing_code(DevicePermission::Control, DeviceAccessScope::Machine)
            .expect("machine code");
        let (_, legacy) = manager
            .exchange_pairing_code_from(&legacy, "legacy", Some("install-2"), None, None)
            .expect("keyless exchange");
        let keyed = manager
            .create_scoped_pairing_code(DevicePermission::Control, DeviceAccessScope::Machine)
            .expect("machine code");
        let (_, keyed) = manager
            .exchange_pairing_code_from(&keyed, "legacy", Some("install-2"), Some(&key_b), None)
            .expect("keyed exchange");
        assert_ne!(
            keyed.id, legacy.id,
            "a key is never bound onto a keyless legacy device"
        );
    }

    #[test]
    fn test_cli_pair_approve() {
        let manager = AuthManager::new();
        let code = manager.create_pairing_code(DevicePermission::Control);

        let device = manager
            .approve_pairing_code_cli(&code)
            .expect("approving a freshly created pairing code must succeed");
        assert_eq!(device.name, "cli-paired-device");
        assert_eq!(device.permission, DevicePermission::Control);
        assert_eq!(manager.list_devices().len(), 1);

        let invalid = manager.approve_pairing_code_cli("000000");
        assert!(matches!(invalid, Err(AuthError::InvalidPairingCode)));
    }

    /// Verifies the three credential tiers - Machine Token, 60s Pairing PIN,
    /// and Device Bearer Token - are validated independently, that a token
    /// from one tier never authenticates another, and that the pairing PIN
    /// both expires after 60 seconds and is consumed on first use.
    #[test]
    fn test_auth_credential_separation() {
        let manager = AuthManager::new();

        // --- Tier 1: Machine Token (daemon-to-relay reverse tunnel) ---
        let machine_token = manager.generate_machine_token();
        assert!(
            manager.validate_machine_token(&machine_token).is_ok(),
            "a freshly generated machine token must validate"
        );
        assert!(matches!(
            manager.validate_machine_token("not-a-real-machine-token"),
            Err(AuthError::Unauthorized)
        ));

        // --- Tier 2: 60-second Pairing PIN, single-use, strict expiry ---
        let code = manager.create_pairing_code(DevicePermission::Control);
        assert_eq!(code.len(), 6, "pairing PIN must be a 6-digit code");

        // A pairing PIN must never validate as a machine token or vice versa.
        assert!(matches!(
            manager.validate_machine_token(&code),
            Err(AuthError::Unauthorized)
        ));

        // Backdate the PIN past its 60-second window and confirm it is rejected.
        manager.backdate_pairing_code(&code, Duration::from_secs(61));
        assert!(matches!(
            manager.exchange_pairing_code(&code, "Expired Phone"),
            Err(AuthError::ExpiredPairingCode)
        ));

        // Issue a fresh PIN and consume it exactly once.
        let code = manager.create_pairing_code(DevicePermission::View);
        let (device_token, device) = manager
            .exchange_pairing_code(&code, "Tablet")
            .expect("a fresh, unexpired pairing code must exchange successfully");
        assert_eq!(device.permission, DevicePermission::View);

        // Re-using the same PIN must fail: pairing codes are single-use.
        assert!(matches!(
            manager.exchange_pairing_code(&code, "Second Device"),
            Err(AuthError::InvalidPairingCode)
        ));

        // --- Tier 3: Device Bearer Token ---
        let validated = manager
            .validate_token(&device_token)
            .expect("a token minted by pairing exchange must validate as a device bearer token");
        assert_eq!(validated.id, device.id);

        // A device bearer token must never validate as a machine token.
        assert!(matches!(
            manager.validate_machine_token(&device_token),
            Err(AuthError::Unauthorized)
        ));

        // A machine token must never validate as a device bearer token.
        assert!(matches!(
            manager.validate_token(&machine_token),
            Err(AuthError::Unauthorized)
        ));

        // Revoking the machine token removes it from the machine-token tier only.
        assert!(manager.revoke_machine_token(&machine_token));
        assert!(matches!(
            manager.validate_machine_token(&machine_token),
            Err(AuthError::Unauthorized)
        ));
        assert!(
            manager.validate_token(&device_token).is_ok(),
            "revoking a machine token must not affect device bearer tokens"
        );
    }

    #[test]
    fn test_repairing_with_same_installation_id_replaces_and_invalidates_old_token() {
        let manager = AuthManager::new();
        let code1 = manager.create_pairing_code(DevicePermission::Control);
        let (token1, device1) = manager
            .exchange_pairing_code_with_installation(&code1, "Phone 1", Some("install-unique-1"))
            .expect("first pairing succeeds");

        assert_eq!(manager.list_devices().len(), 1);
        assert!(manager.validate_token(&token1).is_ok());

        let code2 = manager.create_pairing_code(DevicePermission::Control);
        let (token2, device2) = manager
            .exchange_pairing_code_with_installation(&code2, "Phone 2", Some("install-unique-1"))
            .expect("second pairing succeeds");

        assert_eq!(
            manager.list_devices().len(),
            1,
            "re-pairing with the same installationId must leave exactly ONE device record"
        );
        assert_eq!(device2.id, device1.id, "device id must be preserved");
        assert_eq!(device2.name, "Phone 2", "device name must be updated");
        assert_ne!(token2, token1, "new token must be issued");
        assert!(
            matches!(
                manager.validate_token(&token1),
                Err(AuthError::Unauthorized)
            ),
            "previous token must be invalidated"
        );
        assert!(
            manager.validate_token(&token2).is_ok(),
            "new token must validate"
        );
    }

    #[test]
    fn test_repairing_view_pin_preserves_view_permission_on_replacement() {
        let manager = AuthManager::new();
        let code1 = manager.create_pairing_code(DevicePermission::Control);
        let (_token1, device1) = manager
            .exchange_pairing_code_with_installation(
                &code1,
                "Control Device",
                Some("install-perm-1"),
            )
            .expect("first pairing succeeds");
        assert_eq!(device1.permission, DevicePermission::Control);

        let code2 = manager.create_pairing_code(DevicePermission::View);
        let (token2, device2) = manager
            .exchange_pairing_code_with_installation(&code2, "View Device", Some("install-perm-1"))
            .expect("second pairing succeeds");

        assert_eq!(
            device2.permission,
            DevicePermission::View,
            "re-pairing with view PIN must not produce a control device"
        );
        assert_eq!(manager.list_devices().len(), 1);
        assert_eq!(
            manager.list_devices()[0].permission,
            DevicePermission::View,
            "stored device must have view permission"
        );
        let validated = manager.validate_token(&token2).expect("valid token");
        assert_eq!(validated.permission, DevicePermission::View);
    }

    #[test]
    fn test_device_name_length_capped_and_list_devices_filters_idle() {
        let auth = AuthManager::new();
        let code = auth.create_pairing_code(DevicePermission::Control);
        let long_name = "A".repeat(150);
        let (_token, device) = auth
            .exchange_pairing_code_with_installation(&code, &long_name, Some("inst-len"))
            .expect("exchange");
        assert_eq!(device.name.len(), 100, "name must be capped at 100 chars");

        // Immediately visible in list_devices
        let active = auth.list_devices();
        assert_eq!(active.len(), 1);

        // Manually age the device past idle expiry
        {
            let mut devices = auth.devices.write();
            let d = devices.get_mut(&device.id).unwrap();
            d.last_seen_at = unix_now().saturating_sub(DEVICE_IDLE_EXPIRY_SECS + 10);
        }

        // list_devices filters it out even without store reload
        let filtered = auth.list_devices();
        assert_eq!(
            filtered.len(),
            0,
            "idle devices must be filtered from list_devices"
        );
    }

    #[test]
    fn test_device_idle_expiry() {
        // 1. In-memory: validate_token itself must enforce idle window
        let mem_manager = AuthManager::new();
        let code1 = mem_manager.create_pairing_code(DevicePermission::Control);
        let (idle_token, idle_device) = mem_manager
            .exchange_pairing_code(&code1, "Idle Device")
            .expect("pair idle");

        let code2 = mem_manager.create_pairing_code(DevicePermission::Control);
        let (active_token, active_device) = mem_manager
            .exchange_pairing_code(&code2, "Active Device")
            .expect("pair active");

        let now = unix_now();
        {
            let mut devices = mem_manager.devices.write();
            if let Some(dev) = devices.get_mut(&idle_device.id) {
                dev.last_seen_at = now - (DEVICE_IDLE_EXPIRY_SECS + 100);
            }
            // Active device was created a long time ago, but seen recently (now)
            if let Some(dev) = devices.get_mut(&active_device.id) {
                dev.created_at = now - (DEVICE_IDLE_EXPIRY_SECS + 5000);
                dev.last_seen_at = now;
            }
        }

        assert!(
            matches!(
                mem_manager.validate_token(&idle_token),
                Err(AuthError::Unauthorized)
            ),
            "device idle past window must fail validate_token"
        );

        assert!(
            mem_manager.validate_token(&active_token).is_ok(),
            "recently seen device must succeed validate_token"
        );

        // 2. Persisted: idle devices must be pruned when the store loads
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("remote-auth.json");
        let persisted_state = serde_json::json!({
            "devices": {
                "idle-dev": {
                    "id": "idle-dev",
                    "name": "Idle Stored",
                    "permission": "control",
                    "createdAt": now - (DEVICE_IDLE_EXPIRY_SECS + 500),
                    "lastSeenAt": now - (DEVICE_IDLE_EXPIRY_SECS + 200),
                    "revoked": false
                },
                "active-dev": {
                    "id": "active-dev",
                    "name": "Active Stored",
                    "permission": "control",
                    "createdAt": now - (DEVICE_IDLE_EXPIRY_SECS + 5000),
                    "lastSeenAt": now,
                    "revoked": false
                }
            },
            "tokens": {
                "idle-tok": "idle-dev",
                "active-tok": "active-dev"
            }
        });
        std::fs::write(&path, serde_json::to_vec(&persisted_state).unwrap()).unwrap();

        let disk_manager = AuthManager::with_persistence(Some(path));
        assert!(
            disk_manager
                .list_devices()
                .iter()
                .all(|d| d.id != "idle-dev"),
            "idle device must be pruned on load"
        );
        assert!(
            disk_manager
                .list_devices()
                .iter()
                .any(|d| d.id == "active-dev"),
            "active device must survive store load"
        );
        assert!(
            matches!(
                disk_manager.validate_token("idle-tok"),
                Err(AuthError::Unauthorized)
            ),
            "pruned idle device token must fail validate_token"
        );
        assert!(
            disk_manager.validate_token("active-tok").is_ok(),
            "active device token must succeed"
        );
    }

    #[test]
    fn test_pairing_exchange_with_blank_name_stores_fallback() {
        let manager = AuthManager::new();
        let code1 = manager.create_pairing_code(DevicePermission::Control);
        let (_token1, device1) = manager
            .exchange_pairing_code(&code1, "   ")
            .expect("pairing succeeds");

        assert!(
            !device1.name.trim().is_empty(),
            "blank name must store a non-empty fallback, got {:?}",
            device1.name
        );
        assert_eq!(
            manager.list_devices()[0].name,
            device1.name,
            "stored name must match fallback"
        );

        let code2 = manager.create_pairing_code(DevicePermission::Control);
        let (_token2, device2) = manager
            .exchange_pairing_code(&code2, "")
            .expect("pairing succeeds");

        assert!(
            !device2.name.trim().is_empty(),
            "empty name must store a non-empty fallback, got {:?}",
            device2.name
        );
    }

    #[test]
    fn test_store_without_installation_id_backward_compat() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("remote-auth.json");
        let now = unix_now();
        let legacy_json = serde_json::json!({
            "devices": {
                "legacy-dev": {
                    "id": "legacy-dev",
                    "name": "Legacy Device",
                    "permission": "control",
                    "createdAt": now,
                    "lastSeenAt": now,
                    "revoked": false
                }
            },
            "tokens": {
                "legacy-token": "legacy-dev"
            }
        });
        std::fs::write(&path, serde_json::to_vec(&legacy_json).unwrap()).unwrap();

        let manager = AuthManager::with_persistence(Some(path));
        let devices = manager.list_devices();
        assert_eq!(devices.len(), 1, "legacy store must load device");
        assert_eq!(devices[0].id, "legacy-dev");
        assert_eq!(
            devices[0].installation_id, None,
            "installation_id must be None"
        );
        assert!(
            manager.validate_token("legacy-token").is_ok(),
            "token for legacy device must validate"
        );
    }

    #[test]
    fn test_live_pairing_capability_accepts_attach_key() {
        let manager = AuthManager::new();
        let k = "test-attach-key-k";
        let k2 = "test-attach-key-k2";

        // 1. A live capability registered with attach key K authorizes K
        manager
            .register_scoped_pairing_capability_with_attach(
                "cap-token-1",
                DevicePermission::Control,
                DeviceAccessScope::Machine,
                Some(k.to_string()),
            )
            .expect("register capability");

        assert!(
            manager.live_pairing_capability_accepts_attach_key(k),
            "live capability must authorize its attach key"
        );
        assert!(
            manager.live_pairing_capability_accepts_attach_key(&format!("  {k}  ")),
            "whitespace trimming must be supported"
        );

        // Also test the byte-slice helper
        let k_bytes = b"test-attach-key-bytes-32-chars!!";
        let k_b64 = STANDARD.encode(k_bytes);
        manager
            .register_scoped_pairing_capability_with_attach(
                "cap-token-bytes",
                DevicePermission::Control,
                DeviceAccessScope::Machine,
                Some(k_b64),
            )
            .expect("register capability with b64 key");
        assert!(
            manager.live_pairing_capability_accepts_attach_key_bytes(k_bytes),
            "byte helper must authorize matching key bytes"
        );

        // 2. The same capability does not authorize a different key K2
        assert!(
            !manager.live_pairing_capability_accepts_attach_key(k2),
            "unregistered key K2 must not be authorized"
        );
        assert!(
            !manager.live_pairing_capability_accepts_attach_key(""),
            "empty string must never authorize"
        );
        assert!(
            !manager.live_pairing_capability_accepts_attach_key("   "),
            "whitespace-only string must never authorize"
        );
        assert!(
            !manager.live_pairing_capability_accepts_attach_key_bytes(
                b"wrong-bytes-attach-key-32chars!"
            ),
            "different key bytes must not authorize"
        );

        // 3. After the capability expires, K no longer authorizes
        manager.backdate_pairing_code("cap-token-1", Duration::from_secs(601));
        assert!(
            !manager.live_pairing_capability_accepts_attach_key(k),
            "expired capability must no longer authorize attach key"
        );

        // 4. A revoked device's key still does not authorize
        let dev_key = "device-attach-key-revocation-test";
        manager
            .register_scoped_pairing_capability_with_attach(
                "cap-for-device",
                DevicePermission::Control,
                DeviceAccessScope::Machine,
                Some(dev_key.to_string()),
            )
            .expect("register capability for exchange");
        assert!(manager.live_pairing_capability_accepts_attach_key(dev_key));

        // Exchange the capability into an active device
        let (_token, device) = manager
            .exchange_pairing_code("cap-for-device", "Test Phone")
            .expect("exchange capability into device");
        assert_eq!(device.attach_public_key.as_deref(), Some(dev_key));

        // Consumed capability no longer accepts it in the pairing window
        assert!(!manager.live_pairing_capability_accepts_attach_key(dev_key));
        // But the device store now accepts it
        assert!(manager.device_for_attach_key(dev_key).is_some());

        // Revoke the device
        assert!(manager.revoke_device(&device.id).expect("revoke device"));

        // After revocation, neither device store nor pairing window authorizes the key
        assert!(
            manager.device_for_attach_key(dev_key).is_none(),
            "revoked device must not be found by attach key"
        );
        assert!(
            !manager.live_pairing_capability_accepts_attach_key(dev_key),
            "revoked device must not authorize via pairing capability"
        );

        // Legacy tombstone device (revoked: true) must also not authorize
        {
            let mut devices = manager.devices.write();
            devices.insert(
                "legacy-revoked-dev".to_string(),
                DeviceInfo {
                    id: "legacy-revoked-dev".to_string(),
                    name: "Legacy Revoked".to_string(),
                    permission: DevicePermission::Control,
                    access_scope: DeviceAccessScope::Machine,
                    created_at: unix_now(),
                    last_seen_at: unix_now(),
                    revoked: true,
                    installation_id: None,
                    attach_public_key: Some("tombstone-key".to_string()),
                    account_machine_id: None,
                    ssh_login_grant: false,
                },
            );
        }
        assert!(manager.device_for_attach_key("tombstone-key").is_none());
        assert!(!manager.live_pairing_capability_accepts_attach_key("tombstone-key"));
    }

    #[test]
    fn test_authorizes_attach_key_bytes_cases() {
        let manager = AuthManager::new();

        // 1. Live device key: true
        let dev_key_bytes = b"live-device-attach-key-bytes-32!";
        let dev_key_b64 = STANDARD.encode(dev_key_bytes);
        manager
            .register_scoped_pairing_capability_with_attach(
                "cap-for-live-dev",
                DevicePermission::Control,
                DeviceAccessScope::Machine,
                Some(dev_key_b64),
            )
            .expect("register capability for live device");
        let (_token, device) = manager
            .exchange_pairing_code("cap-for-live-dev", "Live Phone")
            .expect("exchange capability");
        assert_eq!(device.name, "Live Phone");
        assert!(
            manager.authorizes_attach_key_bytes(dev_key_bytes),
            "live device attach key must authorize"
        );

        // 2. Live granted capability key: true
        let cap_key_bytes = b"granted-cap-attach-key-bytes-32!";
        let cap_key_b64 = STANDARD.encode(cap_key_bytes);
        manager
            .register_scoped_pairing_capability_with_attach(
                "cap-granted-live",
                DevicePermission::Control,
                DeviceAccessScope::Machine,
                Some(cap_key_b64),
            )
            .expect("register live capability");
        assert!(
            manager.authorizes_attach_key_bytes(cap_key_bytes),
            "live granted capability key must authorize"
        );

        // 3. Unknown key: false
        let unknown_key_bytes = b"completely-unknown-attach-key-32";
        assert!(
            !manager.authorizes_attach_key_bytes(unknown_key_bytes),
            "unknown key must not authorize"
        );

        // 4. Expired capability key: false
        let expired_key_bytes = b"expired-cap-attach-key-bytes-32!";
        let expired_key_b64 = STANDARD.encode(expired_key_bytes);
        manager
            .register_scoped_pairing_capability_with_attach(
                "cap-to-expire",
                DevicePermission::Control,
                DeviceAccessScope::Machine,
                Some(expired_key_b64),
            )
            .expect("register capability to expire");
        assert!(manager.authorizes_attach_key_bytes(expired_key_bytes));
        manager.backdate_pairing_code("cap-to-expire", Duration::from_secs(601));
        assert!(
            !manager.authorizes_attach_key_bytes(expired_key_bytes),
            "expired capability key must not authorize"
        );
    }

    #[test]
    fn an_attach_keeps_an_attach_only_device_from_idling_out() {
        let manager = AuthManager::new();
        let key: &[u8] = b"attach-only-machine-key-bytes-32";
        manager
            .register_scoped_pairing_capability_with_attach(
                "cap-attach-only",
                DevicePermission::Control,
                DeviceAccessScope::Machine,
                Some(STANDARD.encode(key)),
            )
            .expect("register capability");
        let (_token, device) = manager
            .exchange_pairing_code("cap-attach-only", "Peer Machine")
            .expect("exchange capability");
        // A day short of the idle expiry: still live, and the attach must renew it.
        let nearly_idle = unix_now().saturating_sub(DEVICE_IDLE_EXPIRY_SECS - 86_400);
        manager
            .devices
            .write()
            .get_mut(&device.id)
            .expect("device")
            .last_seen_at = nearly_idle;
        assert!(manager.authorizes_attach_key_bytes(key));
        let renewed = manager
            .devices
            .read()
            .get(&device.id)
            .expect("device")
            .last_seen_at;
        assert!(
            renewed > nearly_idle,
            "a successful attach must count as the device being seen"
        );
        // Past the expiry it stays refused: an attach never revives an idled-out device.
        manager
            .devices
            .write()
            .get_mut(&device.id)
            .expect("device")
            .last_seen_at = unix_now().saturating_sub(DEVICE_IDLE_EXPIRY_SECS + 10);
        manager.backdate_pairing_code("cap-attach-only", Duration::from_secs(601));
        assert!(!manager.authorizes_attach_key_bytes(key));
    }
}

#[cfg(test)]
mod persistence_tests {
    use super::*;

    /// The resolver is well covered, but nothing proved that `canonical_auth_path`
    /// actually routes through it, so a divergent path could ship with the resolver
    /// still green. This drives the real environment variable and requires the
    /// public path to follow it.
    #[test]
    fn canonical_auth_path_follows_the_canonical_remote_dir() {
        // Whatever the ambient environment resolves to, the public path must be that
        // directory plus the store file name - never an independently built path.
        match (canonical_remote_dir(), canonical_auth_path()) {
            (Some(dir), Some(auth)) => {
                assert_eq!(
                    auth,
                    dir.join("remote-auth.json"),
                    "the auth path must be the canonical remote dir plus the store file name"
                );
                assert_eq!(
                    auth.parent().map(Path::to_path_buf),
                    Some(dir),
                    "the auth path must live in the directory the resolver chose"
                );
            }
            (None, None) => {}
            (dir, auth) => panic!(
                "canonical_auth_path must resolve exactly when the remote dir does: \
                 dir={dir:?} auth={auth:?}"
            ),
        }

        // Driving the resolver directly pins the shape the delegation must produce,
        // including the FERRYX_DATA_DIR branch, without mutating process state.
        let explicit = resolve_canonical_remote_dir(|key| {
            (key == "FERRYX_DATA_DIR").then(|| std::ffi::OsString::from("/tmp/ferryx-canonical"))
        })
        .expect("an explicit data dir must resolve");
        assert_eq!(explicit, Path::new("/tmp/ferryx-canonical").join("remote"));
    }

    /// The store holds authorization state (machine ownership, device records), so it
    /// must be owner-only and an unwritable location must be reported rather than
    /// silently reported as written.
    ///
    /// Note on scope: the previous code also DISCARDED both `set_permissions` results
    /// with `let _`. Those are now propagated, but a portable test cannot observe that
    /// specific propagation (an unwritable parent fails earlier, at `create_dir_all`),
    /// so this asserts the observable properties: the resulting mode, correction of a
    /// pre-existing permissive file, and a real error for an impossible path.
    ///
    /// Unix-only: every mode assertion below reads POSIX mode bits, which have no
    /// portable equivalent. This gate is about file modes, not about the store lock.
    #[cfg(unix)]
    #[test]
    fn the_store_is_written_owner_only_or_reports_an_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("nested").join("remote-auth.json");
        write_private_json(&path, &serde_json::json!({"devices": {}})).expect("write succeeds");

        // The written file is owner-only, and so is its directory.
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the store must not be readable by others");
        let parent = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(parent, 0o700, "the store directory must be owner-only");

        // An unwritable location must FAIL rather than report a successful write of
        // an authorization store that does not exist.
        let not_a_dir = dir.path().join("occupied");
        std::fs::write(&not_a_dir, b"this is a file, not a directory").unwrap();
        assert!(
            write_private_json(&not_a_dir.join("remote-auth.json"), &serde_json::json!({}))
                .is_err(),
            "a store that cannot be created must report an error"
        );

        // Rewriting an existing store must not widen its mode, so a pre-existing
        // permissive file is corrected rather than preserved.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private_json(&path, &serde_json::json!({"devices": {}})).expect("rewrite succeeds");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "rewriting the store must restore owner-only access"
        );
    }

    /// Independent PROCESSES write this store, so writers must be serialized across
    /// process boundaries: an in-process mutex cannot stop two processes from each
    /// reading, modifying and renaming, with the later rename discarding the earlier
    /// change. Concurrent writers must therefore never observe a torn store.
    ///
    /// Runs on every platform: the lock it exercises is portable, so a Unix-only gate
    /// would hide exactly the Windows regression this test exists to catch.
    #[test]
    fn concurrent_writers_never_observe_a_torn_store() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("remote-auth.json");
        write_private_json(&path, &serde_json::json!({"devices": {}})).unwrap();

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let (path, stop) = (path.clone(), Arc::clone(&stop));
            std::thread::spawn(move || {
                let mut reads = 0_u32;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    if let Ok(bytes) = std::fs::read(&path) {
                        // A reader must never see a partial document. An empty read
                        // is impossible too: rename always publishes a complete file.
                        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_else(|e| {
                            panic!("torn store observed after {reads} clean reads: {e}")
                        });
                        reads += 1;
                    }
                }
                reads
            })
        };

        let writers: Vec<_> = (0..4)
            .map(|w| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..40 {
                        let payload = serde_json::json!({
                            "devices": {format!("device-{w}"): {"seq": i, "pad": "x".repeat(512)}}
                        });
                        write_private_json(&path, &payload).expect("concurrent write succeeds");
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().expect("writer thread");
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        reader
            .join()
            .expect("reader observed only complete documents");

        // The surviving store is a complete, valid document.
        let final_state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).expect("store is valid JSON");
        assert!(final_state.get("devices").is_some());
    }

    /// An interrupted write must not leave a half-written store: the rename is atomic,
    /// but without fsync the rename can be visible while the bytes are not, so a crash
    /// or power loss yields an empty or truncated authorization store.
    #[test]
    fn a_completed_write_leaves_a_fully_readable_store() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("remote-auth.json");
        let payload = serde_json::json!({"devices": {"a": {"permission": "view"}}});
        write_private_json(&path, &payload).expect("write succeeds");

        // No staging file is left behind to be mistaken for the store.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "a completed write must leave no staging file: {leftovers:?}"
        );
        let read: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).expect("store is valid JSON");
        assert_eq!(read, payload);
    }

    #[test]
    fn revoked_devices_are_deleted_outright_and_never_reappear() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("remote-auth.json");
        let manager = AuthManager::with_persistence(Some(path.clone()));
        let code = manager.create_pairing_code(DevicePermission::Control);
        let (token, device) = manager.exchange_pairing_code(&code, "Phone").expect("pair");
        assert!(manager.revoke_device(&device.id).unwrap());

        assert!(
            manager.list_devices().is_empty(),
            "revoking must delete the device from the list, not leave a tombstone"
        );
        assert!(matches!(
            manager.validate_token(&token),
            Err(AuthError::Unauthorized)
        ));

        let reopened = AuthManager::with_persistence(Some(path.clone()));
        assert!(
            reopened.list_devices().is_empty(),
            "a deleted device must not come back after reopen"
        );
        assert!(matches!(
            reopened.validate_token(&token),
            Err(AuthError::Unauthorized)
        ));

        let persisted = std::fs::read_to_string(&path).expect("read persisted state");
        assert!(
            !persisted.contains(&device.id),
            "the deleted device must not linger on disk: {persisted}"
        );
        assert!(
            !persisted.contains(&token),
            "the deleted device's token must not linger on disk: {persisted}"
        );
    }

    #[test]
    fn legacy_revoked_tombstones_are_pruned_when_the_store_is_loaded() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("remote-auth.json");
        let legacy = serde_json::json!({
            "devices": {
                "dead-id": {
                    "id": "dead-id",
                    "name": "Old Phone",
                    "permission": "control",
                    "createdAt": 1,
                    "lastSeenAt": 2,
                    "revoked": true
                },
                "live-id": {
                    "id": "live-id",
                    "name": "Current Phone",
                    "permission": "control",
                    "createdAt": 3,
                    "lastSeenAt": unix_now(),
                    "revoked": false
                }
            },
            "tokens": { "dead-token": "dead-id", "live-token": "live-id" }
        });
        std::fs::write(
            &path,
            serde_json::to_vec(&legacy).expect("serialize legacy state"),
        )
        .expect("write legacy state");

        let manager = AuthManager::with_persistence(Some(path));
        let listed = manager.list_devices();
        assert_eq!(
            listed.len(),
            1,
            "pre-existing revoked tombstones must be dropped on load"
        );
        assert_eq!(listed[0].id, "live-id");
        assert!(matches!(
            manager.validate_token("dead-token"),
            Err(AuthError::Unauthorized)
        ));
        assert_eq!(
            manager.validate_token("live-token").expect("live token").id,
            "live-id"
        );
    }

    #[test]
    fn validate_token_reuses_unchanged_snapshot_without_reloading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-auth.json");
        let manager = AuthManager::with_persistence(Some(path.clone()));
        let code = manager.create_pairing_code(DevicePermission::Control);
        let (token, device) = manager.exchange_pairing_code(&code, "Phone").unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(2))
            .unwrap();
        let reader = AuthManager::with_persistence(Some(path));
        reader
            .clock
            .store(device.last_seen_at, std::sync::atomic::Ordering::SeqCst);

        for _ in 0..20 {
            assert_eq!(reader.validate_token(&token).unwrap().id, device.id);
            assert!(matches!(
                reader.validate_token("unknown"),
                Err(AuthError::Unauthorized)
            ));
        }

        assert_eq!(
            reader
                .reload_count
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[test]
    fn validate_token_observes_immediate_cross_process_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-auth.json");
        let manager = AuthManager::with_persistence(Some(path.clone()));
        let code = manager.create_pairing_code(DevicePermission::Control);
        let (token, device) = manager.exchange_pairing_code(&code, "Phone").unwrap();
        let other = AuthManager::with_persistence(Some(path));
        assert!(manager.validate_token(&token).is_ok());

        assert!(other.revoke_device(&device.id).unwrap());

        assert!(matches!(
            manager.validate_token(&token),
            Err(AuthError::Unauthorized)
        ));
    }

    #[test]
    fn validate_token_detects_same_length_atomic_replacement_with_preserved_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-auth.json");
        let manager = AuthManager::with_persistence(Some(path.clone()));
        let code = manager.create_pairing_code(DevicePermission::Control);
        let (token, _) = manager.exchange_pairing_code(&code, "Phone").unwrap();
        let old_time = SystemTime::now() - Duration::from_secs(2);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        let reader = AuthManager::with_persistence(Some(path.clone()));
        let mut state = load_persisted_auth(&path).unwrap().unwrap();
        state.devices.values_mut().next().unwrap().name = "Other".into();
        let len = std::fs::metadata(&path).unwrap().len();

        write_private_json(&path, &state).unwrap();
        #[cfg(unix)]
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        assert_eq!(std::fs::metadata(&path).unwrap().len(), len);
        assert_eq!(reader.validate_token(&token).unwrap().name, "Other");
        assert_eq!(
            reader
                .reload_count
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[test]
    fn validate_token_observes_journal_when_cross_process_snapshot_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-auth.json");
        let manager = AuthManager::with_persistence(Some(path.clone()));
        let code = manager.create_pairing_code(DevicePermission::Control);
        let (token, device) = manager.exchange_pairing_code(&code, "Phone").unwrap();
        let other = AuthManager::with_persistence(Some(path));
        other.set_injected_snapshot_failure(true);

        assert!(matches!(
            other.revoke_device(&device.id),
            Err(AuthError::Storage(_))
        ));

        assert!(matches!(
            manager.validate_token(&token),
            Err(AuthError::Unauthorized)
        ));
    }

    #[tokio::test]
    async fn validate_token_async_accepts_valid_and_rejects_unknown_tokens() {
        let dir = tempfile::tempdir().unwrap();
        for path in [None, Some(dir.path().join("remote-auth.json"))] {
            let manager = Arc::new(AuthManager::with_persistence(path));
            let code = manager.create_pairing_code(DevicePermission::Control);
            let (token, device) = manager.exchange_pairing_code(&code, "Phone").unwrap();

            assert_eq!(
                manager.validate_token_async(&token).await.unwrap().id,
                device.id
            );
            assert!(matches!(
                manager.validate_token_async("unknown").await,
                Err(AuthError::Unauthorized)
            ));
        }
    }

    #[tokio::test]
    async fn validate_token_async_observes_cross_process_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-auth.json");
        let manager = Arc::new(AuthManager::with_persistence(Some(path.clone())));
        let code = manager.create_pairing_code(DevicePermission::Control);
        let (token, device) = manager.exchange_pairing_code(&code, "Phone").unwrap();
        let other = AuthManager::with_persistence(Some(path));
        assert!(manager.validate_token_async(&token).await.is_ok());

        assert!(other.revoke_device(&device.id).unwrap());

        assert!(matches!(
            manager.validate_token_async(&token).await,
            Err(AuthError::Unauthorized)
        ));
    }

    #[test]
    fn validate_token_throttles_disk_persistence() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("remote-auth.json");
        let manager = AuthManager::with_persistence(Some(path.clone()));
        let code = manager.create_pairing_code(DevicePermission::Control);
        let (token, device) = manager.exchange_pairing_code(&code, "Phone").expect("pair");
        assert!(path.exists(), "pairing must persist immediately");

        // Remove the file on disk to observe whether validate_token writes to disk
        std::fs::remove_file(&path).expect("remove file");
        assert!(!path.exists());

        // Validating token right after pairing must not rewrite to disk (<60s)
        let validated = manager.validate_token(&token).expect("validate");
        assert_eq!(validated.name, "Phone");
        assert!(
            !path.exists(),
            "validate_token must not persist to disk on every request"
        );

        // When >= 60s have elapsed since last persist, validate_token flushes to disk
        manager.set_last_persisted_at(
            Instant::now()
                .checked_sub(Duration::from_secs(65))
                .expect("instant subtraction"),
        );
        let validated_after = manager
            .validate_token(&token)
            .expect("validate after interval");
        assert_eq!(validated_after.name, "Phone");
        assert!(
            path.exists(),
            "validate_token must persist to disk once >=60s has elapsed"
        );

        // Revoking must persist immediately
        std::fs::remove_file(&path).expect("remove file before revoke");
        assert!(!path.exists());
        assert!(manager.revoke_device(&device.id).unwrap());
        assert!(path.exists(), "revoke_device must persist immediately");
    }

    #[tokio::test]
    async fn test_p03_begin_transaction_runtime_io_failure_propagates_storage_error() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store_dir = temp_dir.path().join("store");
        std::fs::create_dir_all(&store_dir).unwrap();
        let auth_path = store_dir.join("remote-auth.json");
        let lock_path = auth_path.with_extension("tx.lock");
        // A directory where the lock file belongs cannot be opened for writing by any user,
        // root included, so the failure does not depend on who runs the test.
        #[cfg(unix)]
        std::fs::create_dir(&lock_path).unwrap();
        #[cfg(windows)]
        let original_perms = {
            std::fs::File::create(&lock_path).unwrap();
            let mut perms = std::fs::metadata(&lock_path).unwrap().permissions();
            let original = perms.clone();
            perms.set_readonly(true);
            std::fs::set_permissions(&lock_path, perms).unwrap();
            original
        };

        let manager = AuthManager::with_persistence(Some(auth_path));
        // A freshly loaded, unchanged store answers from memory without a transaction; age the
        // last persist so validation has to take the transaction this test is about.
        manager.set_last_persisted_at(
            Instant::now()
                .checked_sub(LAST_SEEN_PERSIST_INTERVAL + Duration::from_secs(5))
                .expect("instant subtraction"),
        );

        let result = manager.validate_token("any-token");

        #[cfg(windows)]
        {
            let _ = std::fs::set_permissions(&lock_path, original_perms);
        }

        assert!(
            result.is_err(),
            "validate_token must return an error on runtime I/O failure"
        );
        assert!(
            matches!(result, Err(AuthError::Storage(_))),
            "expected AuthError::Storage, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_p02_pairing_fails_when_storage_unwritable() {
        let temp_dir = tempfile::tempdir().unwrap();
        let base_dir = temp_dir.path().join("auth");
        std::fs::create_dir_all(&base_dir).unwrap();
        let auth_path = base_dir.join("remote-auth.json");
        let manager = AuthManager::with_persistence(Some(auth_path.clone()));

        let code = manager.create_pairing_code(DevicePermission::Control);

        // Inject snapshot storage failure (e.g. disk full)
        manager.set_injected_snapshot_failure(true);

        let exchange_res = manager.exchange_pairing_code(&code, "Test Device");

        assert!(
            exchange_res.is_err(),
            "pairing exchange must fail when durable persistence fails, but got: {:?}",
            exchange_res
        );
        assert!(
            matches!(exchange_res, Err(AuthError::Storage(_))),
            "pairing exchange must return typed Storage error, got: {:?}",
            exchange_res
        );

        // Reopened manager must not contain the uncommitted device
        manager.set_injected_snapshot_failure(false);
        let reopened = AuthManager::with_persistence(Some(auth_path));
        assert!(reopened.list_devices().is_empty());
    }

    #[tokio::test]
    async fn test_p02_revoke_under_injected_disk_full_leaves_fail_closed_durable_record() {
        let temp_dir = tempfile::tempdir().unwrap();
        let base_dir = temp_dir.path().join("auth");
        std::fs::create_dir_all(&base_dir).unwrap();
        let auth_path = base_dir.join("remote-auth.json");
        let manager = AuthManager::with_persistence(Some(auth_path.clone()));

        // Pair device successfully
        let code = manager.create_pairing_code(DevicePermission::Control);
        let (token, device) = manager
            .exchange_pairing_code(&code, "Test Device")
            .expect("pairing must succeed");
        assert!(manager.validate_token(&token).is_ok());

        // Inject disk-full during snapshot write
        manager.set_injected_snapshot_failure(true);

        // Revocation fails durable snapshot write, but writes revocation journal
        let revoke_res = manager.revoke_device(&device.id);
        assert!(
            matches!(revoke_res, Err(AuthError::Storage(_))),
            "revoke under disk-full must return typed Storage error, got: {revoke_res:?}"
        );

        // Revocation journal file must exist and contain the revoked device id
        let journal_path = auth_path.with_extension("revocations");
        assert!(journal_path.exists(), "revocation journal file must exist");
        let journal_content = std::fs::read_to_string(&journal_path).expect("read journal");
        assert!(
            journal_content.contains(&device.id),
            "journal must contain device id: {journal_content}"
        );

        // On restart (reopen with normal persistence), device must fail-closed (pruned via journal)
        let reopened = AuthManager::with_persistence(Some(auth_path.clone()));
        assert!(
            reopened.list_devices().is_empty(),
            "revoked device must be pruned upon reload"
        );
        assert!(
            matches!(
                reopened.validate_token(&token),
                Err(AuthError::Unauthorized)
            ),
            "revoked token must be unauthorized"
        );

        // N3 extension: durable journal unreadable while previous snapshot remains readable must reject token, not accept it
        std::fs::write(&journal_path, b"\xFF\xFE\xFD\x80\x81").unwrap();
        let unreadable_journal_manager = AuthManager::with_persistence(Some(auth_path.clone()));
        assert!(
            unreadable_journal_manager.validate_token(&token).is_err(),
            "durable journal unreadable while previous snapshot remains readable must reject token"
        );
    }

    #[tokio::test]
    async fn test_n3_unreadable_journal_with_readable_snapshot_fails_closed() {
        let temp_dir = tempfile::tempdir().unwrap();
        let base_dir = temp_dir.path().join("auth");
        std::fs::create_dir_all(&base_dir).unwrap();
        let auth_path = base_dir.join("remote-auth.json");
        let manager = AuthManager::with_persistence(Some(auth_path.clone()));

        // Pair device successfully
        let code = manager.create_pairing_code(DevicePermission::Control);
        let (token, _device) = manager
            .exchange_pairing_code(&code, "Test Device")
            .expect("pairing must succeed");
        assert!(manager.validate_token(&token).is_ok());

        // Corrupt the revocation journal with invalid non-UTF-8 bytes
        let journal_path = auth_path.with_extension("revocations");
        std::fs::write(&journal_path, b"\xFF\xFE\xFD\x80\x81").unwrap();

        // When the journal is unreadable, authentication MUST fail closed (reject token)
        let reopened = AuthManager::with_persistence(Some(auth_path.clone()));
        let validation_res = reopened.validate_token(&token);
        assert!(
            validation_res.is_err(),
            "unreadable journal must reject token (fail closed), but got: {validation_res:?}"
        );
    }

    #[tokio::test]
    async fn test_edge_concurrent_pairing_claims_single_winner() {
        let temp_dir = tempfile::tempdir().unwrap();
        let auth_path = temp_dir.path().join("remote-auth.json");
        let manager = Arc::new(AuthManager::with_persistence(Some(auth_path)));

        let code = manager.create_pairing_code(DevicePermission::Control);

        let manager1 = Arc::clone(&manager);
        let code1 = code.clone();
        let task1 = tokio::spawn(async move { manager1.exchange_pairing_code(&code1, "Device 1") });

        let manager2 = Arc::clone(&manager);
        let code2 = code.clone();
        let task2 = tokio::spawn(async move { manager2.exchange_pairing_code(&code2, "Device 2") });

        let (res1, res2) = tokio::join!(task1, task2);
        let res1 = res1.expect("task1 join");
        let res2 = res2.expect("task2 join");

        let (winner, loser) = match (res1, res2) {
            (Ok(w), Err(l)) => (w, l),
            (Err(l), Ok(w)) => (w, l),
            (r1, r2) => {
                panic!("Expected exactly one winner and one loser, got: r1={r1:?}, r2={r2:?}")
            }
        };

        assert_eq!(loser, AuthError::InvalidPairingCode);
        assert!(!winner.0.is_empty());
        assert_eq!(manager.list_devices().len(), 1);
    }

    fn peer(last: u8) -> Option<IpAddr> {
        Some(IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, last)))
    }

    #[test]
    fn one_source_exhausting_its_budget_does_not_lock_out_another() {
        let manager = AuthManager::new();
        let code = manager.create_pairing_code(DevicePermission::View);
        for _ in 0..PAIRING_FAILURE_BUDGET {
            assert!(matches!(
                manager.exchange_pairing_code_from("000000", "guess", None, None, peer(2)),
                Err(AuthError::InvalidPairingCode)
            ));
        }
        assert!(matches!(
            manager.exchange_pairing_code_from(&code, "attacker", None, None, peer(2)),
            Err(AuthError::PairingRateLimited)
        ));
        let (token, device) = manager
            .exchange_pairing_code_from(&code, "owner", None, None, peer(3))
            .expect("a different source keeps its own budget");
        assert_eq!(device.permission, DevicePermission::View);
        assert_eq!(manager.validate_token(&token).unwrap().id, device.id);
    }

    #[test]
    fn remaining_attempts_count_down_per_source() {
        let manager = AuthManager::new();
        manager.create_pairing_code(DevicePermission::View);
        assert_eq!(
            manager.pairing_attempts_remaining_from(peer(2)),
            PAIRING_FAILURE_BUDGET
        );
        assert!(manager
            .exchange_pairing_code_from("000000", "guess", None, None, peer(2))
            .is_err());
        assert_eq!(manager.pairing_attempts_remaining_from(peer(2)), 4);
        assert_eq!(
            manager.pairing_attempts_remaining_from(peer(3)),
            PAIRING_FAILURE_BUDGET
        );
        for _ in 1..PAIRING_FAILURE_BUDGET {
            assert!(manager
                .exchange_pairing_code_from("000000", "guess", None, None, peer(2))
                .is_err());
        }
        assert_eq!(manager.pairing_attempts_remaining_from(peer(2)), 0);
    }

    #[test]
    fn the_budget_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-auth.json");
        let manager = AuthManager::with_persistence(Some(path.clone()));
        let code = manager.create_pairing_code(DevicePermission::Control);
        for _ in 0..PAIRING_FAILURE_BUDGET {
            assert!(manager
                .exchange_pairing_code_from("000000", "guess", None, None, peer(2))
                .is_err());
        }
        drop(manager);

        let restarted = AuthManager::with_persistence(Some(path));
        assert!(matches!(
            restarted.exchange_pairing_code_from(&code, "after restart", None, None, peer(2)),
            Err(AuthError::PairingRateLimited)
        ));
        assert!(restarted
            .exchange_pairing_code_from(&code, "owner", None, None, peer(3))
            .is_ok());
    }

    #[test]
    fn a_machine_code_allows_at_most_the_global_ceiling_over_its_lifetime() {
        let manager = AuthManager::new();
        let code = manager
            .create_scoped_pairing_code(DevicePermission::Control, DeviceAccessScope::Machine)
            .unwrap();
        let issued_at = manager.pairing_window.read().codes[&code].created_at;
        let lifetime = pairing_code_lifetime(DeviceAccessScope::Machine);
        let mut source = 0u32;
        let mut guess = |at: Duration| {
            source += 1;
            // Every guess comes from a fresh source, so only the ceiling can stop it.
            let ip = IpAddr::V4(std::net::Ipv4Addr::from(0x0a00_0000 + source));
            manager.exchange_pairing_code_at(
                "000000",
                "distributed",
                None,
                None,
                &pairing_source_key(Some(ip)),
                issued_at + at,
            )
        };
        let accepted = |result: &Result<(String, DeviceInfo), AuthError>| {
            !matches!(result, Err(AuthError::PairingRateLimited))
        };

        // A burst at issue time spends the whole ceiling at once.
        let burst: Vec<_> = (0..2 * PAIRING_GLOBAL_FAILURE_CEILING)
            .map(|_| guess(Duration::ZERO))
            .collect();
        let mut total = burst.iter().filter(|r| accepted(r)).count();
        assert_eq!(total, PAIRING_GLOBAL_FAILURE_CEILING as usize);
        // One more guess every second for the rest of the 600 s lifetime: a
        // budget that reset every 60 s would accept more here.
        for second in 1..lifetime.as_secs() {
            total += usize::from(accepted(&guess(Duration::from_secs(second))));
        }
        assert_eq!(total, PAIRING_GLOBAL_FAILURE_CEILING as usize);
    }

    #[test]
    fn set_device_permission_persist_failure_does_not_authorize_unpersisted_elevation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-auth.json");
        let manager = AuthManager::with_persistence(Some(path.clone()));
        let code = manager.create_pairing_code(DevicePermission::View);
        let (token, device) = manager.exchange_pairing_code(&code, "Viewer").unwrap();
        assert_eq!(
            manager.validate_token(&token).unwrap().permission,
            DevicePermission::View
        );

        manager.set_injected_snapshot_failure(true);
        let err = manager
            .set_device_permission(&device.id, DevicePermission::Control)
            .expect_err("elevation must fail when durable persistence fails");
        assert!(
            matches!(err, PermissionChangeError::Auth(AuthError::Storage(_))),
            "expected storage error, got {err:?}"
        );
        assert!(
            manager.loaded_fingerprint.read().is_none(),
            "failed persist_durable must leave loaded_fingerprint cleared"
        );

        let validated = manager
            .validate_token(&token)
            .expect("device token remains valid with original permission");
        assert_eq!(
            validated.permission,
            DevicePermission::View,
            "validate_token must not authorize unpersisted elevated permission"
        );
        assert_eq!(manager.list_devices()[0].permission, DevicePermission::View);

        manager.set_injected_snapshot_failure(false);
        let reopened = AuthManager::with_persistence(Some(path));
        assert_eq!(
            reopened.validate_token(&token).unwrap().permission,
            DevicePermission::View
        );
    }
}
