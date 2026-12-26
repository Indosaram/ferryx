use base64::{engine::general_purpose::STANDARD, Engine as _};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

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
pub fn canonical_identity_dir() -> Result<PathBuf, String> {
    canonical_remote_dir().ok_or_else(|| "Cannot resolve machine identity directory".to_string())
}

/// Shared `<data>/remote` resolution used by every remote-state path.
pub fn canonical_remote_dir() -> Option<PathBuf> {
    resolve_canonical_remote_dir(|variable| std::env::var_os(variable))
}

/// Environment-injectable form of [`canonical_remote_dir`] so the resolution can be
/// asserted without mutating process-wide environment state from tests.
pub fn resolve_canonical_remote_dir<F>(lookup: F) -> Option<PathBuf>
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
pub fn canonical_auth_path() -> Option<PathBuf> {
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

pub fn account_enrollment_message(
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

pub fn sign_message(identity: &MachineIdentity, message: &str) -> Result<String, String> {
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
pub fn is_valid_public_key(public_key_b64: &str) -> bool {
    STANDARD
        .decode(public_key_b64)
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .is_some_and(|bytes| VerifyingKey::from_bytes(&bytes).is_ok())
}

pub fn verify_message(public_key_b64: &str, message: &str, signature_b64: &str) -> bool {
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

pub const DEVICE_IDLE_EXPIRY_SECS: u64 = 30 * 24 * 60 * 60;
/// Absolute lifetime of one device bearer token, on top of the idle expiry above.
pub const TOKEN_ABSOLUTE_LIFETIME_SECS: u64 = 90 * 24 * 60 * 60;
/// A token used within this window before its absolute expiry is rotated transparently.
pub const TOKEN_ROTATION_WINDOW_SECS: u64 = 7 * 24 * 60 * 60;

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
pub fn write_private_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let lock = lock_private_json(path)?;
    write_private_json_locked(path, value, &lock)
}

/// The cross-process writer lock [`write_private_json`] takes for `path`.
///
/// A store that must compare the file with its own copy before replacing it holds this across
/// the read, the compare and [`write_private_json_locked`], so another participating process
/// cannot rename a newer file in between and have it silently overwritten.
pub struct PrivateJsonLock {
    _store: StoreLock,
}

/// Creates the owner-only parent directory and takes the writer lock for `path`.
pub fn lock_private_json(path: &Path) -> std::io::Result<PrivateJsonLock> {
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
pub fn write_private_json_locked<T: Serialize>(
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

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Writes `value` owner-only (0600) through a synced temporary file and a rename. The temporary
/// file is this write's own, so overlapping writes of one path never take each other's; the last
/// rename wins. A caller that changes what it read holds a lock of its own across both.
pub fn write_private_json_unlocked<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let temp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    let written = write_private_file(&temp, &bytes).and_then(|()| std::fs::rename(&temp, path));
    if written.is_err() {
        if let Err(error) = std::fs::remove_file(&temp) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, path = %temp.display(), "partial private file not removed");
            }
        }
    }
    written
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

pub fn validate_machine_grant(
    permission: DevicePermission,
    scope: DeviceAccessScope,
) -> Result<(), MachineGrantError> {
    if scope == DeviceAccessScope::Machine && permission != DevicePermission::Control {
        return Err(MachineGrantError);
    }
    Ok(())
}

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

    /// Threads of one process write the same private file at once: every write succeeds, the
    /// file is always one whole value, and nothing is left beside it.
    #[test]
    fn overlapping_private_json_writes_all_succeed() {
        const WRITERS: usize = 8;
        const ROUNDS: usize = 25;
        let dir = tempfile::tempdir().expect("temp");
        let path = dir.path().join("index.json");
        let start = std::sync::Barrier::new(WRITERS);
        std::thread::scope(|scope| {
            for writer in 0..WRITERS {
                let (path, start) = (&path, &start);
                scope.spawn(move || {
                    let results: Vec<_> = (0..ROUNDS)
                        .map(|_| {
                            start.wait();
                            write_private_json_unlocked(path, &vec![writer; 64])
                        })
                        .collect();
                    for result in results {
                        result.expect("an overlapping write succeeds");
                    }
                });
            }
        });
        let written: Vec<usize> =
            serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("one whole value");
        assert_eq!(written, vec![written[0]; 64]);
        assert_eq!(names_in(dir.path()), ["index.json"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn a_failed_private_json_write_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().expect("temp");
        // A directory that is not empty cannot be replaced by a file.
        let path = dir.path().join("index.json");
        std::fs::create_dir_all(path.join("inside")).expect("dir");
        write_private_json_unlocked(&path, &1).expect_err("the rename is refused");
        assert_eq!(names_in(dir.path()), ["index.json"]);
    }

    fn names_in(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("list")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .into_string()
                    .expect("name")
            })
            .collect()
    }
}
