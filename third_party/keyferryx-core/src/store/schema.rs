//! Database location, pragmas, and DDL.
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

use rusqlite::Connection;

use crate::store::StoreError;

const SCHEMA: &str = "
PRAGMA journal_mode = DELETE;
PRAGMA synchronous = FULL;
PRAGMA secure_delete = ON;
CREATE TABLE IF NOT EXISTS items (
    id TEXT PRIMARY KEY,
    version INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    deleted INTEGER NOT NULL DEFAULT 0,
    blob BLOB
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

/// Opens `<home>/vault.db`, creating the directory and schema when absent.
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
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    connection.execute_batch(SCHEMA)?;
    Ok(connection)
}
