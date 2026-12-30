//! Verified first-open migration from legacy AES-256-GCM `browser-vault/vault.json` into the
//! daemon broker's keyferryx store.
//!
//! The GUI is not a writer (IS-6) and loads no broker key (IS-5), so the migration is ONE owner
//! `import` op: the broker parses the logins, writes them, audits the import and asks for OS
//! presence once. The GUI only reads its own legacy file with its own legacy keystore key.
//!
//! Safety invariants:
//! - Every legacy record is decrypted and validated BEFORE anything is sent to the broker. Any
//!   failure aborts with `MIGRATION_FAILED`, sends nothing, does NOT rename `vault.json`, and
//!   keeps the legacy store active as a non-destructive read fallback.
//! - After the import, the broker's metadata must list every legacy `(origin, username)` and
//!   `imported + skipped_duplicates` must equal the record count. Plaintext is not read back:
//!   that would cost one presence prompt per login.
//! - The import is idempotent: the broker skips a login it already holds (same title, username,
//!   origin), so a retry after a crash or a partial import adds nothing twice.
//! - The rename to `vault.json.migrated-<ts>` (mode 0400 on unix) is the "migrated" marker and
//!   happens ONLY after verification. `vault.json` and its OS keystore key are never deleted.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::keystore::KeyStore;
use super::legacy::LegacyStore;
use super::legacy_io::{decrypt_all_strict, LegacyRecord};
use super::owner_client::{OwnerLogin, OwnerTransport};
use super::store::{validate, NewLogin, VaultError, VaultStore, STORE_FILE};

/// Stable error code reported whenever migration aborts and falls back to the legacy store.
pub const MIGRATION_FAILED: &str = "MIGRATION_FAILED";

const MIGRATION_LOCK_FILE: &str = "vault.json.migrate.lock";

/// Outcome of opening the browser vault with first-open migration support.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationStatus {
    /// No legacy `vault.json` existed (never had one, or already migrated and renamed).
    NoLegacyStore,
    /// All legacy records imported, verified, and `vault.json` backed up read-only.
    Migrated {
        migrated_count: usize,
        backup_path: PathBuf,
    },
    /// Migration aborted without renaming `vault.json`; legacy store remains active as fallback.
    Failed { code: &'static str, reason: String },
}

/// Opened `VaultStore` paired with its migration status.
pub struct MigrationOutcome {
    pub store: VaultStore,
    pub status: MigrationStatus,
}

/// The app's `open_or_migrate` against an explicit broker owner surface.
pub fn open_or_migrate_with_owner(
    legacy_dir: &Path,
    owner: Box<dyn OwnerTransport>,
    legacy_keystore: &dyn KeyStore,
) -> Result<MigrationOutcome, VaultError> {
    let store = VaultStore::connect(owner)?;
    let legacy_path = legacy_dir.join(STORE_FILE);
    if !legacy_path.exists() {
        return Ok(MigrationOutcome {
            store,
            status: MigrationStatus::NoLegacyStore,
        });
    }

    let _migration_lock = match acquire_migration_lock(legacy_dir) {
        Ok(lock) => lock,
        Err(error) => return abort_to_legacy_fallback(legacy_dir, legacy_keystore, error),
    };
    // Re-check under the lock: a concurrent caller may have finished migrating and renamed
    // `vault.json` while this caller was waiting.
    if !legacy_path.exists() {
        return Ok(MigrationOutcome {
            store,
            status: MigrationStatus::NoLegacyStore,
        });
    }

    let records = match decrypt_all_strict(legacy_dir, legacy_keystore).and_then(|records| {
        for record in &records {
            validate(&record.username, &record.password)?;
        }
        Ok(records)
    }) {
        Ok(records) => records,
        Err(error) => return abort_to_legacy_fallback(legacy_dir, legacy_keystore, error),
    };

    if let Err(error) = import_and_verify(&store, &records) {
        // The broker or the user's presence decision may be the cause: keep serving the legacy
        // logins read-only and retry on the next launch. Nothing needs undoing, because a retry
        // skips what this attempt stored.
        return abort_to_legacy_fallback(legacy_dir, legacy_keystore, error);
    }

    let backup_path = match rename_legacy_to_backup(&legacy_path) {
        Ok(path) => path,
        Err(error) => return abort_to_legacy_fallback(legacy_dir, legacy_keystore, error),
    };
    Ok(MigrationOutcome {
        store,
        status: MigrationStatus::Migrated {
            migrated_count: records.len(),
            backup_path,
        },
    })
}

