use std::fs;
use std::path::{Path, PathBuf};

/// Returns the compile-time development profile. Debug builds isolate session state and daemon
/// endpoints so a release GUI cannot attach to a dev daemon; release paths remain byte-identical.
pub fn is_dev_runtime() -> bool {
    cfg!(debug_assertions)
}

/// Returns the QA and multi-instance session directory override. See
/// `docs/SESSION_STATE_WIPE_2026-08-31.md`; release defaults intentionally remain byte-identical.
pub fn session_dir_override() -> Option<PathBuf> {
    std::env::var_os("FERRYX_SESSION_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

#[cfg(feature = "local-split-qa")]
pub fn transport_qa_isolated_profile(
    runtime_dir: &Path,
    data_dir: Option<&std::ffi::OsStr>,
) -> bool {
    let Some(data_dir) = data_dir.filter(|dir| !dir.is_empty()) else {
        return false;
    };
    let data_dir = Path::new(data_dir);
    let Ok(runtime_dir) = runtime_dir.canonicalize() else {
        return false;
    };
    let Ok(data_dir) = data_dir.canonicalize() else {
        return false;
    };
    runtime_dir != Path::new("/")
        && data_dir != Path::new("/")
        && runtime_dir != data_dir
        && !runtime_dir.starts_with(&data_dir)
        && !data_dir.starts_with(&runtime_dir)
}

#[cfg(feature = "local-split-qa")]
pub fn active_transport_qa_profile() -> bool {
    transport_qa_isolated_profile(
        &get_runtime_dir(),
        std::env::var_os("FERRYX_DATA_DIR").as_deref(),
    )
}

/// QA-only gateway port (supervisor F3 harness): an isolated QA daemon must not try to bind the
/// production gateway port a live Ferryx on the same host already owns. Honored only in a
/// `local-split-qa` build while the QA run marker is set; a value that is not a port in
/// 1024..=65535 is refused instead of silently falling back to the production port.
pub const QA_GATEWAY_PORT_ENV: &str = "FERRYX_QA_GATEWAY_PORT";

#[cfg(all(test, feature = "local-split-qa"))]
#[test]
fn transport_qa_profile_refuses_missing_and_shared_profile_paths() {
    use std::ffi::OsStr;
    use std::path::Path;

    let root = tempfile::tempdir().expect("isolated guard fixture");
    let profile = root.path().join("profile");
    let runtime = profile.join("runtime");
    let sibling = root.path().join("other");
    std::fs::create_dir_all(&runtime).expect("profile runtime");
    std::fs::create_dir_all(&sibling).expect("sibling data dir");

    assert!(!transport_qa_isolated_profile(&runtime, None));
    assert!(!transport_qa_isolated_profile(
        &runtime,
        Some(profile.as_os_str())
    ));
    assert!(!transport_qa_isolated_profile(
        &profile,
        Some(profile.as_os_str())
    ));
    assert!(transport_qa_isolated_profile(
        &runtime,
        Some(sibling.as_os_str())
    ));
    assert!(!transport_qa_isolated_profile(
        Path::new("/qa/runtime"),
        Some(OsStr::new("/"))
    ));
}

pub fn resolve_session_path(
    env_dir: Option<&Path>,
    is_dev: bool,
    release_path: &Path,
    dev_path: &Path,
) -> PathBuf {
    env_dir
        .map(|dir| dir.join("session_state.json"))
        .unwrap_or_else(|| {
            if is_dev {
                dev_path.to_path_buf()
            } else {
                release_path.to_path_buf()
            }
        })
}

#[cfg(test)]
mod session_path_tests {
    use super::resolve_session_path;
    use std::path::{Path, PathBuf};

    #[test]
    fn session_path_override_wins_for_release() {
        assert_eq!(
            resolve_session_path(
                Some(Path::new("/qa/session")),
                false,
                Path::new("/app/rorca/session_state.json"),
                Path::new("/app/rorca-dev/session_state.json"),
            ),
            PathBuf::from("/qa/session/session_state.json")
        );
    }

    #[test]
    fn session_path_dev_uses_isolated_path_without_override() {
        assert_eq!(
            resolve_session_path(
                None,
                true,
                Path::new("/app/rorca/session_state.json"),
                Path::new("/app/rorca-dev/session_state.json"),
            ),
            PathBuf::from("/app/rorca-dev/session_state.json")
        );
    }

    #[test]
    fn session_path_release_preserves_existing_path_without_override() {
        assert_eq!(
            resolve_session_path(
                None,
                false,
                Path::new("/app/rorca/session_state.json"),
                Path::new("/app/rorca-dev/session_state.json"),
            ),
            PathBuf::from("/app/rorca/session_state.json")
        );
    }

    #[test]
    fn session_path_override_wins_for_dev() {
        assert_eq!(
            resolve_session_path(
                Some(Path::new("/qa/session")),
                true,
                Path::new("/app/rorca/session_state.json"),
                Path::new("/app/rorca-dev/session_state.json"),
            ),
            PathBuf::from("/qa/session/session_state.json")
        );
    }
}

/// Returns the daemon runtime directory (`/tmp/ferryx-{uid}`). Debug builds use a separate
/// directory to prevent dev and release daemons from sharing endpoints.
#[cfg(unix)]
pub fn get_runtime_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FERRYX_RUNTIME_DIR") {
        return PathBuf::from(dir);
    }
    // SAFETY:
    // Category: Foreign Function Interface (FFI).
    // Invariant: `libc::getuid` is a stateless, side-effect-free POSIX syscall wrapper that
    // takes no arguments, dereferences no pointers, and always returns the current process's UID.
    let uid = unsafe { libc::getuid() };
    let suffix = if is_dev_runtime() { "-dev" } else { "" };
    PathBuf::from(format!("/tmp/ferryx-{uid}{suffix}"))
}

