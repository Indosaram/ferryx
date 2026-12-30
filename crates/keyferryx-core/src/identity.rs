//! Broker-owned device keys and persistence. No secret-export API is provided.
use std::{
    collections::HashMap,
    fmt, io,
    sync::{RwLock, RwLockReadGuard, RwLockWriteGuard},
};

mod file;
#[cfg(target_os = "macos")]
mod macos;

use age::secrecy::ExposeSecret;
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use zeroize::Zeroizing;

pub use file::FileStore;

const SERVICE: &str = "org.keyferryx.device";
/// Broker-home file recording the ACL strength actually applied at creation.
pub const ACL_MARKER_FILE: &str = "identity-acl";
/// Domain separator for the signed ACL marker.
const ACL_MARKER_DOMAIN: &[u8] = b"keyferryx-identity-acl-v1\0";

/// Stable UUID v4 identifying a device, not an authorization capability.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct DeviceId(uuid::Uuid);
impl DeviceId {
    /// Generates a fresh device identifier.
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }
}
impl Default for DeviceId {
    fn default() -> Self {
        Self::new()
    }
}
impl std::str::FromStr for DeviceId {
    type Err = IdentityError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let id = uuid::Uuid::parse_str(value).map_err(|_| IdentityError::InvalidSecret)?;
        match id.get_version() {
            Some(uuid::Version::Random) => Ok(Self(id)),
            _ => Err(IdentityError::InvalidSecret),
        }
    }
}
impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Persistence failures never include serialized key material.
#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("identity file permissions must be 0600")]
    InsecurePermissions,
    #[error("file identity requires Linux and KEYFERRYX_ALLOW_FILE_IDENTITY=1")]
    FileFallbackDisabled,
    #[error("invalid serialized device identity")]
    InvalidSecret,
    #[error("identity storage I/O failed")]
    Io(#[from] io::Error),
    #[error("OS credential store unavailable")]
    Keyring(#[from] keyring::Error),
    #[cfg(target_os = "macos")]
    #[error("macOS access control failed")]
    Access(#[from] security_framework::base::Error),
}

/// Opaque, zeroizing serialized key pair. Debug never reveals its contents.
pub struct Secret(Zeroizing<Vec<u8>>);
impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Broker storage adapter. Loaded bytes remain opaque outside this module.
pub trait IdentityStore {
    fn load(&self, device: DeviceId) -> Result<Option<Secret>, IdentityError>;
    fn store(&self, device: DeviceId, secret: &Secret) -> Result<(), IdentityError>;
    fn delete(&self, device: DeviceId) -> Result<(), IdentityError>;

    /// Access policy applied when this store created an item during this run.
    ///
    /// The broker signs this into the ACL marker, so the marker is written by
    /// the identity owner rather than by whoever can write the home directory.
    fn applied_acl(&self) -> Option<AclStrength> {
        None
    }
}

/// Secret-bearing device identity; owned exclusively by the broker.
pub struct Identity {
    device: DeviceId,
    pub(crate) age: age::x25519::Identity,
    signing: SigningKey,
}
impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Identity([REDACTED])")
    }
}
impl Identity {
    pub const fn device_id(&self) -> DeviceId {
        self.device
    }
    pub fn recipient(&self) -> age::x25519::Recipient {
        self.age.to_public()
    }
    pub fn verifying_key(&self) -> VerifyingKey {
        self.signing.verifying_key()
    }
    /// Signs broker records without exporting the signing key.
    pub fn sign(&self, message: &[u8]) -> ed25519_dalek::Signature {
        self.signing.sign(message)
    }
    pub(crate) fn signing_key(&self) -> SigningKey {
        self.signing.clone()
    }
}

