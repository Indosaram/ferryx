pub fn private_file(path: &std::path::Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            path,
            std::fs::Permissions::from_mode(if path.is_dir() { 0o700 } else { 0o600 }),
        )
        .map_err(|e| e.to_string())?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        let user = std::env::var("USERNAME").map_err(|e| e.to_string())?;
        let grant = if path.is_dir() {
            format!("{user}:(OI)(CI)(F)")
        } else {
            format!("{user}:(F)")
        };
        let result = std::process::Command::new("icacls")
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .arg(path)
            .args(["/inheritance:r", "/grant:r", &grant])
            .output()
            .map_err(|e| e.to_string())?;
        if !result.status.success() {
            return Err("REMOTE_PERMISSION_DENIED: cannot restrict runtime ACL".into());
        }
    }
    Ok(())
}

/// Whether this process is held to file mode bits, so a test can provoke an I/O fault with `chmod`.
///
/// Root (any process with `CAP_DAC_OVERRIDE`) reads, lists and writes paths whose mode denies it,
/// so the fault such a test asserts never happens there and the product correctly succeeds. This is
/// measured rather than inferred from the uid: a root that dropped the capability in a container is
/// still held to the modes. Both kinds of denial the tests use are probed - a create in a `0o500`
/// directory and a listing of a `0o000` directory - and the answer is `true` only if both are
/// refused; a host that refuses just one makes the dependent tests fail loudly, never pass blindly.
pub fn file_modes_are_enforced() -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::OnceLock;

        struct ProbeCleanup {
            root: std::path::PathBuf,
            dir: std::path::PathBuf,
        }

        impl Drop for ProbeCleanup {
            fn drop(&mut self) {
                let _ =
                    std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
                let _ = std::fs::remove_dir_all(&self.root);
            }
        }

        static ENFORCED: OnceLock<bool> = OnceLock::new();
        *ENFORCED.get_or_init(|| {
            let root = std::env::temp_dir().join(format!(
                "ferryx-mode-probe-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            let dir = root.join("probe");
            std::fs::create_dir_all(&dir).expect("mode probe dir");
            let _cleanup = ProbeCleanup {
                root,
                dir: dir.clone(),
            };
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500))
                .expect("chmod 0500");
            let write_denied = std::fs::File::create(dir.join("file")).is_err();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000))
                .expect("chmod 0000");
            let list_denied = std::fs::read_dir(&dir).is_err();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
            write_denied && list_denied
        })
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn file_mode_probe_matches_the_effective_user() {
        // SAFETY: geteuid has no arguments, pointers, or caller preconditions.
        let euid = unsafe { libc::geteuid() };
        if euid != 0 {
            assert!(
                file_modes_are_enforced(),
                "uid {euid} must be held to file modes"
            );
        }
    }
}
