//! Who runs the hub when two daemons share one bot home (`crate::supervisor_home`).
//!
//! A v5 handover commits while the predecessor keeps serving retained SSH/paired sessions,
//! sometimes for days. Before 2026.1022.7 the predecessor's hub kept running through that
//! drain: it held `127.0.0.1:9119`, the cron sockets and `control.sock`, kept its own Slack
//! Socket Mode connection and its own cron scheduler, and the successor's binds failed once
//! and were never retried. This module holds the pieces that fix it:
//!
//! * [`TaskRegistry`]: every hub task's abort handle, so a handover commit callback (which is
//!   synchronous) ends Slack, cron, HTTP, the watchers and the control listener at commit.
//!   A retired registry refuses to start again; the persisted `hub_stopped` flag is not
//!   touched, so the successor still opens the hub.
//! * [`preempt_foreign_hub`]: a successor whose predecessor predates the fix finds that
//!   predecessor still answering `control.sock` and sends it `stop` itself. Only a handover
//!   successor may do that: any other daemon that finds a live hub there (a QA or dev daemon
//!   that shares `HOME`) checks [`control_socket_answers`] and leaves that hub alone.
//! * [`bind_tcp_with_retry`] and [`serve_native_socket_with_retry`]: the successor retries a
//!   bind that is still held, with backoff, until the predecessor lets go.
//! * [`bind_control_socket`]: the control socket is replaced by the daemon that owns the hub,
//!   so `ferryx hub start|stop` reaches the current daemon, not a draining one.

#[cfg(unix)]
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

#[cfg(unix)]
use crate::{HubError, Result};

/// Abort handles of the hub tasks running in this process.
#[derive(Default)]
pub struct TaskRegistry {
    handles: Mutex<Vec<tokio::task::AbortHandle>>,
    retired: AtomicBool,
}

impl TaskRegistry {
    pub const fn new() -> Self {
        Self {
            handles: Mutex::new(Vec::new()),
            retired: AtomicBool::new(false),
        }
    }

    /// Records `handle`. A task tracked after retirement is aborted at once.
    pub fn track<T>(&self, handle: &tokio::task::JoinHandle<T>) {
        if self.is_retired() {
            handle.abort();
            return;
        }
        let mut handles = self.handles.lock().unwrap_or_else(|e| e.into_inner());
        handles.retain(|handle| !handle.is_finished());
        handles.push(handle.abort_handle());
    }

    /// Aborts every tracked task and returns how many were still running.
    pub fn abort_all(&self) -> usize {
        let handles = std::mem::take(&mut *self.handles.lock().unwrap_or_else(|e| e.into_inner()));
        let live = handles
            .iter()
            .filter(|handle| !handle.is_finished())
            .count();
        for handle in handles {
            handle.abort();
        }
        live
    }

    /// Ends the hub in this process for good (handover commit). Safe to call from a
    /// synchronous callback and more than once; only the first call aborts.
    pub fn retire(&self) -> Option<usize> {
        if self.retired.swap(true, Ordering::SeqCst) {
            return None;
        }
        Some(self.abort_all())
    }

    pub fn is_retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }

    pub fn live(&self) -> usize {
        self.handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|handle| !handle.is_finished())
            .count()
    }
}

pub use crate::runs::{RunEnded, Runs};

/// Exponential backoff for binds held by a draining predecessor.
#[derive(Debug, Clone)]
pub struct BindBackoff {
    next: Duration,
    max: Duration,
}

impl Default for BindBackoff {
    fn default() -> Self {
        Self::new(Duration::from_millis(250), Duration::from_secs(30))
    }
}

impl BindBackoff {
    pub fn new(first: Duration, max: Duration) -> Self {
        Self { next: first, max }
    }

    pub fn step(&mut self) -> Duration {
        let wait = self.next;
        self.next = (self.next * 2).min(self.max);
        wait
    }
}

/// Binds `addr`, retrying with `backoff` while it is in use. The first failure is logged as a
/// warning and later ones at debug, so a long drain does not flood the log.
pub async fn bind_tcp_with_retry(addr: &str, mut backoff: BindBackoff) -> tokio::net::TcpListener {
    let mut attempts = 0_u32;
    loop {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => {
                if attempts > 0 {
                    tracing::info!(%addr, attempts, "hub http bound after waiting for the previous owner");
                }
                return listener;
            }
            Err(error) => {
                if attempts == 0 {
                    tracing::warn!(%error, %addr, "hub http is still held; retrying until the previous owner lets go");
                } else {
                    tracing::debug!(%error, %addr, attempts, "hub http bind retry");
                }
                attempts += 1;
                tokio::time::sleep(backoff.step()).await;
            }
        }
    }
}

