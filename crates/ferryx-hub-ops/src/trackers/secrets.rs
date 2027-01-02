//! Credential references and secret storage for external issue tracker providers.
//!
//! Configuration files (`trackers.json`) store ONLY [`CredentialRef`] pointers (a `ferryx-vault`
//! item id/title or an owner-only secret store account key), never raw tokens or passwords.
//! [`ResolvedSecret`] deliberately omits `Serialize`, prints `[REDACTED]` in `Debug`/`Display`,
//! and wipes its buffer on drop.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::model::{Result, TrackerError};

/// Default directory name under Ferryx's data dir for owner-only tracker secret files.
pub const TRACKER_SECRET_DIR: &str = "tracker-secrets";

/// Non-secret pointer to a tracker credential stored in `ferryx-vault` or an owner-only secret
/// store. Serialized into `trackers.json` instead of raw API keys or tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum CredentialRef {
    /// Reference to an item in `ferryx-vault` by item UUID or exact title
    /// (e.g. `ferryx-tracker:linear`).
    VaultItem { item: String },
    /// Reference to an entry in Ferryx's owner-only secret store
    /// (`<data_dir>/tracker-secrets/` or OS keystore adapter), e.g. `tracker:linear-1`.
    SecretStore { account: String },
}

impl CredentialRef {
    /// Canonical owner-only secret store account key for `connection_id`.
    #[must_use]
    pub fn secret_store_account(connection_id: &str) -> Self {
        Self::SecretStore {
            account: format!("tracker:{connection_id}"),
        }
    }

    /// Validates that the reference contains a safe identifier and never embeds a raw token.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::VaultItem { item } => {
                let trimmed = item.trim();
                if trimmed.is_empty()
                    || trimmed.len() > 256
                    || trimmed.chars().any(char::is_control)
                {
                    return Err(TrackerError::Invalid(
                        "vault item reference must be 1-256 printable characters".into(),
                    ));
                }
                if looks_like_plaintext_secret(trimmed) {
                    return Err(TrackerError::Invalid(
                        "vault item reference must name a vault item id or title, not a raw API token"
                            .into(),
                    ));
                }
                Ok(())
            }
            Self::SecretStore { account } => {
                validate_secret_account(account)?;
                if looks_like_plaintext_secret(account) {
                    return Err(TrackerError::Invalid(
                        "secret store account must be an account key, not a raw API token".into(),
                    ));
                }
                Ok(())
            }
        }
    }
}

/// Returns `true` when `value` matches known API token prefixes or HTTP authorization headers,
/// preventing accidental storage of plaintext secrets inside config JSON.
#[must_use]
pub fn looks_like_plaintext_secret(value: &str) -> bool {
    let trimmed = value.trim();
    let lower = trimmed.to_ascii_lowercase();
    trimmed.starts_with("lin_api_")
        || trimmed.starts_with("glpat-")
        || trimmed.starts_with("ATATT3x")
        || trimmed.starts_with("ghp_")
        || trimmed.starts_with("gho_")
        || trimmed.starts_with("ghu_")
        || trimmed.starts_with("ghs_")
        || trimmed.starts_with("ghr_")
        || trimmed.starts_with("github_pat_")
        || trimmed.starts_with("sk-")
        || trimmed.starts_with("xoxb-")
        || trimmed.starts_with("xoxp-")
        || lower.starts_with("bearer ")
        || lower.starts_with("basic ")
}

/// Validates a secret store account key so it can never escape its directory.
pub fn validate_secret_account(account: &str) -> Result<()> {
    let safe = !account.is_empty()
        && account.len() <= 128
        && !account.starts_with('.')
        && !account.contains("..")
        && account
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | ':'));
    if !safe {
        return Err(TrackerError::Invalid(format!(
            "`{account}` is not a valid tracker secret account"
        )));
    }
    Ok(())
}

/// In-memory resolved secret material. Never implements `Serialize`, always formats as
/// `[REDACTED]`, and zeroes its byte buffer on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedSecret(String);

impl ResolvedSecret {
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if value.trim().is_empty() {
            return Err(TrackerError::Secret(
                "resolved tracker credential was empty".into(),
            ));
        }
        Ok(Self(value))
    }

    /// Exposes the secret strictly at the point an outbound HTTP header is constructed.
    #[must_use]
    pub fn expose(&self) -> &str {
        self.0.trim()
    }
}

