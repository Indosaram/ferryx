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
        // Prefer the current process token SID (`*S-1-5-...`) over `%USERNAME%` so
        // Entra ID / localized Windows accounts never fail principal lookup in `icacls`
        // and fail closed rather than trusting an environment variable.
        let principal = current_windows_sid_principal()
            .ok_or_else(|| "cannot resolve current Windows user SID principal".to_string())?;
        let grant = if path.is_dir() {
            format!("{principal}:(OI)(CI)(F)")
        } else {
            format!("{principal}:(F)")
        };
        let icacls = std::env::var_os("SystemRoot")
            .filter(|root| !root.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"))
            .join("System32")
            .join("icacls.exe");
        let result = std::process::Command::new(icacls)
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

#[cfg(windows)]
fn current_windows_sid_principal() -> Option<String> {
    use std::ffi::c_void;

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn LocalFree(hmem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: *mut c_void,
            token_information_class: u32,
            token_information: *mut c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> i32;
    }

    let mut token: *mut c_void = std::ptr::null_mut();
    // SAFETY: OpenProcessToken queries the current process token with read-only TOKEN_QUERY.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0
        || token.is_null()
    {
        return None;
    }

    struct HandleGuard(*mut c_void);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let _token_guard = HandleGuard(token);

    let mut needed = 0u32;
    unsafe {
        let _ = GetTokenInformation(
            token,
            TOKEN_USER_CLASS,
            std::ptr::null_mut(),
            0,
            &mut needed,
        );
    }
    let min_size = std::mem::size_of::<SidAndAttributes>();
    if (needed as usize) < min_size {
        return None;
    }
    let word_size = std::mem::size_of::<usize>();
    let mut buf = vec![0usize; (needed as usize).div_ceil(word_size)];
    let buf_bytes = u32::try_from(buf.len().checked_mul(word_size)?).ok()?;
    let mut written = 0u32;
    if unsafe {
        GetTokenInformation(
            token,
            TOKEN_USER_CLASS,
            buf.as_mut_ptr().cast(),
            buf_bytes,
            &mut written,
        )
    } == 0
        || (written as usize) < min_size
    {
        return None;
    }
    // SAFETY: `buf` is `usize`-aligned (satisfying `SidAndAttributes` alignment) and `GetTokenInformation`
    // initialized at least `size_of::<SidAndAttributes>()` bytes of `TOKEN_USER`.
    let sid = unsafe { (*buf.as_ptr().cast::<SidAndAttributes>()).sid };
    if sid.is_null() {
        return None;
    }
    let mut raw_sid: *mut u16 = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(sid, &mut raw_sid) } == 0 || raw_sid.is_null() {
        return None;
    }
    let mut len = 0usize;
    unsafe {
        while *raw_sid.add(len) != 0 {
            len += 1;
        }
        let sid_str = String::from_utf16_lossy(std::slice::from_raw_parts(raw_sid, len));
        let _ = LocalFree(raw_sid.cast());
        (!sid_str.is_empty()).then(|| format!("*{sid_str}"))
    }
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
                let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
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