/// [`crate::schedule::serve_native_socket`] that keeps retrying the bind while another live
/// process owns the socket.
#[cfg(unix)]
pub async fn serve_native_socket_with_retry(
    path: std::path::PathBuf,
    pool: sqlx::SqlitePool,
    runs: &'static Runs,
    mut backoff: BindBackoff,
) {
    let mut attempts = 0_u32;
    loop {
        let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        match crate::schedule::serve_native_socket(path.clone(), pool.clone(), runs, stop_rx).await
        {
            Ok(()) => return,
            Err(error) => {
                if attempts == 0 {
                    tracing::warn!(%error, path = %path.display(), "cron socket is still held; retrying until the previous owner lets go");
                } else {
                    tracing::debug!(%error, path = %path.display(), attempts, "cron socket bind retry");
                }
                attempts += 1;
                tokio::time::sleep(backoff.step()).await;
            }
        }
    }
}

/// If another live process answers `control.sock`, it is a predecessor hub from before the
/// commit-time stop. Sends it `stop` and returns its reply. Its daemon and sessions stay up.
/// The old code persists `hub_stopped = 1` on stop; the caller restores the flag it read.
#[cfg(unix)]
pub async fn preempt_foreign_hub(control: &Path) -> Option<String> {
    if !control.exists() {
        return None;
    }
    match crate::control::send_control(control, crate::control::ControlOp::Stop).await {
        Ok(reply) => {
            tracing::info!(reply = %reply.trim(), "stopped the previous daemon's hub over control.sock");
            Some(reply)
        }
        Err(error) => {
            // A stale path (connection refused) is the normal case after a fixed predecessor
            // retired its listener at commit.
            tracing::debug!(%error, "no previous hub answered control.sock");
            None
        }
    }
}

/// Whether a live process answers `control.sock`. A path whose owner exited refuses the
/// connection and counts as free.
#[cfg(unix)]
pub async fn control_socket_answers(control: &Path) -> bool {
    tokio::net::UnixStream::connect(control).await.is_ok()
}

/// The code `hub status` shows while another daemon's hub listens on this HOME's control socket.
pub const CONTROL_SOCKET_HELD: &str = "CONTROL_SOCKET_HELD";

/// A live listener on `control.sock` that is not this daemon's own handover predecessor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlSocketHeld {
    /// The listener's process, when its peer credentials could be read.
    pub pid: Option<u32>,
}

impl std::fmt::Display for ControlSocketHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let holder = self.pid.map_or_else(
            || "a process whose pid cannot be read".to_owned(),
            |pid| format!("process {pid}"),
        );
        write!(
            f,
            "{CONTROL_SOCKET_HELD}: the hub control socket is served by {holder}, another Ferryx daemon sharing this HOME and not this daemon's handover predecessor; it is left alone"
        )
    }
}

/// The pid of the process listening on the unix socket `control`; `None` when nothing answers
/// (no path, or a dead socket that refuses the connection). The probe sends nothing, which the
/// hub's control listener treats as a liveness check.
#[cfg(unix)]
async fn control_socket_listener(control: &Path) -> Option<Option<u32>> {
    let stream = tokio::net::UnixStream::connect(control).await.ok()?;
    Some(
        stream
            .peer_cred()
            .ok()
            .and_then(|cred| cred.pid())
            .and_then(|pid| u32::try_from(pid).ok()),
    )
}

/// Whether this daemon may take over `control.sock`: nobody answers it, or the listener is
/// `predecessor`, the daemon this one succeeds in a handover (positive evidence: the socket's
/// peer pid is that daemon's pid). Any other live listener, or one whose pid cannot be read,
/// belongs to another daemon instance that shares this HOME and is never replaced or stopped.
#[cfg(unix)]
pub async fn control_socket_takeover(
    control: &Path,
    predecessor: Option<u32>,
) -> std::result::Result<(), ControlSocketHeld> {
    match control_socket_listener(control).await {
        None => Ok(()),
        Some(pid) if pid.is_some() && pid == predecessor => Ok(()),
        Some(pid) => Err(ControlSocketHeld { pid }),
    }
}

/// The name a control socket is bound under before it is moved to its path: a sibling folder.
#[cfg(unix)]
fn control_staging(parent: &Path) -> std::path::PathBuf {
    let compact = uuid::Uuid::new_v4().to_string().replace('-', "");
    parent.join(format!(".ctl{}", &compact[..8]))
}

/// Why `path` can never be a control socket: a socket address holds 104 bytes on macOS and 108 on
/// Linux, and the socket is bound under a staging name next to it ([`bind_control_socket`]) and
/// reached by its own path. `None` when both fit.
#[cfg(unix)]
pub fn control_socket_too_long(path: &Path) -> Option<String> {
    let staged = control_staging(path.parent().unwrap_or_else(|| Path::new("."))).join("s");
    for candidate in [path, staged.as_path()] {
        if let Err(error) = std::os::unix::net::SocketAddr::from_pathname(candidate) {
            return Some(format!(
                "{} is {} bytes, longer than this system allows a socket ({error})",
                candidate.display(),
                candidate.as_os_str().len()
            ));
        }
    }
    None
}

