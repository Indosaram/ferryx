//! Daemon-owned SSH connection master for one-shot operation reuse.
//!
//! Ownership invariants the code alone does not convey:
//! - No ControlPersist: the master never self-closes, so only the daemon ends it.
//! - ClearAllForwardings=yes on the master: without it the master inherits the user's port
//!   forwards and either fails noisily or competes for their ports (measured defect).
//! - Crash cleanup is a liveness pipe, not a shutdown path: the supervisor is a separate process
//!   holding the read end, so a SIGKILLed daemon closes the write end, the supervisor sees EOF,
//!   and it terminates the master's process group. An in-daemon supervisor cannot do this, since
//!   it dies with the daemon.
//! - ControlMaster=no on every client: a client can never take ownership from the daemon.
//!
//! Windows keeps this module compiled and tested for the port, but every entry point above
//! `acquire` stays unreachable there, so its helpers are allowed to be unused on that target
//! rather than silently deleted.
#![cfg_attr(windows, allow(dead_code))]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use super::{SshAuthMethod, SshHost};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

const ESTABLISH_BUDGET: std::time::Duration = std::time::Duration::from_secs(8);
/// Window during which a cached master whose socket still exists is reused without
/// spawning `ssh -O check`.
const LIVENESS_TTL: std::time::Duration = std::time::Duration::from_secs(5);
/// Maximum concurrent multiplexed channels per SSH master before opening another master.
/// OpenSSH defaults `MaxSessions` to 10; capping at 6 leaves headroom for `ssh -O check` probes
/// and prevents a burst of `ssh -W` forwards from saturating one control master.
const MAX_ACTIVE_PER_MASTER: usize = 6;
/// Upper bound on pooled SSH masters per `ConnectionKey` before callers spill over to cold SSH.
const MAX_MASTERS_PER_KEY: usize = 4;
/// Top bit of `MasterEntry::active`: set atomically when an entry is evicted or forgotten so
/// concurrent `try_lease` callers can never borrow a dying or unlinked control socket.
const CLOSED_BIT: usize = 1usize << (usize::BITS - 1);
/// Monotonic per-process instance counter appended to each created master's control socket path
/// so a reaped/forgotten master can never unlink or collide with a newly created slot.
#[cfg(not(windows))]
static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
const INITIAL_POLL_DELAY: std::time::Duration = std::time::Duration::from_millis(50);
const MID_POLL_DELAY: std::time::Duration = std::time::Duration::from_millis(100);
const MAX_POLL_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