impl fmt::Debug for ResolvedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for ResolvedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Drop for ResolvedSecret {
    fn drop(&mut self) {
        // SAFETY: zeroing the owned UTF-8 bytes right before the String frees its buffer writes
        // valid ASCII NUL bytes and prevents compiler dead-store elimination.
        unsafe {
            for byte in self.0.as_bytes_mut() {
                std::ptr::write_volatile(byte, 0);
            }
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

/// Hook implemented by `ferryx-vault` / daemon runtime to resolve [`CredentialRef::VaultItem`]
/// entries through the user's vault policy and presence boundary.
#[async_trait]
pub trait VaultSecretResolver: Send + Sync {
    async fn resolve_vault_item(&self, item: &str, target_host: &str) -> Result<ResolvedSecret>;
}

static VAULT_RESOLVER: OnceLock<Arc<dyn VaultSecretResolver>> = OnceLock::new();

/// Installs the process-wide `ferryx-vault` resolver for [`TrackerRegistry::open_default`].
/// First caller wins (mirrors `ferryx_hub_core::vault_pass::install`).
pub fn install_vault_resolver(resolver: Arc<dyn VaultSecretResolver>) {
    let _ = VAULT_RESOLVER.set(resolver);
}

/// Returns the installed process-wide vault resolver, if any.
#[must_use]
pub fn installed_vault_resolver() -> Option<Arc<dyn VaultSecretResolver>> {
    VAULT_RESOLVER.get().cloned()
}

/// Unified credential resolution seam injected into providers and [`super::TrackerRegistry`].
#[async_trait]
pub trait TrackerSecretStore: Send + Sync {
    async fn resolve(&self, reference: &CredentialRef, target_host: &str)
        -> Result<ResolvedSecret>;
}

/// Synchronous owner-only key/value store (file-backed or in-memory) backing
/// [`CredentialRef::SecretStore`].
pub trait OwnerSecretBackend: Send + Sync {
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>>;
    fn store(&self, account: &str, secret: &[u8]) -> Result<()>;
    fn delete(&self, account: &str) -> Result<()>;
}

/// Cross-platform owner-only secret files under `<dir>` (mode `0o700` dir and `0o600` files via
/// atomic temp write + rename on Unix; restricted owner-only ACL via
/// `ferryx_foundation::private_file` on Windows).
#[derive(Debug, Clone)]
pub struct OwnerFileSecretStore {
    dir: PathBuf,
}

impl OwnerFileSecretStore {
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn file_path(&self, account: &str) -> Result<PathBuf> {
        validate_secret_account(account)?;
        Ok(self.dir.join(account.replace(':', "_")))
    }

    fn ensure_dir(&self) -> Result<()> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&self.dir)
            .map_err(|error| TrackerError::Io(error.to_string()))?;
        ferryx_foundation::private_file::private_file(&self.dir).map_err(TrackerError::Io)?;
        Ok(())
    }
}

fn write_owner_only_file(path: &Path, secret: &[u8]) -> Result<()> {
    use std::io::Write;
    let staged = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(&staged)
        .and_then(|mut file| file.write_all(secret).and_then(|()| file.sync_all()))
        .and_then(|()| std::fs::rename(&staged, path));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&staged);
        return Err(TrackerError::Io(error.to_string()));
    }
    ferryx_foundation::private_file::private_file(path).map_err(TrackerError::Io)?;
    Ok(())
}

impl OwnerSecretBackend for OwnerFileSecretStore {
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>> {
        let path = self.file_path(account)?;
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(TrackerError::Io(error.to_string())),
        }
    }

    fn store(&self, account: &str, secret: &[u8]) -> Result<()> {
        let path = self.file_path(account)?;
        self.ensure_dir()?;
        write_owner_only_file(&path, secret)
    }

    fn delete(&self, account: &str) -> Result<()> {
        let path = self.file_path(account)?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(TrackerError::Io(error.to_string())),
        }
    }
}

/// Composite secret store resolving `CredentialRef::VaultItem` through `ferryx-vault` and
/// `CredentialRef::SecretStore` through an owner-only secret store (on a blocking thread so async
/// tasks never block on disk I/O).
pub struct VaultBackedSecretStore {
    vault: Option<Arc<dyn VaultSecretResolver>>,
    owner_store: Arc<dyn OwnerSecretBackend>,
}

impl VaultBackedSecretStore {
    #[must_use]
    pub fn new(
        vault: Option<Arc<dyn VaultSecretResolver>>,
        owner_store: Arc<dyn OwnerSecretBackend>,
    ) -> Self {
        Self { vault, owner_store }
    }
}

#[async_trait]
impl TrackerSecretStore for VaultBackedSecretStore {
    async fn resolve(
        &self,
        reference: &CredentialRef,
        target_host: &str,
    ) -> Result<ResolvedSecret> {
        reference.validate()?;
        match reference {
            CredentialRef::VaultItem { item } => {
                let resolver = self.vault.as_ref().ok_or_else(|| {
                    TrackerError::Secret(format!(
                        "vault item `{item}` requires an active ferryx-vault broker"
                    ))
                })?;
                resolver.resolve_vault_item(item, target_host).await
            }
            CredentialRef::SecretStore { account } => {
                let owner_store = Arc::clone(&self.owner_store);
                let account_owned = account.clone();
                let bytes = ferryx_foundation::task::spawn_blocking(move || {
                    owner_store.load(&account_owned)
                })
                .await
                .map_err(|error| TrackerError::Io(format!("secret read task failed: {error}")))??;
                let Some(bytes) = bytes else {
                    return Err(TrackerError::Secret(format!(
                        "no credential found in owner secret store for `{account}`"
                    )));
                };
                let text = String::from_utf8(bytes).map_err(|_| {
                    TrackerError::Secret(format!(
                        "stored credential for `{account}` is not valid UTF-8"
                    ))
                })?;
                ResolvedSecret::new(text)
            }
        }
    }
}

