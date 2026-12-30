//! Per-profile exclusive ownership lock (`<profile dir>/ferryx-owner.lock`), legacy
//! `remote-headless` profile discovery, and `appSeen` policy for sharing real Chromium profile
//! directories between the desktop app and the headless daemon.
//!
//! # Ownership invariants
//! - At most one owner (`desktop` or `daemon`) may open a Chromium profile directory on a machine
//!   at a time.
//! - `<profile dir>/ferryx-owner.lock` holds an OS exclusive advisory lock (`flock` on Unix with
//!   `(dev, ino)` verification; `LockFileEx` on Windows) plus a JSON [`ProfileOwnerLockRecord`]
//!   naming `owner`, the Ferryx process `pid`, and (once started) `enginePid`.
//! - Stale locks left behind after a crash (`kill -9`) are reclaimed **only** after the OS lock is
//!   free **and** both the recorded owner `pid` and `enginePid` (if present) are proven dead
//!   ([`PidLiveness::Dead`]). Ambiguous/permission-denied probes fail closed.
//! - Profile directories are **never** deleted or renamed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::browser::data_paths::{cef_profile_dir, named_profile_dir};
use crate::browser::model::BrowserEngine;
use ferryx_daemon_client::daemon::protocol::{AppSeenState, LoginState};
use ferryx_foundation::util::process_start_time;

/// Lock file name stored inside each Chromium profile directory.
pub const PROFILE_OWNER_LOCK_FILE: &str = "ferryx-owner.lock";

/// Legacy headless profile id and directory name (`<data>/browser-profiles/remote-headless`).
pub const LEGACY_HEADLESS_PROFILE_ID: &str = "remote-headless";

/// Display name for the legacy `remote-headless` directory when listed as a profile.
pub const LEGACY_HEADLESS_PROFILE_NAME: &str = "Headless";

/// Built-in default profile id.
pub const DEFAULT_BROWSER_PROFILE_ID: &str = "default";

/// Returns `<profile_dir>/ferryx-owner.lock`.
pub fn profile_owner_lock_path(profile_dir: &Path) -> PathBuf {
    profile_dir.join(PROFILE_OWNER_LOCK_FILE)
}

/// Which Ferryx runtime owns a Chromium profile directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProfileOwnerKind {
    Desktop,
    Daemon,
}

impl ProfileOwnerKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Daemon => "daemon",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "desktop" => Some(Self::Desktop),
            "daemon" => Some(Self::Daemon),
            _ => None,
        }
    }
}

impl std::fmt::Display for ProfileOwnerKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// JSON payload stored inside `<profile dir>/ferryx-owner.lock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileOwnerLockRecord {
    pub owner: ProfileOwnerKind,
    /// PID of the Ferryx desktop app or daemon holding this profile lock.
    pub pid: u32,
    /// PID of the running Chromium engine (`ferryx_engine`) using this profile directory, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_pid: Option<u32>,
    /// Platform-specific process start-time token for `pid` (guards against PID reuse).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_start_time: Option<u64>,
    /// Platform-specific process start-time token for `engine_pid` (guards against PID reuse).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_start_time: Option<u64>,
    /// Unix timestamp in milliseconds when the lock was acquired.
    pub acquired_at_ms: u64,
}

/// Result of probing whether a PID is alive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PidLiveness {
    /// The process is alive (or exists under another UID, e.g. `EPERM`).
    Alive,
    /// The process is proven dead (`ESRCH`, zombie, exited, or PID recycled with different start time).
    Dead,
    /// Liveness could not be determined safely; callers must fail closed and refuse reclamation.
    Unknown,
}

/// Process liveness oracle used when deciding whether a lock record on disk is stale.
pub trait ProcessLivenessProbe: Send + Sync {
    fn probe(&self, pid: u32, expected_start_time: Option<u64>) -> PidLiveness;
}

/// Real OS process liveness probe.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsProcessLivenessProbe;

impl ProcessLivenessProbe for OsProcessLivenessProbe {
    fn probe(&self, pid: u32, expected_start_time: Option<u64>) -> PidLiveness {
        os_probe_pid(pid, expected_start_time)
    }
}

#[cfg(target_os = "linux")]
fn is_linux_zombie(pid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(close_paren) = stat.rfind(')') else {
        return false;
    };
    stat[close_paren + 1..]
        .split_whitespace()
        .next()
        .is_some_and(|state| state == "Z" || state == "X")
}

#[cfg(unix)]
fn os_probe_pid(pid: u32, expected_start_time: Option<u64>) -> PidLiveness {
    if pid == 0 {
        return PidLiveness::Dead;
    }
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return PidLiveness::Unknown;
    };
    // SAFETY: `kill(pid, 0)` sends no signal and only probes process existence/permission.
    let rc = unsafe { libc::kill(raw_pid, 0) };
    if rc == 0 {
        #[cfg(target_os = "linux")]
        if is_linux_zombie(pid) {
            return PidLiveness::Dead;
        }
        if let (Some(expected), Some(actual)) = (expected_start_time, process_start_time(pid)) {
            if actual != expected {
                return PidLiveness::Dead;
            }
        }
        return PidLiveness::Alive;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => PidLiveness::Dead,
        Some(libc::EPERM) => PidLiveness::Alive,
        _ => PidLiveness::Unknown,
    }
}

