//! Database location, pragmas, DDL, and forward schema migration.
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::Connection;

use crate::store::StoreError;

/// Current SQLite `PRAGMA user_version` after all forward migrations.
pub(super) const SCHEMA_VERSION: i64 = 2;

const SCHEMA: &str = "
PRAGMA journal_mode = DELETE;
PRAGMA synchronous = FULL;
PRAGMA secure_delete = ON;
CREATE TABLE IF NOT EXISTS items (
    id TEXT PRIMARY KEY,
    version INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    deleted INTEGER NOT NULL DEFAULT 0,
    blob BLOB,
    tombstone_blob BLOB
);
CREATE TABLE IF NOT EXISTS devices (
    device_id TEXT PRIMARY KEY,
    x25519_recipient TEXT NOT NULL,
    ed25519_pub BLOB NOT NULL,
    name TEXT NOT NULL,
    added_at INTEGER NOT NULL,
    revoked_at INTEGER
);
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value BLOB NOT NULL
);
";

/// Bounded wait for another connection's write lock.
///
/// Rollback journalling is deliberate: `vault.db` is one file an operator can copy,
/// and a `WAL` vault copied that way loses the commits still in `-wal`. `DELETE`
/// mode instead takes a whole-database lock, so without a busy timeout a second
/// connection fails instantly with `SQLITE_BUSY`; this bound makes writers queue.
pub(super) const BUSY_TIMEOUT: Duration = Duration::from_millis(5_000);

/// Returns `KEYFERRYX_HOME` or `dirs::data_dir()/keyferryx`.
///
/// # Errors
/// Returns [`StoreError::NoHome`] when neither source names a directory.
pub fn default_home() -> Result<PathBuf, StoreError> {
    home_from(std::env::var_os("KEYFERRYX_HOME"), dirs::data_dir())
}

/// Pure resolution step, separated so the precedence is testable.
pub(crate) fn home_from(
    configured: Option<OsString>,
    data_dir: Option<PathBuf>,
) -> Result<PathBuf, StoreError> {
    match configured {
        Some(value) if !value.is_empty() => Ok(PathBuf::from(value)),
        _ => data_dir
            .map(|base| base.join("keyferryx"))
            .ok_or(StoreError::NoHome),
    }
}

/// Opens `<home>/vault.db`, creating the directory and schema and applying any
/// forward migrations when opening an older database.
pub(super) fn connect(home: &Path) -> Result<Connection, StoreError> {
    #[cfg(unix)]
    let created = !home.exists();
    std::fs::create_dir_all(home)?;
    #[cfg(unix)]
    if created {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700))?;
    }
    let path = home.join("vault.db");
    let connection = Connection::open(&path)?;
    // Must precede the schema batch: DDL takes the write lock too.
    connection.busy_timeout(BUSY_TIMEOUT)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    connection.execute_batch(SCHEMA)?;
    migrate(&connection)?;
    Ok(connection)
}

/// Forward-only schema migration for databases created by earlier builds.
fn migrate(connection: &Connection) -> Result<(), StoreError> {
    let mut statement = connection.prepare("PRAGMA table_info(items)")?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);

    let has_tombstone_blob = columns.iter().any(|name| name == "tombstone_blob");
    if !has_tombstone_blob {
        connection.execute("ALTER TABLE items ADD COLUMN tombstone_blob BLOB", [])?;
    }

    let current_version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current_version < SCHEMA_VERSION {
        connection.execute_batch("PRAGMA user_version = 2;")?;
    }
    Ok(())
}
