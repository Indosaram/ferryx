//! Process-level exclusive advisory file lock (`<data>/browser/sync.lock`) ensuring at most one
//! process (either the daemon or an older desktop app) ever syncs a data directory at a time.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use super::SyncError;

/// Exclusive advisory file lock held around the browser sync loop.
pub struct SyncLockFile {
    path: PathBuf,
    #[allow(dead_code)]
    file: File,
}

impl SyncLockFile {
    /// `<data>/browser/sync.lock`.
    #[must_use]
    pub fn default_path(data_dir: &Path) -> PathBuf {
        data_dir.join("browser").join("sync.lock")
    }

    /// Path to the lock file held by this guard.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Tries to acquire `<data>/browser/sync.lock` without blocking.
    /// Returns `Ok(None)` when another process currently holds the lock.
    ///
    /// # Errors
    /// [`SyncError::Local`] if the lock path is a symlink or the filesystem call fails.
    pub fn try_acquire(data_dir: &Path) -> Result<Option<Self>, SyncError> {
        Self::try_acquire_at(&Self::default_path(data_dir))
    }

    /// Tries to acquire an exclusive lock at `path` without blocking.
    /// Returns `Ok(None)` when another process currently holds the lock.
    ///
    /// # Errors
    /// [`SyncError::Local`] if `path` is a symlink or the filesystem call fails.
    pub fn try_acquire_at(path: &Path) -> Result<Option<Self>, SyncError> {
        ensure_parent(path)?;
        reject_symlink(path)?;
        acquire_platform(path)
    }
}

fn ensure_parent(path: &Path) -> Result<(), SyncError> {
    if let Some(parent) = path.parent() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(parent).map_err(SyncError::local)?;
    }
    Ok(())
}

fn reject_symlink(path: &Path) -> Result<(), SyncError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(SyncError::Local(format!(
            "refusing to use symlink at {}",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(SyncError::local(error)),
    }
}

#[cfg(unix)]
fn acquire_platform(path: &Path) -> Result<Option<SyncLockFile>, SyncError> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .open(path)
        .map_err(SyncError::local)?;

    // SAFETY: `file` owns a valid open file descriptor for the duration of this `flock` call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let os_err = std::io::Error::last_os_error();
        if os_err.kind() == std::io::ErrorKind::WouldBlock
            || matches!(
                os_err.raw_os_error(),
                Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
            )
        {
            return Ok(None);
        }
        return Err(SyncError::local(os_err));
    }
    Ok(Some(SyncLockFile {
        path: path.to_path_buf(),
        file,
    }))
}

#[cfg(unix)]
impl Drop for SyncLockFile {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        // SAFETY: `self.file` owns a valid open file descriptor until it is dropped after `Drop`.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(windows)]
fn acquire_platform(path: &Path) -> Result<Option<SyncLockFile>, SyncError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)
        .map_err(SyncError::local)?;

    let handle = file.as_raw_handle() as HANDLE;
    // SAFETY: zero-initialized `OVERLAPPED` locks byte offset 0 with null hEvent.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    // SAFETY: `handle` is valid and open for the duration of `LockFileEx`.
    let ok = unsafe {
        LockFileEx(
            handle,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if ok == 0 {
        return Ok(None);
    }
    Ok(Some(SyncLockFile {
        path: path.to_path_buf(),
        file,
    }))
}

#[cfg(windows)]
impl Drop for SyncLockFile {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
        use windows_sys::Win32::System::IO::OVERLAPPED;

        let handle = self.file.as_raw_handle() as HANDLE;
        // SAFETY: zero-initialized `OVERLAPPED` matches the offset locked in `acquire_platform`.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        // SAFETY: `handle` is still valid until `self.file` drops after this destructor.
        unsafe {
            UnlockFileEx(handle, 0, 1, 0, &mut overlapped);
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn acquire_platform(path: &Path) -> Result<Option<SyncLockFile>, SyncError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)
        .map_err(SyncError::local)?;
    Ok(Some(SyncLockFile {
        path: path.to_path_buf(),
        file,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_lock_excludes_second_acquirer_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let first = SyncLockFile::try_acquire(dir.path())
            .unwrap()
            .expect("first acquire should succeed");
        assert_eq!(first.path(), SyncLockFile::default_path(dir.path()));

        #[cfg(any(unix, windows))]
        {
            let second = SyncLockFile::try_acquire(dir.path()).unwrap();
            assert!(
                second.is_none(),
                "second acquire must fail while first holds sync.lock"
            );
        }

        drop(first);

        let third = SyncLockFile::try_acquire(dir.path())
            .unwrap()
            .expect("acquire should succeed after lock is released");
        drop(third);
    }
}
