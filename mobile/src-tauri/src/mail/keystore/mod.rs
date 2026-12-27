//! The key of the phone's mail store, held by the OS keystore.
//!
//! [`open_store_key`] returns the directory and key to hand to `ferryx_mail::host::open_idle`. A
//! database whose key is gone or unreadable is reported ([`MailKeyError::needs_reset`]) and left
//! alone; only [`reset_store`], called with the user's confirmation, removes it. The whole
//! `<data>/mail` directory is kept out of iCloud and Android backup, so a restored phone signs in
//! again instead of carrying a database whose this-device-only key it cannot have.
//!
//! [`load_or_create_secret`] keeps other per-installation 32-byte secrets (such as an Ed25519
//! seed) under the same platform protection; resetting the mail store does not touch them.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use rand::rngs::OsRng;
use rand::RngCore;
use zeroize::Zeroizing;

#[cfg(target_os = "android")]
pub mod android;
#[cfg(target_os = "ios")]
pub mod ios;

/// The secret name of the mail store key, the same as the daemon's keystore account.
const STORE_KEY_NAME: &str = "ferryx-mail-store-key";

/// Serializes create and reset: two first callers must never each create a key.
static GATE: Mutex<()> = Mutex::new(());

/// Why a platform keystore could not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeystoreError {
    /// An entry exists but cannot be unwrapped into a key, and never will be.
    Malformed,
    /// Anything that may succeed later (locked device, keystore service failure).
    Unavailable(String),
}

/// What the mail store needs from the operating system.
pub trait MailPlatform: Send + Sync {
    /// The app-private directory that holds the `mail` directory.
    fn data_dir(&self) -> Result<PathBuf, KeystoreError>;
    /// Keeps `mail_dir` and everything in it out of device backups.
    fn exclude_from_backup(&self, mail_dir: &Path) -> Result<(), KeystoreError>;
    /// The secret saved as `name`, or `None` when there is none.
    fn load(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>, KeystoreError>;
    fn store(&self, name: &str, secret: &[u8; 32]) -> Result<(), KeystoreError>;
    /// Removes `name`; a missing entry is success.
    fn delete(&self, name: &str) -> Result<(), KeystoreError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailKeyError {
    /// The database exists but its key does not.
    KeyMissing,
    /// The keystore holds something that is not a 32-byte key.
    KeyMalformed,
    /// The keystore cannot be used right now. Nothing is known to be lost.
    Unavailable(String),
    /// The mail directory could not be read, created or removed.
    Storage(String),
    /// [`reset_store`] was called without the user's confirmation.
    ResetNotConfirmed,
    /// [`reset_store`] was called for a store that is not broken.
    ResetNotNeeded,
    /// The name is reserved for the mail store key.
    ReservedName,
}

impl MailKeyError {
    /// Stable code for the UI.
    pub fn code(&self) -> &'static str {
        match self {
            Self::KeyMissing => "MAIL_KEY_MISSING",
            Self::KeyMalformed => "MAIL_CORRUPTED",
            Self::Unavailable(_) => "MAIL_UNAVAILABLE",
            Self::Storage(_) => "MAIL_STORAGE",
            Self::ResetNotConfirmed => "MAIL_RESET_NOT_CONFIRMED",
            Self::ResetNotNeeded => "MAIL_RESET_NOT_NEEDED",
            Self::ReservedName => "MAIL_RESERVED_NAME",
        }
    }

    /// Whether the user must be asked to sign in again, which [`reset_store`] then allows.
    pub fn needs_reset(&self) -> bool {
        matches!(self, Self::KeyMissing | Self::KeyMalformed)
    }
}

impl std::fmt::Display for MailKeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::KeyMissing => write!(f, "the mail store key is missing"),
            Self::KeyMalformed => write!(f, "the mail store key is malformed"),
            Self::Unavailable(detail) => write!(f, "the OS keystore is unavailable: {detail}"),
            Self::Storage(detail) => write!(f, "mail storage: {detail}"),
            Self::ResetNotConfirmed => write!(f, "resetting mail needs confirmation"),
            Self::ResetNotNeeded => write!(f, "the mail store does not need a reset"),
            Self::ReservedName => write!(f, "the secret name is reserved"),
        }
    }
}