#[cfg(windows)]
fn os_probe_pid(pid: u32, expected_start_time: Option<u64>) -> PidLiveness {
    use std::ffi::c_void;

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_INVALID_PARAMETER: u32 = 87;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn GetExitCodeProcess(handle: *mut c_void, code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    if pid == 0 {
        return PidLiveness::Dead;
    }
    // SAFETY: `OpenProcess` takes plain integer arguments and returns a handle or null.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // SAFETY: `GetLastError` reads the calling thread's last Win32 error code.
        return match unsafe { GetLastError() } {
            ERROR_INVALID_PARAMETER => PidLiveness::Dead,
            ERROR_ACCESS_DENIED => PidLiveness::Alive,
            _ => PidLiveness::Unknown,
        };
    }
    let mut exit_code: u32 = 0;
    // SAFETY: `handle` is valid and closed exactly once below.
    let ok = unsafe {
        let ok = GetExitCodeProcess(handle, &mut exit_code) != 0;
        CloseHandle(handle);
        ok
    };
    if !ok {
        return PidLiveness::Unknown;
    }
    if exit_code != STILL_ACTIVE {
        return PidLiveness::Dead;
    }
    if let (Some(expected), Some(actual)) = (expected_start_time, process_start_time(pid)) {
        if actual != expected {
            return PidLiveness::Dead;
        }
    }
    PidLiveness::Alive
}

#[cfg(not(any(unix, windows)))]
fn os_probe_pid(pid: u32, _expected_start_time: Option<u64>) -> PidLiveness {
    if pid == 0 {
        PidLiveness::Dead
    } else {
        PidLiveness::Unknown
    }
}

/// Returns `true` only when every process named in `record` (`pid` and, if set, `engine_pid`)
/// is proven dead by `probe`. Any `Alive` or `Unknown` result returns `false` (fail closed).
pub fn is_lock_stale(record: &ProfileOwnerLockRecord, probe: &dyn ProcessLivenessProbe) -> bool {
    if probe.probe(record.pid, record.owner_start_time) != PidLiveness::Dead {
        return false;
    }
    if let Some(engine_pid) = record.engine_pid {
        if engine_pid != record.pid
            && probe.probe(engine_pid, record.engine_start_time) != PidLiveness::Dead
        {
            return false;
        }
    }
    true
}

/// Errors returned while acquiring, updating, or inspecting `<profile dir>/ferryx-owner.lock`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProfileLockError {
    #[error("profile is currently owned by another live process")]
    Held {
        holder: Option<ProfileOwnerLockRecord>,
    },
    #[error("invalid profile id or directory segment: {0}")]
    InvalidProfileId(String),
    #[error("refusing to use symlink lock file at {0}")]
    Symlink(PathBuf),
    #[error("unreadable or corrupt profile lock record: {0}")]
    Corrupt(String),
    #[error("profile lock I/O error: {0}")]
    Io(String),
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn ensure_profile_dir(profile_dir: &Path) -> Result<(), ProfileLockError> {
    if profile_dir.is_dir() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(profile_dir).map_err(|error| {
        ProfileLockError::Io(format!(
            "failed to create profile dir {}: {error}",
            profile_dir.display()
        ))
    })
}

fn reject_symlink(path: &Path) -> Result<(), ProfileLockError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(ProfileLockError::Symlink(path.to_path_buf()))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(ProfileLockError::Io(format!(
            "failed to inspect {}: {error}",
            path.display()
        ))),
    }
}

fn read_record_from_file(
    file: &mut File,
) -> Result<Option<ProfileOwnerLockRecord>, ProfileLockError> {
    file.seek(SeekFrom::Start(0))
        .map_err(|error| ProfileLockError::Io(format!("seek lock file: {error}")))?;
    let mut raw = String::new();
    file.read_to_string(&mut raw)
        .map_err(|error| ProfileLockError::Io(format!("read lock file: {error}")))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    serde_json::from_str::<ProfileOwnerLockRecord>(trimmed)
        .map(Some)
        .map_err(|error| ProfileLockError::Corrupt(error.to_string()))
}

fn write_record_to_file(
    file: &mut File,
    record: &ProfileOwnerLockRecord,
) -> Result<(), ProfileLockError> {
    let encoded = serde_json::to_string_pretty(record)
        .map_err(|error| ProfileLockError::Io(format!("encode lock record: {error}")))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|error| ProfileLockError::Io(format!("seek lock file: {error}")))?;
    file.set_len(0)
        .map_err(|error| ProfileLockError::Io(format!("truncate lock file: {error}")))?;
    file.write_all(encoded.as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_data())
        .map_err(|error| ProfileLockError::Io(format!("write lock file: {error}")))
}

/// Inspects `<profile_dir>/ferryx-owner.lock` without taking ownership or modifying the file.
/// Returns `Ok(None)` if the lock file is absent or empty.
pub fn inspect_profile_lock(
    profile_dir: &Path,
) -> Result<Option<ProfileOwnerLockRecord>, ProfileLockError> {
    let lock_path = profile_owner_lock_path(profile_dir);
    reject_symlink(&lock_path)?;
    match fs::read_to_string(&lock_path) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                serde_json::from_str::<ProfileOwnerLockRecord>(trimmed)
                    .map(Some)
                    .map_err(|error| ProfileLockError::Corrupt(error.to_string()))
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ProfileLockError::Io(format!(
            "failed to read {}: {error}",
            lock_path.display()
        ))),
    }
}

/// Active exclusive ownership lock on `<profile dir>/ferryx-owner.lock`.
///
/// Dropping this handle truncates and removes the lock file cleanly while releasing the OS
/// advisory lock. Never deletes or renames the profile directory itself.
pub struct ProfileOwnerLock {
    profile_dir: PathBuf,
    lock_path: PathBuf,
    file: Option<File>,
    record: ProfileOwnerLockRecord,
}

