//! On-disk format and AES-256-GCM record helpers for the legacy `vault.json` store.

use std::path::Path;

use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use super::crypto::{
    decrypt_record, encrypt_record, VaultCiphertextEnvelope, VaultCiphertextPurpose,
    VaultCryptoError, VaultKey, VaultKeyVersion,
};
use super::keystore::KeyStore;
use super::origin::CredentialOrigin;
use super::store::{write_durably, VaultError};

pub(super) const STORE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct StoredItem {
    pub(super) id: String,
    pub(super) origin: CredentialOrigin,
    pub(super) created_at: i64,
    pub(super) updated_at: i64,
    pub(super) record: VaultCiphertextEnvelope,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct StoreFile {
    pub(super) version: u32,
    pub(super) key_id: String,
    pub(super) key_version: VaultKeyVersion,
    pub(super) items: Vec<StoredItem>,
}

/// The encrypted part of a legacy login.
#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(rename_all = "camelCase")]
pub(super) struct LoginPayload {
    pub(super) username: String,
    pub(super) password: String,
}

fn aad(id: &str, origin: &CredentialOrigin) -> Vec<u8> {
    format!("ferryx-vault-login-v1:{id}:{}", origin.as_str()).into_bytes()
}

pub(super) fn corrupted(error: VaultCryptoError) -> VaultError {
    VaultError::Corrupted(format!(
        "a saved login does not decrypt with the key in the OS keystore ({error})"
    ))
}

pub(super) fn read_existing_file(path: &Path) -> Result<Option<StoreFile>, VaultError> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let file = serde_json::from_slice::<StoreFile>(&bytes).map_err(|error| {
                VaultError::Corrupted(format!("{} cannot be read: {error}", path.display()))
            })?;
            if file.version != STORE_VERSION {
                return Err(VaultError::Corrupted(format!(
                    "unsupported vault store version {}",
                    file.version
                )));
            }
            Ok(Some(file))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn load_existing_key(
    file: &StoreFile,
    keystore: &dyn KeyStore,
) -> Result<VaultKey, VaultError> {
    match keystore.load(&file.key_id)? {
        Some(bytes) => {
            let bytes = Zeroizing::new(bytes);
            VaultKey::from_slice(&bytes, file.key_version).ok_or_else(|| {
                VaultError::Corrupted("the OS keystore holds a malformed vault key".into())
            })
        }
        None if file.items.is_empty() => {
            let key = VaultKey::generate(file.key_version).map_err(corrupted)?;
            keystore.store(&file.key_id, key.expose())?;
            Ok(key)
        }
        None => Err(VaultError::Corrupted(
            "the vault key is missing from the OS keystore, so saved passwords cannot be read"
                .into(),
        )),
    }
}

pub(super) fn decrypt_item(item: &StoredItem, key: &VaultKey) -> Result<LoginPayload, VaultError> {
    let plaintext =
        decrypt_record(&item.record, key, &aad(&item.id, &item.origin)).map_err(corrupted)?;
    serde_json::from_slice(&plaintext)
        .map_err(|error| VaultError::Corrupted(format!("a saved login is malformed: {error}")))
}

pub(super) fn seal_item(
    key: &VaultKey,
    binding: (&str, &CredentialOrigin),
    payload: &LoginPayload,
) -> Result<VaultCiphertextEnvelope, VaultError> {
    let (id, origin) = binding;
    let plaintext = Zeroizing::new(
        serde_json::to_vec(payload)
            .map_err(|error| VaultError::InvalidArgument(error.to_string()))?,
    );
    encrypt_record(&plaintext, key, VaultCiphertextPurpose::VaultItem, &aad(id, origin))
        .map_err(|error| VaultError::InvalidArgument(error.to_string()))
}

/// One decrypted legacy login prepared for verified migration.
pub(crate) struct LegacyRecord {
    pub(crate) id: String,
    pub(crate) origin: CredentialOrigin,
    pub(crate) username: Zeroizing<String>,
    pub(crate) password: Zeroizing<String>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

/// Decrypts every record in an existing `<dir>/vault.json` without modifying disk or keystore.
pub(crate) fn decrypt_all_strict(
    dir: &Path,
    keystore: &dyn KeyStore,
) -> Result<Vec<LegacyRecord>, VaultError> {
    let path = dir.join(super::store::STORE_FILE);
    let file = read_existing_file(&path)?
        .ok_or_else(|| VaultError::NotFound(path.display().to_string()))?;
    let key = load_existing_key(&file, keystore)?;
    let mut records = Vec::with_capacity(file.items.len());
    for item in &file.items {
        let payload = decrypt_item(item, &key)?;
        records.push(LegacyRecord {
            id: item.id.clone(),
            origin: item.origin.clone(),
            username: Zeroizing::new(payload.username.clone()),
            password: Zeroizing::new(payload.password.clone()),
            created_at: item.created_at,
            updated_at: item.updated_at,
        });
    }
    Ok(records)
}

pub(super) fn persist_file(path: &Path, file: &StoreFile) -> Result<(), VaultError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let bytes = serde_json::to_vec_pretty(file)
        .map_err(|error| VaultError::InvalidArgument(error.to_string()))?;
    let staging = path.with_extension("json.tmp");
    write_durably(path, &staging, &bytes)?;
    Ok(())
}