fn import_and_verify(store: &VaultStore, records: &[LegacyRecord]) -> Result<(), VaultError> {
    let logins: Vec<NewLogin<'_>> = records
        .iter()
        .map(|record| NewLogin {
            origin: &record.origin,
            username: record.username.as_str(),
            password: record.password.as_str(),
        })
        .collect();
    let counts = store.save_new_logins(&logins)?;
    if counts.imported + counts.skipped_duplicates != records.len() {
        return Err(VaultError::MigrationFailed(format!(
            "verified count mismatch: expected {}, broker imported {} and skipped {}",
            records.len(),
            counts.imported,
            counts.skipped_duplicates
        )));
    }
    let live = store.broker_logins()?;
    verify_all_present(&live, records)
}

fn verify_all_present(live: &[OwnerLogin], records: &[LegacyRecord]) -> Result<(), VaultError> {
    let mut present_set: HashSet<(&str, &str)> = HashSet::with_capacity(live.len());
    for login in live {
        present_set.insert((login.origin.as_str(), login.username.as_str()));
    }
    for record in records {
        if !present_set.contains(&(record.origin.as_str(), record.username.as_str())) {
            return Err(VaultError::MigrationFailed(format!(
                "migrated login {} is missing from the vault",
                record.id
            )));
        }
    }
    Ok(())
}

fn abort_to_legacy_fallback(
    legacy_dir: &Path,
    legacy_keystore: &dyn KeyStore,
    cause: VaultError,
) -> Result<MigrationOutcome, VaultError> {
    let reason = cause.to_string();
    match LegacyStore::load_fallback(legacy_dir, legacy_keystore) {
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

fn acquire_migration_lock(legacy_dir: &Path) -> Result<std::fs::File, VaultError> {
    let lock_path = legacy_dir.join(MIGRATION_LOCK_FILE);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    // OS file lock (`flock` on Unix, `LockFileEx` on Windows) serializes concurrent threads and
    // processes migrating the same directory; released automatically when `file` drops. The lock
    // file is intentionally never unlinked so waiters never lock a stale inode.
    file.lock()?;
    Ok(file)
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
    // `set_readonly(true)` is what sets FILE_ATTRIBUTE_READONLY on Windows; the unix mode above
    // would leave the backup writable there, so the "read-only, kept" guarantee needs both arms.
    #[cfg(not(unix))]
    {
        let mut permissions = std::fs::metadata(&backup)?.permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&backup, permissions)?;
    }
    Ok(backup)
}

#[cfg(test)]
mod verify_tests {
    use super::*;
    use crate::browser::vault::origin::canonicalize_origin;
    use zeroize::Zeroizing;

    fn make_record(id: &str, origin: &str, username: &str) -> LegacyRecord {
        LegacyRecord {
            id: id.to_string(),
            origin: canonicalize_origin(origin).expect("valid origin"),
            username: Zeroizing::new(username.to_string()),
            password: Zeroizing::new("secret".to_string()),
        }
    }

    fn make_live(id: &str, origin: &str, username: &str) -> OwnerLogin {
        OwnerLogin {
            id: id.to_string(),
            origin: canonicalize_origin(origin).expect("valid origin"),
            username: username.to_string(),
            version: 1,
        }
    }

    #[test]
    fn verify_all_present_matches_exact_origin_and_username_pairs() {
        let live = vec![
            make_live("l1", "https://example.com", "alice"),
            make_live("l2", "https://example.com", "bob"),
            make_live("l3", "https://other.example", "alice"),
        ];
        let records = vec![
            make_record("r1", "https://other.example", "alice"),
            make_record("r2", "https://example.com", "bob"),
            make_record("r3", "https://example.com", "alice"),
        ];
        verify_all_present(&live, &records).expect("all records present");
    }

    #[test]
    fn verify_all_present_rejects_missing_or_mismatched_username() {
        let live = vec![make_live("l1", "https://example.com", "alice")];
        let records = vec![
            make_record("r-ok", "https://example.com", "alice"),
            make_record("r-missing", "https://example.com", "bob"),
        ];
        let err = verify_all_present(&live, &records).unwrap_err();
        assert!(
            matches!(err, VaultError::MigrationFailed(ref msg) if msg.contains("r-missing")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_vault_migrate_verify_10k() {
        let count = 10_000usize;
        let mut records = Vec::with_capacity(count);
        let mut live = Vec::with_capacity(count);
        for i in 0..count {
            let origin = format!("https://site-{i:05}.example.com");
            let user = format!("user-{i:05}@example.com");
            records.push(make_record(&format!("rec-{i:05}"), &origin, &user));
            live.push(make_live(&format!("live-{i:05}"), &origin, &user));
        }
        live.reverse();

        let t0 = std::time::Instant::now();
        verify_all_present(&live, &records).expect("all 10k logins present");
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!("10WH_BENCH vault_migrate_verify n={count} elapsed_ms={elapsed_ms:.3}");
    }
}
