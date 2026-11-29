//! Verified, reversible first-open migration from legacy AES-256-GCM `browser-vault/vault.json`
//! into the unified age-encrypted `keyferryx_core::store::Store`.
//!
//! Safety invariants:
//! - Every legacy record is decrypted and validated BEFORE writing anything to `vault.db`.
//! - If ANY legacy record fails decryption, migration aborts with `MIGRATION_FAILED`, writes
//!   nothing to `vault.db`, leaves `meta["browser_migrated"]` unset, does NOT rename `vault.json`,
//!   and keeps the legacy store active as a non-destructive read fallback.
//! - After writing into `vault.db`, every record is read back from a fresh `Store` handle and
//!   checked for exact count and per-item `(id, origin, username, password)` equality.
//! - `meta["browser_migrated"] = "1"` and the rename to `vault.json.migrated-<ts>` (mode 0400 on
//!   unix) happen ONLY after 100% verification passes. `vault.json` and its OS keystore key are
//!   never deleted.

use std::path::{Path, PathBuf};

use keyferryx_core::identity::Identity;
use keyferryx_core::store::{ItemId, ItemKind, Store, StoreError};

use super::keystore::KeyStore;
use super::legacy::LegacyStore;
use super::legacy_io::{decrypt_all_strict, LegacyRecord};
use super::store::{VaultError, VaultStore, STORE_FILE};
use super::unified::UnifiedStore;
use super::unified_meta::{
    build_login_item, is_browser_migrated, load_identity, map_store_error, write_meta,
    LoginRecordInput, BROWSER_MIGRATED_META_KEY, BROWSER_MIGRATED_META_VALUE,
};

/// Stable error code reported whenever migration aborts and falls back to the legacy store.
pub const MIGRATION_FAILED: &str = "MIGRATION_FAILED";

/// Paths needed to open the unified store and check for a legacy `vault.json`.
#[derive(Clone, Copy, Debug)]
pub struct MigrationPaths<'a> {
    pub unified_home: &'a Path,
    pub legacy_dir: &'a Path,
}

/// Outcome of opening the browser vault with first-open migration support.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationStatus {
    /// `meta["browser_migrated"]` was already set; unified store opened directly.
    AlreadyMigrated,
    /// No legacy `vault.json` existed; unified store opened directly.
    NoLegacyStore,
    /// All legacy records migrated, verified 100%, marked in `meta`, and backed up read-only.
    Migrated {
        migrated_count: usize,
        backup_path: PathBuf,
    },
    /// Migration aborted without renaming `vault.json`; legacy store remains active as fallback.
    Failed {
        code: &'static str,
        reason: String,
    },
}

/// Opened `VaultStore` paired with its migration status.
pub struct MigrationOutcome {
    pub store: VaultStore,
    pub status: MigrationStatus,
}

/// Opens the unified vault using the platform broker identity, running verified migration first
/// when `meta["browser_migrated"]` is absent and `<legacy_dir>/vault.json` exists.
pub fn open_or_migrate(
    paths: MigrationPaths<'_>,
    legacy_keystore: &dyn KeyStore,
) -> Result<MigrationOutcome, VaultError> {
    let identity = load_identity(paths.unified_home)?;
    open_or_migrate_with_identity(paths, identity, legacy_keystore)
}

