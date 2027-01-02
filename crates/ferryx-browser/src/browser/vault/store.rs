//! Durable encrypted browser login vault.
//!
//! Browser logins live in the daemon broker's keyferryx store as `ItemKind::Login` items with an
//! exact canonical `origin`. This process reaches them only through owner operations
//! (`owner_client`): it holds no key material (IS-5) and never writes `vault.db` (IS-6). The
//! legacy AES-256-GCM `<dir>/vault.json` backend stays for verified first-open migration
//! (`migrate`) and as a non-destructive read fallback when a legacy record fails decryption.

use std::path::Path;

use serde::Serialize;
use zeroize::Zeroizing;

use super::keystore::{KeyStore, KeystoreError};
use super::legacy::LegacyStore;
#[cfg(test)]
use super::origin::canonicalize_origin;
use super::origin::CredentialOrigin;
use super::owner_client::{ImportCounts, OwnerLogin, OwnerTransport};
use super::unified::UnifiedStore;

pub const STORE_FILE: &str = "vault.json";
const MAX_USERNAME_LEN: usize = 512;
const MAX_PASSWORD_LEN: usize = 1024;

#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("password storage is unavailable: {0}")]
    Unavailable(String),
    #[error("the OS keystore failed: {0}")]
    Keystore(String),
    #[error("the password vault is damaged: {0}")]
    Corrupted(String),
    #[error("no saved password with id {0}")]
    NotFound(String),
    #[error("this save prompt is no longer open")]
    PromptExpired,
    #[error("{0}")]
    InvalidArgument(String),
    #[error("browser vault migration failed: {0}")]
    MigrationFailed(String),
    /// The broker's OS user-presence check was denied, timed out or is unavailable.
    #[error("the vault did not get your confirmation: {0}")]
    PresenceRefused(String),
    #[error("password vault I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

impl From<KeystoreError> for VaultError {
    fn from(error: KeystoreError) -> Self {
        match error {
            KeystoreError::Unavailable(reason) => Self::Unavailable(reason),
            KeystoreError::Failed(reason) => Self::Keystore(reason),
        }
    }
}

/// What the UI may see of a login: never the password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultItemSummary {
    pub id: String,
    pub origin: String,
    pub username: String,
    /// Legacy store: milliseconds since the Unix epoch. Broker store: the item's version, which
    /// orders logins (newest first) but is not a wall-clock time.
    pub created_at: i64,
    pub updated_at: i64,
}

/// A login to store, already bound to its exact origin.
#[derive(Clone, Copy)]
pub struct NewLogin<'a> {
    pub origin: &'a CredentialOrigin,
    pub username: &'a str,
    pub password: &'a str,
}

/// A login with its secret, only for filling a page or a revealed copy.
pub struct VaultCredential {
    pub origin: CredentialOrigin,
    pub username: Zeroizing<String>,
    pub password: Zeroizing<String>,
}

/// What saving a submitted login would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveKind {
    /// The same username and password are already saved for this origin.
    Unchanged,
    New,
    /// The username is saved for this origin with another password.
    Update {
        id: String,
    },
}

enum VaultBackend {
    Unified(UnifiedStore),
    /// The legacy store mutates in memory, so it serializes its own calls. The broker store
    /// holds no state, so a save waiting on the broker's presence check blocks nothing else.
    Legacy(parking_lot::Mutex<LegacyStore>),
}

pub struct VaultStore {
    backend: VaultBackend,
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

pub fn validate(username: &str, password: &str) -> Result<(), VaultError> {
    if password.is_empty() {
        return Err(VaultError::InvalidArgument("the password is empty".into()));
    }
    if username.len() > MAX_USERNAME_LEN || password.len() > MAX_PASSWORD_LEN {
        return Err(VaultError::InvalidArgument(
            "the username or password is too long".into(),
        ));
    }
    Ok(())
}

/// Sidecar advisory lock guarding read-modify-write persistence on vault store files
/// (`vault-passkeys.json`, `vault-totp.json`). Uses OS `flock(LOCK_EX)` on Unix (0600 sidecar
/// file) and an atomic `create_new` lockfile with bounded retry on non-Unix platforms.
pub(crate) struct StoreFileLock {
    #[cfg(unix)]
    _file: std::fs::File,
    #[cfg(not(unix))]
    lock_path: std::path::PathBuf,
}

impl StoreFileLock {
    pub(crate) fn acquire(path: &Path) -> std::io::Result<Self> {
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let lock_name = match path.file_name().and_then(|n| n.to_str()) {
            Some(name) => format!("{name}.lock"),
            None => "vault.lock".to_string(),
        };
        let lock_path = path.with_file_name(lock_name);

        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            use std::os::unix::io::AsRawFd;

            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&lock_path)?;
            loop {
                let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
                if rc == 0 {
                    return Ok(Self { _file: file });
                }
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
        }
        #[cfg(not(unix))]
        {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let stale_age = std::time::Duration::from_secs(30);
            loop {
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&lock_path)
                {
                    Ok(_) => return Ok(Self { lock_path }),
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        if let Ok(meta) = std::fs::metadata(&lock_path) {
                            if let Ok(modified) = meta.modified() {
                                if modified
                                    .elapsed()
                                    .is_ok_and(|elapsed| elapsed > stale_age)
                                {
                                    let _ = std::fs::remove_file(&lock_path);
                                    continue;
                                }
                            }
                        }
                        if std::time::Instant::now() >= deadline {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                format!("timed out acquiring vault lock {}", lock_path.display()),
                            ));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(err) => return Err(err),
                }
            }
        }
    }
}