/// The runtime directory used before the rename (`/tmp/rorca-{uid}`). For one release the daemon
/// also listens on `daemon.sock` here, so a GUI from before the rename still connects, and a new
/// client still finds a daemon from before the rename. Under a `FERRYX_RUNTIME_DIR` override
/// there is no legacy directory unless `FERRYX_LEGACY_RUNTIME_DIR` names one (isolated tests/QA).
#[cfg(unix)]
pub fn get_legacy_runtime_dir() -> Option<PathBuf> {
    if std::env::var_os("FERRYX_RUNTIME_DIR").is_some() {
        return std::env::var_os("FERRYX_LEGACY_RUNTIME_DIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from);
    }
    // SAFETY: `getuid` takes no arguments and returns the current process UID.
    let uid = unsafe { libc::getuid() };
    let suffix = if is_dev_runtime() { "-dev" } else { "" };
    Some(PathBuf::from(format!("/tmp/rorca-{uid}{suffix}")))
}

#[cfg(not(unix))]
pub fn get_legacy_runtime_dir() -> Option<PathBuf> {
    None
}

/// `daemon.sock` in [`get_legacy_runtime_dir`].
pub fn get_legacy_socket_path() -> Option<PathBuf> {
    get_legacy_runtime_dir().map(|dir| dir.join("daemon.sock"))
}

#[cfg(not(unix))]
pub fn get_runtime_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FERRYX_RUNTIME_DIR") {
        return PathBuf::from(dir);
    }
    std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("TEMP"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:\\ProgramData"))
        .join("Ferryx")
        .join(if is_dev_runtime() {
            "runtime-dev"
        } else {
            "runtime"
        })
}

#[cfg(unix)]
pub fn get_socket_path() -> PathBuf {
    get_runtime_dir().join("daemon.sock")
}

#[cfg(not(unix))]
pub fn get_socket_path() -> PathBuf {
    get_runtime_dir().join("daemon.port")
}

pub fn get_lock_path() -> PathBuf {
    get_runtime_dir().join("daemon.lock")
}

pub fn get_file_mtime_ms(path: &Path) -> Option<u64> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    let duration = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(duration.as_millis() as u64)
}

pub fn resolve_binary_identity_with<FExe, FMtime>(
    get_exe: FExe,
    get_mtime: FMtime,
) -> (Option<String>, Option<u64>)
where
    FExe: Fn() -> std::io::Result<PathBuf>,
    FMtime: Fn(&Path) -> Option<u64>,
{
    match get_exe() {
        Ok(exe_path) => {
            let mtime = get_mtime(&exe_path);
            (Some(exe_path.to_string_lossy().into_owned()), mtime)
        }
        Err(error) => {
            tracing::warn!(target: "ferryx_lib::daemon::server", "Failed to determine current_exe for binary identity: {error}");
            (None, None)
        }
    }
}

pub fn resolve_binary_identity() -> (Option<String>, Option<u64>) {
    resolve_binary_identity_with(std::env::current_exe, get_file_mtime_ms)
}

