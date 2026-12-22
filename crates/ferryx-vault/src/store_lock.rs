//! Cross-process serialization for vault store mutations.
//!
//! `join-confirm.lock` only serializes join confirmations in one process. Vault mutations also
//! happen in device sync apply/approve/remove/reject, CLI commands, and daemon paths; without a
//! shared lock, concurrent writers can interleave SQLite writes and recovery state.
//!
//! This module provides a process-wide + cross-process advisory lock on
//! `<vault_home>/vault-store.lock`. All callers that mutate `vault.db` or durable join recovery
//! state must hold this lock around the mutation critical section.
//!
//! # Guarantees
//! - **Cross-process exclusion**: OS advisory file lock (`std::fs::File::lock`) held by owner.
//! - **In-process exclusion**: per-path blocking mutex/condvar; every acquirer blocks until the
//!   holder drops, including other threads/tasks in the same process (daemon case).
//! - **Task-agnostic ownership**: no `ThreadId`/depth re-entry. The guard may be dropped on any
//!   thread. Do not nest; pass `&VaultStoreLockGuard` into inner helpers via `*_with_lock`.
//!
//! # Limitations
//! - Advisory lock: cooperative callers only; every mutating path must opt in.
//! - Not a transaction: callers still need idempotent/recoverable multi-step flows.
//! - Do not hold across unbounded network waits unless the boundary is journaled/recoverable.
//! - Lock ordering: do not acquire while holding locks that may be taken by broker startup/
//!   teardown in opposite order; prefer acquiring store lock at the outermost mutation boundary.
//!
//! Async callers must acquire/release in blocking sections (`tokio::task::spawn_blocking` /
//! codebase blocking helper), never hold the guard across `.await`.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

pub const VAULT_STORE_LOCK_FILE: &str = "vault-store.lock";

struct LockState {
    held: bool,
    file: Option<File>,
}

struct ProcessLockEntry {
    state: Mutex<LockState>,
    condvar: Condvar,
}

fn process_locks() -> &'static Mutex<HashMap<PathBuf, Arc<ProcessLockEntry>>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<ProcessLockEntry>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn path_entry(path: &Path) -> Arc<ProcessLockEntry> {
    let mut locks = process_locks().lock().unwrap_or_else(|e| e.into_inner());
    locks
        .entry(path.to_path_buf())
        .or_insert_with(|| {
            Arc::new(ProcessLockEntry {
                state: Mutex::new(LockState {
                    held: false,
                    file: None,
                }),
                condvar: Condvar::new(),
            })
        })
        .clone()
}

/// Holds both in-process and cross-process vault store exclusion.
///
/// Drop releases OS file lock, clears held state, and notifies one waiter.
/// Safe to drop on any thread/task.
pub struct VaultStoreLockGuard {
    path: PathBuf,
    entry: Arc<ProcessLockEntry>,
    active: bool,
}

impl std::fmt::Debug for VaultStoreLockGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultStoreLockGuard")
            .field("path", &self.path)
            .field("active", &self.active)
            .finish_non_exhaustive()
    }
}

impl VaultStoreLockGuard {
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for VaultStoreLockGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut state = self.entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.held {
            if let Some(file) = state.file.take() {
                let _ = file.unlock();
            }
            state.held = false;
            self.active = false;
            self.entry.condvar.notify_one();
        }
    }
}