#[cfg(not(unix))]
impl Drop for StoreFileLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.lock_path);
    }
}

/// Replaces `path` with `bytes` atomically and durably: creates a unique `0o600` (on Unix)
/// temporary file via `create_new(true)` beside `staging`, writes and fsyncs it, renames it
/// over `path`, then (on Unix) fsyncs the parent directory so the rename itself survives a crash.
pub(crate) fn write_durably(path: &Path, staging: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let pid = std::process::id();
    let base_name = staging
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("vault.tmp");

    let (unique_staging, mut file) = loop {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nonce = uuid::Uuid::new_v4().simple();
        let candidate = staging.with_file_name(format!(".{base_name}.{pid}.{seq}.{nonce}"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&unique_staging);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&unique_staging, path) {
        let _ = std::fs::remove_file(&unique_staging);
        return Err(err);
    }
    #[cfg(unix)]
    {
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::File::open(dir)?.sync_all()?;
        }
    }
    Ok(())
}

impl VaultStore {
    /// Opens the legacy AES-256-GCM store in `dir`, creating it and its key on first use.
    pub fn open(dir: &Path, keystore: &dyn KeyStore) -> Result<Self, VaultError> {
        Ok(Self::from_legacy(LegacyStore::load(dir, keystore)?))
    }

    /// Opens the broker's store through `owner`; fails when the broker does not answer.
    pub fn connect(owner: Box<dyn OwnerTransport>) -> Result<Self, VaultError> {
        Ok(Self::from_unified(UnifiedStore::connect(owner)?))
    }

    pub(crate) const fn from_unified(store: UnifiedStore) -> Self {
        Self {
            backend: VaultBackend::Unified(store),
        }
    }

    pub(crate) const fn from_legacy(store: LegacyStore) -> Self {
        Self {
            backend: VaultBackend::Legacy(parking_lot::Mutex::new(store)),
        }
    }

    /// Returns true when backed by the daemon broker's store.
    pub const fn is_unified(&self) -> bool {
        matches!(self.backend, VaultBackend::Unified(_))
    }

    /// The broker's login metadata, with errors (unlike `list`). Refused on the legacy store.
    pub(crate) fn broker_logins(&self) -> Result<Vec<OwnerLogin>, VaultError> {
        match &self.backend {
            VaultBackend::Unified(store) => store.logins(),
            VaultBackend::Legacy(_) => Err(VaultError::Unavailable(
                "the legacy store has no broker".into(),
            )),
        }
    }

    /// Every login, newest first, optionally filtered by a case-insensitive origin/username match.
    pub fn list(&self, query: Option<&str>) -> Vec<VaultItemSummary> {
        match &self.backend {
            VaultBackend::Unified(store) => store.list(query),
            VaultBackend::Legacy(store) => store.lock().list(query),
        }
    }

    /// Logins saved for exactly the origin of `page_url` (scheme, host and port).
    pub fn matches(&self, page_url: &str) -> Vec<VaultItemSummary> {
        match &self.backend {
            VaultBackend::Unified(store) => store.matches(page_url),
            VaultBackend::Legacy(store) => store.lock().matches(page_url),
        }
    }

    pub fn credential(&self, id: &str) -> Result<VaultCredential, VaultError> {
        match &self.backend {
            VaultBackend::Unified(store) => store.credential(id),
            VaultBackend::Legacy(store) => store.lock().credential(id),
        }
    }