impl std::fmt::Debug for ProfileOwnerLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProfileOwnerLock")
            .field("profile_dir", &self.profile_dir)
            .field("record", &self.record)
            .finish()
    }
}

impl ProfileOwnerLock {
    /// Acquires exclusive ownership of `profile_dir` for the current process using the OS
    /// process liveness probe.
    pub fn try_acquire(
        profile_dir: &Path,
        owner: ProfileOwnerKind,
        engine_pid: Option<u32>,
    ) -> Result<Self, ProfileLockError> {
        Self::try_acquire_with_probe(
            profile_dir,
            owner,
            std::process::id(),
            engine_pid,
            &OsProcessLivenessProbe,
        )
    }

    /// Acquires exclusive ownership of `profile_dir` using an explicit `pid` and liveness oracle
    /// (used directly by unit tests for deterministic stale-lock / live-owner testing).
    pub fn try_acquire_with_probe(
        profile_dir: &Path,
        owner: ProfileOwnerKind,
        pid: u32,
        engine_pid: Option<u32>,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<Self, ProfileLockError> {
        ensure_profile_dir(profile_dir)?;
        let lock_path = profile_owner_lock_path(profile_dir);
        let mut file = open_and_lock_exclusive(&lock_path)?;

        // Even after acquiring the OS advisory lock, never blindly overwrite an existing record:
        // a holder whose Ferryx process was SIGKILL'd may still have a live `ferryx_engine` child,
        // or a record may name a live process. Reclaim only when every recorded PID is proven dead.
        if let Some(existing) = read_record_from_file(&mut file)? {
            if !is_lock_stale(&existing, probe) {
                unlock_file(&file);
                return Err(ProfileLockError::Held {
                    holder: Some(existing),
                });
            }
            tracing::info!(
                owner = existing.owner.as_str(),
                stale_pid = existing.pid,
                stale_engine_pid = ?existing.engine_pid,
                "reclaiming stale browser profile owner lock after verifying PIDs are dead"
            );
        }

        let record = ProfileOwnerLockRecord {
            owner,
            pid,
            engine_pid,
            owner_start_time: process_start_time(pid),
            engine_start_time: engine_pid.and_then(process_start_time),
            acquired_at_ms: unix_now_ms(),
        };
        if let Err(error) = write_record_to_file(&mut file, &record) {
            unlock_file(&file);
            return Err(error);
        }

        Ok(Self {
            profile_dir: profile_dir.to_path_buf(),
            lock_path,
            file: Some(file),
            record,
        })
    }

    /// Updates `engine_pid` inside the held lock file once the Chromium engine process starts
    /// or restarts.
    pub fn update_engine_pid(&mut self, engine_pid: Option<u32>) -> Result<(), ProfileLockError> {
        let Some(file) = self.file.as_mut() else {
            return Err(ProfileLockError::Io("lock already released".into()));
        };
        self.record.engine_pid = engine_pid;
        self.record.engine_start_time = engine_pid.and_then(process_start_time);
        write_record_to_file(file, &self.record)
    }

    pub fn record(&self) -> &ProfileOwnerLockRecord {
        &self.record
    }

    pub fn profile_dir(&self) -> &Path {
        &self.profile_dir
    }

    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    /// Explicitly releases the lock and removes `<profile dir>/ferryx-owner.lock`.
    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        let Some(mut file) = self.file.take() else {
            return;
        };
        let _ = file.seek(SeekFrom::Start(0));
        let _ = file.set_len(0);
        let _ = file.flush();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // Remove while holding `flock`, ONLY if the path still points to this exact
            // non-symlink inode. If the directory was renamed (e.g. during profile deletion) and
            // a new owner created a fresh lock file at the same path, we must never unlink it.
            let same_inode = match (file.metadata(), fs::symlink_metadata(&self.lock_path)) {
                (Ok(held), Ok(on_disk)) => {
                    !on_disk.file_type().is_symlink()
                        && held.dev() == on_disk.dev()
                        && held.ino() == on_disk.ino()
                }
                _ => false,
            };
            if same_inode {
                let _ = fs::remove_file(&self.lock_path);
            }
            unlock_file(&file);
            drop(file);
        }
        #[cfg(windows)]
        {
            // Keep the truncated empty lock file in place on Windows instead of calling
            // `remove_file` after drop: Rust opens files with `FILE_SHARE_DELETE`, so unlinking
            // after releasing the lock can mark a racing acquirer's active file delete-pending
            // (`ERROR_ACCESS_DENIED`). `inspect_profile_lock` and `read_record_from_file` treat
            // an empty file as unlocked (`Ok(None)`).
            unlock_file(&file);
            drop(file);
        }
        #[cfg(not(any(unix, windows)))]
        {
            drop(file);
            let _ = fs::remove_file(&self.lock_path);
        }
    }
}

impl Drop for ProfileOwnerLock {
    fn drop(&mut self) {
        self.release_inner();
    }
}