/// Resolve the executable a daemon upgrade or handover should launch.
///
/// A daemon that survived an in-place application replacement keeps executing from an
/// unlinked inode, so `current_exe()` can name a path that no longer exists. Launching that
/// path fails, and it fails *after* the canonical listener has already been handed over,
/// which would leave no daemon serving either socket. Only ever resolve to a file that
/// exists right now; the caller must treat `None` as "upgrade unavailable".
pub fn resolve_upgrade_target_exe_with<FExe>(
    explicit: Option<&str>,
    get_exe: FExe,
) -> Option<PathBuf>
where
    FExe: Fn() -> std::io::Result<PathBuf>,
{
    if let Some(path) = explicit.map(PathBuf::from) {
        if path.is_file() {
            return Some(path);
        }
    }
    match get_exe() {
        Ok(exe) if exe.is_file() => Some(exe),
        _ => None,
    }
}

pub fn resolve_upgrade_target_exe(explicit: Option<&str>) -> Option<PathBuf> {
    resolve_upgrade_target_exe_with(explicit, std::env::current_exe)
}

#[cfg(unix)]
pub fn clear_cloexec(fd: std::os::unix::io::RawFd) -> Result<(), std::io::Error> {
    // SAFETY: Foreign Function Interface to fcntl.
    // Invariant: fd is a valid open file descriptor.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags == -1 {
            return Err(std::io::Error::last_os_error());
        }
        if (flags & libc::FD_CLOEXEC) != 0
            && libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

pub fn get_persistent_lock_path() -> Option<PathBuf> {
    std::env::var_os("FERRYX_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            #[cfg(unix)]
            {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".ferryx"))
            }
            #[cfg(windows)]
            {
                std::env::var_os("APPDATA")
                    .map(|appdata| PathBuf::from(appdata).join("Ferryx"))
                    .or_else(|| {
                        std::env::var_os("USERPROFILE")
                            .map(|home| PathBuf::from(home).join(".ferryx"))
                    })
            }
            #[cfg(not(any(unix, windows)))]
            {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".ferryx"))
            }
        })
        .map(|base| {
            base.join("locks").join(if is_dev_runtime() {
                "daemon-dev.lock"
            } else {
                "daemon.lock"
            })
        })
}

pub fn get_default_session_path() -> PathBuf {
    let override_dir = session_dir_override();
    let is_dev = is_dev_runtime();
    if override_dir.is_some() {
        let path = resolve_session_path(
            override_dir.as_deref(),
            is_dev,
            Path::new(""),
            Path::new(""),
        );
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        return path;
    }

    let path = if let Some(base) = dirs_next().or_else(dirs_fallback) {
        resolve_session_path(
            override_dir.as_deref(),
            is_dev,
            &base.join("rorca").join("session_state.json"),
            &base.join("rorca-dev").join("session_state.json"),
        )
    } else {
        let runtime_dir = get_runtime_dir();
        resolve_session_path(
            override_dir.as_deref(),
            is_dev,
            &runtime_dir.join("session_state.json"),
            &runtime_dir.join("session_state.dev.json"),
        )
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    path
}

pub fn dirs_next() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"))
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(PathBuf::from)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
    }
}

pub fn dirs_fallback() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".rorca"))
}

pub fn get_agent_state_socket_path() -> PathBuf {
    get_runtime_dir().join("agent-state.sock")
}

pub fn agent_state_socket_path() -> String {
    get_agent_state_socket_path().to_string_lossy().into_owned()
}

/// Home directory used for `~` expansion. `HOME` is not set for GUI-launched
/// processes on Windows, where `USERPROFILE` is authoritative.
pub fn home_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            if !profile.is_empty() {
                return Some(PathBuf::from(profile));
            }
        }
    }
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// Environment variable overriding the resolved `ferryx-cli` executable path.
pub const FERRYX_CLI_PATH_ENV: &str = "FERRYX_CLI_PATH";