/// Loads or creates keys for the broker ONLY. CLI/MCP clients must use broker IPC.
/// The caller must retain the public device ID across broker restarts.
///
/// # Errors
/// Returns storage errors or `InvalidSecret` for a malformed/mismatched item.
pub fn load_for_broker(
    store: &dyn IdentityStore,
    device: DeviceId,
) -> Result<Identity, IdentityError> {
    match store.load(device)? {
        Some(secret) => {
            let mut fields = secret.0.splitn(3, |byte| *byte == b'\n');
            let id = fields.next().ok_or(IdentityError::InvalidSecret)?;
            let seed = fields.next().ok_or(IdentityError::InvalidSecret)?;
            let age = fields.next().ok_or(IdentityError::InvalidSecret)?;
            if id != device.to_string().as_bytes() || seed.len() != 64 {
                return Err(IdentityError::InvalidSecret);
            }
            let mut bytes = Zeroizing::new([0u8; 32]);
            for (target, pair) in bytes.iter_mut().zip(seed.chunks_exact(2)) {
                let hex = std::str::from_utf8(pair).map_err(|_| IdentityError::InvalidSecret)?;
                *target = u8::from_str_radix(hex, 16).map_err(|_| IdentityError::InvalidSecret)?;
            }
            Ok(Identity {
                device,
                age: std::str::from_utf8(age)
                    .map_err(|_| IdentityError::InvalidSecret)?
                    .parse()
                    .map_err(|_| IdentityError::InvalidSecret)?,
                signing: SigningKey::from_bytes(&bytes),
            })
        }
        None => {
            use std::io::Write;
            let identity = Identity {
                device,
                age: age::x25519::Identity::generate(),
                signing: SigningKey::generate(&mut rand_core::OsRng),
            };
            let mut serialized = Zeroizing::new(Vec::new());
            writeln!(serialized, "{device}")?;
            let seed = Zeroizing::new(identity.signing.to_bytes());
            for byte in seed.iter() {
                write!(serialized, "{byte:02x}")?;
            }
            writeln!(serialized)?;
            serialized.extend_from_slice(identity.age.to_string().expose_secret().as_bytes());
            store.store(device, &Secret(serialized))?;
            Ok(identity)
        }
    }
}

/// Ephemeral storage for tests; never accesses the OS keystore.
#[derive(Default)]
pub struct MemoryStore(RwLock<HashMap<DeviceId, Secret>>);
impl fmt::Debug for MemoryStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MemoryStore([REDACTED])")
    }
}
impl IdentityStore for MemoryStore {
    fn load(&self, device: DeviceId) -> Result<Option<Secret>, IdentityError> {
        let guard: RwLockReadGuard<'_, HashMap<DeviceId, Secret>> =
            self.0.read().map_err(|_| IdentityError::InvalidSecret)?;
        Ok(guard.get(&device).map(|secret| Secret(secret.0.clone())))
    }
    fn store(&self, device: DeviceId, secret: &Secret) -> Result<(), IdentityError> {
        let mut guard: RwLockWriteGuard<'_, HashMap<DeviceId, Secret>> =
            self.0.write().map_err(|_| IdentityError::InvalidSecret)?;
        guard.insert(device, Secret(secret.0.clone()));
        Ok(())
    }
    fn delete(&self, device: DeviceId) -> Result<(), IdentityError> {
        let mut guard: RwLockWriteGuard<'_, HashMap<DeviceId, Secret>> =
            self.0.write().map_err(|_| IdentityError::InvalidSecret)?;
        guard.remove(&device);
        Ok(())
    }
}

/// Access policy actually applied when the OS keystore item was created.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AclStrength {
    /// Only the creating executable is trusted for silent reads (macOS only).
    /// Other same-uid binaries trigger a macOS confirmation dialog instead.
    BinaryScoped,
    /// Platform default access; no executable restriction was applied.
    Default,
}

/// Runs the binary-scoped creation first and falls back to the plain creation.
///
/// Kept free of keychain calls so the selection logic is testable everywhere.
/// # Errors
/// Returns the fallback error; a failed scoped attempt alone is not fatal.
#[cfg(any(target_os = "macos", test))]
fn create_with_acl_fallback(
    scoped: impl FnOnce() -> Result<(), IdentityError>,
    fallback: impl FnOnce() -> Result<(), IdentityError>,
) -> Result<AclStrength, IdentityError> {
    match scoped() {
        Ok(()) => Ok(AclStrength::BinaryScoped),
        Err(error) => {
            eprintln!("WARNING: binary-scoped ACL failed, using default keychain access: {error}");
            fallback()?;
            Ok(AclStrength::Default)
        }
    }
}

impl AclStrength {
    /// Whether the store fell back from binary-scoped to default access.
    #[must_use]
    pub const fn is_degraded(self) -> bool {
        matches!(self, Self::Default)
    }

    /// Optional audit reason string for a degraded fallback.
    #[must_use]
    pub const fn degradation_reason(self) -> Option<&'static str> {
        match self {
            Self::BinaryScoped => None,
            Self::Default => Some("acl_default_fallback"),
        }
    }
}

/// Returns whether this broker home reports a degraded identity ACL.
///
/// The marker is authorization-relevant state: it decides whether `status` and
/// the audit chain report that the keystore item fell back to platform-default
/// access. A plain text file would let a same-UID writer hide that fallback, so
/// the marker is an Ed25519 envelope over the device id and strength. A marker
/// that exists but does not verify is reported as degraded, never as
/// binary-scoped, so damage can only make the report more pessimistic. An absent
/// marker is not evidence either way: it means no store recorded a strength, so
/// it is not reported as a fallback that never happened.
#[must_use]
pub fn acl_strength(home: &std::path::Path, identity: &Identity) -> bool {
    match read_acl_marker(home, identity) {
        Ok(Some(strength)) => strength.is_degraded(),
        Ok(None) => false,
        Err(()) => true,
    }
}

