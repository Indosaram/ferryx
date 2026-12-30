//! Explicitly opted-in Linux file fallback. The file holds unencrypted secret keys.

use std::{io, path::PathBuf};

use zeroize::Zeroizing;

use super::{DeviceId, IdentityError, IdentityStore, Secret};

/// On-disk fallback used only when the OS keystore is unavailable.
pub struct FileStore {
    pub(crate) path: PathBuf,
}
impl FileStore {
    /// # Errors
    /// Refuses non-Linux platforms or absent explicit opt-in.
    pub fn new(home: &std::path::Path) -> Result<Self, IdentityError> {
        if !cfg!(target_os = "linux")
            || std::env::var_os("KEYFERRYX_ALLOW_FILE_IDENTITY").as_deref()
                != Some(std::ffi::OsStr::new("1"))
        {
            return Err(IdentityError::FileFallbackDisabled);
        }
        eprintln!(
            "WARNING: file identity fallback stores device keys without OS keystore protection"
        );
        Ok(Self::at(home))
    }

    /// Opens the file store for a machine that uses the vault of another one (see
    /// `service::holder`). Its key signs only its own agents' capabilities and audit entries, so
    /// it needs no opt-in. The host must keep items and device sync away from such a broker.
    ///
    /// # Errors
    /// Refuses platforms other than Linux, and a home whose vault was made with another store.
    pub fn for_holder_client(home: &std::path::Path) -> Result<Self, IdentityError> {
        let store = Self::at(home);
        let foreign_vault = home.join("vault.db").exists() && !store.path.exists();
        if !cfg!(target_os = "linux") || foreign_vault {
            return Err(IdentityError::FileFallbackDisabled);
        }
        Ok(store)
    }

    fn at(home: &std::path::Path) -> Self {
        Self {
            path: home.join("identity.age"),
        }
    }
}
impl IdentityStore for FileStore {
    fn load(&self, _device: DeviceId) -> Result<Option<Secret>, IdentityError> {
        use std::io::Read;
        let mut file = match std::fs::File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if file.metadata()?.permissions().mode() & 0o777 != 0o600 {
                return Err(IdentityError::InsecurePermissions);
            }
        }
        let mut secret = Zeroizing::new(Vec::new());
        file.read_to_end(&mut secret)?;
        Ok(Some(Secret(secret)))
    }
    fn store(&self, _device: DeviceId, secret: &Secret) -> Result<(), IdentityError> {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&self.path)?;
        file.write_all(&secret.0)?;
        file.sync_all()?;
        Ok(())
    }
    fn delete(&self, _device: DeviceId) -> Result<(), IdentityError> {
        std::fs::remove_file(&self.path)?;
        Ok(())
    }
}