    /// Requests one approved browser-fill lease; legacy fallback cannot authorize one.
    pub fn request_fill_lease(
        &self,
        id: &str,
        origin: &str,
        principal: &str,
    ) -> Result<String, VaultError> {
        match &self.backend {
            VaultBackend::Unified(store) => store.request_fill_lease(id, origin, principal),
            VaultBackend::Legacy(_) => Err(VaultError::Unavailable(
                "browser-fill leases require the daemon vault".into(),
            )),
        }
    }

    /// Redeems a broker browser-fill lease. Legacy fallback cannot authorize a lease.
    pub fn leased_credential(
        &self,
        id: &str,
        lease_id: &str,
        origin: &str,
    ) -> Result<VaultCredential, VaultError> {
        match &self.backend {
            VaultBackend::Unified(store) => store.leased_credential(id, lease_id, origin),
            VaultBackend::Legacy(_) => Err(VaultError::Unavailable(
                "browser-fill leases require the daemon vault".into(),
            )),
        }
    }

    /// What saving `username`/`password` for `origin` would do.
    pub fn classify(
        &self,
        origin: &CredentialOrigin,
        username: &str,
        password: &str,
    ) -> Result<SaveKind, VaultError> {
        match &self.backend {
            VaultBackend::Unified(store) => store.classify(origin, username, password),
            VaultBackend::Legacy(store) => store.lock().classify(origin, username, password),
        }
    }

    /// Batch version of [`Self::classify`]: fetches broker metadata (or indexes legacy items) once
    /// for the entire slice instead of once per login.
    pub fn classify_many(&self, logins: &[NewLogin<'_>]) -> Result<Vec<SaveKind>, VaultError> {
        if logins.is_empty() {
            return Ok(Vec::new());
        }
        match &self.backend {
            VaultBackend::Unified(store) => store.classify_many(logins),
            VaultBackend::Legacy(store) => store.lock().classify_many(logins),
        }
    }

    /// Classifies many `(origin, username, password)` tuples against one vault snapshot so bulk
    /// imports avoid per-login broker IPCs or repeated linear scans.
    pub fn classify_batch(
        &self,
        items: &[(&CredentialOrigin, &str, &str)],
    ) -> Result<Vec<SaveKind>, VaultError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let logins: Vec<NewLogin<'_>> = items
            .iter()
            .map(|&(origin, username, password)| NewLogin {
                origin,
                username,
                password,
            })
            .collect();
        self.classify_many(&logins)
    }

    /// Saves a login, replacing the password of the same username on the same origin.
    pub fn save(
        &self,
        origin: &str,
        username: &str,
        password: &str,
    ) -> Result<VaultItemSummary, VaultError> {
        let id = self.write_login(origin, username, password)?;
        self.saved_summary(&id)
    }

    /// The write half of [`Self::save`]: returns the saved login's id. An error here means
    /// nothing was written; [`Self::saved_summary`] then reads the login back.
    pub fn write_login(
        &self,
        origin: &str,
        username: &str,
        password: &str,
    ) -> Result<String, VaultError> {
        match &self.backend {
            VaultBackend::Unified(store) => store.write_login(origin, username, password),
            VaultBackend::Legacy(store) => store
                .lock()
                .save(origin, username, password)
                .map(|saved| saved.id),
        }
    }

    /// A saved login's summary, read back after [`Self::write_login`].
    pub fn saved_summary(&self, id: &str) -> Result<VaultItemSummary, VaultError> {
        match &self.backend {
            VaultBackend::Unified(store) => store.saved_summary(id),
            VaultBackend::Legacy(store) => store.lock().saved_summary(id),
        }
    }

    /// Changes a login's username and, when given, its password.
    pub fn update(
        &self,
        id: &str,
        username: &str,
        password: Option<&str>,
    ) -> Result<VaultItemSummary, VaultError> {
        match &self.backend {
            VaultBackend::Unified(store) => store.update(id, username, password),
            VaultBackend::Legacy(store) => store.lock().update(id, username, password),
        }
    }

    pub fn delete(&self, id: &str) -> Result<(), VaultError> {
        match &self.backend {
            VaultBackend::Unified(store) => store.delete(id),
            VaultBackend::Legacy(store) => store.lock().delete(id),
        }
    }

    /// Stores many logins the caller already classified as new. The broker store takes them in
    /// one owner `import`, so the user confirms once instead of once per login.
    pub fn save_new_logins(&self, logins: &[NewLogin<'_>]) -> Result<ImportCounts, VaultError> {
        if logins.is_empty() {
            return Ok(ImportCounts {
                imported: 0,
                skipped_duplicates: 0,
            });
        }
        match &self.backend {
            VaultBackend::Unified(store) => store.import(logins),
            VaultBackend::Legacy(store) => store.lock().save_new_batch(logins),
        }
    }
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
