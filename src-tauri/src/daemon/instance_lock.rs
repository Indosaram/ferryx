//! Single-instance daemon locks, including the legacy runtime dir lock.

use super::runtime_fs::{
    ensure_runtime_directory, open_secure_lock_file, validate_safe_ownership_and_type,
    RuntimeNodeKind,
};
#[cfg(unix)]
use parking_lot::Mutex;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// The legacy runtime dir's `daemon.lock`, held while this daemon serves the legacy socket so a
/// launcher from before the rename sees an owner instead of starting a second daemon.
#[cfg(unix)]
pub(super) static LEGACY_COMPAT_LOCK: Mutex<Option<DaemonLockFile>> =
    parking_lot::const_mutex(None);

/// Takes the legacy `daemon.lock`. Without `wait` a held lock is Ok(None); with `wait` the call
/// blocks until a daemon from before the rename that still owns it exits.
#[cfg(unix)]
pub(super) fn take_legacy_lock(path: &Path, wait: bool) -> Result<Option<DaemonLockFile>, String> {
    use std::os::unix::io::AsRawFd;
    let file = open_secure_lock_file(path)?;
    if !wait {
        return Ok(DaemonLockFile::try_lock(file).ok());
    }
    // SAFETY: `file` stays open for the whole call; LOCK_EX blocks until the lock is granted.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!(
            "Failed to lock {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(Some(DaemonLockFile::from_locked_file(file)))
}

#[cfg(unix)]
#[derive(Debug)]
pub(crate) struct DaemonLockFile {
    pub(super) _file: File,
}

#[cfg(unix)]
impl DaemonLockFile {
    pub(crate) fn try_lock(file: File) -> Result<Self, String> {
        use std::os::unix::io::AsRawFd;

        // SAFETY:
        // Category: Foreign Function Interface (FFI) / Invalid File Descriptor.
        // Invariant: `file.as_raw_fd()` returns a valid open file descriptor borrowed from `file`,
        // which remains open and valid for the duration of the `libc::flock` call.
        let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if ret != 0 {
            return Err("Another daemon instance is already holding the lock.".into());
        }
        Ok(Self { _file: file })
    }

    /// Detaches the underlying file without invoking `LOCK_UN`, preserving the lock
    /// across ownership transfer to the successor process.
    pub(crate) fn detach_without_unlock(self) -> File {
        // SAFETY: `self._file` is a valid File. We read it out and forget `self`
        // so that the `Drop` implementation (which calls `LOCK_UN`) does not execute.
        let file = unsafe { std::ptr::read(&self._file) };
        std::mem::forget(self);
        file
    }

    /// Constructs a `DaemonLockFile` from an already-locked file descriptor received
    /// during handover transfer.
    pub(crate) fn from_locked_file(file: File) -> Self {
        Self { _file: file }
    }
}

#[cfg(unix)]
impl Drop for DaemonLockFile {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;