#[cfg(unix)]
fn open_and_lock_exclusive(lock_path: &Path) -> Result<File, ProfileLockError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::os::unix::io::AsRawFd;

    const MAX_INODE_RETRIES: usize = 8;

    for _ in 0..MAX_INODE_RETRIES {
        reject_symlink(lock_path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .open(lock_path)
            .map_err(|error| {
                ProfileLockError::Io(format!("failed to open {}: {error}", lock_path.display()))
            })?;

        // SAFETY: `file` owns a valid open fd for the duration of `flock`.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let os_err = std::io::Error::last_os_error();
            if os_err.kind() == std::io::ErrorKind::WouldBlock
                || matches!(
                    os_err.raw_os_error(),
                    Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
                )
            {
                let holder = fs::read_to_string(lock_path).ok().and_then(|raw| {
                    serde_json::from_str::<ProfileOwnerLockRecord>(raw.trim()).ok()
                });
                return Err(ProfileLockError::Held { holder });
            }
            return Err(ProfileLockError::Io(format!(
                "failed to lock {}: {os_err}",
                lock_path.display()
            )));
        }

        // Verify our locked descriptor still refers to the live directory entry at `lock_path`
        // (guards against the classic Unix unlink-while-locked race).
        let fd_meta = file.metadata().map_err(|error| {
            unlock_file(&file);
            ProfileLockError::Io(format!("fstat {}: {error}", lock_path.display()))
        })?;
        match fs::symlink_metadata(lock_path) {
            Ok(path_meta)
                if !path_meta.file_type().is_symlink()
                    && path_meta.dev() == fd_meta.dev()
                    && path_meta.ino() == fd_meta.ino() =>
            {
                return Ok(file);
            }
            Ok(path_meta) if path_meta.file_type().is_symlink() => {
                unlock_file(&file);
                return Err(ProfileLockError::Symlink(lock_path.to_path_buf()));
            }
            Ok(_) => {
                // Path was unlinked and replaced before we acquired `flock`; retry on the live inode.
                unlock_file(&file);
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Previous owner unlinked while releasing; recreate and retry.
                unlock_file(&file);
                continue;
            }
            Err(error) => {
                unlock_file(&file);
                return Err(ProfileLockError::Io(format!(
                    "stat {}: {error}",
                    lock_path.display()
                )));
            }
        }
    }

    Err(ProfileLockError::Held { holder: None })
}

#[cfg(unix)]
fn unlock_file(file: &File) {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `file` owns a valid open fd.
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}

/// Byte offset locked on Windows outside the JSON lock record payload at offset 0.
/// Because Windows byte-range locks are mandatory for reads, locking byte 0 blocks every
/// concurrent `fs::read_to_string(lock_path)` (`ERROR_LOCK_VIOLATION`) and prevents callers
/// from learning whether the daemon holds the profile for handover.
#[cfg(windows)]
const WINDOWS_LOCK_BYTE_OFFSET: u32 = 0x7FFF_FFFF;

#[cfg(windows)]
fn open_and_lock_exclusive(lock_path: &Path) -> Result<File, ProfileLockError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    reject_symlink(lock_path)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(lock_path)
        .map_err(|error| {
            ProfileLockError::Io(format!("failed to open {}: {error}", lock_path.display()))
        })?;
    let handle = file.as_raw_handle() as HANDLE;
    // SAFETY: zero-initialized `OVERLAPPED` locks sentinel byte `WINDOWS_LOCK_BYTE_OFFSET`
    // (leaving the JSON record at offset 0 readable by `inspect_profile_lock` and contending
    // acquirers for daemon-to-desktop handover).
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.Anonymous.Anonymous.Offset = WINDOWS_LOCK_BYTE_OFFSET;
    // SAFETY: `handle` is open and valid for the duration of `LockFileEx`.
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
        let holder = fs::read_to_string(lock_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<ProfileOwnerLockRecord>(raw.trim()).ok());
        return Err(ProfileLockError::Held { holder });
    }
    Ok(file)
}

#[cfg(windows)]
fn unlock_file(file: &File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let handle = file.as_raw_handle() as HANDLE;
    // SAFETY: zero-initialized `OVERLAPPED` matches sentinel byte `WINDOWS_LOCK_BYTE_OFFSET`.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.Anonymous.Anonymous.Offset = WINDOWS_LOCK_BYTE_OFFSET;
    // SAFETY: `handle` is still valid before `file` drops.
    unsafe {
        UnlockFileEx(handle, 0, 1, 0, &mut overlapped);
    }
}

#[cfg(not(any(unix, windows)))]
fn open_and_lock_exclusive(lock_path: &Path) -> Result<File, ProfileLockError> {
    reject_symlink(lock_path)?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(lock_path)
        .map_err(|error| {
            ProfileLockError::Io(format!("failed to open {}: {error}", lock_path.display()))
        })
}

#[cfg(not(any(unix, windows)))]
fn unlock_file(_file: &File) {}

/// Validates that a profile id or local `dirId` is a single safe directory segment (no path
/// separators, traversal components, control characters, or empty strings).
pub fn is_safe_profile_dir_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    if segment == "." || segment == ".." {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'.' | b'_' | b'-'))
}

/// Resolves the on-disk Chromium profile directory for local directory id `dir_id`.
///
/// - `"remote-headless"` stays in its existing `<data>/browser-profiles/remote-headless` path
///   (never moved or renamed).
/// - Every other profile uses `cef_profile_dir(data_root, dir_id)`
///   (`<data>/browser-profiles/<dir_id>/chromium`, or `<data>/browser-cef/<dir_id>` when a
///   pre-existing legacy profile already lives there), the exact directory the desktop Chromium
///   engine uses.
pub fn resolve_profile_storage_dir(
    data_root: &Path,
    dir_id: &str,
) -> Result<PathBuf, ProfileLockError> {
    if !is_safe_profile_dir_segment(dir_id) || dir_id.eq_ignore_ascii_case("private") {
        return Err(ProfileLockError::InvalidProfileId(dir_id.to_string()));
    }
    if dir_id == LEGACY_HEADLESS_PROFILE_ID {
        Ok(named_profile_dir(data_root, LEGACY_HEADLESS_PROFILE_ID))
    } else {
        Ok(cef_profile_dir(data_root, dir_id))
    }
}

