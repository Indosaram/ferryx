//! Where connection secrets (OAuth tokens, CalDAV passwords) live. The hub may inject its own
//! store; [`FileSecretStore`] is the default, the same owner-only secret files the hub keeps
//! in the `secrets` directory of its bot home. Nothing here ever writes a secret to the environment.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::model::{CalendarError, Result};

pub trait SecretStore: Send + Sync {
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>>;
    fn store(&self, account: &str, secret: &[u8]) -> Result<()>;
    fn delete(&self, account: &str) -> Result<()>;
}

/// The keystore account of a connection's secret.
pub fn secret_account(connection_id: &str) -> String {
    format!("calendar:{connection_id}")
}

/// An in-process store for tests and for callers that keep nothing.
#[derive(Default)]
pub struct MemorySecretStore {
    slots: Mutex<HashMap<String, Vec<u8>>>,
}

impl MemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for MemorySecretStore {
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(account)
            .cloned())
    }

    fn store(&self, account: &str, secret: &[u8]) -> Result<()> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(account.to_owned(), secret.to_vec());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<()> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(account);
        Ok(())
    }
}

/// One owner-only file per account in a directory: the directory is mode 0700 and every file
/// 0600 on Unix (written through a temporary file and a rename); on Windows the files inherit
/// the user profile's ACL. Calls do synchronous file I/O.
pub struct FileSecretStore {
    dir: PathBuf,
}

impl FileSecretStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The file of `account`; only `[A-Za-z0-9._-]` and `:` (stored as `_`) are accepted, so an
    /// account can never name a path outside the directory.
    fn file(&self, account: &str) -> Result<PathBuf> {
        let safe = !account.is_empty()
            && !account.starts_with('.')
            && account
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | ':'));
        if !safe {
            return Err(CalendarError::Invalid(format!(
                "`{account}` is not a valid secret account"
            )));
        }
        Ok(self.dir.join(account.replace(':', "_")))
    }

    fn create_dir(&self) -> Result<()> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&self.dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
}

fn write_private(path: &Path, secret: &[u8]) -> Result<()> {
    use std::io::Write;
    let staged = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(&staged)
        .and_then(|mut file| file.write_all(secret).and_then(|_| file.sync_all()))
        .and_then(|_| std::fs::rename(&staged, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    Ok(written?)
}

impl SecretStore for FileSecretStore {
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>> {
        match std::fs::read(self.file(account)?) {
            Ok(secret) => Ok(Some(secret)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn store(&self, account: &str, secret: &[u8]) -> Result<()> {
        let path = self.file(account)?;
        self.create_dir()?;
        write_private(&path, secret)
    }

    fn delete(&self, account: &str) -> Result<()> {
        match std::fs::remove_file(self.file(account)?) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_secrets_round_trip_privately_and_refuse_odd_accounts() {
        let dir =
            std::env::temp_dir().join(format!("ferryx-calendar-secrets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = FileSecretStore::new(&dir);
        assert_eq!(store.load("calendar:google-1").unwrap(), None);
        store.store("calendar:google-1", b"tok").unwrap();
        store.store("calendar:google-1", b"tok2").unwrap();
        assert_eq!(
            store.load("calendar:google-1").unwrap().as_deref(),
            Some(&b"tok2"[..])
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&dir.join("calendar_google-1")), 0o600);
        }
        store.delete("calendar:google-1").unwrap();
        store.delete("calendar:google-1").unwrap();
        assert_eq!(store.load("calendar:google-1").unwrap(), None);
        for bad in ["", "../x", "a/b", "..", "a\\b"] {
            assert!(store.store(bad, b"x").is_err(), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