        // SAFETY:
        // Category: Foreign Function Interface (FFI) / Invalid File Descriptor.
        // Invariant: `self._file.as_raw_fd()` returns a valid open file descriptor owned by `self._file`,
        // which has not been closed yet. Calling `libc::flock` with `LOCK_UN` synchronously clears
        // the exclusive lock before the descriptor is closed by `_file`'s drop.
        unsafe {
            libc::flock(self._file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(windows)]
#[derive(Debug)]
pub(crate) struct DaemonLockFile {
    pub(super) file: File,
}

#[cfg(windows)]
impl DaemonLockFile {
    pub(crate) fn try_lock(file: File) -> Result<Self, String> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::{
            LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
        };
        use windows_sys::Win32::System::IO::OVERLAPPED;

        let handle = file.as_raw_handle() as HANDLE;
        // SAFETY:
        // Category: Uninitialized Memory.
        // Invariant: `OVERLAPPED` is a C-compatible repr(C) struct whose all-zero bit pattern
        // is valid memory representing zero offset (Offset=0, OffsetHigh=0) and null hEvent.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };

        // SAFETY:
        // Category: Foreign Function Interface (FFI) / Invalid Handle Dereference.
        // Invariant: `handle` is guaranteed to be a valid, open Win32 file handle owned by `file`,
        // which remains open and valid for the duration of this Win32 `LockFileEx` call.
        // `&mut overlapped` points to a valid, properly aligned, stack-allocated `OVERLAPPED` struct.
        let ret = unsafe {
            LockFileEx(
                handle,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                1,
                0,
                &mut overlapped,
            )
        };

        if ret == 0 {
            return Err("Another daemon instance is already holding the lock.".into());
        }

        Ok(Self { file })
    }

    /// Detaches the underlying file without invoking `UnlockFileEx`, preserving the lock
    /// across ownership transfer to the successor process.
    pub(crate) fn detach_without_unlock(self) -> File {
        let file = unsafe { std::ptr::read(&self.file) };
        std::mem::forget(self);
        file
    }
}

#[cfg(windows)]
impl Drop for DaemonLockFile {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
        use windows_sys::Win32::System::IO::OVERLAPPED;

        let handle = self.file.as_raw_handle() as HANDLE;
        // SAFETY:
        // Category: Uninitialized Memory.
        // Invariant: `OVERLAPPED` is a C-compatible repr(C) struct whose all-zero bit pattern
        // is valid memory representing zero offset (Offset=0, OffsetHigh=0) and null hEvent.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };

        // SAFETY:
        // Category: Foreign Function Interface (FFI) / Invalid Handle Dereference.
        // Invariant: `handle` is guaranteed to be a valid, open Win32 file handle owned by `self.file`,
        // which has not been closed yet. The offset (0) and length (1 byte) exactly match the
        // exclusive range locked in `DaemonLockFile::try_lock`.
        unsafe {
            UnlockFileEx(handle, 0, 1, 0, &mut overlapped);
        }
    }
}

#[cfg(not(any(unix, windows)))]
#[derive(Debug)]
pub(crate) struct DaemonLockFile {
    pub(super) _file: File,
}

#[cfg(not(any(unix, windows)))]
impl DaemonLockFile {
    pub(crate) fn try_lock(file: File) -> Result<Self, String> {
        Ok(Self { _file: file })
    }

    pub(crate) fn detach_without_unlock(self) -> File {
        let file = unsafe { std::ptr::read(&self._file) };
        std::mem::forget(self);
        file
    }
}

#[derive(Debug)]
pub(crate) struct DaemonLockFiles {
    pub(super) _persistent: Option<DaemonLockFile>,
    pub(super) _legacy: DaemonLockFile,
}

impl DaemonLockFiles {
    /// Detaches both lock files without invoking `LOCK_UN`, preserving held locks
    /// across handover ownership transfer.
    pub(crate) fn detach_without_unlock(self) -> (Option<File>, File) {
        let mut me = std::mem::ManuallyDrop::new(self);
        let persistent = me._persistent.take().map(|p| p.detach_without_unlock());
        let legacy = unsafe { std::ptr::read(&me._legacy) }.detach_without_unlock();
        (persistent, legacy)
    }

    /// Adopts pre-locked files received via handover descriptor transfer.
    #[cfg(unix)]
    pub(crate) fn from_locked_files(persistent: Option<File>, legacy: File) -> Self {
        Self {
            _persistent: persistent.map(DaemonLockFile::from_locked_file),
            _legacy: DaemonLockFile::from_locked_file(legacy),
        }
    }

    /// Raw descriptors of the held locks (persistent, legacy), for duplication into an
    /// authority transfer. The returned fds stay owned by self.
    #[cfg(unix)]
    pub(crate) fn raw_fds(&self) -> (Option<std::os::fd::RawFd>, std::os::fd::RawFd) {
        use std::os::fd::AsRawFd;
        (
            self._persistent.as_ref().map(|lock| lock._file.as_raw_fd()),
            self._legacy._file.as_raw_fd(),
        )
    }
}

