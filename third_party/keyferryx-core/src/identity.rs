//! Broker-owned device keys and persistence. No secret-export API is provided.
use std::{cell::RefCell, collections::HashMap, fmt, io};

mod file;
#[cfg(target_os = "macos")]
mod macos;

use age::secrecy::ExposeSecret;
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use zeroize::Zeroizing;

pub use file::FileStore;

const SERVICE: &str = "org.keyferryx.device";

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
pub struct MemoryStore(RefCell<HashMap<DeviceId, Secret>>);
impl fmt::Debug for MemoryStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MemoryStore([REDACTED])")
    }
}
impl IdentityStore for MemoryStore {
    fn load(&self, device: DeviceId) -> Result<Option<Secret>, IdentityError> {
        Ok(self
            .0
            .borrow()
            .get(&device)
            .map(|secret| Secret(secret.0.clone())))
    }
    fn store(&self, device: DeviceId, secret: &Secret) -> Result<(), IdentityError> {
        self.0.borrow_mut().insert(device, Secret(secret.0.clone()));
        Ok(())
    }
    fn delete(&self, device: DeviceId) -> Result<(), IdentityError> {
        self.0.borrow_mut().remove(&device);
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