/// Descriptor for the legacy `remote-headless` directory when it exists on disk with data.
///
/// Local-only metadata: profiles sync `id` and `name` only, never directory paths, and this
/// legacy entry is listed on a machine **only** if `<data>/browser-profiles/remote-headless`
/// exists with data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyHeadlessProfile {
    pub id: String,
    pub name: String,
    pub dir_id: String,
}

/// Returns `true` iff `<data_root>/browser-profiles/remote-headless` exists and contains at
/// least one entry other than `ferryx-owner.lock`. Never creates, modifies, deletes, or renames
/// the directory.
pub fn legacy_headless_profile_has_data(data_root: &Path) -> bool {
    let dir = named_profile_dir(data_root, LEGACY_HEADLESS_PROFILE_ID);
    let Ok(entries) = fs::read_dir(&dir) else {
        return false;
    };
    entries
        .filter_map(Result::ok)
        .any(|entry| entry.file_name().to_str() != Some(PROFILE_OWNER_LOCK_FILE))
}

/// Lists the legacy `remote-headless` directory as profile `"Headless"` **only** if it exists
/// with data.
pub fn legacy_headless_profile(data_root: &Path) -> Option<LegacyHeadlessProfile> {
    legacy_headless_profile_has_data(data_root).then(|| LegacyHeadlessProfile {
        id: LEGACY_HEADLESS_PROFILE_ID.to_string(),
        name: LEGACY_HEADLESS_PROFILE_NAME.to_string(),
        dir_id: LEGACY_HEADLESS_PROFILE_ID.to_string(),
    })
}

/// Detects whether pre-existing desktop app browser data exists under `data_root` that was not
/// created by a lock-aware daemon (used when `appSeen == None` to guard against an older
/// lock-unaware desktop app sharing the same data directory).
pub fn detect_legacy_desktop_browser_data(
    data_root: &Path,
    known_profile_dirs: &BTreeMap<String, String>,
) -> bool {
    for marker in [
        "webview",
        "browser-private-webview",
        ".window-state.json",
        "browser-library.sqlite",
        "browser-history.sqlite",
    ] {
        if data_root.join(marker).exists() {
            return true;
        }
    }
    let known_dirs: BTreeSet<&str> = known_profile_dirs.values().map(String::as_str).collect();
    if let Ok(entries) = fs::read_dir(data_root.join("browser-profiles")) {
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                return true;
            };
            if name_str == LEGACY_HEADLESS_PROFILE_ID
                || (name_str.starts_with('.') && name_str.contains(".deleting-"))
            {
                continue;
            }
            if !known_dirs.contains(name_str) {
                return true;
            }
            // A known profile created by the daemon only holds `<id>/chromium` (and possibly an
            // empty Windows `ferryx-owner.lock` file); any other child entry (such as WebView2
            // `EBWebView` or WebKitGTK files) indicates pre-existing desktop system-webview data.
            let Ok(children) = fs::read_dir(entry.path()) else {
                return true;
            };
            if children.filter_map(Result::ok).any(|child| {
                let child_name = child.file_name();
                let child_str = child_name.to_str();
                child_str != Some("chromium") && child_str != Some(PROFILE_OWNER_LOCK_FILE)
            }) {
                return true;
            }
        }
    }
    if let Ok(entries) = fs::read_dir(data_root.join("browser-cef")) {
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                return true;
            };
            if name_str.starts_with('.') && name_str.contains(".deleting-") {
                continue;
            }
            if !known_dirs.contains(name_str) {
                return true;
            }
        }
    }
    false
}

/// Inputs to [`decide_real_profile_access`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RealProfilePolicyInput {
    /// Device-only `appSeen` persisted in `registry.sqlite`.
    pub app_seen: AppSeenState,
    /// `true` if a desktop app is currently attached to this daemon without announcing profile
    /// lock support. Counts as `Old` whatever `app_seen` or `bundled_app_lock_aware` says.
    pub unannounced_app_attached: bool,
    /// `true` if legacy desktop browser data exists under `<data>` while `app_seen == None`.
    pub legacy_desktop_data_detected: bool,
    /// `true` if the app bundled with this daemon is known to obey `ferryx-owner.lock`.
    pub bundled_app_lock_aware: bool,
    /// Optional originating engine of the tab being opened headlessly.
    pub tab_origin_engine: Option<BrowserEngine>,
}

/// Resolution produced by [`decide_real_profile_access`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RealProfileDecision {
    /// `true` when the daemon may open the requested real Chromium profile directory
    /// (`cef_profile_dir(root, profileDirs[profileId])`); `false` when it must fall back to
    /// `remote-headless`.
    pub use_real_profile: bool,
    /// Login/cookie sharing state reported to the caller (`"shared"` or `"separate"`).
    pub login_state: LoginState,
}

