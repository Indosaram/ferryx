//! Durable encrypted browser login vault.
//!
//! Unifies browser logins onto `keyferryx_core::store::Store` (age-encrypted `ItemKind::Login`
//! items with exact canonical `origin` in `<home>/vault.db`) while preserving the legacy
//! AES-256-GCM `<dir>/vault.json` backend for verified first-open migration (`migrate`) and
//! non-destructive fallback when a legacy record fails decryption.

use std::path::Path;

use keyferryx_core::identity::Identity;
use serde::Serialize;
use zeroize::Zeroizing;

use super::keystore::{KeyStore, KeystoreError};
use super::legacy::LegacyStore;
#[cfg(test)]
use super::origin::canonicalize_origin;
use super::origin::CredentialOrigin;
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
    /// Milliseconds since the Unix epoch.
    pub created_at: i64,
    pub updated_at: i64,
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
    Update { id: String },
}

enum VaultBackend {
    Unified(UnifiedStore),
    Legacy(LegacyStore),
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

pub(crate) fn validate(username: &str, password: &str) -> Result<(), VaultError> {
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

/// Replaces `path` with `bytes` atomically and durably: writes and fsyncs `staging`, renames it
/// over `path`, then (on unix) fsyncs the parent directory so the rename itself survives a crash.
pub(crate) fn write_durably(path: &Path, staging: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let mut file = std::fs::File::create(staging)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(staging, path)?;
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
        Ok(Self::from_legacy(LegacyStore::open(dir, keystore)?))
    }

    /// Opens the unified age-encrypted store (`<home>/vault.db`) using the given broker identity.
    pub fn open_unified(home: &Path, identity: Identity) -> Result<Self, VaultError> {
        Ok(Self::from_unified(UnifiedStore::open(home, identity)?))
    }

    /// Opens the unified age-encrypted store (`<home>/vault.db`) with the platform identity store.
    pub fn open_unified_default(home: &Path) -> Result<Self, VaultError> {
        Ok(Self::from_unified(UnifiedStore::open_default(home)?))
    }

    pub(crate) const fn from_unified(store: UnifiedStore) -> Self {
        Self { backend: VaultBackend::Unified(store) }
    }

    pub(crate) const fn from_legacy(store: LegacyStore) -> Self {
        Self { backend: VaultBackend::Legacy(store) }
    }

    /// Returns true when backed by the unified `keyferryx_core::store::Store`.
    pub const fn is_unified(&self) -> bool {
        matches!(self.backend, VaultBackend::Unified(_))
    }

    /// Every login, newest first, optionally filtered by a case-insensitive origin/username match.
    pub fn list(&self, query: Option<&str>) -> Vec<VaultItemSummary> {
        match &self.backend {
            VaultBackend::Unified(store) => store.list(query),
            VaultBackend::Legacy(store) => store.list(query),
        }
    }

    /// Logins saved for exactly the origin of `page_url` (scheme, host and port).
    pub fn matches(&self, page_url: &str) -> Vec<VaultItemSummary> {
        match &self.backend {
            VaultBackend::Unified(store) => store.matches(page_url),
            VaultBackend::Legacy(store) => store.matches(page_url),
        }
    }

    pub fn credential(&self, id: &str) -> Result<VaultCredential, VaultError> {
        match &self.backend {
            VaultBackend::Unified(store) => store.credential(id),
            VaultBackend::Legacy(store) => store.credential(id),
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
            VaultBackend::Legacy(store) => store.classify(origin, username, password),
        }
    }

    /// Saves a login, replacing the password of the same username on the same origin.
    pub fn save(
        &mut self,
        origin: &str,
        username: &str,
        password: &str,
    ) -> Result<VaultItemSummary, VaultError> {
        match &mut self.backend {
            VaultBackend::Unified(store) => store.save(origin, username, password),
            VaultBackend::Legacy(store) => store.save(origin, username, password),
        }
    }

    /// Changes a login's username and, when given, its password.
    pub fn update(
        &mut self,
        id: &str,
        username: &str,
        password: Option<&str>,
    ) -> Result<VaultItemSummary, VaultError> {
        match &mut self.backend {
            VaultBackend::Unified(store) => store.update(id, username, password),
            VaultBackend::Legacy(store) => store.update(id, username, password),
        }
    }

    pub fn delete(&mut self, id: &str) -> Result<(), VaultError> {
        match &mut self.backend {
            VaultBackend::Unified(store) => store.delete(id),
            VaultBackend::Legacy(store) => store.delete(id),
        }
    }
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
