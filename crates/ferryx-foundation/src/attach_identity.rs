//! The desktop's persisted attach identity. The key type and its JSON form come from
//! `crates/ferryx-attach-core`; the file under the canonical remote directory and its
//! cross-process lock stay here, next to the auth store that owns that directory.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

pub use ferryx_attach_core::identity::{
    generate_attach_identity, parse_attach_identity, serialize_attach_identity, AttachIdentity,
};

use crate::remote_paths::{canonical_remote_dir, write_private_json};

pub fn load_or_generate_attach_identity(base_dir: &Path) -> Result<AttachIdentity, String> {
    let _guard = AttachLock::acquire(base_dir)?;
    let path = base_dir.join("attach-identity.json");
    match std::fs::read(&path) {
        Ok(bytes) => parse_attach_identity(&bytes)
            .map_err(|error| format!("ATTACH_IDENTITY_CORRUPT: {error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let identity = generate_attach_identity();
            write_private_json(&path, &identity)
                .map_err(|error| format!("Failed to persist attach identity: {error}"))?;
            Ok(identity)
        }
        Err(error) => Err(format!("Failed to read attach identity: {error}")),
    }
}

pub fn load_or_generate_canonical_attach_identity() -> Result<AttachIdentity, String> {
    let dir = canonical_remote_dir().ok_or("Cannot resolve machine identity directory")?;
    load_or_generate_attach_identity(&dir)
}

struct AttachLock {
    _file: File,
}

impl AttachLock {
    fn acquire(base_dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(base_dir)
            .map_err(|error| format!("Failed to create attach identity directory: {error}"))?;
        let path = lock_path(base_dir);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|error| format!("Failed to open attach identity lock: {error}"))?;
        // `File::lock` is the portable cross-process lock on every target; the lock
        // releases when the file handle drops, so no manual unlock is needed.
        file.lock()
            .map_err(|error| format!("Failed to lock attach identity: {error}"))?;
        Ok(Self { _file: file })
    }
}

fn lock_path(base_dir: &Path) -> PathBuf {
    base_dir.join("attach-identity.tx.lock")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn attach_identity_does_not_rewrite_machine_key() {
        let dir = tempfile::tempdir().expect("temp");
        let identity_path = dir.path().join("identity.json");
        std::fs::write(&identity_path, b"{\"machineId\":\"keep\"}").expect("seed");
        let first = load_or_generate_attach_identity(dir.path()).expect("generate");
        assert_eq!(
            std::fs::read(&identity_path).expect("read"),
            b"{\"machineId\":\"keep\"}"
        );
        #[cfg(unix)]
        {
            let mode = std::fs::metadata(dir.path().join("attach-identity.json"))
                .expect("meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let second = load_or_generate_attach_identity(dir.path()).expect("reload");
        assert_eq!(first, second);
        std::fs::remove_file(dir.path().join("attach-identity.json")).expect("remove");
        let third = load_or_generate_attach_identity(dir.path()).expect("regen");
        assert_ne!(first.private_key, third.private_key);
        assert_eq!(
            std::fs::read(&identity_path).expect("still"),
            b"{\"machineId\":\"keep\"}"
        );

        std::fs::write(dir.path().join("attach-identity.json"), b"{not-json").expect("corrupt");
        let error = load_or_generate_attach_identity(dir.path()).expect_err("corrupt");
        assert!(error.contains("ATTACH_IDENTITY_CORRUPT"), "{error}");
        assert_eq!(
            std::fs::read(dir.path().join("attach-identity.json")).expect("untouched"),
            b"{not-json"
        );
    }
}