/// Decides whether the daemon may open a real Chromium profile directory or must stay on
/// `remote-headless`, and which [`LoginState`] to report.
///
/// Rules:
/// 1. An attached desktop app that has not announced lock support always counts as `Old`,
///    whatever the bundled version or persisted `appSeen` says -> stay on `remote-headless`,
///    `LoginState::Separate`.
/// 2. `appSeen == Old` -> stay on `remote-headless`, `LoginState::Separate`.
/// 3. `appSeen == Aware` -> may open real profile directories.
/// 4. `appSeen == None` -> may open real profile directories when no legacy desktop browser
///    data exists, OR when the bundled app is known to obey the lock; otherwise stay on
///    `remote-headless`, `LoginState::Separate`.
/// 5. A tab originating on the system webview (`BrowserEngine::System`) has no Chromium profile:
///    opening it headlessly uses the Chromium profile (when allowed) and always reports
///    `LoginState::Separate`.
pub fn decide_real_profile_access(input: RealProfilePolicyInput) -> RealProfileDecision {
    let may_open_real = if input.unannounced_app_attached {
        false
    } else {
        match input.app_seen {
            AppSeenState::Old => false,
            AppSeenState::Aware => true,
            AppSeenState::None => {
                !input.legacy_desktop_data_detected || input.bundled_app_lock_aware
            }
        }
    };

    if !may_open_real {
        return RealProfileDecision {
            use_real_profile: false,
            login_state: LoginState::Separate,
        };
    }

    let login_state = match input.tab_origin_engine {
        Some(BrowserEngine::System) => LoginState::Separate,
        Some(BrowserEngine::Chromium) | None => LoginState::Shared,
    };

    RealProfileDecision {
        use_real_profile: true,
        login_state,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct FakeProbe {
        states: HashMap<u32, PidLiveness>,
        default: PidLiveness,
    }

    impl FakeProbe {
        fn new(default: PidLiveness, pairs: impl IntoIterator<Item = (u32, PidLiveness)>) -> Self {
            Self {
                states: pairs.into_iter().collect(),
                default,
            }
        }
    }

    impl ProcessLivenessProbe for FakeProbe {
        fn probe(&self, pid: u32, _expected_start_time: Option<u64>) -> PidLiveness {
            self.states.get(&pid).copied().unwrap_or(self.default)
        }
    }

    #[test]
    fn acquire_update_inspect_and_release_lock_lifecycle() {
        let root = tempfile::tempdir().unwrap();
        let profile_dir = cef_profile_dir(root.path(), "work");
        assert_eq!(inspect_profile_lock(&profile_dir).unwrap(), None);

        let mut lock =
            ProfileOwnerLock::try_acquire(&profile_dir, ProfileOwnerKind::Daemon, None).unwrap();
        assert_eq!(lock.record().owner, ProfileOwnerKind::Daemon);
        assert_eq!(lock.record().pid, std::process::id());
        assert_eq!(lock.record().engine_pid, None);

        // Second acquisition while first is held is refused with the live holder record.
        let held = ProfileOwnerLock::try_acquire(&profile_dir, ProfileOwnerKind::Desktop, None)
            .unwrap_err();
        match held {
            ProfileLockError::Held { holder: Some(rec) } => {
                assert_eq!(rec.owner, ProfileOwnerKind::Daemon);
                assert_eq!(rec.pid, std::process::id());
            }
            other => panic!("expected Held with daemon record, got {other:?}"),
        }

        // Updating engine PID updates the JSON on disk under the held lock.
        lock.update_engine_pid(Some(424242)).unwrap();
        let inspected = inspect_profile_lock(&profile_dir).unwrap().unwrap();
        assert_eq!(inspected.owner, ProfileOwnerKind::Daemon);
        assert_eq!(inspected.engine_pid, Some(424242));

        // Release clears and removes the lock file without deleting or renaming the profile dir.
        lock.release();
        assert!(profile_dir.is_dir(), "profile dir must never be deleted");
        assert_eq!(inspect_profile_lock(&profile_dir).unwrap(), None);

        // Desktop can immediately acquire the released profile dir.
        let desktop =
            ProfileOwnerLock::try_acquire(&profile_dir, ProfileOwnerKind::Desktop, Some(999))
                .unwrap();
        assert_eq!(desktop.record().owner, ProfileOwnerKind::Desktop);
        assert_eq!(desktop.record().engine_pid, Some(999));
    }

    #[test]
    fn stale_lock_is_reclaimed_only_when_owner_and_engine_pids_are_proven_dead() {
        let root = tempfile::tempdir().unwrap();
        let profile_dir = cef_profile_dir(root.path(), "work");
        fs::create_dir_all(&profile_dir).unwrap();
        let lock_path = profile_owner_lock_path(&profile_dir);

        let stale_record = ProfileOwnerLockRecord {
            owner: ProfileOwnerKind::Daemon,
            pid: 50001,
            engine_pid: Some(50002),
            owner_start_time: None,
            engine_start_time: None,
            acquired_at_ms: 1_700_000_000_000,
        };
        let write_stale = || {
            fs::write(&lock_path, serde_json::to_string(&stale_record).unwrap()).unwrap();
        };

        // 1. Live owner PID refuses takeover even when OS flock is not held.
        write_stale();
        let probe = FakeProbe::new(
            PidLiveness::Dead,
            [(50001, PidLiveness::Alive), (50002, PidLiveness::Dead)],
        );
        assert!(matches!(
            ProfileOwnerLock::try_acquire_with_probe(
                &profile_dir,
                ProfileOwnerKind::Desktop,
                60001,
                None,
                &probe,
            ),
            Err(ProfileLockError::Held { holder: Some(rec) }) if rec.pid == 50001
        ));

        // 2. Dead owner PID with still-live engine PID refuses takeover!
        write_stale();
        let probe = FakeProbe::new(
            PidLiveness::Dead,
            [(50001, PidLiveness::Dead), (50002, PidLiveness::Alive)],
        );
        assert!(matches!(
            ProfileOwnerLock::try_acquire_with_probe(
                &profile_dir,
                ProfileOwnerKind::Desktop,
                60001,
                None,
                &probe,
            ),
            Err(ProfileLockError::Held { holder: Some(rec) }) if rec.engine_pid == Some(50002)
        ));

        // 3. Unknown liveness fails closed (never reclaims when liveness cannot be proven).
        write_stale();
        let probe = FakeProbe::new(
            PidLiveness::Dead,
            [(50001, PidLiveness::Unknown), (50002, PidLiveness::Dead)],
        );
        assert!(matches!(
            ProfileOwnerLock::try_acquire_with_probe(
                &profile_dir,
                ProfileOwnerKind::Desktop,
                60001,
                None,
                &probe,
            ),
            Err(ProfileLockError::Held { .. })
        ));

        // 4. Both owner PID and engine PID proven dead -> lock IS reclaimed cleanly!
        write_stale();
        let probe = FakeProbe::new(
            PidLiveness::Dead,
            [(50001, PidLiveness::Dead), (50002, PidLiveness::Dead)],
        );
        let reclaimed = ProfileOwnerLock::try_acquire_with_probe(
            &profile_dir,
            ProfileOwnerKind::Desktop,
            60001,
            Some(60002),
            &probe,
        )
        .expect("reclaim succeeds once both PIDs are proven dead");
        assert_eq!(reclaimed.record().owner, ProfileOwnerKind::Desktop);
        assert_eq!(reclaimed.record().pid, 60001);
        assert_eq!(reclaimed.record().engine_pid, Some(60002));
    }

    #[cfg(unix)]
    #[test]
    fn sigkill_owner_stale_lock_is_reclaimed_only_after_process_dies() {
        let root = tempfile::tempdir().unwrap();
        let profile_dir = cef_profile_dir(root.path(), "sigkill-test");
        fs::create_dir_all(&profile_dir).unwrap();
        let lock_path = profile_owner_lock_path(&profile_dir);

        // Spawn a real child process standing in for an owner process that holds a lock record.
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep");
        let child_pid = child.id();

        let record = ProfileOwnerLockRecord {
            owner: ProfileOwnerKind::Daemon,
            pid: child_pid,
            engine_pid: Some(child_pid),
            owner_start_time: process_start_time(child_pid),
            engine_start_time: process_start_time(child_pid),
            acquired_at_ms: unix_now_ms(),
        };
        fs::write(&lock_path, serde_json::to_string(&record).unwrap()).unwrap();

        // While the process is alive, takeover MUST be refused even though no flock is held.
        let refused = ProfileOwnerLock::try_acquire(&profile_dir, ProfileOwnerKind::Desktop, None);
        assert!(
            matches!(&refused, Err(ProfileLockError::Held { holder: Some(rec) }) if rec.pid == child_pid),
            "live pid must refuse takeover: {refused:?}"
        );

        // SIGKILL (`kill -9`) and reap the child process; now the PID is proven dead.
        // SAFETY: `child_pid` is our live child spawned above.
        assert_eq!(
            unsafe { libc::kill(child_pid as libc::pid_t, libc::SIGKILL) },
            0
        );
        let _ = child.wait();

        let reclaimed =
            ProfileOwnerLock::try_acquire(&profile_dir, ProfileOwnerKind::Desktop, None)
                .expect("dead SIGKILL'd owner lock must be reclaimed");
        assert_eq!(reclaimed.record().owner, ProfileOwnerKind::Desktop);
        assert_eq!(reclaimed.record().pid, std::process::id());
    }

    #[test]
    fn legacy_remote_headless_is_listed_as_headless_only_when_it_exists_with_data() {
        let root = tempfile::tempdir().unwrap();
        let legacy_dir = named_profile_dir(root.path(), LEGACY_HEADLESS_PROFILE_ID);

        // Absent -> not listed.
        assert_eq!(legacy_headless_profile(root.path()), None);

        // Empty directory -> not listed.
        fs::create_dir_all(&legacy_dir).unwrap();
        assert_eq!(legacy_headless_profile(root.path()), None);

        // Lock file alone without browser data -> not listed.
        fs::write(profile_owner_lock_path(&legacy_dir), "").unwrap();
        assert_eq!(legacy_headless_profile(root.path()), None);

        // Real profile data present -> listed as "Headless", directory untouched.
        fs::create_dir_all(legacy_dir.join("Default")).unwrap();
        fs::write(legacy_dir.join("Local State"), b"{}").unwrap();
        let listed = legacy_headless_profile(root.path()).expect("Headless profile listed");
        assert_eq!(listed.id, LEGACY_HEADLESS_PROFILE_ID);
        assert_eq!(listed.name, LEGACY_HEADLESS_PROFILE_NAME);
        assert_eq!(listed.dir_id, LEGACY_HEADLESS_PROFILE_ID);
        assert!(
            legacy_dir.join("Local State").is_file(),
            "legacy directory must never be deleted or renamed"
        );
    }

    #[test]
    fn profile_storage_dir_resolution_rejects_traversal_and_private() {
        let root = Path::new("/data");
        assert_eq!(
            resolve_profile_storage_dir(root, "default").unwrap(),
            root.join("browser-profiles")
                .join("default")
                .join("chromium")
        );
        assert_eq!(
            resolve_profile_storage_dir(root, "work").unwrap(),
            root.join("browser-profiles").join("work").join("chromium")
        );
        assert_eq!(
            resolve_profile_storage_dir(root, LEGACY_HEADLESS_PROFILE_ID).unwrap(),
            root.join("browser-profiles").join("remote-headless")
        );
        for invalid in [
            "",
            "private",
            "Private",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            ".hidden",
        ] {
            assert!(
                matches!(
                    resolve_profile_storage_dir(root, invalid),
                    Err(ProfileLockError::InvalidProfileId(_))
                ),
                "{invalid} must be rejected"
            );
        }
    }

    #[test]
    fn app_seen_and_origin_engine_policy_truth_table() {
        // 1. Fresh headless-only machine (appSeen == None, no legacy desktop data) -> real profile, shared.
        assert_eq!(
            decide_real_profile_access(RealProfilePolicyInput {
                app_seen: AppSeenState::None,
                unannounced_app_attached: false,
                legacy_desktop_data_detected: false,
                bundled_app_lock_aware: false,
                tab_origin_engine: None,
            }),
            RealProfileDecision {
                use_real_profile: true,
                login_state: LoginState::Shared,
            }
        );

        // 2. appSeen == Aware -> real profile, shared.
        assert_eq!(
            decide_real_profile_access(RealProfilePolicyInput {
                app_seen: AppSeenState::Aware,
                unannounced_app_attached: false,
                legacy_desktop_data_detected: true,
                bundled_app_lock_aware: false,
                tab_origin_engine: Some(BrowserEngine::Chromium),
            }),
            RealProfileDecision {
                use_real_profile: true,
                login_state: LoginState::Shared,
            }
        );

        // 3. System webview tab opened headlessly -> real Chromium profile, loginState: Separate.
        assert_eq!(
            decide_real_profile_access(RealProfilePolicyInput {
                app_seen: AppSeenState::Aware,
                unannounced_app_attached: false,
                legacy_desktop_data_detected: false,
                bundled_app_lock_aware: true,
                tab_origin_engine: Some(BrowserEngine::System),
            }),
            RealProfileDecision {
                use_real_profile: true,
                login_state: LoginState::Separate,
            }
        );

        // 4. appSeen == Old -> fallback to remote-headless, Separate.
        assert_eq!(
            decide_real_profile_access(RealProfilePolicyInput {
                app_seen: AppSeenState::Old,
                unannounced_app_attached: false,
                legacy_desktop_data_detected: false,
                bundled_app_lock_aware: true,
                tab_origin_engine: None,
            }),
            RealProfileDecision {
                use_real_profile: false,
                login_state: LoginState::Separate,
            }
        );

        // 5. Attached app that has not announced lock support counts as Old whatever bundled/appSeen says!
        for app_seen in [AppSeenState::None, AppSeenState::Old, AppSeenState::Aware] {
            assert_eq!(
                decide_real_profile_access(RealProfilePolicyInput {
                    app_seen,
                    unannounced_app_attached: true,
                    legacy_desktop_data_detected: false,
                    bundled_app_lock_aware: true,
                    tab_origin_engine: Some(BrowserEngine::Chromium),
                }),
                RealProfileDecision {
                    use_real_profile: false,
                    login_state: LoginState::Separate,
                },
                "unannounced attached app must force Old even when appSeen={app_seen:?}"
            );
        }

        // 6. Legacy desktop data with appSeen == None and bundled app NOT known lock-aware -> fallback.
        assert_eq!(
            decide_real_profile_access(RealProfilePolicyInput {
                app_seen: AppSeenState::None,
                unannounced_app_attached: false,
                legacy_desktop_data_detected: true,
                bundled_app_lock_aware: false,
                tab_origin_engine: None,
            }),
            RealProfileDecision {
                use_real_profile: false,
                login_state: LoginState::Separate,
            }
        );

        // 7. Legacy desktop data with appSeen == None when bundled app IS lock-aware -> real profile.
        assert_eq!(
            decide_real_profile_access(RealProfilePolicyInput {
                app_seen: AppSeenState::None,
                unannounced_app_attached: false,
                legacy_desktop_data_detected: true,
                bundled_app_lock_aware: true,
                tab_origin_engine: None,
            }),
            RealProfileDecision {
                use_real_profile: true,
                login_state: LoginState::Shared,
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn drop_does_not_unlink_replacement_lock_inode_after_rename() {
        let root = tempfile::tempdir().expect("tempdir");
        let profile = root.path().join("work");
        let staged = root.path().join(".work.deleting-1");
        let old_lock = ProfileOwnerLock::try_acquire(&profile, ProfileOwnerKind::Desktop, None)
            .expect("acquire initial lock");

        // Simulate atomic directory rename during delete while old_lock is still held.
        fs::rename(&profile, &staged).expect("rename profile dir");

        // A concurrent owner recreates the directory and acquires a fresh lock inode at the same path.
        let new_lock = ProfileOwnerLock::try_acquire(&profile, ProfileOwnerKind::Daemon, None)
            .expect("acquire replacement lock");
        let new_lock_path = new_lock.lock_path().to_path_buf();
        assert!(new_lock_path.exists());

        // Dropping the old lock must NOT unlink the new owner's live lock file.
        drop(old_lock);
        assert!(
            new_lock_path.exists(),
            "dropping renamed lock must not remove racing owner's lock file"
        );

        // And a third acquirer must still see the profile as held by new_lock.
        assert!(matches!(
            ProfileOwnerLock::try_acquire(&profile, ProfileOwnerKind::Desktop, None),
            Err(ProfileLockError::Held { .. })
        ));
        drop(new_lock);
    }
}