impl std::error::Error for MailKeyError {}

impl From<KeystoreError> for MailKeyError {
    fn from(error: KeystoreError) -> Self {
        match error {
            KeystoreError::Malformed => Self::KeyMalformed,
            KeystoreError::Unavailable(detail) => Self::Unavailable(detail),
        }
    }
}

/// What `ferryx_mail::host::open_idle` takes.
pub struct MailStoreKey {
    pub data_dir: PathBuf,
    pub key: Zeroizing<[u8; 32]>,
}

/// The platform of the running app. Android reads the activity's context, so a process woken
/// without an activity uses `android::AndroidKeystore::from_context` instead.
pub fn app_platform() -> Result<Box<dyn MailPlatform>, MailKeyError> {
    #[cfg(target_os = "ios")]
    return Ok(Box::new(ios::IosKeychain));
    #[cfg(target_os = "android")]
    return Ok(Box::new(android::AndroidKeystore::from_app()?));
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    return Err(MailKeyError::Unavailable(
        "only iOS and Android have a phone mail store".to_string(),
    ));
}

/// The key of the store, created on first use. Blocking.
pub fn open_store_key(platform: &dyn MailPlatform) -> Result<MailStoreKey, MailKeyError> {
    let _gate = gate();
    let data_dir = platform.data_dir()?;
    let db_path = ferryx_mail::host::db_path(&data_dir);
    let mail_dir = mail_dir(&data_dir);
    std::fs::create_dir_all(&mail_dir).map_err(storage)?;
    // Before the key and the database exist, so neither is ever eligible for a backup.
    platform.exclude_from_backup(&mail_dir)?;
    let key = match load(platform, STORE_KEY_NAME)? {
        Some(key) => key,
        None if db_path.try_exists().map_err(storage)? => return Err(MailKeyError::KeyMissing),
        None => create(platform, STORE_KEY_NAME)?,
    };
    Ok(MailStoreKey { data_dir, key })
}

/// Deletes the unreadable mail store and its key, after the user confirmed it. Refused unless the
/// database has no key or the key is malformed. Blocking.
pub fn reset_store(platform: &dyn MailPlatform, confirmed: bool) -> Result<(), MailKeyError> {
    if !confirmed {
        return Err(MailKeyError::ResetNotConfirmed);
    }
    let _gate = gate();
    let data_dir = platform.data_dir()?;
    let db_path = ferryx_mail::host::db_path(&data_dir);
    match load(platform, STORE_KEY_NAME) {
        Err(MailKeyError::KeyMalformed) => {}
        Ok(None) if db_path.try_exists().map_err(storage)? => {}
        Ok(_) => return Err(MailKeyError::ResetNotNeeded),
        Err(error) => return Err(error),
    }
    // The data goes first: an interrupted reset leaves a state that can be reset again.
    match std::fs::remove_dir_all(mail_dir(&data_dir)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(storage(error)),
        _ => {}
    }
    Ok(platform.delete(STORE_KEY_NAME)?)
}

/// A per-installation 32-byte secret, created on first use. A malformed entry is an error.
/// Blocking.
pub fn load_or_create_secret(
    platform: &dyn MailPlatform,
    name: &str,
) -> Result<Zeroizing<[u8; 32]>, MailKeyError> {
    if name == STORE_KEY_NAME {
        return Err(MailKeyError::ReservedName);
    }
    let _gate = gate();
    match load(platform, name)? {
        Some(secret) => Ok(secret),
        None => create(platform, name),
    }
}

/// The directory of the store and everything it caches.
fn mail_dir(data_dir: &Path) -> PathBuf {
    let mut dir = ferryx_mail::host::db_path(data_dir);
    dir.pop();
    dir
}

fn gate() -> MutexGuard<'static, ()> {
    GATE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn storage(error: std::io::Error) -> MailKeyError {
    MailKeyError::Storage(error.to_string())
}