/// Binds `control.sock` for the daemon that owns the hub. A live listener at the path belongs
/// to a draining predecessor (preempted above); its path is replaced atomically, so later
/// `ferryx hub start|stop` calls reach this daemon. The old listener keeps its unlinked inode
/// and nobody new can reach it. The caller checks [`control_socket_takeover`] first: no other
/// daemon's listener is ever replaced.
#[cfg(unix)]
pub async fn bind_control_socket(path: &Path) -> Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    let staging = control_staging(parent);
    tokio::fs::create_dir(&staging)
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    let staged = staging.join("s");
    let bound = async {
        tokio::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o700)).await?;
        let listener = tokio::net::UnixListener::bind(&staged)?;
        tokio::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600)).await?;
        tokio::fs::rename(&staged, path).await?;
        std::io::Result::Ok(listener)
    }
    .await;
    let _ = tokio::fs::remove_dir_all(&staging).await;
    bound.map_err(|error| HubError::message(error.to_string()))
}

/// Runs `run` after each change of `changes` whose `key` differs from the last one run, but only
/// while `ready` is true: a change that arrives before then is kept and run (once, with the key
/// of that moment) as soon as `ready` turns true. Returns when `changes` closes. The daemon
/// reruns the start self-check this way on each supervisor lease change, so a change between the
/// boot check and the hub's publication is not lost.
pub async fn rerun_on_change<T, K, R, F, Fut>(
    mut changes: tokio::sync::watch::Receiver<T>,
    mut ready: tokio::sync::watch::Receiver<bool>,
    mut key: R,
    mut run: F,
) where
    K: PartialEq,
    R: FnMut() -> K,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut seen: Option<K> = None;
    let mut pending = false;
    let mut ready_open = true;
    loop {
        tokio::select! {
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
                pending = true;
            }
            changed = ready.changed(), if ready_open => {
                if changed.is_err() {
                    ready_open = false;
                }
            }
        }
        if !pending || !*ready.borrow_and_update() {
            continue;
        }
        pending = false;
        let now = key();
        if seen.as_ref() == Some(&now) {
            continue;
        }
        seen = Some(now);
        run().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A successor may take over the control socket only from its own predecessor (the
    /// listener's peer pid is the predecessor's) or when nobody answers it; a live listener of
    /// any other daemon sharing the HOME is left alone (the QA successor cut the owner's).
    #[cfg(unix)]
    #[tokio::test]
    async fn only_the_own_predecessor_or_a_dead_socket_is_taken_over() {
        let dir = std::env::temp_dir().join(format!(
            "fxcs-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let control = dir.join("control.sock");
        assert_eq!(control_socket_takeover(&control, None).await, Ok(()));

        let listener = tokio::net::UnixListener::bind(&control).unwrap();
        let me = std::process::id();
        let other = me.wrapping_add(1);
        assert_eq!(
            control_socket_takeover(&control, Some(other)).await,
            Err(ControlSocketHeld { pid: Some(me) }),
            "another instance's live listener is not this daemon's predecessor"
        );
        assert_eq!(
            control_socket_takeover(&control, None).await,
            Err(ControlSocketHeld { pid: Some(me) }),
            "a daemon that succeeds nobody takes over no live listener"
        );
        assert_eq!(control_socket_takeover(&control, Some(me)).await, Ok(()));

        drop(listener);
        assert!(control.exists(), "a dead socket keeps its path");
        assert_eq!(control_socket_takeover(&control, Some(other)).await, Ok(()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A home too deep for a socket address is named with its length before anything is bound;
    /// an ordinary one fits.
    #[cfg(unix)]
    #[test]
    fn a_control_socket_path_too_long_for_the_system_is_named_with_its_length() {
        let ordinary = Path::new("/Users/someone/.ferryx/hub/control.sock");
        assert_eq!(control_socket_too_long(ordinary), None);
        let deep = Path::new("/tmp")
            .join("d".repeat(120))
            .join(".ferryx/hub/control.sock");
        let why = control_socket_too_long(&deep).expect("too long");
        assert!(why.contains("bytes"), "{why}");
    }

    #[tokio::test]
    async fn a_change_before_ready_runs_once_ready_and_repeats_are_skipped() {
        let (role_tx, roles) = tokio::sync::watch::channel(0_u32);
        let (ready_tx, ready) = tokio::sync::watch::channel(false);
        let (ran_tx, mut ran) = tokio::sync::mpsc::unbounded_channel();
        let current = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let seen = std::sync::Arc::clone(&current);
        let follower = tokio::spawn(rerun_on_change(
            roles,
            ready,
            move || seen.load(std::sync::atomic::Ordering::SeqCst),
            move || {
                let ran_tx = ran_tx.clone();
                async move {
                    let _ = ran_tx.send(());
                }
            },
        ));
        let set = |value: u32| {
            current.store(value, std::sync::atomic::Ordering::SeqCst);
            role_tx.send_replace(value);
        };
        // Before the hub is published: kept, not run.
        set(1);
        tokio::task::yield_now().await;
        assert!(ran.try_recv().is_err(), "ran before ready");
        // Published: the kept change runs once.
        ready_tx.send_replace(true);
        tokio::time::timeout(Duration::from_secs(5), ran.recv())
            .await
            .expect("the deferred change runs once ready")
            .unwrap();
        // The same key again is skipped; a new one runs.
        set(1);
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(ran.try_recv().is_err(), "the same key ran again");
        set(2);
        tokio::time::timeout(Duration::from_secs(5), ran.recv())
            .await
            .expect("a new key runs")
            .unwrap();
        drop(role_tx);
        tokio::time::timeout(Duration::from_secs(5), follower)
            .await
            .expect("the follower ends with its changes")
            .unwrap();
    }

    #[tokio::test]
    async fn retiring_aborts_every_task_once_and_refuses_new_ones() {
        let registry = TaskRegistry::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let held = tokio::spawn(async move {
            let _keep = listener;
            std::future::pending::<()>().await;
        });
        registry.track(&held);
        assert_eq!(registry.live(), 1);
        assert_eq!(registry.retire(), Some(1));
        assert_eq!(registry.retire(), None);
        assert!(held.await.unwrap_err().is_cancelled());
        // The aborted task dropped its listener, so the port is free again.
        tokio::net::TcpListener::bind(&addr).await.unwrap();
        let late = tokio::spawn(std::future::pending::<()>());
        registry.track(&late);
        assert!(late.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn a_held_port_is_bound_once_the_previous_owner_lets_go() {
        let first = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = first.local_addr().unwrap().to_string();
        let waiter = {
            let addr = addr.clone();
            tokio::spawn(async move {
                bind_tcp_with_retry(
                    &addr,
                    BindBackoff::new(Duration::from_millis(20), Duration::from_millis(80)),
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!waiter.is_finished());
        drop(first);
        let bound = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bound.local_addr().unwrap().to_string(), addr);
    }

    #[test]
    fn backoff_doubles_up_to_its_cap() {
        let mut backoff = BindBackoff::new(Duration::from_millis(250), Duration::from_secs(1));
        let steps: Vec<_> = (0..5).map(|_| backoff.step().as_millis()).collect();
        assert_eq!(steps, [250, 500, 1000, 1000, 1000]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_a_live_listener_answers_the_control_socket() {
        let dir = crate::test_dirs::ShortDir::new("ans");
        let path = dir.join("control.sock");
        assert!(!control_socket_answers(&path).await, "no socket file");
        let listener = bind_control_socket(&path).await.unwrap();
        assert!(control_socket_answers(&path).await, "a live hub answers");
        // The owner exits: the path stays behind but refuses every connection.
        drop(listener);
        assert!(path.exists());
        assert!(!control_socket_answers(&path).await, "a dead path is free");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_successor_stops_a_live_foreign_hub_and_takes_over_its_control_socket() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        // Unix socket paths are capped at 104 bytes on macOS, so the socket tree grows under a
        // short directory, never under `TMPDIR`.
        let dir = crate::test_dirs::ShortDir::new("ctl");
        let path = dir.join("control.sock");
        assert!(preempt_foreign_hub(&path).await.is_none());
        // An old-style hub: answers stop, keeps its listener.
        let old = crate::schedule::bind_native_socket(&path).await.unwrap();
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel();
        let old_task = tokio::spawn(async move {
            loop {
                let (stream, _) = old.accept().await.unwrap();
                let mut reader = tokio::io::BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let _ = seen_tx.send(line.trim().to_owned());
                let mut stream = reader.into_inner();
                let _ = stream
                    .write_all(b"{\"status\":\"ok\",\"op\":\"stop\"}\n")
                    .await;
            }
        });
        let reply = preempt_foreign_hub(&path).await.unwrap();
        assert!(reply.contains("\"op\":\"stop\""));
        assert_eq!(seen_rx.recv().await.unwrap(), "{\"op\":\"stop\"}");
        let ours = bind_control_socket(&path).await.unwrap();
        let accept = tokio::spawn(async move { ours.accept().await.is_ok() });
        let _client = tokio::net::UnixStream::connect(&path).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(5), accept)
            .await
            .unwrap()
            .unwrap());
        assert!(
            seen_rx.try_recv().is_err(),
            "new clients reach the successor, not the old hub"
        );
        old_task.abort();
    }
}