pub(super) fn try_lock_file(file: File) -> Result<DaemonLockFile, String> {
    DaemonLockFile::try_lock(file)
}

/// Takes one lock file, optionally outlasting a predecessor that is still shutting down. The
/// wait is only ever armed for a declared successor, so ordinary startup keeps failing fast.
/// The deadline is checked before every attempt, so a closed window can never be reopened by a
/// lock that happens to free up after it.
pub(super) fn lock_file_with_optional_wait(
    path: &Path,
    deadline: Option<std::time::Instant>,
) -> Result<DaemonLockFile, String> {
    lock_file_with_optional_wait_internal(path, deadline, || {})
}

pub(super) fn lock_file_with_optional_wait_internal<F: FnMut()>(
    path: &Path,
    deadline: Option<std::time::Instant>,
    mut on_pre_attempt: F,
) -> Result<DaemonLockFile, String> {
    let mut last_error: Option<String> = None;
    loop {
        let Some(deadline) = deadline else {
            let file = open_secure_lock_file(path)?;
            return try_lock_file(file);
        };
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(last_error.unwrap_or_else(|| {
                format!(
                    "Timed out waiting for the daemon instance lock at {}",
                    path.display()
                )
            }));
        }
        on_pre_attempt();
        let file = open_secure_lock_file(path)?;
        match try_lock_file(file) {
            Ok(locked) => {
                if std::time::Instant::now() >= deadline {
                    drop(locked);
                    return Err(format!(
                        "Acquired instance lock at {} after the wait window expired",
                        path.display()
                    ));
                }
                return Ok(locked);
            }
            Err(error) => {
                last_error = Some(error);
                std::thread::sleep(remaining.min(std::time::Duration::from_millis(200)));
            }
        }
    }
}

#[cfg(all(test, unix))]
pub(crate) fn acquire_daemon_locks(
    persistent_path: Option<&Path>,
    legacy_path: &Path,
) -> Result<DaemonLockFiles, String> {
    let deadline = crate::daemon::handover::successor_wait_from_env()
        .map(|wait| std::time::Instant::now() + wait);
    acquire_daemon_locks_until(persistent_path, legacy_path, deadline)
}

/// The daemon's startup lock acquisition, awaited from the serving runtime. A successor's
/// wait sleeps between attempts, so it runs on the blocking pool instead of the runtime.
pub(super) async fn acquire_daemon_locks_off_runtime(
    persistent_path: Option<PathBuf>,
    legacy_path: PathBuf,
    deadline: Option<std::time::Instant>,
) -> Result<DaemonLockFiles, String> {
    ferryx_foundation::task::spawn_blocking(move || {
        acquire_daemon_locks_until(persistent_path.as_deref(), &legacy_path, deadline)
    })
    .await
    .map_err(|error| format!("Daemon lock acquisition task failed: {error}"))?
}

pub(super) fn acquire_daemon_locks_until(
    persistent_path: Option<&Path>,
    legacy_path: &Path,
    deadline: Option<std::time::Instant>,
) -> Result<DaemonLockFiles, String> {
    let persistent = if let Some(path) = persistent_path {
        let parent = path
            .parent()
            .ok_or_else(|| format!("Persistent lock path has no parent: {}", path.display()))?;
        ensure_runtime_directory(parent)?;
        let locked = lock_file_with_optional_wait(path, deadline)?;
        Some(locked)
    } else {
        None
    };

    let locked = lock_file_with_optional_wait(legacy_path, deadline)?;
    Ok(DaemonLockFiles {
        _persistent: persistent,
        _legacy: locked,
    })
}

pub(super) fn remove_stale_socket_after_lock(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            validate_safe_ownership_and_type(path, RuntimeNodeKind::Socket)?;
            fs::remove_file(path).map_err(|error| {
                format!("Failed to remove stale socket {}: {error}", path.display())
            })
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Failed to inspect daemon socket: {error}")),
    }
}