/// In-memory store for deterministic offline unit tests covering both `VaultItem` and
/// `SecretStore` credential references.
#[derive(Default)]
pub struct MemorySecretStore {
    vault_items: Mutex<HashMap<String, String>>,
    store_accounts: Mutex<HashMap<String, Vec<u8>>>,
}

impl MemorySecretStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_vault_item(&self, item: impl Into<String>, secret: impl Into<String>) {
        self.vault_items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(item.into(), secret.into());
    }

    pub fn insert_secret(&self, account: impl Into<String>, secret: impl AsRef<[u8]>) {
        self.store_accounts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(account.into(), secret.as_ref().to_vec());
    }
}

impl OwnerSecretBackend for MemorySecretStore {
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>> {
        validate_secret_account(account)?;
        Ok(self
            .store_accounts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(account)
            .cloned())
    }

    fn store(&self, account: &str, secret: &[u8]) -> Result<()> {
        validate_secret_account(account)?;
        self.store_accounts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(account.to_owned(), secret.to_vec());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<()> {
        validate_secret_account(account)?;
        self.store_accounts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(account);
        Ok(())
    }
}

#[async_trait]
impl TrackerSecretStore for MemorySecretStore {
    async fn resolve(
        &self,
        reference: &CredentialRef,
        _target_host: &str,
    ) -> Result<ResolvedSecret> {
        reference.validate()?;
        match reference {
            CredentialRef::VaultItem { item } => {
                let value = self
                    .vault_items
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(item)
                    .cloned()
                    .ok_or_else(|| {
                        TrackerError::Secret(format!("vault item `{item}` was not found"))
                    })?;
                ResolvedSecret::new(value)
            }
            CredentialRef::SecretStore { account } => {
                let bytes = self
                    .store_accounts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(account)
                    .cloned()
                    .ok_or_else(|| {
                        TrackerError::Secret(format!("secret account `{account}` was not found"))
                    })?;
                let text = String::from_utf8(bytes)
                    .map_err(|_| TrackerError::Secret("invalid UTF-8 secret".into()))?;
                ResolvedSecret::new(text)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_secret_never_prints_plaintext_in_debug_or_display() {
        let secret = ResolvedSecret::new(concat!("lin_api_", "supersecret12345")).unwrap();
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(format!("{secret}"), "[REDACTED]");
        assert_eq!(secret.expose(), concat!("lin_api_", "supersecret12345"));
    }

    #[test]
    fn credential_ref_rejects_raw_tokens_and_path_traversal() {
        for bad in [
            CredentialRef::VaultItem {
                item: concat!("lin_api_", "1234567890").into(),
            },
            CredentialRef::VaultItem {
                item: concat!("glpat-", "abcdef123456").into(),
            },
            CredentialRef::VaultItem {
                item: concat!("ATATT3x", "SecretToken999").into(),
            },
            CredentialRef::VaultItem {
                item: "Bearer some-token".into(),
            },
            CredentialRef::SecretStore {
                account: "../etc/passwd".into(),
            },
            CredentialRef::SecretStore {
                account: "a/b".into(),
            },
            CredentialRef::SecretStore {
                account: concat!("ghp_", "1234567890abcdef").into(),
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }

        assert!(CredentialRef::VaultItem {
            item: "ferryx-tracker:linear".into()
        }
        .validate()
        .is_ok());
        assert!(CredentialRef::secret_store_account("linear-1")
            .validate()
            .is_ok());
    }

    #[tokio::test]
    async fn owner_file_secret_store_writes_owner_only_files_and_resolves() {
        let dir = std::env::temp_dir().join(format!(
            "ferryx-tracker-secrets-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = Arc::new(OwnerFileSecretStore::new(&dir));
        store
            .store(
                "tracker:gitlab-1",
                concat!("glpat-", "test-secret-0001").as_bytes(),
            )
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&dir.join("tracker_gitlab-1")), 0o600);
        }

        let backed = VaultBackedSecretStore::new(None, store.clone());
        let resolved = backed
            .resolve(
                &CredentialRef::secret_store_account("gitlab-1"),
                "gitlab.com",
            )
            .await
            .unwrap();
        assert_eq!(resolved.expose(), concat!("glpat-", "test-secret-0001"));

        // Vault references refuse cleanly when no vault broker is attached.
        let err = backed
            .resolve(
                &CredentialRef::VaultItem {
                    item: "ferryx-tracker:linear".into(),
                },
                "api.linear.app",
            )
            .await
            .unwrap_err();
        assert!(matches!(err, TrackerError::Secret(_)));
        assert!(!err
            .to_string()
            .contains(concat!("glpat-", "test-secret-0001")));

        store.delete("tracker:gitlab-1").unwrap();
        assert_eq!(store.load("tracker:gitlab-1").unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