fn acl_marker_preimage(device_id: &str, strength: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(ACL_MARKER_DOMAIN.len() + device_id.len() + strength.len());
    bytes.extend_from_slice(ACL_MARKER_DOMAIN);
    bytes.extend_from_slice(device_id.as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(strength.as_bytes());
    bytes
}

/// Reads and verifies the ACL marker.
///
/// `Ok(None)` means no marker was written, `Ok(Some)` means one verified, and
/// `Err(())` means a marker is present but unusable, which the caller must treat
/// as degraded.
fn read_acl_marker(home: &std::path::Path, identity: &Identity) -> Result<Option<AclStrength>, ()> {
    let text = match std::fs::read_to_string(home.join(ACL_MARKER_FILE)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    let fields = text.split_whitespace().collect::<Vec<_>>();
    let [strength, device_id, signature] = fields[..] else {
        return Err(());
    };
    if device_id != identity.device_id().to_string() {
        return Err(());
    }
    let signature = signature
        .parse::<ed25519_dalek::Signature>()
        .map_err(|_| ())?;
    identity
        .verifying_key()
        .verify_strict(&acl_marker_preimage(device_id, strength), &signature)
        .map_err(|_| ())?;
    match strength {
        "binary_scoped" => Ok(Some(AclStrength::BinaryScoped)),
        "default" => Ok(Some(AclStrength::Default)),
        _ => Err(()),
    }
}

/// Persists a signed identity ACL marker for later `Status` reporting.
///
/// # Errors
/// Returns a filesystem failure.
pub fn record_acl_strength(
    home: &std::path::Path,
    identity: &Identity,
    strength: AclStrength,
) -> Result<(), IdentityError> {
    std::fs::create_dir_all(home)?;
    let text = match strength {
        AclStrength::BinaryScoped => "binary_scoped",
        AclStrength::Default => "default",
    };
    let device_id = identity.device_id().to_string();
    let signature = identity.sign(&acl_marker_preimage(&device_id, text));
    std::fs::write(
        home.join(ACL_MARKER_FILE),
        format!("{text} {device_id} {signature}"),
    )?;
    Ok(())
}

/// Stores the item with the platform default access policy.
fn store_with_default_access(device: DeviceId, secret: &Secret) -> Result<(), IdentityError> {
    let entry = keyring::Entry::new(SERVICE, &format!("device:{device}"))?;
    entry.set_secret(secret.0.as_slice())?;
    Ok(())
}

/// OS keystore, service `org.keyferryx.device`, account `device:<UUID>`.
///
/// # Enforced access control
/// The broker reads this item on every daemon start and handover, including
/// headless runs, so reading it must never require user presence.
///
/// - macOS: the item is a legacy login-keychain generic password whose
///   `SecAccess` trusted-application list contains only `std::env::current_exe()`.
///   That executable reads it silently; any other same-uid binary gets a macOS
///   confirmation dialog. This is an OS-managed ACL: it does not stop root, code
///   injection into this binary, or a user explicitly approving another binary.
///   If ACL creation fails, the item is written with the default keychain access
///   and a warning is logged; `create` reports which policy was applied.
/// - Other platforms: the OS keystore default applies with no executable
///   restriction, because the platform exposes no equivalent per-binary ACL.
///
/// Items created earlier keep the ACL they were written with.
#[derive(Debug, Default)]
pub struct KeyringStore;
impl KeyringStore {
    /// Creates a keystore item and reports the access policy actually applied.
    ///
    /// # Errors
    /// Returns an error only when storing with the platform default also fails.
    pub fn create(&self, device: DeviceId, secret: &Secret) -> Result<AclStrength, IdentityError> {
        #[cfg(target_os = "macos")]
        {
            create_with_acl_fallback(
                || macos::create(device, secret),
                || store_with_default_access(device, secret),
            )
        }
        #[cfg(not(target_os = "macos"))]
        {
            store_with_default_access(device, secret)?;
            Ok(AclStrength::Default)
        }
    }
}
impl IdentityStore for KeyringStore {
    fn load(&self, device: DeviceId) -> Result<Option<Secret>, IdentityError> {
        match keyring::Entry::new(SERVICE, &format!("device:{device}"))?.get_secret() {
            Ok(bytes) => Ok(Some(Secret(Zeroizing::new(bytes)))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
    fn store(&self, device: DeviceId, secret: &Secret) -> Result<(), IdentityError> {
        self.create(device, secret).map(|_| ())
    }

    fn delete(&self, device: DeviceId) -> Result<(), IdentityError> {
        keyring::Entry::new(SERVICE, &format!("device:{device}"))?.delete_credential()?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/identity/mod.rs"]
mod tests;