fn lock_path(home: &Path) -> PathBuf {
    home.join(VAULT_STORE_LOCK_FILE)
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

/// Acquires the shared vault store lock, blocking until available.
///
/// Provides real exclusion for every acquirer: per-path in-process blocking mutex/condvar +
/// OS file lock held by the owner. No reentrancy - pass `&VaultStoreLockGuard` into inner helpers.
pub fn acquire(home: &Path) -> io::Result<VaultStoreLockGuard> {
    let path = lock_path(home);
    let entry = path_entry(&path);
    let mut state = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    while state.held {
        state = entry.condvar.wait(state).unwrap_or_else(|e| e.into_inner());
    }
    let file = open_lock_file(&path)?;
    // Hold process-state lock while taking OS lock so in-process waiters block on condvar.
    // OS lock may block on another process; intended cross-process exclusion.
    file.lock()?;
    state.held = true;
    state.file = Some(file);
    Ok(VaultStoreLockGuard {
        path,
        entry: Arc::clone(&entry),
        active: true,
    })
}

/// Attempts to acquire the shared vault store lock without blocking.
///
/// Returns `Ok(None)` when another process/thread holds the lock.
pub fn try_acquire(home: &Path) -> io::Result<Option<VaultStoreLockGuard>> {
    let path = lock_path(home);
    let entry = path_entry(&path);
    let mut state = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    if state.held {
        return Ok(None);
    }
    let file = open_lock_file(&path)?;
    match file.try_lock() {
        Ok(()) => {
            state.held = true;
            state.file = Some(file);
            Ok(Some(VaultStoreLockGuard {
                path,
                entry: Arc::clone(&entry),
                active: true,
            }))
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

/// Runs `f` while holding the shared vault store lock.
pub fn with_lock<T>(home: &Path, f: impl FnOnce() -> T) -> io::Result<T> {
    let _guard = acquire(home)?;
    Ok(f())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    #[test]
    fn acquire_creates_lock_file_with_restrictive_perms() {
        let dir = tempfile::tempdir().expect("tempdir");
        let guard = acquire(dir.path()).expect("acquire");
        assert!(guard.path().exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(guard.path())
                .expect("meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "lock file mode {mode:o}");
        }
        drop(guard);
    }

    #[test]
    fn try_acquire_reports_in_process_contention() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _held = acquire(dir.path()).expect("acquire");
        let second = try_acquire(dir.path()).expect("try_acquire");
        assert!(
            second.is_none(),
            "same-process second acquire must block/fail while held"
        );
    }

    #[test]
    fn lock_serializes_concurrent_threads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().to_path_buf();
        let counter = Arc::new(std::sync::Mutex::new(0_u32));
        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let home = home.clone();
            let counter = Arc::clone(&counter);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                let _guard = acquire(&home).expect("acquire");
                let current = *counter.lock().unwrap();
                std::thread::sleep(Duration::from_millis(50));
                *counter.lock().unwrap() = current + 1;
            }));
        }
        for handle in handles {
            handle.join().expect("join");
        }
        assert_eq!(*counter.lock().unwrap(), 2);
    }

    #[test]
    fn thread_b_blocks_until_thread_a_drops() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().to_path_buf();
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (b_attempt_tx, b_attempt_rx) = std::sync::mpsc::channel::<()>();
        let (b_acquired_tx, b_acquired_rx) = std::sync::mpsc::channel::<()>();

        let home_a = home.clone();
        let handle_a = std::thread::spawn(move || {
            let _guard = acquire(&home_a).expect("acquire A");
            acquired_tx.send(()).expect("signal acquired");
            release_rx.recv().expect("wait release");
            drop(_guard);
        });

        acquired_rx.recv().expect("A acquired");

        let home_b = home.clone();
        let handle_b = std::thread::spawn(move || {
            b_attempt_tx.send(()).expect("B attempting");
            let _guard = acquire(&home_b).expect("acquire B");
            b_acquired_tx.send(()).expect("B acquired");
            drop(_guard);
        });

        b_attempt_rx.recv().expect("B attempt signaled");
        // B must be blocked while A holds lock.
        assert!(
            b_acquired_rx
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "thread B acquired lock while A still held it"
        );

        release_tx.send(()).expect("release A");
        handle_a.join().expect("join A");

        b_acquired_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("B should acquire after A drops");
        handle_b.join().expect("join B");
    }

    #[test]
    fn same_thread_nested_acquire_is_rejected() {
        // No reentrancy: nesting is a bug. Use try_acquire to observe without deadlocking test.
        let dir = tempfile::tempdir().expect("tempdir");
        let _first = acquire(dir.path()).expect("first");
        let second = try_acquire(dir.path()).expect("try_acquire");
        assert!(
            second.is_none(),
            "no-reentry lock must reject nested same-thread acquire"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guard_can_be_dropped_after_await_on_multi_thread_runtime() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().to_path_buf();
        let guard = tokio::task::spawn_blocking({
            let home = home.clone();
            move || acquire(&home).expect("acquire")
        })
        .await
        .expect("spawn_blocking");

        // Cross an await point; on multi-thread runtime resume may happen on another worker.
        tokio::task::yield_now().await;

        drop(guard);

        let reacquired = tokio::task::spawn_blocking(move || try_acquire(&home).expect("try"))
            .await
            .expect("spawn_blocking");
        assert!(
            reacquired.is_some(),
            "lock should be releasable after await/drop"
        );
    }

    #[test]
    fn with_lock_runs_closure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let value = with_lock(dir.path(), || 42).expect("with_lock");
        assert_eq!(value, 42);
    }
}