/// Opens the unified vault with an explicit broker `Identity`, running verified first-open
/// migration when `meta["browser_migrated"]` is absent and `<legacy_dir>/vault.json` exists.
pub fn open_or_migrate_with_identity(
    paths: MigrationPaths<'_>,
    identity: Identity,
    legacy_keystore: &dyn KeyStore,
) -> Result<MigrationOutcome, VaultError> {
    let legacy_path = paths.legacy_dir.join(STORE_FILE);
    if is_browser_migrated(paths.unified_home)? {
        let store = UnifiedStore::open(paths.unified_home, identity)?;
        // Recover from a crash between `write_meta` and `rename_legacy_to_backup` idempotently.
        if legacy_path.exists() {
            match rename_legacy_to_backup(&legacy_path) {
                Ok(_) => {}
                Err(VaultError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        return Ok(MigrationOutcome {
            store: VaultStore::from_unified(store),
            status: MigrationStatus::AlreadyMigrated,
        });
    }

    if !legacy_path.exists() {
        let store = UnifiedStore::open(paths.unified_home, identity)?;
        return Ok(MigrationOutcome {
            store: VaultStore::from_unified(store),
            status: MigrationStatus::NoLegacyStore,
        });
    }

    let records = match decrypt_all_strict(paths.legacy_dir, legacy_keystore) {
        Ok(records) => records,
        Err(error) => return abort_to_legacy_fallback(paths.legacy_dir, legacy_keystore, error),
    };

    let prepared = match prepare_item_ids(&records) {
        Ok(prepared) => prepared,
        Err(error) => return abort_to_legacy_fallback(paths.legacy_dir, legacy_keystore, error),
    };

    if let Err(error) = write_and_verify(paths.unified_home, &identity, &prepared) {
        return abort_to_legacy_fallback(paths.legacy_dir, legacy_keystore, error);
    }

    write_meta(
        paths.unified_home,
        BROWSER_MIGRATED_META_KEY,
        BROWSER_MIGRATED_META_VALUE,
    )?;
    let backup_path = rename_legacy_to_backup(&legacy_path)?;
    let store = UnifiedStore::open(paths.unified_home, identity)?;
    Ok(MigrationOutcome {
        store: VaultStore::from_unified(store),
        status: MigrationStatus::Migrated {
            migrated_count: records.len(),
            backup_path,
        },
    })
}

fn prepare_item_ids(records: &[LegacyRecord]) -> Result<Vec<(ItemId, &LegacyRecord)>, VaultError> {
    let mut prepared = Vec::with_capacity(records.len());
    for record in records {
        let item_id = ItemId::try_from(record.id.clone()).map_err(|err| {
            VaultError::Corrupted(format!(
                "legacy vault item id {:?} is not a valid UUID: {err}",
                record.id
            ))
        })?;
        prepared.push((item_id, record));
    }
    Ok(prepared)
}

fn write_and_verify(
    unified_home: &Path,
    identity: &Identity,
    prepared: &[(ItemId, &LegacyRecord)],
) -> Result<(), VaultError> {
    let recipients = [identity.recipient()];
    {
        let mut store =
            Store::open(unified_home, identity, &recipients).map_err(map_store_error)?;
        for (item_id, record) in prepared {
            let item = build_login_item(LoginRecordInput {
                id: item_id.clone(),
                origin: &record.origin,
                username: record.username.as_str(),
                password: record.password.as_str(),
                created_at: record.created_at,
                updated_at: record.updated_at,
            });
            match store.add(&item) {
                Ok(_) => {}
                Err(StoreError::AlreadyExists) => {
                    let existing = store.get(item_id).map_err(map_store_error)?;
                    if !matches_legacy_record(&existing.item, record) {
                        return Err(VaultError::MigrationFailed(format!(
                            "conflicting unified item already exists for id {}",
                            record.id
                        )));
                    }
                }
                Err(error) => return Err(map_store_error(error)),
            }
        }
    }

    // Re-open a fresh Store handle to prove durable decryption and 100% count + plaintext match.
    let fresh = Store::open(unified_home, identity, &recipients).map_err(map_store_error)?;
    let live_summaries = fresh.list().map_err(map_store_error)?;
    if live_summaries.len() < prepared.len() {
        return Err(VaultError::MigrationFailed(format!(
            "verified count mismatch: expected at least {}, found {}",
            prepared.len(),
            live_summaries.len()
        )));
    }
    let mut verified_count = 0usize;
    for (item_id, record) in prepared {
        let stored = fresh.get(item_id).map_err(map_store_error)?;
        if !matches_legacy_record(&stored.item, record) {
            return Err(VaultError::MigrationFailed(format!(
                "plaintext verification failed for migrated item {}",
                record.id
            )));
        }
        verified_count += 1;
    }
    if verified_count != prepared.len() {
        return Err(VaultError::MigrationFailed(format!(
            "verified count mismatch: expected {}, verified {verified_count}",
            prepared.len()
        )));
    }
    Ok(())
}

fn matches_legacy_record(item: &keyferryx_core::store::Item, record: &LegacyRecord) -> bool {
    let username = item
        .username
        .as_ref()
        .map(|value| value.expose_secret())
        .unwrap_or("");
    item.kind == ItemKind::Login
        && item.id.to_string() == record.id
        && item.origin.as_deref() == Some(record.origin.as_str())
        && username == record.username.as_str()
        && item.secret.expose_secret() == record.password.as_str()
}

fn abort_to_legacy_fallback(
    legacy_dir: &Path,
    legacy_keystore: &dyn KeyStore,
    cause: VaultError,
) -> Result<MigrationOutcome, VaultError> {
    let reason = cause.to_string();
    match LegacyStore::open_fallback(legacy_dir, legacy_keystore) {
        Ok(fallback) => Ok(MigrationOutcome {
            store: VaultStore::from_legacy(fallback),
            status: MigrationStatus::Failed {
                code: MIGRATION_FAILED,
                reason,
            },
        }),
        Err(_) => Err(VaultError::MigrationFailed(format!(
            "{MIGRATION_FAILED}: {reason}"
        ))),
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn backup_path_for(legacy_path: &Path, ts: u64) -> PathBuf {
    let base = legacy_path.with_file_name(format!("{STORE_FILE}.migrated-{ts}"));
    if !base.exists() {
        return base;
    }
    for suffix in 1u64..=1000 {
        let candidate = legacy_path.with_file_name(format!("{STORE_FILE}.migrated-{ts}-{suffix}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    base
}

fn rename_legacy_to_backup(legacy_path: &Path) -> Result<PathBuf, VaultError> {
    let backup = backup_path_for(legacy_path, now_secs());
    std::fs::rename(legacy_path, &backup)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o400))?;
        if let Some(dir) = backup.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::File::open(dir)?.sync_all()?;
        }
    }
    Ok(backup)
}