fn next_poll_delay(current: std::time::Duration) -> std::time::Duration {
    if current < MID_POLL_DELAY {
        MID_POLL_DELAY
    } else {
        MAX_POLL_DELAY
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
// `pub(crate)` for the argv pin in `ssh::tunnel::refusals`, which builds the real
// master argv instead of copying its option list.
pub(crate) struct ConnectionKey {
    target: String,
    port: Option<u16>,
    identity_file: Option<String>,
    jump_host: Option<String>,
}

impl ConnectionKey {
    pub(crate) fn of(host: &SshHost) -> Self {
        Self {
            target: host.target(),
            port: host.port,
            identity_file: host.identity_file.clone(),
            jump_host: host.jump_host.clone(),
        }
    }
}

struct MasterEntry {
    slot: usize,
    socket: PathBuf,
    _liveness: tokio::process::ChildStdin,
    /// Operations currently holding the master. Idle expiry is gated on this reaching zero,
    /// never on elapsed time alone: an elapsed-time reaper could close a socket a live
    /// terminal session or a slow git probe is still using.
    active: std::sync::atomic::AtomicUsize,
    /// Timestamp of the last successful liveness verification (`ssh -O check` or establishment).
    last_verified: Mutex<std::time::Instant>,
}

impl MasterEntry {
    fn active_count(&self) -> usize {
        self.active.load(std::sync::atomic::Ordering::SeqCst) & !CLOSED_BIT
    }

    fn is_closed(&self) -> bool {
        (self.active.load(std::sync::atomic::Ordering::SeqCst) & CLOSED_BIT) != 0
    }

    fn busy(&self) -> bool {
        self.active_count() > 0
    }

    fn recently_verified(&self, ttl: std::time::Duration) -> bool {
        self.last_verified
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .elapsed()
            < ttl
    }

    fn mark_verified(&self) {
        *self
            .last_verified
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = std::time::Instant::now();
    }
}

static MASTERS: LazyLock<Mutex<HashMap<ConnectionKey, Vec<Arc<MasterEntry>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static CREATE_LOCKS: LazyLock<Mutex<HashMap<ConnectionKey, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct CreateLockGuard {
    key: ConnectionKey,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for CreateLockGuard {
    fn drop(&mut self) {
        // Release the mutex and its Arc clone before checking whether the map
        // holds the last strong reference.
        let _ = self.guard.take();
        let mut locks = CREATE_LOCKS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = locks.get(&self.key) {
            if Arc::strong_count(existing) == 1 {
                locks.remove(&self.key);
            }
        }
    }
}

async fn acquire_create_lock(key: &ConnectionKey) -> CreateLockGuard {
    let lock = {
        let mut locks = CREATE_LOCKS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks.retain(|_, existing| Arc::strong_count(existing) > 1);
        Arc::clone(
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    };
    let guard = lock.lock_owned().await;
    CreateLockGuard {
        key: key.clone(),
        guard: Some(guard),
    }
}

#[cfg(not(windows))]
fn control_path_for_pid_gen(key: &ConnectionKey, pid: u32, generation: u64) -> PathBuf {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    // 12 hex digits of key hash + monotonic generation keeps the filename compact for macOS's
    // 104-byte sun_path limit (OpenSSH appends `.16chars` during bind) while guaranteeing that
    // no two master instances ever share a socket path across reap/forget/re-acquire races.
    let short_hash = hasher.finish() & 0xffff_ffff_ffff;
    let filename = if generation == 0 {
        format!("p{pid}-{short_hash:012x}.sock")
    } else {
        format!("p{pid}-{short_hash:012x}-{generation:x}.sock")
    };
    crate::daemon::server::get_runtime_dir()
        .join("ssh")
        .join(filename)
}

#[cfg(all(test, not(windows)))]
fn control_path_for_pid(key: &ConnectionKey, pid: u32) -> PathBuf {
    control_path_for_pid_gen(key, pid, 0)
}

#[cfg(all(test, not(windows)))]
fn control_path(key: &ConnectionKey) -> PathBuf {
    control_path_for_pid(key, std::process::id())
}

#[cfg(windows)]
fn control_path_for_pid_gen(_key: &ConnectionKey, _pid: u32, _generation: u64) -> PathBuf {
    PathBuf::new()
}

#[cfg(not(windows))]
fn ensure_socket_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub(crate) fn master_args(key: &ConnectionKey, socket: &Path) -> Vec<String> {
    let program = super::exec::resolve_ssh_program().unwrap_or_else(|_| "ssh".to_string());
    let mut args = vec![
        program,
        "-M".to_string(),
        "-N".to_string(),
        "-T".to_string(),
    ];
    for option in [
        "BatchMode=yes".to_string(),
        "StrictHostKeyChecking=yes".to_string(),
        "UpdateHostKeys=no".to_string(),
        "ConnectTimeout=3".to_string(),
        "ConnectionAttempts=1".to_string(),
        "ServerAliveInterval=15".to_string(),
        "ServerAliveCountMax=2".to_string(),
        "PermitLocalCommand=no".to_string(),
        "ClearAllForwardings=yes".to_string(),
        "ControlMaster=yes".to_string(),
        format!("ControlPath={}", socket.display()),
        "ControlPersist=no".to_string(),
    ] {
        args.push("-o".to_string());
        args.push(option);
    }
    if let Some(port) = key.port {
        args.push("-p".to_string());
        args.push(port.to_string());
    }
    if let Some(identity) = &key.identity_file {
        args.push("-i".to_string());
        args.push(identity.clone());
    }
    if let Some(jump) = &key.jump_host {
        args.push("-J".to_string());
        args.push(jump.clone());
    }
    args.push(key.target.clone());
    args
}

#[cfg(not(windows))]
fn supervisor_command(master: &[String]) -> std::process::Command {
    use std::os::unix::process::CommandExt as _;
    let quoted = master
        .iter()
        .map(|arg| format!("'{}'", arg.replace('\'', r#"'\''"#)))
        .collect::<Vec<_>>()
        .join(" ");
    // `$child` is signalled rather than `-$$` so the supervisor survives long enough to reap it;
    // the trailing group sweep then catches anything the master forked, without risking a zombie
    // from a pid that has already been reaped.
    let script = format!(
        "{quoted} </dev/null >/dev/null 2>&1 &\n\
         child=$!\n\
         cat >/dev/null\n\
         kill -TERM $child 2>/dev/null\n\
         wait $child 2>/dev/null\n\
         kill -KILL -- -$$ 2>/dev/null\n"
    );
    let mut command = std::process::Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(script)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: `setsid` is async-signal-safe, takes no pointers, and returns a value instead of
    // unwinding, which is what `pre_exec` requires between fork and exec. Making the shell a
    // group leader is what lets it kill the master's whole group by targeting its own pid.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
}

async fn master_is_live(program: &str, socket: &Path, target: &str, port: Option<u16>) -> bool {
    let mut command = crate::util::no_window_tokio_command(program);
    command
        .arg("-O")
        .arg("check")
        .arg("-o")
        .arg(format!("ControlPath={}", socket.display()));
    if let Some(port) = port {
        command.arg("-p").arg(port.to_string());
    }
    command
        .arg(target)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    matches!(command.status().await, Ok(status) if status.success())
}

pub fn client_reuse_args(socket: &Path) -> Vec<String> {
    vec![
        "-o".to_string(),
        "ControlMaster=no".to_string(),
        "-o".to_string(),
        format!("ControlPath={}", socket.display()),
    ]
}

/// A borrowed master socket. The lease keeps the operation counted as active so the idle
/// reaper cannot close the master while a command is still running on it; dropping it is what
/// allows expiry, and only after every other holder has also dropped.
pub struct MasterLease {
    socket: PathBuf,
    key: ConnectionKey,
    entry: Arc<MasterEntry>,
}

impl MasterLease {
    pub fn socket(&self) -> &Path {
        &self.socket
    }
}

impl Drop for MasterLease {
    fn drop(&mut self) {
        let prev = self
            .entry
            .active
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        let closed = (prev & CLOSED_BIT) != 0;
        let outstanding = (prev & !CLOSED_BIT).saturating_sub(1);
        // A lease can be dropped from a plain (non-runtime) thread, where spawning a reaper
        // would panic; the master then simply expires on the next acquire instead.
        if !closed && outstanding == 0 && tokio::runtime::Handle::try_current().is_ok() {
            reap_when_idle(self.key.clone(), Arc::clone(&self.entry), IDLE_GRACE);
        }
    }
}

/// How long a master may sit with no active operation before it is closed. Only the count of
/// active operations starts this clock; an operation that starts inside the grace window
/// cancels the expiry because the reaper re-checks before tearing anything down.
const IDLE_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

fn remove_entry(
    masters: &mut HashMap<ConnectionKey, Vec<Arc<MasterEntry>>>,
    key: &ConnectionKey,
    entry: &Arc<MasterEntry>,
) -> Option<Arc<MasterEntry>> {
    let entries = masters.get_mut(key)?;
    let idx = entries
        .iter()
        .position(|current| Arc::ptr_eq(current, entry))?;
    let removed = entries.swap_remove(idx);
    if entries.is_empty() {
        masters.remove(key);
    }
    Some(removed)
}

fn reap_when_idle(key: ConnectionKey, entry: Arc<MasterEntry>, grace: std::time::Duration) {
    ferryx_foundation::task::spawn(async move {
        tokio::time::sleep(grace).await;
        if entry.busy() || entry.is_closed() {
            return;
        }
        let removed = {
            let mut masters = MASTERS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Atomically claim shutdown (`0 -> CLOSED_BIT`) so a concurrent `try_lease` can
            // never borrow this entry once eviction has begun.
            if entry
                .active
                .compare_exchange(
                    0,
                    CLOSED_BIT,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                )
                .is_ok()
            {
                // Identity, not just the key: sibling slots and re-established masters must survive.
                remove_entry(&mut masters, &key, &entry)
            } else {
                None
            }
        };
        if let Some(removed) = removed {
            // Drop both strong refs before unlinking so the supervisor's liveness pipe closes
            // immediately and tears the connection tree down before socket removal.
            let socket = entry.socket.clone();
            drop(removed);
            drop(entry);
            unlink_socket(&socket).await;
        }
    });
}

#[cfg(windows)]
pub async fn acquire(_host: &SshHost) -> Result<Option<MasterLease>, IpcError> {
    // Windows is gated off until the supervisor and control-socket path are ported; every caller
    // then uses cold SSH, exactly as before this module existed.
    Ok(None)
}

/// Socket-directory work stays off the runtime threads, per the crate's blocking-I/O rule.
async fn probe_socket(socket: &Path) -> bool {
    let socket = socket.to_path_buf();
    ferryx_foundation::blocking::run_blocking(move || Ok(socket.exists()))
        .await
        .unwrap_or(false)
}

async fn unlink_socket(socket: &Path) {
    let socket = socket.to_path_buf();
    let _ = ferryx_foundation::blocking::run_blocking(move || {
        let _ = std::fs::remove_file(&socket);
        Ok::<(), IpcError>(())
    })
    .await;
}

#[cfg(not(windows))]
async fn try_reuse_from_pool(key: &ConnectionKey) -> Option<MasterLease> {
    let candidates = lookup_candidates(key);
    for entry in candidates {
        // Fast path: skip spawning `ssh -O check` while liveness is fresh and the socket exists.
        let live = if entry.recently_verified(LIVENESS_TTL) && probe_socket(&entry.socket).await {
            true
        } else {
            // A cached entry whose master has died (host rebooted, connection dropped) must never
            // be handed out: the client would fail with a socket nobody is listening on. Re-check
            // and fall through to establish a fresh one.
            let program = super::exec::resolve_ssh_program().unwrap_or_else(|_| "ssh".to_string());
            if master_is_live(&program, &entry.socket, &key.target, key.port).await {
                entry.mark_verified();
                true
            } else {
                false
            }
        };
        if live {
            if let Some(leased) = try_lease(key.clone(), entry) {
                return Some(leased);
            }
        } else {
            forget_entry(key, &entry).await;
        }
    }
    None
}

#[cfg(not(windows))]
pub async fn acquire(host: &SshHost) -> Result<Option<MasterLease>, IpcError> {
    if host.auth_method == SshAuthMethod::Password {
        return Ok(None);
    }
    let key = ConnectionKey::of(host);
    if let Some(leased) = try_reuse_from_pool(&key).await {
        return Ok(Some(leased));
    }
    let _guard = acquire_create_lock(&key).await;
    if let Some(leased) = try_reuse_from_pool(&key).await {
        return Ok(Some(leased));
    }
    let Some(slot) = next_available_slot(&key) else {
        // All `MAX_MASTERS_PER_KEY` slots are live and at `MAX_ACTIVE_PER_MASTER`; fall back to
        // a cold SSH connection rather than saturating a single master or blocking the caller.
        return Ok(None);
    };
    let generation = NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let socket = control_path_for_pid_gen(&key, std::process::id(), generation);
    let program = super::exec::resolve_ssh_program().unwrap_or_else(|_| "ssh".to_string());
    // A socket left behind by a daemon that died without reaping is unusable: `ssh -O check`
    // cannot answer for it, and a client that tried to use it would only fail. Unlinking it is
    // the prerequisite for a fresh master, so it happens before anything is spawned.
    let stale = probe_socket(&socket).await
        && !master_is_live(&program, &socket, &key.target, key.port).await;
    if stale {
        unlink_socket(&socket).await;
    }
    let dir_target = socket.clone();
    let dir_ready = ferryx_foundation::blocking::run_blocking(move || {
        ensure_socket_dir(&dir_target).map_err(|error| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("SSH master socket directory is unusable: {error}"),
            )
        })
    })
    .await;
    dir_ready?;

    let mut child = tokio::process::Command::from(supervisor_command(&master_args(&key, &socket)))
        .spawn()
        .map_err(|error| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("Failed to start SSH master supervisor: {error}"),
            )
        })?;
    let liveness = child
        .stdin
        .take()
        .ok_or_else(|| IpcError::internal("SSH master supervisor has no liveness pipe"))?;

    let deadline = tokio::time::Instant::now() + ESTABLISH_BUDGET;
    let mut established = false;
    let mut poll_delay = INITIAL_POLL_DELAY;
    while tokio::time::Instant::now() < deadline {
        if probe_socket(&socket).await
            && master_is_live(&program, &socket, &key.target, key.port).await
        {
            established = true;
            break;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(poll_delay.min(remaining)).await;
        poll_delay = next_poll_delay(poll_delay);
    }
    if !established {
        unlink_socket(&socket).await;
        let supervisor_pid = child.id();
        // Closing liveness delivers EOF to the supervisor cat >/dev/null, letting it run
        // kill -TERM $child; wait $child; kill -KILL -- -$$. Killing only /bin/sh with
        // child.kill() immediately strands the forked ssh -M as an orphan (PPID=1).
        drop(liveness);
        if tokio::time::timeout(std::time::Duration::from_secs(2), child.wait())
            .await
            .is_err()
        {
            #[cfg(not(windows))]
            if let Some(pid) = supervisor_pid {
                // SAFETY: supervisor_command called setsid() in pre_exec, so -pid
                // targets the supervisor process group (both /bin/sh and ssh -M).
                unsafe {
                    libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                }
            }
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        return Err(IpcError::new(
            IpcErrorCode::IoError,
            "SSH master did not become usable in time",
        ));
    }

    // `wait()` both reaps the supervisor and keeps this task as the only owner of its status;
    // dropping the child without waiting would leave a zombie for the daemon's whole lifetime.
    ferryx_foundation::task::spawn(async move {
        let _ = child.wait().await;
    });

    // Initialize with `active = 1` for the caller's own lease before publishing into `MASTERS`,
    // so concurrent pool borrowers cannot over-subscribe or drop `1 -> 0` before we return.
    let entry = Arc::new(MasterEntry {
        slot,
        socket: socket.clone(),
        _liveness: liveness,
        active: std::sync::atomic::AtomicUsize::new(1),
        last_verified: Mutex::new(std::time::Instant::now()),
    });
    {
        let mut masters = MASTERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        masters
            .entry(key.clone())
            .or_default()
            .push(Arc::clone(&entry));
    }
    Ok(Some(MasterLease { socket, key, entry }))
}

#[cfg(test)]
fn lease(key: ConnectionKey, entry: Arc<MasterEntry>) -> MasterLease {
    entry
        .active
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    MasterLease {
        socket: entry.socket.clone(),
        key,
        entry,
    }
}

/// Atomically takes a lease on `entry` if it is still open and below [`MAX_ACTIVE_PER_MASTER`].
fn try_lease(key: ConnectionKey, entry: Arc<MasterEntry>) -> Option<MasterLease> {
    let mut current = entry.active.load(std::sync::atomic::Ordering::SeqCst);
    loop {
        if (current & CLOSED_BIT) != 0 || current >= MAX_ACTIVE_PER_MASTER {
            return None;
        }
        match entry.active.compare_exchange(
            current,
            current + 1,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        ) {
            Ok(_) => {
                return Some(MasterLease {
                    socket: entry.socket.clone(),
                    key,
                    entry,
                });
            }
            Err(actual) => current = actual,
        }
    }
}

/// Pooled entries for `key` that still have spare capacity, ordered least-loaded first.
fn lookup_candidates(key: &ConnectionKey) -> Vec<Arc<MasterEntry>> {
    let mut candidates: Vec<Arc<MasterEntry>> = MASTERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(key)
        .map(|entries| {
            entries
                .iter()
                .filter(|entry| !entry.is_closed() && entry.active_count() < MAX_ACTIVE_PER_MASTER)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    candidates.sort_by_key(|entry| (entry.active_count(), entry.slot));
    candidates
}

fn next_available_slot(key: &ConnectionKey) -> Option<usize> {
    let masters = MASTERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entries = masters.get(key).map(Vec::as_slice).unwrap_or(&[]);
    if entries.len() >= MAX_MASTERS_PER_KEY {
        return None;
    }
    (0..MAX_MASTERS_PER_KEY).find(|slot| !entries.iter().any(|entry| entry.slot == *slot))
}

#[cfg(test)]
fn lookup(key: &ConnectionKey) -> Option<Arc<MasterEntry>> {
    lookup_candidates(key).into_iter().next().or_else(|| {
        MASTERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(key)
            .and_then(|entries| entries.first().cloned())
    })
}

/// Removes one specific entry, and only if it is still registered: sibling slots and a master
/// re-established in the meantime must survive a stale holder's cleanup.
async fn forget_entry(key: &ConnectionKey, entry: &Arc<MasterEntry>) {
    let removed = {
        let mut masters = MASTERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entry
            .active
            .fetch_or(CLOSED_BIT, std::sync::atomic::Ordering::SeqCst);
        remove_entry(&mut masters, key, entry)
    };
    if let Some(removed) = removed {
        let socket = removed.socket.clone();
        drop(removed);
        unlink_socket(&socket).await;
    }
}

/// Windows never has a master (`acquire` yields none there), so forgetting one is a no-op.
/// The call sites are shared with unix, so the symbol has to exist on every platform.
#[cfg(windows)]
pub fn forget(_host: &SshHost) {}

#[cfg(not(windows))]
pub fn forget(host: &SshHost) {
    let removed = {
        let mut masters = MASTERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let removed = masters.remove(&ConnectionKey::of(host));
        if let Some(entries) = &removed {
            for entry in entries {
                entry
                    .active
                    .fetch_or(CLOSED_BIT, std::sync::atomic::Ordering::SeqCst);
            }
        }
        removed
    };
    drop(removed);
}

#[cfg(windows)]
pub fn live_count() -> usize {
    0
}

#[cfg(not(windows))]
pub fn live_count() -> usize {
    MASTERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .values()
        .map(Vec::len)
        .sum()
}

static REUSED_TOTAL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static COLD_TOTAL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Records which path a one-shot operation actually took, so the reuse win is measured
/// rather than assumed, the way the plan requires.
///
/// Compiled on every platform because the call sites are shared: Windows never has a master
/// (acquire yields none there), so its counters honestly record cold spawns instead of the
/// symbol going missing and breaking that build.
pub fn note_path(operation: &str, reused: bool) {
    use std::sync::atomic::Ordering;
    let (counter, path) = if reused {
        (&REUSED_TOTAL, "master_reused")
    } else {
        (&COLD_TOTAL, "cold_spawn")
    };
    let count = counter.fetch_add(1, Ordering::Relaxed) + 1;
    tracing::debug!(operation, path, count, "ssh one-shot transport");
}

/// `(reused, cold)` totals since the daemon started, so a later run reads the win instead of
/// trusting that reuse happened.
pub fn path_totals() -> (usize, usize) {
    use std::sync::atomic::Ordering;
    (
        REUSED_TOTAL.load(Ordering::Relaxed),
        COLD_TOTAL.load(Ordering::Relaxed),
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The plan requires the reuse win to be measured rather than assumed, so the counters must
    /// actually move: a path that never increments would make every later reading a lie.
    #[test]
    fn path_counters_move_independently() {
        let (reused_before, cold_before) = path_totals();
        note_path("test_reused", true);
        let (reused_after, cold_after) = path_totals();
        assert_eq!(reused_after, reused_before + 1);
        assert_eq!(cold_after, cold_before);

        note_path("test_cold", false);
        let (reused_final, cold_final) = path_totals();
        assert_eq!(reused_final, reused_after);
        assert_eq!(cold_final, cold_after + 1);
    }

    fn host(hostname: &str) -> SshHost {
        SshHost {
            os: None,
            id: "t".into(),
            label: "t".into(),
            hostname: hostname.into(),
            username: None,
            port: None,
            identity_file: None,
            jump_host: None,
            source: super::super::SshHostSource::Manual,
            auth_method: SshAuthMethod::Key,
            disabled: None,
            shell: None,
        }
    }

    #[test]
    fn distinct_targets_get_distinct_sockets_and_one_target_is_stable() {
        let a = ConnectionKey::of(&host("a.example"));
        let b = ConnectionKey::of(&host("b.example"));
        assert_ne!(control_path(&a), control_path(&b));
        assert_eq!(
            control_path(&a),
            control_path(&ConnectionKey::of(&host("a.example")))
        );
    }

    #[test]
    fn master_arguments_never_enable_persistence_and_clear_forwardings() {
        let key = ConnectionKey::of(&host("a.example"));
        let args = master_args(&key, Path::new("/run/ferryx/x.sock"));
        assert!(args.iter().any(|a| a == "ControlMaster=yes"));
        assert!(args.iter().any(|a| a == "ControlPersist=no"));
        assert!(args.iter().any(|a| a == "ClearAllForwardings=yes"));
        assert!(args.iter().any(|a| a == "ControlPath=/run/ferryx/x.sock"));
        assert!(args.iter().any(|a| a == "-N"));
    }

    #[test]
    fn client_arguments_can_never_take_ownership() {
        let args = client_reuse_args(Path::new("/run/ferryx/x.sock"));
        assert!(args.iter().any(|a| a == "ControlMaster=no"));
        assert!(!args.iter().any(|a| a == "ControlMaster=yes"));
    }

    #[test]
    fn supervisor_kills_its_own_group_and_quotes_the_master_command() {
        let command = supervisor_command(&["ssh".into(), "-N".into(), "it's".into()]);
        let script = command
            .get_args()
            .nth(1)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(script.contains("kill -TERM $child"));
        assert!(script.contains("kill -KILL -- -$$"));
        assert!(script.contains(r"'it'\''s'"));
    }

    /// A lease is the only thing that counts as activity; the placeholder supervisor stands in
    /// for the `ssh -M` process so the counting logic runs without a network or a real host.
    async fn entry_for_slot(key: &ConnectionKey, slot: usize) -> Arc<MasterEntry> {
        let mut child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("placeholder supervisor spawns");
        let liveness = child
            .stdin
            .take()
            .expect("placeholder supervisor has a stdin pipe");
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        let generation = NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Arc::new(MasterEntry {
            slot,
            socket: control_path_for_pid_gen(key, std::process::id(), generation),
            _liveness: liveness,
            active: std::sync::atomic::AtomicUsize::new(0),
            last_verified: Mutex::new(std::time::Instant::now()),
        })
    }

    async fn entry_for(key: &ConnectionKey) -> Arc<MasterEntry> {
        entry_for_slot(key, 0).await
    }

    fn insert_entry(key: &ConnectionKey, entry: Arc<MasterEntry>) {
        MASTERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(key.clone())
            .or_default()
            .push(entry);
    }

    #[tokio::test]
    async fn a_held_lease_keeps_the_master_past_its_idle_grace() {
        let key = ConnectionKey::of(&host("held.example"));
        let entry = entry_for(&key).await;
        insert_entry(&key, Arc::clone(&entry));
        let held = lease(key.clone(), Arc::clone(&entry));
        reap_when_idle(
            key.clone(),
            Arc::clone(&entry),
            std::time::Duration::from_millis(20),
        );
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        assert!(
            MASTERS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key(&key),
            "an operation still holding the master must survive the grace window"
        );
        assert_eq!(entry.active.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(held);
        assert_eq!(entry.active.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_idle_master_is_reaped_and_its_socket_removed() {
        let key = ConnectionKey::of(&host("idle.example"));
        let entry = entry_for(&key).await;
        let socket = entry.socket.clone();
        if let Some(parent) = socket.parent() {
            std::fs::create_dir_all(parent).expect("socket dir is creatable");
        }
        std::fs::write(&socket, b"stale").expect("placeholder socket is writable");
        insert_entry(&key, Arc::clone(&entry));
        reap_when_idle(
            key.clone(),
            Arc::clone(&entry),
            std::time::Duration::from_millis(20),
        );
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(
            !MASTERS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key(&key),
            "an idle master must leave the table so the next call re-establishes it"
        );
        assert!(
            !socket.exists(),
            "the control socket must not outlive its master"
        );
    }

    #[tokio::test]
    async fn a_replaced_masters_socket_is_not_unlinked_by_an_old_reaper() {
        let key = ConnectionKey::of(&host("replaced.example"));
        let old_entry = entry_for(&key).await;
        let new_entry = entry_for(&key).await;
        let socket = new_entry.socket.clone();
        if let Some(parent) = socket.parent() {
            std::fs::create_dir_all(parent).expect("socket dir is creatable");
        }
        std::fs::write(&socket, b"live-replacement").expect("placeholder socket is writable");
        insert_entry(&key, Arc::clone(&new_entry));

        reap_when_idle(
            key.clone(),
            Arc::clone(&old_entry),
            std::time::Duration::from_millis(20),
        );
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;

        let surviving = lookup(&key);
        assert!(
            surviving
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &new_entry)),
            "replacement master must stay registered when old reaper fires"
        );
        assert!(
            socket.exists(),
            "old reaper must never unlink a replacement master's live socket"
        );

        forget_entry(&key, &new_entry).await;
    }

    #[tokio::test]
    async fn per_key_create_locks_do_not_block_other_hosts_and_prune_on_drop() {
        let key_a = ConnectionKey::of(&host("lock-a.example"));
        let key_b = ConnectionKey::of(&host("lock-b.example"));

        let guard_a = acquire_create_lock(&key_a).await;
        // Acquiring a lock for a different host must succeed immediately even while key_a is held.
        let guard_b = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            acquire_create_lock(&key_b),
        )
        .await
        .expect("different ConnectionKey must not be blocked by another host's create lock");

        drop(guard_b);
        assert!(
            !CREATE_LOCKS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key(&key_b),
            "idle per-key create lock must be pruned when dropped"
        );
        drop(guard_a);
        assert!(
            !CREATE_LOCKS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key(&key_a),
            "idle per-key create lock must be pruned when dropped"
        );
    }

    #[test]
    fn readiness_poll_delay_backs_off_from_50ms_to_250ms() {
        assert_eq!(INITIAL_POLL_DELAY, std::time::Duration::from_millis(50));
        let second = next_poll_delay(INITIAL_POLL_DELAY);
        assert_eq!(second, std::time::Duration::from_millis(100));
        let third = next_poll_delay(second);
        assert_eq!(third, std::time::Duration::from_millis(250));
        assert_eq!(
            next_poll_delay(third),
            std::time::Duration::from_millis(250)
        );
    }

    #[tokio::test]
    async fn recently_verified_honors_ttl_and_refresh() {
        let key = ConnectionKey::of(&host("ttl.example"));
        let entry = entry_for(&key).await;
        assert!(entry.recently_verified(LIVENESS_TTL));
        assert!(!entry.recently_verified(std::time::Duration::ZERO));
        if let Some(stale) =
            std::time::Instant::now().checked_sub(LIVENESS_TTL + std::time::Duration::from_secs(1))
        {
            *entry
                .last_verified
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = stale;
            assert!(!entry.recently_verified(LIVENESS_TTL));
            entry.mark_verified();
            assert!(entry.recently_verified(LIVENESS_TTL));
        }
    }

    /// Password auth cannot be handed to a multiplexed master: there is no agent socket for the
    /// background connection to authenticate with, so a master would either prompt on a pty that
    /// does not exist or hang. The gate must answer "cold path" instead of failing the caller.
    #[tokio::test]
    async fn a_password_host_never_enters_the_multiplexed_path() {
        let mut password_host = host("password.example");
        password_host.auth_method = SshAuthMethod::Password;
        let key = ConnectionKey::of(&password_host);
        let acquired = acquire(&password_host)
            .await
            .expect("a password host is a cold path, not an error");
        assert!(
            acquired.is_none(),
            "no lease may be handed out for password auth"
        );
        assert!(
            !MASTERS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key(&key),
            "a password host must not leave a table entry behind"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn control_path_differs_across_process_ids() {
        let key = ConnectionKey::of(&host("multi.example"));
        assert_ne!(
            control_path_for_pid(&key, 1001),
            control_path_for_pid(&key, 1002)
        );
        assert_eq!(
            control_path(&key),
            control_path_for_pid(&key, std::process::id())
        );
        assert_eq!(
            control_path_for_pid_gen(&key, 1001, 0),
            control_path_for_pid(&key, 1001)
        );
        let g1 = control_path_for_pid_gen(&key, 1001, 1);
        let g2 = control_path_for_pid_gen(&key, 1001, 2);
        assert_ne!(control_path_for_pid_gen(&key, 1001, 0), g1);
        assert_ne!(g1, g2);
    }

    #[tokio::test]
    async fn try_lease_refuses_evicted_closed_entry() {
        let key = ConnectionKey::of(&host("closed-lease.example"));
        let entry = entry_for_slot(&key, 0).await;
        insert_entry(&key, Arc::clone(&entry));
        forget_entry(&key, &entry).await;
        assert!(
            entry.is_closed(),
            "forget_entry must atomically mark the entry closed"
        );
        assert!(
            try_lease(key, Arc::clone(&entry)).is_none(),
            "try_lease must never hand out a lease on an evicted/closed entry"
        );
    }

    #[tokio::test]
    async fn pool_balances_across_slots_and_spills_past_capacity() {
        let key = ConnectionKey::of(&host("pool-balance.example"));
        assert_eq!(next_available_slot(&key), Some(0));

        let slot0 = entry_for_slot(&key, 0).await;
        let slot1 = entry_for_slot(&key, 1).await;
        insert_entry(&key, Arc::clone(&slot0));
        insert_entry(&key, Arc::clone(&slot1));
        assert_eq!(next_available_slot(&key), Some(2));

        // Fill slot0 to capacity; try_lease must stop at MAX_ACTIVE_PER_MASTER.
        let mut slot0_leases = Vec::new();
        for _ in 0..MAX_ACTIVE_PER_MASTER {
            slot0_leases.push(
                try_lease(key.clone(), Arc::clone(&slot0))
                    .expect("slot0 accepts leases up to MAX_ACTIVE_PER_MASTER"),
            );
        }
        assert!(
            try_lease(key.clone(), Arc::clone(&slot0)).is_none(),
            "slot0 must refuse leases once at MAX_ACTIVE_PER_MASTER"
        );

        // lookup_candidates must skip full slot0 and pick least-loaded slot1.
        let candidates = lookup_candidates(&key);
        assert_eq!(candidates.len(), 1);
        assert!(Arc::ptr_eq(&candidates[0], &slot1));

        // Adding slots up to MAX_MASTERS_PER_KEY exhausts pool creation slots.
        let mut extra_entries = Vec::new();
        for slot in 2..MAX_MASTERS_PER_KEY {
            let entry = entry_for_slot(&key, slot).await;
            insert_entry(&key, Arc::clone(&entry));
            extra_entries.push(entry);
        }
        assert_eq!(next_available_slot(&key), None);

        drop(slot0_leases);
        forget_entry(&key, &slot0).await;
        forget_entry(&key, &slot1).await;
        for entry in extra_entries {
            forget_entry(&key, &entry).await;
        }
    }

    #[tokio::test]
    async fn reaping_one_idle_slot_leaves_sibling_busy_slot_intact() {
        let key = ConnectionKey::of(&host("pool-reap.example"));
        let slot0 = entry_for_slot(&key, 0).await;
        let slot1 = entry_for_slot(&key, 1).await;
        if let Some(parent) = slot0.socket.parent() {
            std::fs::create_dir_all(parent).expect("socket dir is creatable");
        }
        std::fs::write(&slot0.socket, b"slot0").expect("slot0 socket writable");
        std::fs::write(&slot1.socket, b"slot1").expect("slot1 socket writable");
        insert_entry(&key, Arc::clone(&slot0));
        insert_entry(&key, Arc::clone(&slot1));

        let held_slot1 = lease(key.clone(), Arc::clone(&slot1));
        reap_when_idle(
            key.clone(),
            Arc::clone(&slot0),
            std::time::Duration::from_millis(20),
        );
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;

        assert!(!slot0.socket.exists(), "idle slot0 socket must be unlinked");
        assert!(slot1.socket.exists(), "busy slot1 socket must stay intact");
        let remaining = lookup_candidates(&key);
        assert_eq!(remaining.len(), 1);
        assert!(Arc::ptr_eq(&remaining[0], &slot1));
        assert_eq!(next_available_slot(&key), Some(0));

        drop(held_slot1);
        forget_entry(&key, &slot1).await;
    }
}