/// Resolves the stable `ferryx-cli` alias written into MCP configs and hooks.
///
/// The daemon runs from a generation-keyed staged copy whose path changes on every update, so an
/// MCP entry naming `current_exe()` would go stale after one upgrade. Registrations therefore name
/// the install alias `scripts/install.sh` writes (`$HOME/.local/bin/ferryx-cli`, or
/// `/usr/local/bin/ferryx-cli`), which survives updates the way `hook_command` survives them:
/// 1. `$FERRYX_CLI_PATH` when set and non-empty (packagers and tests pin the alias this way).
/// 2. `<home>/.local/bin/ferryx-cli` when that alias exists.
/// 3. `/usr/local/bin/ferryx-cli` when that alias exists.
/// 4. Bare `ferryx-cli` / `ferryx-cli.exe` for `PATH` lookup, which is stable without a path.
///
/// A sibling of `current_exe()` is deliberately not used: that is the build artifact path the plan
/// rules out.
#[must_use]
pub fn stable_ferryx_cli_path(home: Option<&Path>) -> PathBuf {
    if let Some(raw) = std::env::var_os(FERRYX_CLI_PATH_ENV).filter(|v| !v.is_empty()) {
        return PathBuf::from(raw);
    }
    #[cfg(unix)]
    {
        let mut candidates: Vec<PathBuf> = Vec::with_capacity(2);
        if let Some(home) = home {
            candidates.push(home.join(".local").join("bin").join("ferryx-cli"));
        }
        candidates.push(PathBuf::from("/usr/local/bin/ferryx-cli"));
        for alias in candidates {
            if alias.is_file() {
                return alias;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = home;
    PathBuf::from(if cfg!(windows) {
        "ferryx-cli.exe"
    } else {
        "ferryx-cli"
    })
}

pub fn daemon_ssh_store_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("FERRYX_DATA_DIR") {
        return PathBuf::from(dir).join("ssh_hosts.json");
    }
    let base = dirs_next()
        .unwrap_or_else(get_runtime_dir)
        .join("com.ferryx.app");
    if is_dev_runtime() {
        base.join("dev/ssh_hosts.json")
    } else {
        base.join("ssh_hosts.json")
    }
}

#[derive(Clone, Copy)]
pub enum RuntimeNodeKind {
    Directory,
    RegularFile,
    Socket,
}

#[cfg(unix)]
pub fn validate_safe_ownership_and_type_for_uid(
    path: &Path,
    kind: RuntimeNodeKind,
    expected_uid: libc::uid_t,
) -> Result<(), String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("Failed to read metadata for {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "Path {} is a symlink, which is prohibited for daemon runtime",
            path.display()
        ));
    }
    if meta.uid() != expected_uid {
        return Err(format!(
            "Path {} is owned by UID {} (expected current UID {})",
            path.display(),
            meta.uid(),
            expected_uid
        ));
    }
    let valid_type = match kind {
        RuntimeNodeKind::Directory => meta.file_type().is_dir(),
        RuntimeNodeKind::RegularFile => meta.file_type().is_file(),
        RuntimeNodeKind::Socket => meta.file_type().is_socket(),
    };
    if !valid_type {
        return Err(format!(
            "Path {} has an invalid runtime node type",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn validate_safe_ownership_and_type_for_uid(
    path: &Path,
    kind: RuntimeNodeKind,
    _expected_uid: u32,
) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("Failed to read metadata for {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "Path {} is a symlink, which is prohibited for daemon runtime",
            path.display()
        ));
    }
    let valid_type = match kind {
        RuntimeNodeKind::Directory => meta.file_type().is_dir(),
        RuntimeNodeKind::RegularFile | RuntimeNodeKind::Socket => !meta.file_type().is_dir(),
    };
    if !valid_type {
        return Err(format!(
            "Path {} has an invalid runtime node type",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(unix)]
pub fn validate_safe_ownership_and_type(path: &Path, kind: RuntimeNodeKind) -> Result<(), String> {
    // SAFETY:
    // Category: Foreign Function Interface (FFI).
    // Invariant: `libc::getuid` is a stateless, side-effect-free POSIX syscall wrapper that
    // takes no arguments, dereferences no pointers, and always returns the current process's UID.
    validate_safe_ownership_and_type_for_uid(path, kind, unsafe { libc::getuid() })
}

#[cfg(not(unix))]
pub fn validate_safe_ownership_and_type(path: &Path, kind: RuntimeNodeKind) -> Result<(), String> {
    validate_safe_ownership_and_type_for_uid(path, kind, 0)
}

pub fn ensure_runtime_directory(path: &Path) -> Result<(), String> {
    match fs::create_dir_all(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(format!(
                "Failed to create daemon runtime directory {}: {error}",
                path.display()
            ));
        }
    }
    validate_safe_ownership_and_type(path, RuntimeNodeKind::Directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| {
            format!(
                "Failed to secure daemon runtime directory {}: {error}",
                path.display()
            )
        })?;
        let mode = fs::symlink_metadata(path)
            .map_err(|error| format!("Failed to verify {}: {error}", path.display()))?
            .permissions()
            .mode()
            & 0o777;
        if mode != 0o700 {
            return Err(format!(
                "Daemon runtime directory {} has mode {mode:o}, expected 700",
                path.display()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_upgrade_target_exe_only_resolves_paths_that_exist() {
        let live = std::env::current_exe().expect("test binary path");
        let deleted = PathBuf::from("/nonexistent/Ferryx.app.bak-deleted/Contents/MacOS/ferryx");

        let explicit_wins = {
            let live = live.clone();
            resolve_upgrade_target_exe_with(live.to_str(), || {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "current_exe unavailable",
                ))
            })
        };
        assert_eq!(explicit_wins.as_deref(), Some(live.as_path()));

        let falls_back = {
            let live = live.clone();
            resolve_upgrade_target_exe_with(deleted.to_str(), move || Ok(live.clone()))
        };
        assert_eq!(falls_back.as_deref(), Some(live.as_path()));

        // An orphaned daemon: current_exe names an unlinked image and the caller supplied
        // nothing usable. Resolving here would exec a path that cannot be launched.
        let orphaned = {
            let deleted = deleted.clone();
            resolve_upgrade_target_exe_with(None, move || Ok(deleted.clone()))
        };
        assert!(
            orphaned.is_none(),
            "must not resolve to an executable that no longer exists"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_runtime_paths_are_profile_aware() {
        struct RestoreRuntimeDir(Option<std::ffi::OsString>);
        impl Drop for RestoreRuntimeDir {
            fn drop(&mut self) {
                match &self.0 {
                    Some(value) => std::env::set_var("FERRYX_RUNTIME_DIR", value),
                    None => std::env::remove_var("FERRYX_RUNTIME_DIR"),
                }
            }
        }
        // This Unix-only test reads no other environment overrides. Restore even
        // on assertion failure; environment-mutating tests run serially.
        let _restore = RestoreRuntimeDir(std::env::var_os("FERRYX_RUNTIME_DIR"));
        std::env::remove_var("FERRYX_RUNTIME_DIR");
        // SAFETY: `getuid` takes no arguments and returns the current process UID.
        let uid = unsafe { libc::getuid() };
        let expected = if cfg!(debug_assertions) {
            PathBuf::from(format!("/tmp/ferryx-{uid}-dev"))
        } else {
            PathBuf::from(format!("/tmp/ferryx-{uid}"))
        };
        assert_eq!(get_runtime_dir(), expected);

        let expected = if cfg!(debug_assertions) {
            PathBuf::from(format!("/tmp/ferryx-{uid}-dev/daemon.sock"))
        } else {
            PathBuf::from(format!("/tmp/ferryx-{uid}/daemon.sock"))
        };
        assert_eq!(get_socket_path(), expected);
        assert_eq!(get_lock_path(), get_runtime_dir().join("daemon.lock"));

        let legacy = if cfg!(debug_assertions) {
            PathBuf::from(format!("/tmp/rorca-{uid}-dev/daemon.sock"))
        } else {
            PathBuf::from(format!("/tmp/rorca-{uid}/daemon.sock"))
        };
        assert_eq!(get_legacy_socket_path(), Some(legacy));
    }

    #[test]
    fn test_persistent_lock_filename_is_profile_aware() {
        let expected = if cfg!(debug_assertions) {
            "daemon-dev.lock"
        } else {
            "daemon.lock"
        };
        assert_eq!(
            get_persistent_lock_path()
                .expect("persistent daemon lock path")
                .file_name()
                .and_then(|name| name.to_str()),
            Some(expected)
        );
    }

    #[test]
    fn test_binary_identity_helper_pure_and_injection() {
        // Injection test: successful exe and mtime
        let mock_exe = || Ok(PathBuf::from("/opt/ferryx/bin/ferryx"));
        let mock_mtime = |_path: &Path| Some(1725280000000u64);
        let (path, mtime) = resolve_binary_identity_with(mock_exe, mock_mtime);
        assert_eq!(path, Some("/opt/ferryx/bin/ferryx".to_string()));
        assert_eq!(mtime, Some(1725280000000u64));

        // Injection test: exe failure
        let mock_exe_err = || {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "not found",
            ))
        };
        let (path_err, mtime_err) = resolve_binary_identity_with(mock_exe_err, mock_mtime);
        assert_eq!(path_err, None);
        assert_eq!(mtime_err, None);

        // Injection test: mtime failure
        let mock_mtime_none = |_path: &Path| None;
        let (path_no_mtime, mtime_none) = resolve_binary_identity_with(mock_exe, mock_mtime_none);
        assert_eq!(path_no_mtime, Some("/opt/ferryx/bin/ferryx".to_string()));
        assert_eq!(mtime_none, None);

        // Live identity test
        let (live_path, live_mtime) = resolve_binary_identity();
        assert!(live_path.is_some(), "live binary path should be resolved");
        assert!(
            live_mtime.is_some_and(|t| t > 0),
            "live binary mtime should be non-zero"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_clear_cloexec_and_fd_inheritance_across_exec() {
        use std::io::Write;
        use std::os::unix::io::FromRawFd;

        // 1. Create a pipe
        let mut pipe_fds = [0i32; 2];
        let ret = unsafe { libc::pipe(pipe_fds.as_mut_ptr()) };
        assert_eq!(ret, 0);
        let [read_fd, write_fd] = pipe_fds;

        // 2. Set FD_CLOEXEC explicitly on read_fd (simulating portable-pty behavior)
        let set_cloexec_ret = unsafe { libc::fcntl(read_fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_eq!(set_cloexec_ret, 0);

        let flags = unsafe { libc::fcntl(read_fd, libc::F_GETFD) };
        assert_ne!(flags & libc::FD_CLOEXEC, 0, "FD_CLOEXEC must be set");

        // 3. Clear FD_CLOEXEC using clear_cloexec
        clear_cloexec(read_fd).expect("clear_cloexec must succeed");

        let flags_cleared = unsafe { libc::fcntl(read_fd, libc::F_GETFD) };
        assert_eq!(
            flags_cleared & libc::FD_CLOEXEC,
            0,
            "FD_CLOEXEC must be cleared"
        );

        // 4. Write data to write_fd
        let test_message = b"ferryx-inherited-fd-payload\n";
        let mut write_file = unsafe { std::fs::File::from_raw_fd(write_fd) };
        write_file.write_all(test_message).expect("write to pipe");
        drop(write_file); // Close writer so reader hits EOF

        // 5. Read the inherited read_fd in an exec'd child through /dev/fd/N, which Linux and
        // macOS both resolve to the child's own descriptor N. No shell fd syntax is involved:
        // dash (Ubuntu's sh) only parses single-digit fds in `<&N`, and under a parallel test
        // run the pipe is routinely allocated at fd 10 or above. One line, not EOF: a child
        // another test forks meanwhile may hold an inherited copy of the write end open.
        let read_inherited = |fd: i32| {
            std::process::Command::new("head")
                .args(["-n", "1"])
                .arg(format!("/dev/fd/{fd}"))
                .output()
                .expect("spawn helper process")
        };
        let output = read_inherited(read_fd);

        unsafe {
            libc::close(read_fd);
        }

        assert!(output.status.success(), "{output:?}");
        let stdout_str = String::from_utf8_lossy(&output.stdout);
        assert_eq!(stdout_str.trim(), "ferryx-inherited-fd-payload");

        // 6. Control: the same probe must not see a descriptor that keeps FD_CLOEXEC, so the
        // success above is owed to clear_cloexec and not to the probe.
        let mut control_fds = [0i32; 2];
        let ret = unsafe { libc::pipe(control_fds.as_mut_ptr()) };
        assert_eq!(ret, 0);
        let [control_read, control_write] = control_fds;
        let set_cloexec_ret = unsafe { libc::fcntl(control_read, libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_eq!(set_cloexec_ret, 0);
        let mut control_file = unsafe { std::fs::File::from_raw_fd(control_write) };
        control_file
            .write_all(b"ferryx-cloexec-control-payload\n")
            .expect("write to control pipe");
        drop(control_file);
        let control = read_inherited(control_read);
        unsafe {
            libc::close(control_read);
        }
        assert!(
            !String::from_utf8_lossy(&control.stdout).contains("ferryx-cloexec-control-payload"),
            "a close-on-exec descriptor must not survive exec: {control:?}"
        );
    }
}