fn load(
    platform: &dyn MailPlatform,
    name: &str,
) -> Result<Option<Zeroizing<[u8; 32]>>, MailKeyError> {
    let Some(bytes) = platform.load(name)? else {
        return Ok(None);
    };
    if bytes.len() != 32 {
        return Err(MailKeyError::KeyMalformed);
    }
    let mut secret = Zeroizing::new([0u8; 32]);
    secret.copy_from_slice(&bytes);
    Ok(Some(secret))
}

fn create(platform: &dyn MailPlatform, name: &str) -> Result<Zeroizing<[u8; 32]>, MailKeyError> {
    let mut secret = Zeroizing::new([0u8; 32]);
    OsRng
        .try_fill_bytes(secret.as_mut())
        .map_err(|error| MailKeyError::Unavailable(format!("key generation: {error}")))?;
    platform.store(name, &secret)?;
    // Read it back: what is used now must be what the next start loads.
    match load(platform, name)? {
        Some(stored) if *stored == *secret => Ok(secret),
        _ => Err(MailKeyError::Unavailable(
            "the OS keystore did not keep the new key".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct Faults {
        load: Option<KeystoreError>,
        exclusion: bool,
        drop_writes: bool,
    }

    struct FakePlatform {
        dir: tempfile::TempDir,
        secrets: Mutex<HashMap<String, Vec<u8>>>,
        excluded: Mutex<Vec<PathBuf>>,
        faults: Mutex<Faults>,
    }

    impl FakePlatform {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().expect("tempdir"),
                secrets: Mutex::default(),
                excluded: Mutex::default(),
                faults: Mutex::default(),
            }
        }

        fn db(&self) -> PathBuf {
            ferryx_mail::host::db_path(self.dir.path())
        }

        fn put(&self, name: &str, value: &[u8]) {
            self.secrets
                .lock()
                .unwrap()
                .insert(name.to_string(), value.to_vec());
        }

        fn secret(&self, name: &str) -> Option<Vec<u8>> {
            self.secrets.lock().unwrap().get(name).cloned()
        }
    }

    impl MailPlatform for FakePlatform {
        fn data_dir(&self) -> Result<PathBuf, KeystoreError> {
            Ok(self.dir.path().to_path_buf())
        }

        fn exclude_from_backup(&self, mail_dir: &Path) -> Result<(), KeystoreError> {
            if self.faults.lock().unwrap().exclusion {
                return Err(KeystoreError::Unavailable("exclusion".to_string()));
            }
            self.excluded.lock().unwrap().push(mail_dir.to_path_buf());
            Ok(())
        }

        fn load(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>, KeystoreError> {
            match &self.faults.lock().unwrap().load {
                Some(error) => Err(error.clone()),
                None => Ok(self.secret(name).map(Zeroizing::new)),
            }
        }

        fn store(&self, name: &str, secret: &[u8; 32]) -> Result<(), KeystoreError> {
            if !self.faults.lock().unwrap().drop_writes {
                self.put(name, secret);
            }
            Ok(())
        }

        fn delete(&self, name: &str) -> Result<(), KeystoreError> {
            self.secrets.lock().unwrap().remove(name);
            Ok(())
        }
    }

    #[test]
    fn create_then_reload_returns_the_same_key_and_excludes_the_mail_directory() {
        let platform = FakePlatform::new();
        let first = open_store_key(&platform).expect("create");
        std::fs::write(platform.db(), b"db").unwrap();
        let second = open_store_key(&platform).expect("reload");
        assert_eq!(*first.key, *second.key);
        assert_eq!(first.data_dir, platform.dir.path());
        assert_eq!(platform.secret(STORE_KEY_NAME), Some(first.key.to_vec()));
        let mail_dir = platform.db().parent().unwrap().to_path_buf();
        assert_eq!(
            *platform.excluded.lock().unwrap(),
            vec![mail_dir.clone(), mail_dir]
        );
    }

    #[test]
    fn concurrent_first_callers_share_one_key() {
        let platform = FakePlatform::new();
        let keys: Vec<[u8; 32]> = std::thread::scope(|scope| {
            let callers: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| *open_store_key(&platform).expect("open").key))
                .collect();
            callers
                .into_iter()
                .map(|caller| caller.join().unwrap())
                .collect()
        });
        assert!(keys.iter().all(|key| *key == keys[0]));
        assert_eq!(platform.secret(STORE_KEY_NAME), Some(keys[0].to_vec()));
    }

    #[test]
    fn a_missing_key_keeps_the_database_and_creates_nothing() {
        let platform = FakePlatform::new();
        open_store_key(&platform).expect("create");
        std::fs::write(platform.db(), b"db").unwrap();
        platform.delete(STORE_KEY_NAME).unwrap();
        let error = open_store_key(&platform).err().expect("missing");
        assert_eq!(error, MailKeyError::KeyMissing);
        assert!(error.needs_reset());
        assert_eq!(std::fs::read(platform.db()).unwrap(), b"db");
        assert_eq!(platform.secret(STORE_KEY_NAME), None);
    }

    #[test]
    fn a_malformed_key_is_reported_and_nothing_is_replaced() {
        let platform = FakePlatform::new();
        open_store_key(&platform).expect("create");
        std::fs::write(platform.db(), b"db").unwrap();
        platform.put(STORE_KEY_NAME, b"short");
        assert_eq!(
            open_store_key(&platform).err(),
            Some(MailKeyError::KeyMalformed)
        );
        assert_eq!(platform.secret(STORE_KEY_NAME), Some(b"short".to_vec()));
        platform.faults.lock().unwrap().load = Some(KeystoreError::Malformed);
        assert_eq!(
            open_store_key(&platform).err(),
            Some(MailKeyError::KeyMalformed)
        );
        assert_eq!(std::fs::read(platform.db()).unwrap(), b"db");
    }

    #[test]
    fn an_unavailable_keystore_is_not_a_missing_key_and_cannot_reset() {
        let platform = FakePlatform::new();
        std::fs::create_dir_all(platform.db().parent().unwrap()).unwrap();
        std::fs::write(platform.db(), b"db").unwrap();
        platform.faults.lock().unwrap().load = Some(KeystoreError::Unavailable("locked".into()));
        let error = open_store_key(&platform).err().expect("unavailable");
        assert_eq!(error, MailKeyError::Unavailable("locked".into()));
        assert!(!error.needs_reset());
        assert_eq!(reset_store(&platform, true), Err(error));
        assert!(platform.db().exists());
    }

    #[test]
    fn reset_needs_confirmation_and_a_broken_store() {
        let platform = FakePlatform::new();
        open_store_key(&platform).expect("create");
        std::fs::write(platform.db(), b"db").unwrap();
        assert_eq!(
            reset_store(&platform, true),
            Err(MailKeyError::ResetNotNeeded)
        );
        let identity = load_or_create_secret(&platform, "relay-identity").unwrap();
        platform.delete(STORE_KEY_NAME).unwrap();
        assert_eq!(
            reset_store(&platform, false),
            Err(MailKeyError::ResetNotConfirmed)
        );
        assert!(platform.db().exists());
        reset_store(&platform, true).expect("reset");
        assert!(!platform.db().parent().unwrap().exists());
        open_store_key(&platform).expect("fresh store");
        assert_eq!(
            *load_or_create_secret(&platform, "relay-identity").unwrap(),
            *identity
        );
    }

    #[test]
    fn nothing_is_created_without_the_backup_exclusion_or_a_kept_key() {
        let platform = FakePlatform::new();
        platform.faults.lock().unwrap().exclusion = true;
        assert!(matches!(
            open_store_key(&platform),
            Err(MailKeyError::Unavailable(_))
        ));
        assert_eq!(platform.secret(STORE_KEY_NAME), None);
        *platform.faults.lock().unwrap() = Faults {
            drop_writes: true,
            ..Faults::default()
        };
        assert!(matches!(
            open_store_key(&platform),
            Err(MailKeyError::Unavailable(_))
        ));
    }

    #[test]
    fn the_store_key_is_not_reachable_as_a_generic_secret() {
        let platform = FakePlatform::new();
        assert_eq!(
            load_or_create_secret(&platform, STORE_KEY_NAME).err(),
            Some(MailKeyError::ReservedName)
        );
    }
}
