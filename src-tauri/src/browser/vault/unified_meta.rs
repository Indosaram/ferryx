//! Unified vault SQLite `meta` table access, broker identity loading, and item encoding helpers.

use std::collections::BTreeMap;
use std::path::Path;

use keyferryx_core::identity::{Identity, IdentityError, IdentityStore};
use keyferryx_core::store::{Item, ItemId, ItemKind, SecretString, StoreError};
use rusqlite::OptionalExtension;

use super::origin::CredentialOrigin;
use super::store::VaultError;

pub const BROWSER_MIGRATED_META_KEY: &str = "browser_migrated";
pub const BROWSER_MIGRATED_META_VALUE: &[u8] = b"1";

pub(super) const CREATED_AT_MS_FIELD: &str = "_browser_created_at_ms";
pub(super) const UPDATED_AT_MS_FIELD: &str = "_browser_updated_at_ms";
const BROWSER_LOGIN_TAG: &str = "browser-vault";
const VAULT_DB_FILE: &str = "vault.db";

pub(crate) struct LoginRecordInput<'a> {
    pub(crate) id: ItemId,
    pub(crate) origin: &'a CredentialOrigin,
    pub(crate) username: &'a str,
    pub(crate) password: &'a str,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

pub(crate) fn map_identity_error(error: IdentityError) -> VaultError {
    match error {
        IdentityError::Keyring(err) => VaultError::Unavailable(err.to_string()),
        IdentityError::FileFallbackDisabled => VaultError::Unavailable(error.to_string()),
        IdentityError::InvalidSecret | IdentityError::InsecurePermissions => {
            VaultError::Corrupted(error.to_string())
        }
        IdentityError::Io(err) => VaultError::Io(err),
        #[cfg(target_os = "macos")]
        IdentityError::Access(err) => VaultError::Keystore(err.to_string()),
    }
}

pub(crate) fn map_store_error(error: StoreError) -> VaultError {
    match error {
        StoreError::Integrity => {
            VaultError::Corrupted("unified vault item integrity check failed".into())
        }
        StoreError::NotFound => VaultError::NotFound("item not found".into()),
        StoreError::AlreadyExists => {
            VaultError::InvalidArgument("vault item id already exists".into())
        }
        StoreError::NoHome | StoreError::NoRecipients => VaultError::Unavailable(error.to_string()),
        StoreError::VersionOverflow
        | StoreError::Encode(_)
        | StoreError::Crypto(_)
        | StoreError::Sqlite(_) => VaultError::Corrupted(error.to_string()),
        StoreError::Io(err) => VaultError::Io(err),
    }
}

/// Loads or creates the broker device identity for `home` using `store`.
pub(crate) fn load_identity_from(
    home: &Path,
    store: &dyn IdentityStore,
) -> Result<Identity, VaultError> {
    std::fs::create_dir_all(home)?;
    let device = keyferryx_core::service::device_id(home).map_err(map_identity_error)?;
    keyferryx_core::identity::load_for_broker(store, device).map_err(map_identity_error)
}

/// Loads or creates the broker device identity for `home`.
pub(crate) fn load_identity(home: &Path) -> Result<Identity, VaultError> {
    std::fs::create_dir_all(home)?;
    let store = keyferryx_core::service::identity_store(home).map_err(map_identity_error)?;
    load_identity_from(home, store.as_ref())
}

fn open_meta_connection(home: &Path) -> Result<rusqlite::Connection, VaultError> {
    std::fs::create_dir_all(home)?;
    let conn = rusqlite::Connection::open(home.join(VAULT_DB_FILE))
        .map_err(|err| VaultError::Corrupted(format!("unified vault database failed: {err}")))?;
    conn.execute_batch(
        "PRAGMA synchronous = FULL;
         PRAGMA secure_delete = ON;
         CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value BLOB NOT NULL);",
    )
    .map_err(|err| VaultError::Corrupted(format!("unified vault meta setup failed: {err}")))?;
    Ok(conn)
}

pub fn read_meta(home: &Path, key: &str) -> Result<Option<Vec<u8>>, VaultError> {
    if !home.join(VAULT_DB_FILE).exists() {
        return Ok(None);
    }
    let conn = open_meta_connection(home)?;
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
        row.get::<_, Vec<u8>>(0)
    })
    .optional()
    .map_err(|err| VaultError::Corrupted(format!("unified vault meta read failed: {err}")))
}

pub fn write_meta(home: &Path, key: &str, value: &[u8]) -> Result<(), VaultError> {
    let conn = open_meta_connection(home)?;
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![key, value],
    )
    .map_err(|err| VaultError::Corrupted(format!("unified vault meta write failed: {err}")))?;
    Ok(())
}

pub fn is_browser_migrated(home: &Path) -> Result<bool, VaultError> {
    Ok(read_meta(home, BROWSER_MIGRATED_META_KEY)?.as_deref() == Some(BROWSER_MIGRATED_META_VALUE))
}

pub(crate) fn build_login_item(input: LoginRecordInput<'_>) -> Item {
    let mut fields = BTreeMap::new();
    fields.insert(CREATED_AT_MS_FIELD.to_owned(), SecretString::new(input.created_at.to_string()));
    fields.insert(UPDATED_AT_MS_FIELD.to_owned(), SecretString::new(input.updated_at.to_string()));
    Item {
        id: input.id,
        kind: ItemKind::Login,
        title: input.origin.as_str().to_owned(),
        username: Some(SecretString::new(input.username.to_owned())),
        secret: SecretString::new(input.password.to_owned()),
        origin: Some(input.origin.as_str().to_owned()),
        fields,
        tags: vec![BROWSER_LOGIN_TAG.to_owned()],
        totp: None,
    }
}
