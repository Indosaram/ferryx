use crate::output_hub::{SessionHubSnapshot, TerminalOutputHub};
use crate::PtyError;
use parking_lot::{Mutex, RwLock};
use portable_pty::{Child, MasterPty, PtySize, ReaderInterrupt};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
#[cfg(windows)]
#[path = "windows_input.rs"]
pub mod windows_input;

#[path = "pty_reader.rs"]
pub(crate) mod pty_reader;

/// Chunks a session's reader may queue for its output pump before its send waits.
///
/// The pump parses, splits and records every chunk under the session lock, so it is slower than
/// the reader's copy; a deeper queue only lets `cat bigfile` run further ahead of the screen, which
/// Ctrl-C and a handover drain then wait out. At one `pty_reader::READ_BUFFER` read per chunk
/// this bounds the queue at 512 KiB (32 chunks).
pub const OUTPUT_QUEUE_CHUNKS: usize = 512 * 1024 / pty_reader::READ_BUFFER;

#[cfg(windows)]
pub mod windows_suspend {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};

    const PROCESS_SUSPEND_RESUME: u32 = 0x0800;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const PROCESS_QUERY_INFORMATION: u32 = 0x0400;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> HANDLE;
        fn K32EmptyWorkingSet(process: HANDLE) -> i32;
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn NtSuspendProcess(process: HANDLE) -> i32;
        fn NtResumeProcess(process: HANDLE) -> i32;
    }

    pub fn suspend_process(pid: u32) -> Result<(), String> {
        let handle = unsafe {
            OpenProcess(
                PROCESS_SUSPEND_RESUME | PROCESS_SET_QUOTA | PROCESS_QUERY_INFORMATION,
                0,
                pid,
            )
        };
        if handle.is_null() {
            return Err(format!(
                "OpenProcess failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let status = unsafe { NtSuspendProcess(handle) };
        if status < 0 {
            unsafe {
                CloseHandle(handle);
            }
            return Err(format!("NtSuspendProcess failed with status {status:#x}"));
        }
        unsafe {
            K32EmptyWorkingSet(handle);
        }
        unsafe {
            CloseHandle(handle);
        }
        Ok(())
    }

    pub fn resume_process(pid: u32) -> Result<(), String> {
        let handle = unsafe { OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid) };
        if handle.is_null() {
            return Err(format!(
                "OpenProcess failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let status = unsafe { NtResumeProcess(handle) };
        unsafe {
            CloseHandle(handle);
        }
        if status < 0 {
            return Err(format!("NtResumeProcess failed with status {status:#x}"));
        }
        Ok(())
    }
}

pub use ferryx_daemon_protocol::protocol::ExitReason;

/// How a session's process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionExit {
    /// `None` when the status could not be read, never a success.
    pub code: Option<i32>,
    pub reason: ExitReason,
}

/// Why a child whose status was read ended. On Windows an exit the program did not choose has an
/// NTSTATUS failure as its code.
fn classify_exit(code: i32, signal: Option<i32>, oom_killed: bool) -> ExitReason {
    /// `STATUS_CONTROL_C_EXIT`: what an unhandled Ctrl-C leaves, as SIGINT does on Unix.
    const CONTROL_C_EXIT: u32 = 0xC000_013A;
    match signal {
        Some(_) if oom_killed => ExitReason::OomKilled,
        Some(signal) => ExitReason::Signalled { signal },
        None if cfg!(windows) && code as u32 == CONTROL_C_EXIT => {
            ExitReason::Signalled { signal: 2 }
        }
        None if cfg!(windows) && code as u32 >= 0xC000_0000 => ExitReason::Crashed,
        None => ExitReason::NormalExit,
    }
}

/// How many processes the kernel has killed for memory in this daemon's cgroup, which its panes
/// share or sit below. `None` where nothing counts them: off Linux, or without cgroup v2.
#[cfg(target_os = "linux")]
fn oom_kills() -> Option<u64> {
    let groups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let group = groups.lines().find_map(|line| line.strip_prefix("0::"))?;
    let events = std::fs::read_to_string(format!("/sys/fs/cgroup{group}/memory.events")).ok()?;
    parse_oom_kills(&events)
}

#[cfg(not(target_os = "linux"))]
fn oom_kills() -> Option<u64> {
    None
}

#[cfg(any(target_os = "linux", test))]
fn parse_oom_kills(events: &str) -> Option<u64> {
    events
        .lines()
        .find_map(|line| line.strip_prefix("oom_kill "))?
        .trim()
        .parse()
        .ok()
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PtySessionState {
    Starting,
    Running,
    Closing,
    Exited {
        code: Option<i32>,
        #[serde(default)]
        reason: ExitReason,
    },
    Failed {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AdoptedProcess {
    pub pid: u32,
    pub process_group: Option<u32>,
}

#[cfg(unix)]
impl AdoptedProcess {
    pub fn is_alive(&self) -> bool {
        let res = unsafe { libc::kill(self.pid as i32, 0) };
        if res != 0 {
            let err = std::io::Error::last_os_error();
            return err.raw_os_error() == Some(libc::EPERM);
        }
        // A successor daemon is not the adopted shell's parent, so it can never waitpid it.
        // An exited-but-unreaped shell still answers kill(pid, 0) until its real parent reaps
        // it; treating that zombie as alive made Close time out after a successful SIGKILL.
        !process_is_zombie(self.pid)
    }
}

/// How long an adopted child that is gone may still owe its status: Linux publishes it when the
/// child's real parent (the predecessor, then init) reaps it.
#[cfg(unix)]
const ADOPTED_STATUS_GRACE: Duration = Duration::from_millis(400);

/// A child a predecessor daemon spawned. This daemon is never its parent and cannot `waitpid` it,
/// so the kernel's exit report, armed at adoption, supplies the status.
#[cfg(unix)]
pub struct AdoptedChild {
    process: AdoptedProcess,
    exit_status: Option<ferryx_foundation::util::process_exit::ExitStatusWatch>,
    gone_since: Option<std::time::Instant>,
}

#[cfg(unix)]
impl AdoptedChild {
    fn new(process: AdoptedProcess) -> Self {
        use ferryx_foundation::util::process_exit::ExitStatusWatch;
        let exit_status = ExitStatusWatch::observe(process.pid).unwrap_or_else(|error| {
            tracing::warn!(pid = process.pid, %error, "adopted child's exit status is not observable");
            None
        });
        Self {
            process,
            exit_status,
            gone_since: None,
        }
    }

    /// `None` while the child runs or its status is still outstanding. Once it ended: its status,
    /// or `Some(None)` when this host cannot report one.
    fn try_wait(&mut self) -> Option<Option<portable_pty::ExitStatus>> {
        use std::os::unix::process::ExitStatusExt as _;
        let status = self.exit_status.as_ref().map(|watch| watch.status());
        if let Some(Ok(Some(raw))) = status {
            return Some(Some(std::process::ExitStatus::from_raw(raw).into()));
        }
        if self.process.is_alive() {
            return None;
        }
        match status {
            Some(Ok(_)) => {
                let gone_since = self.gone_since.get_or_insert_with(std::time::Instant::now);
                if gone_since.elapsed() < ADOPTED_STATUS_GRACE {
                    return None;
                }
            }
            Some(Err(error)) => {
                tracing::debug!(pid = self.process.pid, %error, "adopted child's exit status is unavailable");
            }
            None => {}
        }
        Some(None)
    }
}

/// The process group the kernel currently reports for `pid`.
#[cfg(unix)]
fn live_process_group(pid: u32) -> Option<u32> {
    let group = unsafe { libc::getpgid(pid as libc::pid_t) };
    (group > 0).then_some(group as u32)
}

#[cfg(target_os = "macos")]
fn process_is_zombie(pid: u32) -> bool {
    kinfo_proc_stat(pid) == Some(libc::SZOMB)
}

/// Whether the kernel reports `pid` as job-control stopped (SIGSTOP/SIGTSTP). This is the
/// ground truth for "suspended": it survives GUI restarts and daemon handovers, which the
/// in-memory lifecycle registry and the frontend's sleeping set do not.
#[cfg(target_os = "macos")]
fn process_is_stopped(pid: u32) -> bool {
    kinfo_proc_stat(pid) == Some(libc::SSTOP)
}

#[cfg(target_os = "macos")]
fn kinfo_proc_stat(pid: u32) -> Option<u32> {
    // proc_pidinfo answers ESRCH for a zombie, so only the kinfo_proc sysctl can see one.
    // libc does not bind kinfo_proc on Apple targets; read extern_proc.p_stat by offset
    // (identical on arm64 and x86_64: 648-byte struct, p_stat at 36).
    const KINFO_PROC_SIZE: usize = 648;
    const P_STAT_OFFSET: usize = 36;
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_PID,
        pid as i32,
    ];
    let mut info = [0u8; KINFO_PROC_SIZE];
    let mut len = info.len();
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            info.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (read == 0 && len == KINFO_PROC_SIZE).then(|| u32::from(info[P_STAT_OFFSET]))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn process_is_zombie(pid: u32) -> bool {
    proc_stat_state(pid) == Some('Z')
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn process_is_stopped(pid: u32) -> bool {
    // 'T' is a job-control stop; 't' is a ptrace stop, which is not a Ferryx suspension.
    proc_stat_state(pid) == Some('T')
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn proc_stat_state(pid: u32) -> Option<char> {
    // The state field follows the parenthesised command name, which may itself contain ')'.
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(')')
                .and_then(|(_, rest)| rest.trim_start().chars().next())
        })
}

#[cfg(all(
    unix,
    not(any(target_os = "macos", target_os = "linux", target_os = "android"))
))]
fn process_is_zombie(_pid: u32) -> bool {
    false
}

#[cfg(all(
    unix,
    not(any(target_os = "macos", target_os = "linux", target_os = "android"))
))]
fn process_is_stopped(_pid: u32) -> bool {
    false
}

/// The process groups of every process in the terminal session `leader` leads.
///
/// Empty unless `leader` really is a session leader (its session id is its own pid) of a session
/// other than this process's own, so a caller can never be pointed at a process outside the
/// shell's session or at the daemon's own session.
#[cfg(unix)]
fn session_process_groups(leader: u32) -> Vec<u32> {
    let sid = unsafe { libc::getsid(leader as libc::pid_t) };
    if sid <= 1 || sid as u32 != leader || sid == unsafe { libc::getsid(0) } {
        return Vec::new();
    }
    let mut groups: Vec<u32> = all_process_ids()
        .into_iter()
        .filter(|pid| *pid > 1 && unsafe { libc::getsid(*pid) } == sid)
        .filter_map(|pid| {
            let group = unsafe { libc::getpgid(pid) };
            (group > 1).then_some(group as u32)
        })
        .collect();
    groups.sort_unstable();
    groups.dedup();
    groups
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn all_process_ids() -> Vec<libc::pid_t> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .collect()
}

#[cfg(target_os = "macos")]
fn all_process_ids() -> Vec<libc::pid_t> {
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Vec::new();
    }
    // Headroom for processes started between the two calls.
    let mut pids: Vec<libc::pid_t> = vec![0; count as usize + 64];
    let size = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
    let listed = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    pids.truncate(listed.max(0) as usize);
    pids
}

/// No process table reader here: Close still reaches the shell's group and the foreground job.
#[cfg(all(
    unix,
    not(any(target_os = "macos", target_os = "linux", target_os = "android"))
))]
fn all_process_ids() -> Vec<libc::pid_t> {
    Vec::new()
}

/// How a session learns that its child exited.
#[derive(Clone)]
pub enum ChildExitWatch {
    /// The OS signals the exit (pidfd, kqueue `NOTE_EXIT`, a registered process-handle wait).
    Event(Arc<ferryx_foundation::util::process_exit::ExitWatch>),
    /// The child was already exiting when the watch was armed; only its reap is outstanding.
    Exited,
    /// No event source: poll.
    Poll,
}

pub enum ProcessHandle {
    Spawned(Box<dyn Child + Send + Sync>),
    #[cfg(unix)]
    Adopted(AdoptedChild),
}

#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
pub struct QaOwnedChild {
    child: Arc<Mutex<Option<ProcessHandle>>>,
    pub pid: u32,
    pub incarnation: String,
}

#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
impl QaOwnedChild {
    pub fn capture<T>(&self, read: impl FnOnce(u32) -> Result<T, String>) -> Result<T, String> {
        let mut slot = self.child.lock();
        let Some(ProcessHandle::Spawned(child)) = slot.as_mut() else {
            return Err("creation child was removed or adopted".into());
        };
        if child.process_id() != Some(self.pid)
            || child
                .try_wait()
                .map_err(|error| error.to_string())?
                .is_some()
        {
            return Err("creation child exited or changed PID".into());
        }
        let identity = read(self.pid)?;
        if child.process_id() != Some(self.pid)
            || child
                .try_wait()
                .map_err(|error| error.to_string())?
                .is_some()
        {
            return Err("creation child exited during identity capture".into());
        }
        Ok(identity)
    }
}

impl ProcessHandle {
    pub fn pid(&self) -> Option<u32> {
        match self {
            Self::Spawned(child) => child.process_id(),
            #[cfg(unix)]
            Self::Adopted(adopted) => Some(adopted.process.pid),
        }
    }

    pub fn process_group(&self) -> Option<u32> {
        match self {
            Self::Spawned(_) => None,
            #[cfg(unix)]
            Self::Adopted(adopted) => adopted.process.process_group,
        }
    }

    pub fn kill(&mut self) -> Result<(), PtyError> {
        match self {
            Self::Spawned(child) => child
                .kill()
                .map_err(|e| PtyError::KillError(format!("Kill failed: {e}"))),
            #[cfg(unix)]
            Self::Adopted(adopted) => {
                let pid = adopted.process.pid as i32;
                if pid <= 1 {
                    return Err(PtyError::KillError(format!("Invalid PID for kill: {pid}")));
                }
                if let Some(pg) = adopted.process.process_group {
                    if pg > 1 {
                        let target = -(pg as i32);
                        let res = unsafe { libc::kill(target, libc::SIGKILL) };
                        if res == 0 {
                            return Ok(());
                        }
                    }
                }
                let res = unsafe { libc::kill(pid, libc::SIGKILL) };
                if res == 0 {
                    return Ok(());
                }
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ESRCH) {
                    Ok(())
                } else {
                    Err(PtyError::KillError(format!(
                        "Failed to kill adopted process {pid}: {err}"
                    )))
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SuspensionReceiptWire {
    pub pid: u32,
    pub incarnation: String,
    pub actuated_at_unix_ms: u64,
    /// Carried across handover so a successor reports the guarantee the actuating
    /// backend actually proved, instead of inferring the stronger one. Defaults to
    /// `false` for a snapshot written by a predecessor that predates this field, so
    /// a cross-version handover deserializes instead of failing.
    #[serde(default)]
    pub stop_observed: bool,
}

impl SuspensionReceiptWire {
    pub fn matches(&self, pid: Option<u32>, incarnation: Option<&str>) -> bool {
        pid == Some(self.pid)
            && incarnation == Some(self.incarnation.as_str())
            && !self.incarnation.is_empty()
    }

    pub fn receipt(&self) -> super::ActuationReceipt {
        super::ActuationReceipt {
            pid: self.pid,
            incarnation: self.incarnation.clone(),
            source: super::SuspensionSource::FerryxOwned,
            actuated_at_unix_ms: self.actuated_at_unix_ms,
            stop_observed: self.stop_observed,
            guarantee: if self.stop_observed {
                super::StopGuarantee::IdentityBoundObservedStop
            } else {
                super::StopGuarantee::IdentityBoundUnverifiedStop
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PtySessionSnapshot {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
    pub pid: Option<u32>,
    pub pgid: Option<u32>,
    pub cols: u16,
    pub rows: u16,
    pub worktree_path: Option<PathBuf>,
    pub state: PtySessionState,
    pub hub_snapshot: Option<SessionHubSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspension_receipt: Option<SuspensionReceiptWire>,
    /// Principal only. No capability or secret is serialized into a handover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_principal: Option<String>,
}

pub type PtyAdoptSnapshot = PtySessionSnapshot;

#[cfg(unix)]
#[derive(Debug)]
pub struct PtySessionExport {
    pub session_id: String,
    pub incarnation: Option<String>,
    pub pid: Option<u32>,
    pub pgid: Option<u32>,
    pub cols: u16,
    pub rows: u16,
    pub worktree_path: Option<PathBuf>,
    pub state: PtySessionState,
    pub hub_snapshot: Option<SessionHubSnapshot>,
    pub suspension_receipt: Option<SuspensionReceiptWire>,
    pub vault_principal: Option<String>,
    pub master_raw_fd: std::os::fd::RawFd,
    pub master_fd: std::os::fd::OwnedFd,
}

#[cfg(unix)]
pub type ExportedPtySession = PtySessionExport;

#[cfg(unix)]
impl PtySessionExport {
    pub fn snapshot(&self) -> PtySessionSnapshot {
        PtySessionSnapshot {
            session_id: self.session_id.clone(),
            incarnation: self.incarnation.clone(),
            pid: self.pid,
            pgid: self.pgid,
            cols: self.cols,
            rows: self.rows,
            worktree_path: self.worktree_path.clone(),
            state: self.state.clone(),
            hub_snapshot: self.hub_snapshot.clone(),
            suspension_receipt: self
                .suspension_receipt
                .clone()
                .filter(|receipt| receipt.matches(self.pid, self.incarnation.as_deref())),
            vault_principal: self.vault_principal.clone(),
        }
    }

    pub fn into_parts(self) -> (std::os::fd::OwnedFd, PtySessionSnapshot) {
        let snapshot = self.snapshot();
        (self.master_fd, snapshot)
    }

    pub fn from_parts(snapshot: PtySessionSnapshot, master_fd: std::os::fd::OwnedFd) -> Self {
        use std::os::fd::AsRawFd;
        let master_raw_fd = master_fd.as_raw_fd();
        let suspension_receipt = snapshot
            .suspension_receipt
            .clone()
            .filter(|receipt| receipt.matches(snapshot.pid, snapshot.incarnation.as_deref()));
        Self {
            session_id: snapshot.session_id,
            incarnation: snapshot.incarnation,
            pid: snapshot.pid,
            pgid: snapshot.pgid,
            cols: snapshot.cols,
            rows: snapshot.rows,
            worktree_path: snapshot.worktree_path,
            state: snapshot.state,
            hub_snapshot: snapshot.hub_snapshot,
            suspension_receipt,
            vault_principal: snapshot.vault_principal,
            master_raw_fd,
            master_fd,
        }
    }
}

#[cfg(unix)]
impl From<PtySessionExport> for PtySessionSnapshot {
    fn from(export: PtySessionExport) -> Self {
        export.snapshot()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalSignal {
    Interrupt,
    Terminate,
    Kill,
    Stop,
    Continue,
}

/// Why a pane is closed. Only a stop of the work in it (the supervisor's Stop, Stop everything, a
/// worker or scheduled-job stop) ends what the pane's program started outside its own process
/// group and terminal session. A pane closed by hand, a shell exit, layout cleanup and daemon
/// shutdown or handover keep such processes (`nohup job &`), as a terminal emulator does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClosePurpose {
    #[default]
    Pane,
    Stop,
    /// Nobody asked: nothing reads the running program's output any more. Never a request.
    #[serde(skip)]
    OutputLost,
}

impl ClosePurpose {
    pub fn is_pane(&self) -> bool {
        matches!(self, Self::Pane)
    }
}

pub struct PtySessionConfig {
    #[cfg(windows)]
    pub input: windows_input::WindowsInput,
    #[cfg(unix)]
    pub input: tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
    pub id: String,
    pub incarnation: Option<String>,
    pub master: Box<dyn MasterPty + Send>,
    /// The same master's reader-interruption handle, taken before the master was boxed, so the
    /// session keeps it for the whole of its life rather than only while the master is present.
    pub reader_interrupt: Option<Arc<dyn ReaderInterrupt>>,
    pub child: Box<dyn Child + Send + Sync>,
    pub writer: Box<dyn Write + Send>,
    /// The EOF-on-drop switch of `writer` when it is a [PtyInputWriter] (unix); `None` otherwise.
    pub writer_eof: Option<Arc<AtomicBool>>,
    pub reader: Box<dyn Read + Send>,
    pub cols: u16,
    pub rows: u16,
    pub tx: mpsc::Sender<Vec<u8>>,
    /// Canonical worktree/repository root that owns this interactive terminal.
    ///
    /// Interactive terminals are intentionally *not* exclusive worktree writers: Orca
    /// allows several PTYs in the same worktree.  Keeping the ownership path directly on
    /// the PTY session preserves session listing and CWD validation without abusing the
    /// exclusive writer lease used by agent/destructive-operation safety.
    pub worktree_path: Option<PathBuf>,
    /// Broker identity minted for this pane. The principal crosses handover so the successor can
    /// revoke it on final exit; the capability token stays in memory only and is never serialized.
    pub vault_principal: Option<String>,
    pub vault_capability: Option<String>,
}

/// Where a PTY reader thread currently is. Written by the reader loop and read by the handover
/// export (`reader_holds_no_live_read`), by tests and by failure messages. A parked thread reports
/// the phase it was entering when it stopped, which is what locates a stall the boolean
/// `reader_finished` cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtyReaderPhase {
    Starting,
    BeforeRead,
    AfterRead,
    BeforeSend,
    AfterSend,
    Finished,
}

impl PtyReaderPhase {
    pub fn as_raw(self) -> u64 {
        match self {
            PtyReaderPhase::Starting => 0,
            PtyReaderPhase::BeforeRead => 1,
            PtyReaderPhase::AfterRead => 2,
            PtyReaderPhase::BeforeSend => 3,
            PtyReaderPhase::AfterSend => 4,
            PtyReaderPhase::Finished => 5,
        }
    }

    pub fn from_raw(raw: u64) -> Self {
        match raw {
            1 => PtyReaderPhase::BeforeRead,
            2 => PtyReaderPhase::AfterRead,
            3 => PtyReaderPhase::BeforeSend,
            4 => PtyReaderPhase::AfterSend,
            5 => PtyReaderPhase::Finished,
            _ => PtyReaderPhase::Starting,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn as_str(self) -> &'static str {
        match self {
            PtyReaderPhase::Starting => "starting",
            PtyReaderPhase::BeforeRead => "before-read",
            PtyReaderPhase::AfterRead => "after-read",
            PtyReaderPhase::BeforeSend => "before-send",
            PtyReaderPhase::AfterSend => "after-send",
            PtyReaderPhase::Finished => "finished",
        }
    }
}

/// Held by the output pump of one session: one `published` per chunk it took from the output channel.
pub struct OutputPublishAck {
    in_flight: Arc<AtomicU64>,
    park: Arc<(Mutex<()>, parking_lot::Condvar)>,
}

impl OutputPublishAck {
    pub fn published(&self) {
        if self.in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
            // Under the park mutex, so an export checking the count cannot miss this wake.
            let _park = self.park.0.lock();
            self.park.1.notify_all();
        }
    }
}

/// A PTY reader's completion: resolves when the reader loop returns.
///
/// The reader runs on the PTY reactor (unix) or a dedicated OS thread, never on the runtime's
/// blocking pool, so this is the signal a close awaits instead of a pool task handle. `Err` means
/// the loop ended without publishing - a panic inside it - and is reported, not read as a completed
/// read.
pub type ReaderCompletion = tokio::sync::oneshot::Receiver<()>;

pub struct PtySession {
    #[cfg(windows)]
    input: windows_input::WindowsInput,
    #[cfg(unix)]
    input: tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
    input_gate: tokio::sync::Mutex<()>,
    pub id: String,
    incarnation: Option<String>,
    suspension_receipt: Mutex<Option<SuspensionReceiptWire>>,
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    /// The reader-interruption handle, taken from the master while it was still present.
    ///
    /// Retained separately from `master` on purpose: a session gives its master up - after a failed
    /// handover export the master is already gone - and must still be able to end its reader when it
    /// finally closes. A platform whose reader needs no handle yields `None` and behaves as before.
    reader_interrupt: Arc<Mutex<Option<Arc<dyn ReaderInterrupt>>>>,
    /// The master release this session handed to the runtime's blocking pool, if the release went
    /// off-thread. Kept so the close can OBSERVE that release and bound it: the pool is a thread
    /// budget and not a duration bound, so an unobserved handle cannot tell a release that ran from
    /// one that is still queued - or from one the pool never ran at all.
    master_release: Arc<Mutex<Option<JoinHandle<()>>>>,
    writer: Arc<Mutex<Option<Box<dyn Write + Send>>>>,
    child: Arc<Mutex<Option<ProcessHandle>>>,
    reader_task: Arc<Mutex<Option<ReaderCompletion>>>,
    output_tx: Arc<Mutex<Option<mpsc::Sender<Vec<u8>>>>>,
    worktree_path: Option<PathBuf>,
    vault_principal: Option<String>,
    vault_capability: Option<String>,
    vault_revoked: AtomicBool,
    /// Another daemon serves this session's process now, so its end here is no exit.
    relinquished: AtomicBool,
    reader_finished: Arc<AtomicBool>,
    /// Signalled once right after `reader_finished` is set, so the lifecycle watcher wakes
    /// immediately instead of on its next poll.
    reader_finished_notify: Arc<tokio::sync::Notify>,
    /// Set when this session begins closing, so its reader stops instead of issuing another
    /// blocking read. Deliberately separate from `reader_finished`, which means "the reader thread
    /// has returned" and is consumed by the lifecycle watcher.
    reader_stop_requested: Arc<AtomicBool>,
    /// The reader's own phase (see `PtyReaderPhase`).
    ///
    /// Written by the reader on every transition and read by `reader_holds_no_live_read`, which is
    /// how a handover export learns that a reader blocked in its output send is not reading the
    /// master - the one fact the park flag cannot publish, because a send-blocked reader never
    /// reaches the park point. Also read by tests and failure messages.
    reader_phase: Arc<AtomicU64>,
    reaped: Arc<AtomicBool>,
    /// The signal that ended the child, when its reaped status names one (Unix only; on Windows
    /// a process ends with an exit code alone).
    exit_signal: parking_lot::Mutex<Option<String>>,
    /// How the child ended, recorded when it is reaped.
    observed_exit: Mutex<Option<SessionExit>>,
    /// [`oom_kills`] when this session began. A SIGKILL after it rose is taken for the kernel's: the
    /// count does not name its victims.
    oom_kills_before: Option<u64>,
    /// How the child's exit is observed, registered on first use.
    exit_watch: Mutex<Option<ChildExitWatch>>,
    /// Epoch millis of the last PTY output chunk read from the child (0 = none).
    last_output_at: Arc<AtomicU64>,
    state: Arc<Mutex<PtySessionState>>,
    cols: Arc<Mutex<u16>>,
    rows: Arc<Mutex<u16>>,
    output_hub: Arc<RwLock<Option<Arc<TerminalOutputHub>>>>,
    exit_status: RwLock<Option<crate::output_hub::ExitStatusSlot>>,
    pause_requested: Arc<AtomicBool>,
    reader_paused: Arc<AtomicBool>,
    /// Set when a teardown releases a reader parked by `pause_reader`.
    ///
    /// Deliberately NOT `reader_finished`: releasing a parked reader is not the reader's end, and the
    /// close path reads `reader_finished` as proof that the reader thread returned, so writing the
    /// release into that flag let a close pass stage 1 with the reader still parked.
    pause_released: Arc<AtomicBool>,
    reader_park: Arc<(Mutex<()>, parking_lot::Condvar)>,
    /// Chunks the reader has handed to the output channel that the output pump has not yet
    /// published to the hub. A handover snapshot taken while this is non-zero would miss bytes the
    /// reader already took off the master, and the successor's first output would then reuse
    /// their sequence numbers.
    output_in_flight: Arc<AtomicU64>,
    /// Set once an output pump took this session's [OutputPublishAck]; without a pump nothing
    /// publishes, so the export has nothing to wait for.
    publish_ack_attached: AtomicBool,
    /// The TERM grace the close that claimed this session is running, kept at the MAXIMUM over every
    /// close that claimed it.
    ///
    /// The concurrent-close fence has to cover the close it waits on, and that close's grace phase is
    /// a caller parameter rather than a module constant: a fence sized from the waiting call's own
    /// grace is still short whenever the two callers pass different ones, and a 1 s `close_session`
    /// waiting on a 5 s machine close is exactly that case. Empty until a close claims the session.
    close_grace: Arc<Mutex<Option<Duration>>>,
    #[cfg(unix)]
    relinquish_wake: Option<std::os::unix::net::UnixStream>,
    /// Unix, spawned sessions: the write end of the socketpair the reader polls beside the PTY.
    /// A background job that keeps the slave open means the PTY never reports EOF, so without this
    /// a reader waiting in `poll` could never observe `request_reader_stop`, and a teardown that
    /// releases a paused reader of a quiet shell would wait out the whole reader-shutdown bound
    /// for every session a predecessor hands over. Both callers write the same byte: the reader
    /// wakes and re-reads its flags. Kept apart from `relinquish_wake`, whose presence marks an
    /// adopted session as relinquishing.
    #[cfg(unix)]
    reader_wake: Option<std::os::unix::net::UnixStream>,
    /// Unix: the EOF-on-drop switch of this session's [PtyInputWriter]. Cleared before a session
    /// another daemon still serves is let go, so dropping the writer here never sends EOF to that
    /// daemon's child. `None` on Windows, whose ConPTY writer is portable-pty's own.
    writer_eof: Option<Arc<AtomicBool>>,
}

/// Unix PTY input writer owned by Ferryx, used instead of portable-pty's `take_writer` writer.
///
/// portable-pty's unix writer sends `\n` + VEOF to the terminal whenever it is dropped, with no way
/// to opt out. That is right for a close, and wrong for a session given to another daemon: a
/// candidate relinquishing an aborted adoption (or a predecessor dropping a committed session)
/// would end the shell the other daemon still serves. run-q08 Q08 lost its local session exactly
/// this way after two aborted handovers. This writer keeps the same EOF on drop by default (same
/// tcgetattr/VEOF rule, same open file description as the master), and lets the session switch
/// it off for a relinquish.
#[cfg(unix)]
pub struct PtyInputWriter {
    file: std::fs::File,
    eof_on_drop: Arc<AtomicBool>,
}

#[cfg(unix)]
impl PtyInputWriter {
    /// A writer on a duplicate of `raw` (the master), plus its EOF-on-drop switch.
    pub fn from_master_fd(raw: std::os::fd::RawFd) -> Result<(Self, Arc<AtomicBool>), PtyError> {
        use std::os::fd::FromRawFd;
        let dup = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(PtyError::IoError(
                std::io::Error::last_os_error().to_string(),
            ));
        }
        let eof_on_drop = Arc::new(AtomicBool::new(true));
        let file = unsafe { std::fs::File::from_raw_fd(dup) };
        Ok((
            Self {
                file,
                eof_on_drop: Arc::clone(&eof_on_drop),
            },
            eof_on_drop,
        ))
    }
}

#[cfg(unix)]
impl Write for PtyInputWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.file.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

#[cfg(unix)]
impl Drop for PtyInputWriter {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        if !self.eof_on_drop.load(Ordering::Acquire) {
            return;
        }
        // portable-pty unix.rs UnixMasterWriter::drop: EOF is only interpreted after a newline.
        let mut termios: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(self.file.as_raw_fd(), &mut termios) } == 0 {
            let eot = termios.c_cc[libc::VEOF];
            if eot != 0 {
                let _ = self.file.write_all(&[b'\n', eot]);
            }
        }
    }
}

fn record_output_millis(target: &AtomicU64) {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    target.store(millis, Ordering::Relaxed);
}

fn last_output_age_from(last_output_millis: u64) -> Option<u64> {
    if last_output_millis == 0 {
        return None;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(last_output_millis);
    Some(now.saturating_sub(last_output_millis))
}

/// Outcome of a token-bounded write that did not complete.
#[derive(Debug)]
pub enum InputStop {
    /// The token fired at an await point; `bytes_written` bytes of this call were accepted.
    Cancelled {
        bytes_written: usize,
    },
    Failed(PtyError),
}

/// Internal stop reason inside the bounded write loop.
#[cfg(any(unix, windows))]
enum WriteStop {
    Cancelled,
    Io(PtyError),
}

#[cfg(any(unix, windows))]
impl From<PtyError> for WriteStop {
    fn from(error: PtyError) -> Self {
        Self::Io(error)
    }
}

/// Awaits `fut` unless `cancel` fires first. Only ever wraps a wait (gate, writability,
/// retry pause), so a cancellation never tears a syscall and the byte count stays exact.
#[cfg(any(unix, windows))]
async fn until_cancelled<F: std::future::Future>(
    cancel: Option<&tokio_util::sync::CancellationToken>,
    fut: F,
) -> Result<F::Output, WriteStop> {
    match cancel {
        None => Ok(fut.await),
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => Err(WriteStop::Cancelled),
            out = fut => Ok(out),
        },
    }
}

/// The slave device path of a pty master: ptsname_r where the platform has it, and
/// ptsname under a process-wide lock elsewhere (macOS has no ptsname_r before 13.4).
#[cfg(unix)]
fn slave_path_of_master(fd: std::os::fd::RawFd) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let mut buf = vec![0 as libc::c_char; 128];
        // SAFETY: `buf` is writable for its length; ptsname_r NUL-terminates on success.
        if unsafe { libc::ptsname_r(fd, buf.as_mut_ptr(), buf.len()) } != 0 {
            return None;
        }
        // SAFETY: success guarantees a NUL-terminated string inside `buf`.
        let name = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes())))
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        static PTSNAME: Mutex<()> = parking_lot::const_mutex(());
        let _guard = PTSNAME.lock();
        // SAFETY: ptsname returns a static buffer; the lock serializes every caller here.
        let name = unsafe { libc::ptsname(fd) };
        if name.is_null() {
            return None;
        }
        // SAFETY: non-null ptsname results are NUL-terminated.
        let name = unsafe { std::ffi::CStr::from_ptr(name) };
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes())))
    }
}

/// Signals first and discards pending input only once the signal is delivered, the order the
/// line discipline itself uses. A refused signal (EPERM for a privileged foreground group)
/// leaves the user's pending input untouched. A failed flush after a delivered signal is only
/// logged: the interrupt reached the program, which is what the user asked for.
#[cfg(unix)]
fn signal_then_flush(
    noflsh: bool,
    signal: impl FnOnce() -> std::io::Result<()>,
    flush: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    signal()?;
    if !noflsh {
        if let Err(error) = flush() {
            tracing::warn!(%error, "pending tty input was not discarded after a delivered signal");
        }
    }
    Ok(())
}

/// Cheap prefilter before any tty syscall: signal characters are control bytes, so a frame
/// ending in a printable byte (most keystrokes and every paste chunk of text) can never be one.
#[cfg(unix)]
fn could_be_signal_frame(frame: &[u8]) -> bool {
    matches!(frame.last(), Some(&byte) if byte < 0x20 || byte == 0x7f)
}

/// The signal the tty line discipline raises for `frame`, or None. Only a frame ending in an
/// enabled signal character (VINTR, VQUIT, VSUSP under ISIG) qualifies, and only when the kernel
/// result is reproducible without queueing anything: bytes in front of the character would be
/// flushed along with the full queue unless NOFLSH keeps them, and a full queue cannot keep them.
#[cfg(unix)]
fn signal_for_frame(frame: &[u8], lflag: libc::tcflag_t, cc: &[libc::cc_t]) -> Option<libc::c_int> {
    if lflag & libc::ISIG == 0 {
        return None;
    }
    let signal_of = |byte: u8| {
        if byte == 0 || byte == 0xff {
            return None; // _POSIX_VDISABLE on Linux and macOS respectively.
        }
        [
            (libc::VINTR, libc::SIGINT),
            (libc::VQUIT, libc::SIGQUIT),
            (libc::VSUSP, libc::SIGTSTP),
        ]
        .into_iter()
        .find(|(index, _)| cc.get(*index) == Some(&byte))
        .map(|(_, signal)| signal)
    };
    let (&last, prefix) = frame.split_last()?;
    let signal = signal_of(last)?;
    if prefix.iter().any(|&byte| signal_of(byte).is_some()) {
        return None;
    }
    if !prefix.is_empty() && lflag & libc::NOFLSH != 0 {
        return None;
    }
    Some(signal)
}

impl PtySession {
    /// Build a session and start its reader.
    ///
    /// Fallible because the reader may need an OS thread (Windows, or the unix fallback when the
    /// reactor cannot take the session, see `pty_reader`): under descriptor or thread pressure
    /// `pthread_create` fails with EAGAIN, and a session whose reader never started is one whose
    /// output nobody can deliver. Reporting it here is what lets the spawn path fail cleanly instead
    /// of panicking on a host that is already out of resources.
    pub fn new(config: PtySessionConfig) -> Result<Self, PtyError> {
        // Kills and reaps the child unless the session takes it over at the very end of this
        // function. The caller's own guard only covers the window before this call; from here on
        // the guard is what makes both the `Err` path *and* an unwind inside `new` leave no
        // untracked pane process behind, because `Box<dyn Child>` has no `Drop` that would.
        struct ChildReapGuard(Option<Box<dyn Child + Send + Sync>>);
        impl ChildReapGuard {
            fn take(&mut self) -> Box<dyn Child + Send + Sync> {
                self.0.take().expect("pane child is handed over once")
            }
        }
        impl Drop for ChildReapGuard {
            fn drop(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        let mut child_guard = ChildReapGuard(Some(config.child));
        let reader_interrupt = Arc::new(Mutex::new(config.reader_interrupt));
        let output_tx = Arc::new(Mutex::new(Some(config.tx)));
        let reader_tx = output_tx
            .lock()
            .as_ref()
            .expect("output sender must exist while starting reader")
            .clone();
        let reader = config.reader;
        let writer_eof = config.writer_eof;
        #[cfg(unix)]
        let reader_poll = {
            use std::os::fd::AsFd;
            config
                .input
                .get_ref()
                .as_fd()
                .try_clone_to_owned()
                .expect("duplicate PTY poll descriptor")
        };
        #[cfg(unix)]
        let (reader_wake_read, reader_wake) = match std::os::unix::net::UnixStream::pair() {
            // Non-blocking write end: a wake that finds the buffer full has nothing left to add.
            // The read end is non-blocking too, so the READER can drain its own byte: a pause now
            // wakes the reader and lets it park and later resume, and a byte left in the socket
            // would keep the fd readable forever, turning every later poll into an instant return
            // and the reader into a full-speed spin.
            Ok((read, write)) => {
                let _ = read.set_nonblocking(true);
                (Some(read), write.set_nonblocking(true).ok().map(|()| write))
            }
            Err(error) => {
                tracing::warn!(%error, "PTY reader wake socketpair unavailable; stop waits for output");
                (None, None)
            }
        };
        let reader_finished = Arc::new(AtomicBool::new(false));
        let reader_finished_notify = Arc::new(tokio::sync::Notify::new());
        let reader_stop_requested = Arc::new(AtomicBool::new(false));
        let last_output_at = Arc::new(AtomicU64::new(0));
        let pause_requested = Arc::new(AtomicBool::new(false));
        let reader_paused = Arc::new(AtomicBool::new(false));
        let pause_released = Arc::new(AtomicBool::new(false));
        let reader_park = Arc::new((Mutex::new(()), parking_lot::Condvar::new()));
        let reader_phase = Arc::new(AtomicU64::new(PtyReaderPhase::Starting.as_raw()));
        let output_in_flight = Arc::new(AtomicU64::new(0));
        // Never a thread of the runtime's blocking pool: a reader lives as long as its session, and
        // a pool thread held that way is one the close path's own blocking work - the master
        // release above all - would queue behind (see `pty_reader` for where it does run).
        let (reader_done_tx, reader_done_rx) = tokio::sync::oneshot::channel::<()>();
        let reader_loop = pty_reader::ReaderLoop {
            reader,
            tx: reader_tx,
            session_id: config.id.clone(),
            label: "PTY reader",
            stop_requested: Arc::clone(&reader_stop_requested),
            pause_requested: Arc::clone(&pause_requested),
            paused: Arc::clone(&reader_paused),
            pause_released: Arc::clone(&pause_released),
            park: Arc::clone(&reader_park),
            phase: Arc::clone(&reader_phase),
            in_flight: Arc::clone(&output_in_flight),
            last_output_at: Arc::clone(&last_output_at),
            finished: Arc::clone(&reader_finished),
            finished_notify: Arc::clone(&reader_finished_notify),
            done_tx: reader_done_tx,
            #[cfg(unix)]
            poll_fd: reader_poll,
            #[cfg(unix)]
            wake: reader_wake_read,
        };
        if let Err(error) = reader_loop.start("ferryx-pty-reader") {
            // The child is already running and no reader will ever drain it, so kill and reap it
            // here: returning the error while merely dropping the handle would leave an
            // untracked pane process behind for the life of the daemon. `child_guard` does exactly
            // that on drop, which is why this path needs no explicit kill.
            return Err(PtyError::IoError(format!(
                "Failed to start the PTY reader: {error}"
            )));
        }
        let reader_task = reader_done_rx;

        Ok(Self {
            input: config.input,
            input_gate: tokio::sync::Mutex::new(()),
            id: config.id,
            #[cfg(unix)]
            relinquish_wake: None,
            #[cfg(unix)]
            reader_wake,
            writer_eof,
            incarnation: config.incarnation,
            suspension_receipt: Mutex::new(None),
            master: Arc::new(Mutex::new(Some(config.master))),
            reader_interrupt,
            master_release: Arc::new(Mutex::new(None)),
            writer: Arc::new(Mutex::new(Some(config.writer))),
            child: Arc::new(Mutex::new(Some(ProcessHandle::Spawned(child_guard.take())))),
            reader_task: Arc::new(Mutex::new(Some(reader_task))),
            output_tx,
            worktree_path: config.worktree_path,
            vault_principal: config.vault_principal,
            vault_capability: config.vault_capability,
            vault_revoked: AtomicBool::new(false),
            relinquished: AtomicBool::new(false),
            reader_finished,
            reader_finished_notify,
            reader_stop_requested,
            reader_phase,
            last_output_at,
            reaped: Arc::new(AtomicBool::new(false)),
            exit_signal: parking_lot::Mutex::new(None),
            observed_exit: Mutex::new(None),
            oom_kills_before: oom_kills(),
            exit_watch: Mutex::new(None),
            state: Arc::new(Mutex::new(PtySessionState::Starting)),
            cols: Arc::new(Mutex::new(config.cols)),
            rows: Arc::new(Mutex::new(config.rows)),
            output_hub: Arc::new(RwLock::new(None)),
            exit_status: RwLock::new(None),
            pause_requested,
            reader_paused,
            pause_released,
            reader_park,
            output_in_flight,
            publish_ack_attached: AtomicBool::new(false),
            close_grace: Arc::new(Mutex::new(None)),
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn incarnation(&self) -> Option<&str> {
        self.incarnation.as_deref()
    }

    #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
    pub fn qa_owned_identity(&self) -> Result<super::qa_liveness::OwnedProcessIdentity, String> {
        let mut slot = self.child.lock();
        let Some(ProcessHandle::Spawned(child)) = slot.as_mut() else {
            return Err("session has no live Ferryx-owned child".into());
        };
        let pid = child
            .process_id()
            .ok_or_else(|| "owned child PID unavailable".to_string())?;
        let incarnation = self
            .incarnation
            .clone()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "PTY incarnation unavailable".to_string())?;
        match child.try_wait().map_err(|error| error.to_string())? {
            Some(_) => return Err("owned child already exited".into()),
            None => {}
        }
        let identity = super::qa_liveness::capture_owned_identity(pid)?;
        if child.process_id() != Some(pid)
            || self.incarnation.as_deref() != Some(incarnation.as_str())
            || child
                .try_wait()
                .map_err(|error| error.to_string())?
                .is_some()
        {
            return Err("owned child identity changed during capture".into());
        }
        Ok(super::qa_liveness::OwnedProcessIdentity {
            pid,
            incarnation,
            executable: identity.executable,
            process_start: identity.process_start,
        })
    }

    pub fn set_suspension_receipt(&self, receipt: Option<super::ActuationReceipt>) {
        *self.suspension_receipt.lock() = receipt
            .filter(|receipt| {
                receipt.source == super::SuspensionSource::FerryxOwned
                    && self.pid() == Some(receipt.pid)
                    && self.incarnation() == Some(receipt.incarnation.as_str())
            })
            .map(|receipt| SuspensionReceiptWire {
                pid: receipt.pid,
                incarnation: receipt.incarnation,
                actuated_at_unix_ms: receipt.actuated_at_unix_ms,
                stop_observed: receipt.stop_observed,
            });
    }

    pub fn suspension_receipt(&self) -> Option<super::ActuationReceipt> {
        self.suspension_receipt
            .lock()
            .as_ref()
            .filter(|receipt| receipt.matches(self.pid(), self.incarnation()))
            .map(SuspensionReceiptWire::receipt)
    }

    /// Blocking kernel identity lookup; callers must use `run_blocking`.
    pub fn suspension_target(&self) -> Result<super::SuspensionTarget, PtyError> {
        let pid = self
            .pid()
            .ok_or_else(|| PtyError::Other("Missing suspension PID".into()))?;
        let incarnation = self
            .incarnation()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| PtyError::Other("Missing PTY incarnation".into()))?
            .to_owned();
        #[cfg(target_os = "linux")]
        let started_at_unix_ms = {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .map_err(|error| PtyError::Other(error.to_string()))?;
            let start = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().nth(19))
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or_else(|| PtyError::Other("Invalid process start ticks".into()))?;
            let boot = std::fs::read_to_string("/proc/stat")
                .map_err(|error| PtyError::Other(error.to_string()))?;
            let boot = boot
                .lines()
                .find_map(|line| line.strip_prefix("btime "))
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or_else(|| PtyError::Other("Invalid kernel boot time".into()))?;
            // SAFETY: sysconf takes a constant selector and no pointers.
            let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
            if ticks <= 0 {
                return Err(PtyError::Other("Invalid kernel clock ticks".into()));
            }
            Some(
                boot.checked_mul(1000)
                    .and_then(|base| {
                        start
                            .checked_mul(1000)
                            .and_then(|elapsed| base.checked_add(elapsed / ticks as u64))
                    })
                    .ok_or_else(|| PtyError::Other("Process start time overflow".into()))?,
            )
        };
        #[cfg(target_os = "macos")]
        let started_at_unix_ms = {
            // SAFETY: proc_bsdinfo is a C POD; the kernel receives its exact size.
            let mut info = unsafe { std::mem::zeroed::<libc::proc_bsdinfo>() };
            let size = std::mem::size_of_val(&info) as i32;
            // SAFETY: info is writable for size bytes for the duration of this call.
            let count = unsafe {
                libc::proc_pidinfo(
                    pid as i32,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    (&mut info as *mut libc::proc_bsdinfo).cast(),
                    size,
                )
            };
            if count != size || info.pbi_pid != pid {
                return Err(PtyError::Other("Cannot verify process start time".into()));
            }
            Some(
                info.pbi_start_tvsec
                    .checked_mul(1_000_000)
                    .and_then(|value| value.checked_add(info.pbi_start_tvusec))
                    .ok_or_else(|| PtyError::Other("Process start time overflow".into()))?
                    / 1000,
            )
        };
        // The delivered Windows/other-platform backend reports UnsupportedPlatform.
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let started_at_unix_ms = None;
        Ok(super::SuspensionTarget {
            pid,
            incarnation,
            started_at_unix_ms,
        })
    }

    /// Milliseconds since the PTY child last produced output, or `None` when no
    /// output has been read yet. Ground truth for auto-suspend decisions: a
    /// working agent keeps writing (spinners, redraws), so recent output must
    /// veto suspension even when a screen classifier mislabels the session idle.
    pub fn last_output_age_ms(&self) -> Option<u64> {
        last_output_age_from(self.last_output_at.load(Ordering::Relaxed))
    }

    pub fn state(&self) -> PtySessionState {
        self.state.lock().clone()
    }

    /// Kernel-observed job-control stop of the session's process. Windows has no queryable
    /// equivalent for `NtSuspendProcess`; callers combine this with the lifecycle registry.
    pub fn process_stopped(&self) -> bool {
        #[cfg(unix)]
        {
            self.pid().is_some_and(process_is_stopped)
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    #[cfg(unix)]
    pub fn raw_master_fd(&self) -> Option<std::os::unix::io::RawFd> {
        self.master.lock().as_ref().and_then(|m| m.as_raw_fd())
    }

    /// The slave tty device this session's master serves, if known. The foreground observer
    /// matches it against each process's controlling terminal.
    #[cfg(unix)]
    pub fn slave_tty_name(&self) -> Option<PathBuf> {
        self.master.lock().as_ref().and_then(|m| m.tty_name())
    }

    #[cfg(unix)]
    pub fn foreground_process_group(&self) -> std::io::Result<Option<u32>> {
        let master = self.master.lock();
        let Some(fd) = master.as_ref().and_then(|m| m.as_raw_fd()) else {
            return Ok(None);
        };
        // Hold the master lock across the syscall so teardown cannot recycle the fd.
        let group = unsafe { libc::tcgetpgrp(fd) };
        if group < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(Some(group as u32))
        }
    }

    pub fn mark_running(&self) {
        let mut state = self.state.lock();
        if matches!(*state, PtySessionState::Starting) {
            *state = PtySessionState::Running;
        }
    }

    /// Takes back [`Self::begin_closing`] for a close refused before the child was killed, so the
    /// surviving session can be used and closed again.
    pub(crate) fn abort_closing(&self) {
        let mut state = self.state.lock();
        if matches!(*state, PtySessionState::Closing) {
            *state = PtySessionState::Running;
        }
    }

    /// Marks the session closing. Deliberately does NOT stop the reader: closing is entered before
    /// the child is signalled, so stopping here would truncate output the process has not written
    /// yet. The stop is requested by the close paths once the process that produced the output is
    /// dead, and by `Drop` when the session is simply let go.
    pub fn begin_closing(&self) -> bool {
        let mut state = self.state.lock();
        match *state {
            PtySessionState::Starting | PtySessionState::Running => {
                *state = PtySessionState::Closing;
                true
            }
            PtySessionState::Closing
            | PtySessionState::Exited { .. }
            | PtySessionState::Failed { .. } => false,
        }
    }

    pub fn mark_exited(&self, exit: SessionExit) {
        *self.state.lock() = PtySessionState::Exited {
            code: exit.code,
            reason: exit.reason,
        };
        self.publish_exit(exit);
    }

    /// Handling the session's end failed with `error`; `reason` is why it was ending.
    pub fn mark_failed(&self, error: impl Into<String>, reason: ExitReason) {
        *self.state.lock() = PtySessionState::Failed {
            reason: error.into(),
        };
        self.publish_exit(SessionExit {
            code: self.observed_exit().code,
            reason,
        });
    }

    /// Every caller closes the output channel after this, so the status is recorded before the
    /// stream ends and the stream's Exit frame can carry it.
    fn publish_exit(&self, exit: SessionExit) {
        if let Some(status) = self.exit_status.read().as_ref() {
            *status.write() = Some(exit);
        }
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.lock().as_ref().and_then(|child| child.pid())
    }

    #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
    pub fn qa_owned_child(&self) -> Result<QaOwnedChild, String> {
        let slot = self.child.lock();
        let Some(ProcessHandle::Spawned(child)) = slot.as_ref() else {
            return Err("creation child is no longer owned".into());
        };
        let pid = child
            .process_id()
            .filter(|pid| *pid > 0)
            .ok_or("spawned child has no PID")?;
        let incarnation = self
            .incarnation
            .as_ref()
            .filter(|value| !value.is_empty())
            .ok_or("spawned child has no incarnation")?
            .clone();
        Ok(QaOwnedChild {
            child: Arc::clone(&self.child),
            pid,
            incarnation,
        })
    }

    /// The shell's own process group. This is what handover records and what lifecycle
    /// signals target. It must never be the terminal's foreground job group
    /// (`tcgetpgrp`): a record holding a job's group makes Close kill only that job and
    /// leave the shell running. The kernel's live answer wins over a recorded group so a
    /// record written by an older daemon (which stored the job group) cannot misdirect.
    pub fn pgid(&self) -> Option<u32> {
        let pid = self.pid();
        #[cfg(unix)]
        {
            if let Some(group) = pid.and_then(live_process_group) {
                return Some(group);
            }
        }
        self.child
            .lock()
            .as_ref()
            .and_then(|child| child.process_group())
            .or(pid)
    }

    /// Park this session's reader, so it stops consuming the master before a successor owns it.
    ///
    /// The flag alone is only half of it. On unix the master is `O_NONBLOCK` (every duplicate of it
    /// shares one open file description, so `F_SETFL` on one dup is seen by all), which means the
    /// reader does not block inside `read` - it gets `EAGAIN` and waits inside `poll`, with `-1` as
    /// the timeout. A reader parked in `poll` does not observe `pause_requested` until the child
    /// happens to print, and after a handover the next thing the child prints is the echo of the
    /// successor's own first write. Writing the wake byte ends that wait immediately, so the loop
    /// reaches its top-of-iteration check and parks without reading.
    ///
    /// This is the unix equivalent of the interrupt handle, not a substitute for one: unix has none
    /// (`MasterPty::interrupt_handle` returns `None` here; only the ConPTY master implements it),
    /// and this is the same wake socketpair `request_reader_stop` already uses - both callers write
    /// the same byte and the reader re-reads its flags. The adopted reader keeps its wake in
    /// `relinquish_wake`, so both slots are tried, exactly as `release_paused_reader` does.
    pub fn pause_reader(&self) {
        self.pause_requested.store(true, Ordering::Release);
        #[cfg(unix)]
        if let Some(wake) = self.relinquish_wake.as_ref().or(self.reader_wake.as_ref()) {
            match std::io::Write::write_all(&mut &*wake, &[1]) {
                Ok(()) => {}
                // A full buffer means a wake is already pending, so the reader cannot miss this one.
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => tracing::warn!(%error, "failed to wake PTY reader for pause"),
            }
        }
    }

    /// Wait, bounded, for the reader to stop being able to consume the master.
    ///
    /// `true` when the reader has parked, when it has already returned, and when it is in a phase
    /// that provably holds no read (see `reader_holds_no_live_read`). A requested STOP is
    /// deliberately not accepted here - the flag says the loop will end, not that the read it may be
    /// inside has returned, and a read in flight is exactly what must not exist when the master is
    /// handed over.
    ///
    /// The wait is on the reader's own park condvar, not a poll: the reader publishes
    /// `reader_paused` under this mutex and notifies, so a park that lands just before this call is
    /// still observed (no missed wake) and the export returns the moment the reader parks instead of
    /// sleeping out an interval.
    pub fn await_reader_parked(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut park = self.reader_park.0.lock();
        loop {
            if self.reader_paused.load(Ordering::Acquire)
                || self.reader_finished.load(Ordering::Acquire)
                || self.reader_holds_no_live_read()
            {
                return true;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            // Timing out is not a verdict: the loop re-reads the flags and decides on them, so a
            // park that lands between the notify and this wait still ends the wait correctly.
            let _ = self.reader_park.1.wait_for(&mut park, deadline - now);
        }
    }

    /// True while the reader is provably stalled holding a chunk it already took off the master.
    ///
    /// `before-send` is the only phase that qualifies, and it is a BLOCKED state rather than a
    /// transient one: the reader has completed its `read`, has the bytes in hand, and is inside
    /// `blocking_send` on a full output channel. It needs a receiver to free a slot before it can
    /// make any progress, so it cannot issue another read while it sits there - which is exactly the
    /// property the handover needs, and exactly the property the park flag cannot publish, because
    /// the pause check is at the top of the loop and this reader never reaches it.
    ///
    /// `after-read` and `after-send` deliberately do NOT qualify even though they also hold an
    /// already-read chunk. They are microsecond-long transitions, not stalls: a reader in either is
    /// about to reach the loop's pause check and park there, so waiting for the park costs nothing
    /// and asks the reader to prove it, instead of inferring it from a snapshot that may already be
    /// stale by the time the export acts on it. `starting` and `before-read` do not qualify for the
    /// stronger reason: a `before-read` reader may be inside the read syscall right now.
    fn reader_holds_no_live_read(&self) -> bool {
        matches!(
            PtyReaderPhase::from_raw(self.reader_phase.load(Ordering::Acquire)),
            PtyReaderPhase::BeforeSend
        )
    }

    /// Lets this session go without ending the shell another daemon still serves: the writer
    /// this daemon drops on close then sends no EOF to the shared terminal.
    pub fn keep_writer_from_sending_eof(&self) {
        if let Some(eof) = &self.writer_eof {
            eof.store(false, Ordering::Release);
        }
    }

    pub fn resume_reader(&self) -> bool {
        let resumed = {
            let _park = self.reader_park.0.lock();
            let resumed = self.pause_requested.swap(false, Ordering::AcqRel);
            self.reader_park.1.notify_all();
            resumed
        };
        // A reactor-driven reader parks on its wake socket, not on the condvar, so the resume is
        // also announced there - after the flag, so the woken reader reads the cleared flag.
        #[cfg(unix)]
        if resumed {
            if let Some(wake) = self.relinquish_wake.as_ref().or(self.reader_wake.as_ref()) {
                match std::io::Write::write_all(&mut &*wake, &[1]) {
                    Ok(()) => {}
                    // A full buffer means a wake is already pending.
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(error) => tracing::warn!(%error, "failed to wake PTY reader for resume"),
                }
            }
        }
        resumed
    }

    pub fn is_reader_paused(&self) -> bool {
        self.reader_paused.load(Ordering::Acquire)
    }

    /// A pause a handover export asked for and nothing has resumed yet.
    pub fn is_pause_requested(&self) -> bool {
        self.pause_requested.load(Ordering::Acquire)
    }

    /// Hands the task that publishes this session's output channel into the hub the ack it calls
    /// after each publish, so a handover export can wait until the hub holds every chunk the reader
    /// already took off the master.
    pub fn take_publish_ack(&self) -> OutputPublishAck {
        self.publish_ack_attached.store(true, Ordering::Release);
        OutputPublishAck {
            in_flight: Arc::clone(&self.output_in_flight),
            park: Arc::clone(&self.reader_park),
        }
    }

    /// Wait, bounded, until every chunk the reader sent has been published to the hub. `true` at
    /// once when no output pump publishes this session, because then nothing would ever publish it.
    ///
    /// The export needs this after the park: a parked reader takes nothing more off the master, but
    /// chunks it sent before parking may still sit in the output channel. A hub snapshot taken then
    /// misses them, the successor's reader starts its sequence where the snapshot ended, and its
    /// first chunks would reuse sequence numbers a client already saw from this daemon.
    pub fn await_output_published(&self, timeout: Duration) -> bool {
        if !self.publish_ack_attached.load(Ordering::Acquire) {
            return true;
        }
        let deadline = std::time::Instant::now() + timeout;
        let mut park = self.reader_park.0.lock();
        loop {
            if self.output_in_flight.load(Ordering::Acquire) == 0 {
                return true;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let _ = self.reader_park.1.wait_for(&mut park, deadline - now);
        }
    }

    /// Record the TERM grace a close is about to run on this session.
    ///
    /// Called before the close claims the session, so the value is published whichever close wins the
    /// race: a concurrent close reads it to size its fence, and keeping the maximum means a later
    /// close's shorter grace can never shrink the bound an earlier, longer one needs. The closing
    /// phase is claimed at most once (`begin_closing`), so the maximum is the grace of that close.
    pub fn note_close_grace(&self, grace: Duration) {
        let mut recorded = self.close_grace.lock();
        *recorded = Some(match *recorded {
            Some(existing) => existing.max(grace),
            None => grace,
        });
    }

    /// The TERM grace the close that claimed this session is running, if one has claimed it.
    ///
    /// `None` until a close records one; a caller that gets `None` still holds the session open and is
    /// about to run a grace phase of its own, so it has nothing to wait on.
    pub fn close_grace(&self) -> Option<Duration> {
        *self.close_grace.lock()
    }

    /// A reader parked by `pause_reader` never reads again on its own, so tearing the session
    /// down must release it, or its blocking thread outlives the session and stalls runtime
    /// shutdown. Only a paused reader is touched, and it exits without reading.
    pub fn release_paused_reader(&self) {
        let _park = self.reader_park.0.lock();
        #[cfg(unix)]
        let relinquishing = self.relinquish_wake.is_some();
        #[cfg(not(unix))]
        let relinquishing = false;
        if !relinquishing && !self.pause_requested.load(Ordering::Acquire) {
            return;
        }
        self.pause_released.store(true, Ordering::Release);
        self.pause_requested.store(false, Ordering::Release);
        self.reader_park.1.notify_all();
        #[cfg(unix)]
        if let Some(wake) = self.relinquish_wake.as_ref().or(self.reader_wake.as_ref()) {
            if let Err(error) = std::io::Write::write_all(&mut &*wake, &[1]) {
                tracing::warn!(%error, "failed to wake relinquished PTY reader");
            }
        }
    }

    /// Stop this session's reader for good.
    ///
    /// Both halves are required, and the park is the half that is easy to miss: a reader parked by
    /// `pause_reader` waits on `pause_released` and no longer observes `reader_finished`, so setting
    /// the flag alone left the thread parked forever while `is_reader_finished()` already reported
    /// true - a close would pass its first stage on that flag without the thread ever ending, and a
    /// parked reader holds the last output sender. Releasing the park here is what makes "stopped"
    /// mean the thread really ends.
    ///
    /// The other half is the same lesson where the reader is NOT parked. `abort()` cannot end a
    /// `spawn_blocking` closure that has already started, so a reader blocked in `read()` needs the
    /// stop request - the flag, and on Windows the retained interrupt that makes the read return - or
    /// the abort ends nothing and only this function's own word said the reader had stopped. That is
    /// also why this no longer sets `reader_finished` itself: the flag means the reader thread
    /// returned, it is set by the reader as its own last act, and `Drop` - the other path that
    /// stops a reader without waiting for a tail - does not set it either.
    pub fn stop_reader(&self) {
        self.request_reader_stop();
        self.release_paused_reader();
        // The completion is dropped rather than aborted: `abort()` never ended a blocking read that
        // had already started, so the stop request above is what ends it, and the thread is its own.
        self.reader_task.lock().take();
    }

    pub fn set_output_hub(&self, hub: Arc<TerminalOutputHub>) {
        // Installed before the lifecycle watcher starts. Output registration may
        // happen after a fast child exits, so it must not clear this lifetime's status.
        *self.exit_status.write() = Some(hub.begin_exit_status(&self.id));
        *self.output_hub.write() = Some(hub);
    }

    pub fn output_hub(&self) -> Option<Arc<TerminalOutputHub>> {
        self.output_hub.read().clone()
    }

    pub fn worktree_path(&self) -> Option<PathBuf> {
        self.worktree_path.clone()
    }

    pub const DEFAULT_PTY_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

    pub fn vault_principal(&self) -> Option<&str> {
        self.vault_principal.as_deref()
    }

    pub fn vault_capability(&self) -> Option<&str> {
        self.vault_capability.as_deref()
    }

    pub fn mark_relinquished(&self) {
        self.relinquished.store(true, Ordering::Release);
    }

    pub fn is_relinquished(&self) -> bool {
        self.relinquished.load(Ordering::Acquire)
    }

    /// Whether a predecessor daemon spawned this session's process and handed it over.
    pub fn is_adopted(&self) -> bool {
        #[cfg(unix)]
        return matches!(*self.child.lock(), Some(ProcessHandle::Adopted(_)));
        #[cfg(not(unix))]
        false
    }

    /// Claims this session's one revocation. Natural exit and explicit close can race, but only
    /// the winner may call the daemon's revoker.
    pub fn claim_vault_revocation(&self) -> bool {
        !self.vault_revoked.swap(true, Ordering::AcqRel)
    }

    pub fn write_input(&self, data: &[u8]) -> Result<(), PtyError> {
        self.write_input_with_deadline(data, Self::DEFAULT_PTY_WRITE_TIMEOUT)
    }

    #[cfg(unix)]
    fn poll_writable_deadline(
        &self,
        start: std::time::Instant,
        deadline: Duration,
    ) -> Result<(), PtyError> {
        use std::os::fd::AsRawFd;
        let elapsed = start.elapsed();
        if elapsed >= deadline {
            return Err(PtyError::IoError("PTY_INPUT_TIMEOUT".into()));
        }
        let remaining_duration = deadline - elapsed;
        let timeout_ms = i32::try_from(remaining_duration.as_millis())
            .unwrap_or(i32::MAX)
            .max(1);

        let mut poll = libc::pollfd {
            fd: self.input.get_ref().as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        let res = unsafe { libc::poll(&mut poll, 1, timeout_ms) };
        if res == 0 {
            return Err(PtyError::IoError("PTY_INPUT_TIMEOUT".into()));
        }
        if res < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                if start.elapsed() >= deadline {
                    return Err(PtyError::IoError("PTY_INPUT_TIMEOUT".into()));
                }
                return Ok(());
            }
            return Err(PtyError::IoError(err.to_string()));
        }
        Ok(())
    }

    pub fn write_input_with_deadline(
        &self,
        data: &[u8],
        deadline: Duration,
    ) -> Result<(), PtyError> {
        let start = std::time::Instant::now();

        let mut writer = self.writer.lock();
        let writer = writer
            .as_mut()
            .ok_or_else(|| PtyError::IoError("PTY writer is closed".into()))?;
        let mut remaining = data;
        while !remaining.is_empty() {
            if start.elapsed() >= deadline {
                return Err(PtyError::IoError("PTY_INPUT_TIMEOUT".into()));
            }
            match writer.write(remaining) {
                Ok(0) => return Err(PtyError::IoError("PTY write returned zero".into())),
                Ok(n) => remaining = &remaining[n..],
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    if start.elapsed() >= deadline {
                        return Err(PtyError::IoError("PTY_INPUT_TIMEOUT".into()));
                    }
                    continue;
                }
                #[cfg(unix)]
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    self.poll_writable_deadline(start, deadline)?;
                }
                Err(e) => return Err(PtyError::IoError(format!("Write failed: {e}"))),
            }
        }
        loop {
            if start.elapsed() >= deadline {
                return Err(PtyError::IoError("PTY_INPUT_TIMEOUT".into()));
            }
            match writer.flush() {
                Ok(()) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    if start.elapsed() >= deadline {
                        return Err(PtyError::IoError("PTY_INPUT_TIMEOUT".into()));
                    }
                    continue;
                }
                #[cfg(unix)]
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    self.poll_writable_deadline(start, deadline)?;
                }
                Err(e) => return Err(PtyError::IoError(format!("Flush failed: {e}"))),
            }
        }
        Ok(())
    }

    /// Test seam: replace the PTY writer so the WouldBlock stall path can be
    /// reproduced without depending on kernel input-queue limits.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_writer_for_test(&self, writer: Box<dyn Write + Send>) {
        *self.writer.lock() = Some(writer);
    }

    /// Cancellation drops the pending readiness future: no worker owns bytes.
    /// Bytes accepted before cancellation cannot be withdrawn from the kernel.
    /// A partial failure must never be retried as a complete frame.
    #[cfg(any(unix, windows))]
    pub async fn write_input_cancellable(&self, data: &[u8]) -> Result<(), PtyError> {
        self.write_input_bounded(data, None, None)
            .await
            .map_err(|stop| match stop {
                InputStop::Failed(error) => error,
                InputStop::Cancelled { bytes_written } => PtyError::InputError {
                    bytes_written,
                    message: "PTY_INPUT_CANCELLED".into(),
                },
            })
    }

    /// The same bounded write, additionally stopped by `cancel` at its next await point (the
    /// input gate, kernel writability, or the Windows retry pause). It never interrupts a
    /// syscall, and adds every accepted byte to `progress` as the kernel takes it, so the count
    /// stays exact even if this future is dropped mid-chunk. A frame the kernel refuses outright
    /// gets the same signal-character handling as any bounded write (see
    /// `signal_char_past_full_queue`).
    #[cfg(any(unix, windows))]
    pub async fn write_input_until(
        &self,
        data: &[u8],
        cancel: &tokio_util::sync::CancellationToken,
        progress: &std::sync::atomic::AtomicU64,
    ) -> Result<(), InputStop> {
        self.write_input_bounded(data, Some(cancel), Some(progress))
            .await
    }

    #[cfg(unix)]
    async fn write_input_bounded(
        &self,
        data: &[u8],
        cancel: Option<&tokio_util::sync::CancellationToken>,
        progress: Option<&std::sync::atomic::AtomicU64>,
    ) -> Result<(), InputStop> {
        use std::os::fd::AsRawFd;
        if data.len() > 65536 {
            return Err(InputStop::Failed(PtyError::InputError {
                bytes_written: 0,
                message: "PTY_INPUT_TOO_LARGE".into(),
            }));
        }
        let mut bytes_written = 0;
        let result: Result<(), WriteStop> =
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let _gate = until_cancelled(cancel, self.input_gate.lock()).await?;
                let mut remaining = data;
                // A signal character the kernel accepts can still sit behind unread input: once the
                // line discipline's queue is full it stops taking bytes, so a 0x03 accepted into the
                // pty buffer is never seen as a signal. With input already pending, do now what the
                // line discipline does on receipt.
                if could_be_signal_frame(remaining)
                    && self.signal_char_past_full_queue(remaining, false)?
                {
                    bytes_written += remaining.len();
                    if let Some(progress) = progress {
                        progress.fetch_add(remaining.len() as u64, Ordering::AcqRel);
                    }
                    return Ok(());
                }
                // Write readiness is edge-triggered: after an earlier write was refused, `writable()`
                // waits for the queue to drain, which never happens while nothing reads it. Attempt
                // first, so a full queue shows up as a refused write and a signal character still
                // does what the line discipline would have done.
                match self.try_write_input_now(remaining)? {
                    Some(n) => {
                        bytes_written += n;
                        if let Some(progress) = progress {
                            progress.fetch_add(n as u64, Ordering::AcqRel);
                        }
                        remaining = &remaining[n..];
                    }
                    None => {
                        if self.signal_char_past_full_queue(remaining, true)? {
                            bytes_written += remaining.len();
                            if let Some(progress) = progress {
                                progress.fetch_add(remaining.len() as u64, Ordering::AcqRel);
                            }
                            return Ok(());
                        }
                    }
                }
                while !remaining.is_empty() {
                    let mut ready = until_cancelled(cancel, self.input.writable())
                        .await?
                        .map_err(|e| PtyError::IoError(e.to_string()))?;
                    // Do not wait behind a synchronous legacy writer or closed I/O.
                    let writer = self
                        .writer
                        .try_lock()
                        .ok_or_else(|| PtyError::IoError("PTY_INPUT_BUSY".into()))?;
                    if writer.is_none() {
                        return Err(PtyError::IoError("PTY_INPUT_CLOSED".into()).into());
                    }
                    let state = self.state.lock();
                    if !matches!(*state, PtySessionState::Starting | PtySessionState::Running) {
                        return Err(PtyError::IoError("PTY_INPUT_CLOSED".into()).into());
                    }
                    let result = ready.try_io(|fd| {
                        let n = unsafe {
                            libc::write(
                                fd.get_ref().as_raw_fd(),
                                remaining.as_ptr().cast(),
                                remaining.len(),
                            )
                        };
                        if n < 0 {
                            Err(std::io::Error::last_os_error())
                        } else {
                            Ok(n as usize)
                        }
                    });
                    drop(state);
                    drop(writer);
                    match result {
                        Ok(Ok(0)) => {
                            return Err(PtyError::IoError("PTY write returned zero".into()).into())
                        }
                        Ok(Ok(n)) => {
                            bytes_written += n;
                            if let Some(progress) = progress {
                                progress.fetch_add(n as u64, Ordering::AcqRel);
                            }
                            remaining = &remaining[n..];
                        }
                        Ok(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Ok(Err(e)) => return Err(PtyError::IoError(e.to_string()).into()),
                        // The kernel refused every byte: the tty input queue is full. A signal
                        // character can still do what the line discipline would have done.
                        Err(_) => {
                            if self.signal_char_past_full_queue(remaining, true)? {
                                bytes_written += remaining.len();
                                if let Some(progress) = progress {
                                    progress.fetch_add(remaining.len() as u64, Ordering::AcqRel);
                                }
                                return Ok(());
                            }
                            continue;
                        }
                    }
                }
                Ok::<(), WriteStop>(())
            })
            .await
            .unwrap_or_else(|_| Err(PtyError::IoError("PTY_INPUT_TIMEOUT".into()).into()));
        result.map_err(|stop| match stop {
            WriteStop::Cancelled => InputStop::Cancelled { bytes_written },
            WriteStop::Io(error) => InputStop::Failed(PtyError::InputError {
                bytes_written,
                message: error.to_string(),
            }),
        })
    }

    /// One nonblocking write attempt, without waiting for readiness: Some(accepted bytes), or
    /// None when the kernel refused every byte. An interrupted call is retried.
    #[cfg(unix)]
    fn try_write_input_now(&self, data: &[u8]) -> Result<Option<usize>, PtyError> {
        use std::os::fd::AsRawFd;
        if data.is_empty() {
            return Ok(Some(0));
        }
        let writer = self
            .writer
            .try_lock()
            .ok_or_else(|| PtyError::IoError("PTY_INPUT_BUSY".into()))?;
        if writer.is_none() {
            return Err(PtyError::IoError("PTY_INPUT_CLOSED".into()));
        }
        let state = self.state.lock();
        if !matches!(*state, PtySessionState::Starting | PtySessionState::Running) {
            return Err(PtyError::IoError("PTY_INPUT_CLOSED".into()));
        }
        let (n, error) = loop {
            // SAFETY: `data` is valid for its length; the session owns the nonblocking master fd.
            let n = unsafe {
                libc::write(
                    self.input.get_ref().as_raw_fd(),
                    data.as_ptr().cast(),
                    data.len(),
                )
            };
            let error = (n < 0).then(std::io::Error::last_os_error);
            if !matches!(&error, Some(e) if e.kind() == std::io::ErrorKind::Interrupted) {
                break (n, error);
            }
        };
        drop(state);
        drop(writer);
        if n > 0 {
            return Ok(Some(n as usize));
        }
        if n == 0 {
            return Err(PtyError::IoError("PTY write returned zero".into()));
        }
        let error = error.unwrap_or_else(std::io::Error::last_os_error);
        match error.kind() {
            std::io::ErrorKind::WouldBlock => Ok(None),
            _ => Err(PtyError::IoError(error.to_string())),
        }
    }

    /// When the tty input queue is full the kernel cannot receive a signal character, so the
    /// foreground program never gets the interrupt the user typed. This performs exactly what the
    /// line discipline would have done on receiving it: signal the foreground process group, then
    /// flush pending input (unless NOFLSH). It acts when `refused` (the kernel refused the frame
    /// outright) or when unread input is already queued on the slave: measured on Linux, a full
    /// line-discipline queue stops consuming the pty buffer, so a signal byte the master accepts
    /// behind it is never processed, while poll readiness keeps reporting the master writable.
    /// With nothing pending the frame is written and the kernel handles it itself. It acts only
    /// when the current termios makes the frame a signal; otherwise the frame keeps waiting and a
    /// still-full queue fails honestly within its bound. A foreground group that is already gone
    /// is not an error: the frame is then written as ordinary input. Echo of ^C is not emulated.
    #[cfg(unix)]
    fn signal_char_past_full_queue(&self, frame: &[u8], refused: bool) -> Result<bool, PtyError> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        // The program's line discipline settings live on the slave side. On Linux a master's own
        // termios is separate (ISIG off), so it must not be used to decide the frame's meaning.
        let Some(slave_path) = self.master.lock().as_ref().and_then(|m| m.tty_name()) else {
            return Ok(false);
        };
        let Ok(slave) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(&slave_path)
        else {
            return Ok(false);
        };
        let mut termios: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `slave` is an open tty fd; tcgetattr fills the zeroed termios.
        if unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut termios) } != 0 {
            return Ok(false);
        }
        let Some(signal) = signal_for_frame(frame, termios.c_lflag, &termios.c_cc) else {
            return Ok(false);
        };
        if !refused {
            let mut pending: libc::c_int = 0;
            // SAFETY: `slave` is an open tty fd; FIONREAD writes one c_int.
            if unsafe { libc::ioctl(slave.as_raw_fd(), libc::FIONREAD, &mut pending) } != 0
                || pending <= 0
            {
                return Ok(false);
            }
        }
        if !matches!(
            *self.state.lock(),
            PtySessionState::Starting | PtySessionState::Running
        ) {
            return Ok(false);
        }
        let Some(group) = self
            .foreground_process_group()
            .map_err(|e| PtyError::IoError(e.to_string()))?
        else {
            return Ok(false);
        };
        if group == 0 {
            return Ok(false);
        }
        let delivered = signal_then_flush(
            termios.c_lflag & libc::NOFLSH != 0,
            || {
                // SAFETY: plain syscall; `group` is the terminal's foreground process group.
                if unsafe { libc::killpg(group as libc::pid_t, signal) } == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            },
            || {
                // SAFETY: `slave` is an open tty fd for the duration of the call.
                if unsafe { libc::tcflush(slave.as_raw_fd(), libc::TCIFLUSH) } == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            },
        );
        match delivered {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return Ok(false),
            Err(error) => return Err(PtyError::IoError(error.to_string())),
        }
        tracing::info!(session_id = %self.id, signal, "signal character delivered past a full tty input queue");
        Ok(true)
    }

    #[cfg(windows)]
    async fn write_input_bounded(
        &self,
        data: &[u8],
        cancel: Option<&tokio_util::sync::CancellationToken>,
        progress: Option<&std::sync::atomic::AtomicU64>,
    ) -> Result<(), InputStop> {
        if data.len() > 65536 {
            return Err(InputStop::Failed(PtyError::InputError {
                bytes_written: 0,
                message: "PTY_INPUT_TOO_LARGE".into(),
            }));
        }
        let mut bytes_written = 0;
        let result: Result<(), WriteStop> =
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let _gate = until_cancelled(cancel, self.input_gate.lock()).await?;
                if self.writer.try_lock().is_none_or(|w| w.is_none()) {
                    return Err(PtyError::IoError("PTY_INPUT_BUSY_OR_CLOSED".into()).into());
                }
                let mut bytes = data;
                while !bytes.is_empty() {
                    let n = self.write_input_slice(bytes)?;
                    if n == 0 {
                        until_cancelled(
                            cancel,
                            tokio::time::sleep(std::time::Duration::from_millis(1)),
                        )
                        .await?;
                    } else {
                        bytes_written += n;
                        if let Some(progress) = progress {
                            progress.fetch_add(n as u64, Ordering::AcqRel);
                        }
                        bytes = &bytes[n..];
                    }
                }
                Ok::<(), WriteStop>(())
            })
            .await
            .unwrap_or_else(|_| Err(PtyError::IoError("PTY_INPUT_TIMEOUT".into()).into()));
        result.map_err(|stop| match stop {
            WriteStop::Cancelled => InputStop::Cancelled { bytes_written },
            WriteStop::Io(error) => InputStop::Failed(PtyError::InputError {
                bytes_written,
                message: error.to_string(),
            }),
        })
    }

    /// One synchronous pump iteration for the Windows ConPTY input path. Every
    /// lock is acquired and released inside this plain frame, so no guard or
    /// raw-handle-bearing input value is ever live across the caller's await
    /// point: the ConPTY input type made the surrounding async block !Send and
    /// broke the axum WebSocket upgrade future.
    #[cfg(windows)]
    fn write_input_slice(&self, bytes: &[u8]) -> Result<usize, PtyError> {
        let writer = self
            .writer
            .try_lock()
            .ok_or_else(|| PtyError::IoError("PTY_INPUT_BUSY".into()))?;
        let state = self.state.lock();
        if writer.is_none()
            || !matches!(*state, PtySessionState::Starting | PtySessionState::Running)
        {
            return Err(PtyError::IoError("PTY_INPUT_CLOSED".into()));
        }
        self.input
            .try_write(bytes)
            .map_err(|e| PtyError::IoError(e.to_string()))
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), PtyError> {
        let size = PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        };
        let master = self.master.lock();
        let master = master
            .as_ref()
            .ok_or_else(|| PtyError::ResizeError("PTY master is closed".into()))?;
        master
            .resize(size)
            .map_err(|e| PtyError::ResizeError(format!("Resize failed: {e}")))?;
        *self.cols.lock() = cols;
        *self.rows.lock() = rows;
        Ok(())
    }

    pub fn get_size(&self) -> (u16, u16) {
        (*self.cols.lock(), *self.rows.lock())
    }

    pub fn kill(&self) -> Result<(), PtyError> {
        let mut child = self.child.lock();
        let Some(child) = child.as_mut() else {
            return Ok(());
        };
        child.kill()
    }

    #[cfg(unix)]
    pub fn signal(&self, signal: TerminalSignal) -> Result<(), PtyError> {
        if signal == TerminalSignal::Interrupt {
            // A literal VINTR byte goes through the PTY line discipline, which directs
            // SIGINT to the terminal's current foreground process group.
            return self.write_input(&[0x03]);
        }

        let pid = self
            .pid()
            .ok_or_else(|| PtyError::KillError("PID not available for signal".into()))?;
        let sig = match signal {
            TerminalSignal::Interrupt => libc::SIGINT,
            TerminalSignal::Terminate => libc::SIGTERM,
            TerminalSignal::Kill => libc::SIGKILL,
            TerminalSignal::Stop => libc::SIGSTOP,
            TerminalSignal::Continue => libc::SIGCONT,
        };

        // portable-pty creates the child as the PTY session/process-group leader on Unix.
        // Addressing the negative group signals the shell's whole process group rather
        // than only the shell process.
        let shell_group = self.pgid().unwrap_or(pid);
        let terminating = matches!(signal, TerminalSignal::Terminate | TerminalSignal::Kill);
        // Termination must also reach a job that currently owns the terminal from its own
        // group (job control puts every foreground job in a separate group). Read it before
        // signalling, while the shell still holds the terminal.
        let foreground_group = if terminating {
            self.foreground_process_group()
                .ok()
                .flatten()
                .filter(|group| *group > 1 && *group != shell_group)
        } else {
            None
        };
        // ...and every other job of the shell's terminal session: background and disowned jobs
        // sit in groups of their own that neither of the two above reaches. Read from the process
        // table while the shell, which leads the session, is still alive.
        let session_groups = if signal == TerminalSignal::Terminate {
            session_process_groups(pid)
        } else {
            Vec::new()
        };
        let other_groups = || {
            foreground_group
                .into_iter()
                .chain(session_groups.iter().copied())
                .filter(move |group| *group != shell_group)
        };

        let mut delivered = false;
        if signal == TerminalSignal::Terminate {
            // SIGHUP first, as a terminal emulator does when its window closes: an interactive shell
            // ignores SIGTERM, but exits on SIGHUP and forwards it to each of its jobs. Every group
            // of the session gets it directly too, which covers jobs the shell no longer tracks.
            delivered |= unsafe { libc::kill(-(shell_group as i32), libc::SIGHUP) } == 0;
            for group in other_groups() {
                delivered |= unsafe { libc::kill(-(group as i32), libc::SIGHUP) } == 0;
            }

            // Preserve background work that explicitly ignored terminal hangup (the common `nohup`
            // contract). Only the shell and its foreground group receive TERM; all session groups
            // remain covered by the mandatory KILL escalation if the pane closes.
            delivered |= unsafe { libc::kill(-(shell_group as i32), sig) } == 0
                || unsafe { libc::kill(pid as i32, sig) } == 0;
            if let Some(group) = foreground_group {
                delivered |= unsafe { libc::kill(-(group as i32), sig) } == 0;
            }
        } else {
            delivered |= unsafe { libc::kill(-(shell_group as i32), sig) } == 0
                // Fallback to direct PID if process group signaling failed
                || unsafe { libc::kill(pid as i32, sig) } == 0;
            for group in other_groups() {
                delivered |= unsafe { libc::kill(-(group as i32), sig) } == 0;
            }
        }
        if delivered {
            return Ok(());
        }

        Err(PtyError::KillError(format!(
            "Failed to send signal {signal:?} to process group {pid}: {}",
            std::io::Error::last_os_error()
        )))
    }

    #[cfg(not(unix))]
    pub fn signal(&self, signal: TerminalSignal) -> Result<(), PtyError> {
        match signal {
            TerminalSignal::Interrupt => self.write_input(&[0x03]),
            TerminalSignal::Terminate | TerminalSignal::Kill => self.kill(),
            #[cfg(windows)]
            TerminalSignal::Stop => {
                let pid = self
                    .pid()
                    .ok_or_else(|| PtyError::KillError("PID not available for signal".into()))?;
                windows_suspend::suspend_process(pid).map_err(PtyError::Other)
            }
            #[cfg(windows)]
            TerminalSignal::Continue => {
                let pid = self
                    .pid()
                    .ok_or_else(|| PtyError::KillError("PID not available for signal".into()))?;
                windows_suspend::resume_process(pid).map_err(PtyError::Other)
            }
            #[cfg(not(windows))]
            TerminalSignal::Stop | TerminalSignal::Continue => Err(PtyError::Other(
                "Process suspend/resume is not supported on this platform".into(),
            )),
        }
    }

    /// Records how the child whose status was just read ended, and returns its code.
    fn observe_exit(&self, status: &portable_pty::ExitStatus) -> i32 {
        let code = status.exit_code() as i32;
        let signal = status.signal_number();
        let oom_killed = signal == Some(9)
            && self
                .oom_kills_before
                .is_some_and(|before| oom_kills().is_some_and(|now| now > before));
        *self.exit_signal.lock() = status.signal().map(str::to_owned);
        *self.observed_exit.lock() = Some(SessionExit {
            code: Some(code),
            reason: classify_exit(code, signal, oom_killed),
        });
        code
    }

    /// How the child ended: as read when it was reaped, or as the session's predecessor left it.
    pub(crate) fn observed_exit(&self) -> SessionExit {
        let observed = *self.observed_exit.lock();
        observed.unwrap_or_else(|| match self.state() {
            PtySessionState::Exited { code, reason } => SessionExit { code, reason },
            _ => SessionExit {
                code: None,
                reason: ExitReason::Unknown,
            },
        })
    }

    pub fn poll_exit_code(&self) -> Result<Option<i32>, PtyError> {
        let mut child_slot = self.child.lock();
        let Some(process) = child_slot.as_mut() else {
            return Ok(self.observed_exit().code);
        };

        match process {
            ProcessHandle::Spawned(child) => {
                let status = child
                    .try_wait()
                    .map_err(|e| PtyError::Other(format!("try_wait failed: {e}")))?;
                let Some(status) = status else {
                    return Ok(None);
                };

                let code = self.observe_exit(&status);
                child_slot.take();
                self.reaped.store(true, Ordering::Release);
                Ok(Some(code))
            }
            #[cfg(unix)]
            ProcessHandle::Adopted(adopted) => {
                let Some(status) = adopted.try_wait() else {
                    return Ok(None);
                };
                child_slot.take();
                let code = self.observe_adopted_exit(status);
                self.reaped.store(true, Ordering::Release);
                Ok(code)
            }
        }
    }

    /// Records how an adopted child that ended with `status` ended, and returns its code. Without a
    /// status it is the code the predecessor recorded, or else unknown, never a success.
    #[cfg(unix)]
    fn observe_adopted_exit(&self, status: Option<portable_pty::ExitStatus>) -> Option<i32> {
        if let Some(status) = status {
            return Some(self.observe_exit(&status));
        }
        let mut exit = self.observed_exit();
        if exit.reason == ExitReason::Unknown {
            exit.reason = ExitReason::Handover;
        }
        *self.observed_exit.lock() = Some(exit);
        exit.code
    }

    #[cfg(any(all(test, unix), feature = "test-support"))]
    pub fn wait_and_reap(&self) -> Result<Option<i32>, PtyError> {
        let mut child_slot = self.child.lock();
        let Some(mut process) = child_slot.take() else {
            return Ok(self.observed_exit().code);
        };

        let result = match &mut process {
            ProcessHandle::Spawned(child) => child
                .wait()
                .map(|status| Some(self.observe_exit(&status)))
                .map_err(|e| PtyError::Other(format!("wait failed: {e}"))),
            #[cfg(unix)]
            ProcessHandle::Adopted(adopted) => {
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
                let status = loop {
                    match adopted.try_wait() {
                        Some(status) => break status,
                        None if std::time::Instant::now() >= deadline => break None,
                        None => std::thread::sleep(std::time::Duration::from_millis(20)),
                    }
                };
                Ok(self.observe_adopted_exit(status))
            }
        };
        self.reaped.store(true, Ordering::Release);
        result
    }

    pub fn is_alive(&self) -> bool {
        matches!(self.poll_exit_code(), Ok(None)) && !self.is_reaped()
    }

    /// The signal that ended the reaped child, when its status named one.
    pub fn exit_signal(&self) -> Option<String> {
        self.exit_signal.lock().clone()
    }

    /// The exit observation for this session's child, registered once and shared by every waiter.
    /// Registered under the child lock while the child is unreaped, so its PID cannot be reused.
    pub fn child_exit_watch(&self) -> ChildExitWatch {
        use ferryx_foundation::util::process_exit::{ExitObservation, ExitWatch};
        let mut slot = self.exit_watch.lock();
        if let Some(watch) = slot.as_ref() {
            return watch.clone();
        }
        let child = self.child.lock();
        let watch = match child.as_ref().and_then(ProcessHandle::pid) {
            None => ChildExitWatch::Poll,
            Some(pid) => match ExitWatch::observe(pid) {
                Ok(ExitObservation::Watch(watch)) => ChildExitWatch::Event(Arc::new(watch)),
                Ok(ExitObservation::Exited) => ChildExitWatch::Exited,
                Ok(ExitObservation::Unsupported) => ChildExitWatch::Poll,
                Err(error) => {
                    tracing::warn!(session_id = %self.id, pid, %error, "PTY child exit watch unavailable; polling");
                    ChildExitWatch::Poll
                }
            },
        };
        drop(child);
        *slot = Some(watch.clone());
        watch
    }

    /// A sender on this session's output channel, for awaiting `closed()`; `None` once closed.
    pub fn output_sender(&self) -> Option<mpsc::Sender<Vec<u8>>> {
        self.output_tx.lock().clone()
    }

    pub fn is_reaped(&self) -> bool {
        self.reaped.load(Ordering::Acquire)
    }

    /// A child a predecessor daemon spawned: this daemon is not its parent and cannot reap it,
    /// so its status comes from the kernel's exit report or not at all.
    #[cfg(unix)]
    pub(crate) fn is_adopted(&self) -> bool {
        matches!(
            self.child.lock().as_ref(),
            Some(ProcessHandle::Adopted(_))
        )
    }

    pub fn is_reader_finished(&self) -> bool {
        self.reader_finished.load(Ordering::Acquire)
    }

    /// Woken, for every waiter registered at that moment, after the reader thread has set
    /// `reader_finished`. The flag is persistent, so a waiter enables its `Notified` before checking
    /// the flag and no waiter can consume another's wake.
    pub fn reader_finished_notify(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.reader_finished_notify)
    }

    pub fn output_receiver_closed(&self) -> bool {
        self.output_tx
            .lock()
            .as_ref()
            .map(mpsc::Sender::is_closed)
            .unwrap_or(true)
    }

    /// Ask this session's reader to stop.
    ///
    /// Two halves, both required: the flag ends the loop once the read in flight returns, and on
    /// Windows the master's cancellation event is what makes that read return. The flag alone
    /// cannot end a read the kernel still owns, and the event alone would leave the loop waiting
    /// for a read to answer it again.
    pub fn request_reader_stop(&self) {
        self.reader_stop_requested.store(true, Ordering::Release);
        // The retained handle, not the master: this must work on a session that has already given
        // its master up, which is exactly what a failed handover export leaves behind. Cloned out of
        // the slot first so no lock is held across the request.
        let interrupt = self.reader_interrupt.lock().clone();
        if let Some(interrupt) = interrupt {
            interrupt.request();
        }
        // Unix: a reader waiting in poll on a PTY whose slave a background job holds open would
        // otherwise never see the flag.
        #[cfg(unix)]
        if let Some(wake) = &self.reader_wake {
            if let Err(error) = std::io::Write::write_all(&mut &*wake, &[1]) {
                tracing::warn!(%error, "failed to wake PTY reader");
            }
        }
    }

    /// Arm a subscription to this session's outstanding-read gauge and wait on it, bounded.
    ///
    /// Test-only. It blocks, so the tests drive it on a blocking thread; production never waits on
    /// this gauge.
    #[cfg(all(test, windows))]
    pub fn await_outstanding_reader_for_test(&self, timeout: Duration) -> bool {
        let interrupt = self.reader_interrupt.lock().clone();
        match interrupt {
            Some(interrupt) => interrupt.await_outstanding_read(timeout),
            None => false,
        }
    }

    pub fn close_output(&self) {
        self.output_tx.lock().take();
    }

    /// The reader's current phase, for diagnostics only.
    #[cfg(any(test, feature = "test-support"))]
    pub fn reader_phase(&self) -> &'static str {
        PtyReaderPhase::from_raw(self.reader_phase.load(Ordering::Acquire)).as_str()
    }

    pub fn close_io(&self) {
        self.writer.lock().take();
        self.release_master();
        self.release_paused_reader();
    }

    /// Give up the master, handing the drop to the runtime's blocking pool.
    ///
    /// Dropping the master runs `ClosePseudoConsole`, which waits for the console host to exit and
    /// flushes the output the host still holds - the operation that can still produce the last bytes
    /// of a pane. It can also wait on a client that has stopped reading, so the thread that drops it
    /// must be one nothing else depends on: the close path has to stay free to apply the bounded
    /// cancellation, and the reader is the thread that lets the host finish. The slot is emptied
    /// synchronously, so a caller that checks for a live master (export, resize) sees it gone at
    /// once - only the drop itself is off-thread.
    ///
    /// The handle the pool returns is KEPT, because the pool is a thread budget and not a duration
    /// bound. A pool whose blocking threads are all busy leaves the drop queued with the master alive,
    /// and a pool that is shutting down never runs it at all - in that case the pool has already
    /// dropped the closure on the thread that called `spawn_blocking`, which is the very reactor this
    /// seam exists to keep free. Neither outcome is visible through a discarded handle, so the close
    /// observes the handle it kept (`observe_master_release`) and reports a release that did not
    /// happen instead of reading it as a completed one. The cancelled case RESOLVES that handle rather
    /// than leaving it pending, which is why the observation reads the closure's own result: a handle
    /// that finished is not a closure that ran.
    fn release_master(&self) {
        let master = self.master.lock().take();
        let Some(master) = master else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let release = handle.spawn_blocking(move || drop(master));
            *self.master_release.lock() = Some(release);
            return;
        }
        // Outside a runtime this thread is not a reactor, so dropping it here cannot block one: the
        // caller waits and the release is complete when this returns, which is why nothing is left
        // for `observe_master_release` to observe.
        tracing::debug!("releasing PTY master on the calling thread (no runtime is entered)");
        drop(master);
    }

    /// Wait, bounded, for the master release this session handed to the blocking pool.
    ///
    /// `None` when nothing was handed over: no master was left to drop, or there was no runtime to
    /// enter and the drop already ran inline on the caller. `Some(true)` only when the pool RAN the
    /// drop within `timeout`. `Some(false)` when it did not, which is two conditions rather than one:
    /// a pool whose blocking threads are all busy leaves the release queued with the master alive, and
    /// a pool that is already shutting down cancels the task and drops the closure - and the master
    /// with it - inline on the thread that called `spawn_blocking`, which is the very reactor this
    /// seam exists to keep free. The cancelled handle still RESOLVES, so the wait must read its result
    /// and not merely whether it finished, or that inline drop would be reported as a release that
    /// happened on the pool.
    ///
    /// The handle is taken out of its slot, so two callers cannot wait on the same release and a
    /// release that was already observed is not waited on twice.
    pub async fn observe_master_release(&self, timeout: Duration) -> Option<bool> {
        let release = self.master_release.lock().take()?;
        match tokio::time::timeout(timeout, release).await {
            // The closure ran: the master was dropped on the pool's own thread.
            Ok(Ok(())) => Some(true),
            // The wait finished without the closure running. `spawn_blocking` returns its handle
            // unchanged when the pool is already shutting down, but `spawn_task` has shutdown()-ed the
            // task by then, so the handle resolves with a cancellation instead of a run: the drop
            // happened inline on the caller. A pool that is merely saturated never resolves the handle
            // at all and lands in the timeout arm below. Neither is a release.
            Ok(Err(_)) => Some(false),
            Err(_) => Some(false),
        }
    }

    pub fn take_reader_task(&self) -> Option<ReaderCompletion> {
        self.reader_task.lock().take()
    }

    /// Exports session state, metadata, output-hub snapshot, and duplicated master raw fd
    /// for ownership transfer to another daemon process (design doc sections 7.2, 9.2, 11).
    #[cfg(unix)]
    pub fn export_for_transfer(&self) -> Result<PtySessionExport, PtyError> {
        let hub = self.output_hub.read().clone();
        self.export_for_transfer_with_hub(hub.as_deref())
    }

    /// Variant of `export_for_transfer` allowing an explicit `TerminalOutputHub` reference.
    #[cfg(unix)]
    pub fn export_for_transfer_with_hub(
        &self,
        hub: Option<&TerminalOutputHub>,
    ) -> Result<PtySessionExport, PtyError> {
        use std::os::fd::FromRawFd;

        let master_raw_fd = {
            let master_lock = self.master.lock();
            let master = master_lock
                .as_ref()
                .ok_or_else(|| PtyError::IoError("PTY master is closed".into()))?;
            let raw = master
                .as_raw_fd()
                .ok_or_else(|| PtyError::IoError("PTY descriptor unavailable".into()))?;
            let dup_fd = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0) };
            if dup_fd < 0 {
                return Err(PtyError::IoError(format!(
                    "Failed to duplicate master PTY fd: {}",
                    std::io::Error::last_os_error()
                )));
            }
            dup_fd
        };

        let master_fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(master_raw_fd) };

        let pid = self.pid();
        let pgid = self.pgid();
        let (cols, rows) = self.get_size();
        let worktree_path = self.worktree_path();
        let state = self.state();

        let hub_snapshot = hub.and_then(|h| h.export_session_state(&self.id));

        Ok(PtySessionExport {
            session_id: self.id.clone(),
            incarnation: self.incarnation.clone(),
            pid,
            pgid,
            cols,
            rows,
            worktree_path,
            state,
            hub_snapshot,
            suspension_receipt: self
                .suspension_receipt
                .lock()
                .clone()
                .filter(|receipt| receipt.matches(pid, self.incarnation())),
            vault_principal: self.vault_principal.clone(),
            master_raw_fd,
            master_fd,
        })
    }

    /// Adoption constructor that rebuilds a `PtySession` from an adopted master PTY descriptor
    /// and snapshot WITHOUT spawning a command (design doc section 11 'Adopted process lifecycle').
    /// Starts the reader task fresh from the transferred master and represents the child as an
    /// `AdoptedChild`, whose exit status comes from the kernel instead of `waitpid`.
    #[cfg(unix)]
    pub fn adopt_from_transfer(
        master: std::os::fd::OwnedFd,
        snapshot: PtySessionSnapshot,
    ) -> Result<(Self, mpsc::Receiver<Vec<u8>>), PtyError> {
        use std::os::fd::{AsFd, AsRawFd, FromRawFd};

        let _runtime = tokio::runtime::Handle::try_current().map_err(|error| {
            PtyError::IoError(format!("Tokio runtime required for adoption: {error}"))
        })?;

        // Reconstruct UnixMasterPty from the transferred master OwnedFd
        // The slave path is not part of the handover snapshot; derive it from the master so an
        // adopted session keeps every slave-side operation (termios, input flush) it had before.
        let slave_path = slave_path_of_master(master.as_raw_fd());
        let master_pty = portable_pty::master_from_owned_fd(master, slave_path).map_err(|e| {
            PtyError::PtyCreationError(format!("Failed to adopt master PTY fd: {e}"))
        })?;

        // Mirror the existing nonblocking-input pattern in PtyManager::spawn_with_id_and_worktree
        let raw = master_pty
            .as_raw_fd()
            .ok_or_else(|| PtyError::IoError("PTY descriptor unavailable".into()))?;
        let duplicate = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0) };
        if duplicate < 0 {
            return Err(PtyError::IoError(
                std::io::Error::last_os_error().to_string(),
            ));
        }
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(duplicate) };
        let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        if flags < 0
            || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
        {
            return Err(PtyError::IoError(
                std::io::Error::last_os_error().to_string(),
            ));
        }
        let input =
            tokio::io::unix::AsyncFd::new(fd).map_err(|e| PtyError::IoError(e.to_string()))?;

        let reader = master_pty
            .try_clone_reader()
            .map_err(|e| PtyError::IoError(format!("Failed to clone reader: {e}")))?;
        // Taken before the master moves into the session, so an adopted session can end its reader
        // just as a spawned one can.
        let reader_interrupt = master_pty.interrupt_handle();
        let (writer, writer_eof) = PtyInputWriter::from_master_fd(raw)?;
        let writer: Box<dyn Write + Send> = Box::new(writer);
        let writer_eof = Some(writer_eof);

        if snapshot.cols > 0 && snapshot.rows > 0 {
            let _ = master_pty.resize(PtySize {
                rows: snapshot.rows,
                cols: snapshot.cols,
                pixel_width: 0,
                pixel_height: 0,
            });
        }

        let (tx, rx) = mpsc::channel::<Vec<u8>>(OUTPUT_QUEUE_CHUNKS);
        let output_tx = Arc::new(Mutex::new(Some(tx)));
        let reader_tx = output_tx
            .lock()
            .as_ref()
            .expect("output sender must exist while starting reader")
            .clone();

        let reader_poll = input
            .get_ref()
            .as_fd()
            .try_clone_to_owned()
            .expect("duplicate PTY poll descriptor");

        let (wake_read, wake_write) = std::os::unix::net::UnixStream::pair()
            .map_err(|error| PtyError::IoError(error.to_string()))?;
        // Non-blocking read end: the reader drains its own wake byte, so a paused-then-resumed or
        // relinquished adopted reader never spins on a socket that stays readable forever.
        let _ = wake_read.set_nonblocking(true);
        let reader_finished = Arc::new(AtomicBool::new(false));
        let reader_finished_notify = Arc::new(tokio::sync::Notify::new());
        let reader_stop_requested = Arc::new(AtomicBool::new(false));
        let last_output_at = Arc::new(AtomicU64::new(0));
        let pause_requested = Arc::new(AtomicBool::new(false));
        let reader_paused = Arc::new(AtomicBool::new(false));
        let pause_released = Arc::new(AtomicBool::new(false));
        let reader_park = Arc::new((Mutex::new(()), parking_lot::Condvar::new()));
        let reader_phase = Arc::new(AtomicU64::new(PtyReaderPhase::Starting.as_raw()));
        let output_in_flight = Arc::new(AtomicU64::new(0));

        // Same driver as a spawned session's reader (`pty_reader`).
        let (reader_done_tx, reader_done_rx) = tokio::sync::oneshot::channel::<()>();
        pty_reader::ReaderLoop {
            reader,
            tx: reader_tx,
            session_id: snapshot.session_id.clone(),
            label: "adopted PTY reader",
            stop_requested: Arc::clone(&reader_stop_requested),
            pause_requested: Arc::clone(&pause_requested),
            paused: Arc::clone(&reader_paused),
            pause_released: Arc::clone(&pause_released),
            park: Arc::clone(&reader_park),
            phase: Arc::clone(&reader_phase),
            in_flight: Arc::clone(&output_in_flight),
            last_output_at: Arc::clone(&last_output_at),
            finished: Arc::clone(&reader_finished),
            finished_notify: Arc::clone(&reader_finished_notify),
            done_tx: reader_done_tx,
            poll_fd: reader_poll,
            wake: Some(wake_read),
        }
        .start("ferryx-pty-reader-adopted")
        .map_err(|error| {
            PtyError::IoError(format!("Failed to start the adopted PTY reader: {error}"))
        })?;
        let reader_task = reader_done_rx;

        let child_handle = snapshot.pid.map(|pid| {
            ProcessHandle::Adopted(AdoptedChild::new(AdoptedProcess {
                pid,
                process_group: snapshot.pgid,
            }))
        });

        let adopted_vault_principal = snapshot.vault_principal.clone();
        let adopted_vault_revoked = AtomicBool::new(adopted_vault_principal.is_none());

        let session =
            Self {
                input,
                input_gate: tokio::sync::Mutex::new(()),
                id: snapshot.session_id,
                relinquish_wake: Some(wake_write),
                // The adopted reader has its own wake (above); its stop semantics stay unchanged.
                reader_wake: None,
                writer_eof,
                suspension_receipt: Mutex::new(snapshot.suspension_receipt.filter(|receipt| {
                    receipt.matches(snapshot.pid, snapshot.incarnation.as_deref())
                })),
                incarnation: snapshot.incarnation,
                master: Arc::new(Mutex::new(Some(master_pty))),
                reader_interrupt: Arc::new(Mutex::new(reader_interrupt)),
                master_release: Arc::new(Mutex::new(None)),
                writer: Arc::new(Mutex::new(Some(writer))),
                child: Arc::new(Mutex::new(child_handle)),
                reader_task: Arc::new(Mutex::new(Some(reader_task))),
                output_tx,
                worktree_path: snapshot.worktree_path,
                // Only the principal crosses the handover; the capability token never does. The
                // successor owns the live lease and must revoke by principal when it finally exits.
                vault_principal: adopted_vault_principal,
                vault_capability: None,
                vault_revoked: adopted_vault_revoked,
                relinquished: AtomicBool::new(false),
                reader_finished,
                reader_finished_notify,
                reader_stop_requested,
                reader_phase,
                last_output_at,
                reaped: Arc::new(AtomicBool::new(false)),
                exit_signal: parking_lot::Mutex::new(None),
                observed_exit: Mutex::new(None),
                oom_kills_before: oom_kills(),
                exit_watch: Mutex::new(None),
                state: Arc::new(Mutex::new(snapshot.state)),
                cols: Arc::new(Mutex::new(snapshot.cols)),
                rows: Arc::new(Mutex::new(snapshot.rows)),
                output_hub: Arc::new(RwLock::new(None)),
                exit_status: RwLock::new(None),
                pause_requested,
                reader_paused,
                pause_released,
                reader_park,
                output_in_flight,
                publish_ack_attached: AtomicBool::new(false),
                close_grace: Arc::new(Mutex::new(None)),
            };

        Ok((session, rx))
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.writer.lock().take();
        // A session dropped without an explicit close must still not leave its reader parked on the
        // pipe: the blocking thread would outlive the session and hold runtime shutdown open. Drop
        // cannot wait for a tail and it closes the output channel a few lines below, so there is no
        // consumer left for one: the cancellation is the only thing that can end the read here, and
        // it is applied directly instead of after a drain.
        self.request_reader_stop();
        self.release_master();
        self.release_paused_reader();
        self.output_tx.lock().take();
        self.reader_task.lock().take();
    }
}

#[cfg(test)]
mod exit_reason_tests {
    use super::*;

    #[test]
    fn a_sigkill_is_an_oom_kill_only_when_the_kernel_counted_one() {
        let events = "low 0\nhigh 0\nmax 4\noom 1\noom_kill 2\noom_group_kill 0\n";
        assert_eq!(parse_oom_kills(events), Some(2));
        assert_eq!(classify_exit(1, Some(9), true), ExitReason::OomKilled);
        assert_eq!(
            classify_exit(1, Some(9), false),
            ExitReason::Signalled { signal: 9 }
        );
    }

    /// A handover snapshot from a daemon that recorded only the code still loads.
    #[test]
    fn a_code_only_exit_state_loads_with_an_unknown_reason() {
        let state: PtySessionState = serde_json::from_str(r#"{"exited":{"code":7}}"#).unwrap();
        assert_eq!(
            state,
            PtySessionState::Exited {
                code: Some(7),
                reason: ExitReason::Unknown,
            }
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Real PTY, Linux: a raw-mode program with ISIG on never reads and its line-discipline
    /// queue fills. The master can then still ACCEPT a lone 0x03 that the kernel never processes
    /// (measured, pty-ctrlc-after-drain.log). The bounded write must deliver SIGINT anyway.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ctrl_c_accepted_behind_a_full_queue_still_interrupts() {
        use std::os::fd::AsRawFd;
        async fn wait_for(rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>, marker: &str) -> bool {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let mut seen = Vec::new();
                while let Some(chunk) = rx.recv().await {
                    seen.extend_from_slice(&chunk);
                    if String::from_utf8_lossy(&seen).contains(marker) {
                        return true;
                    }
                }
                false
            })
            .await
            .unwrap_or(false)
        }
        let manager = crate::PtyManager::new();
        let mut cmd = portable_pty::CommandBuilder::new("python3");
        cmd.args(["-c", "import os,signal,termios,time\na=termios.tcgetattr(0)\na[3]=(a[3]&~(termios.ICANON|termios.ECHO))|termios.ISIG\ntermios.tcsetattr(0,termios.TCSANOW,a)\nsignal.signal(signal.SIGINT,lambda *_:(os.write(1,b'GOT_INT\\n'),os._exit(0)))\nos.write(1,b'READY\\n')\ntime.sleep(30)\n"]);
        let (id, mut output) = manager.spawn(cmd, 80, 24).unwrap();
        let session = manager.get_session(&id).unwrap();
        let ready = wait_for(&mut output, "READY").await;
        let master_fd = session.raw_master_fd().expect("master fd");
        let slave = std::fs::OpenOptions::new()
            .read(true)
            .open(session.slave_tty_name().expect("slave path"))
            .expect("open slave");
        let pending = || {
            let mut n: libc::c_int = 0;
            // SAFETY: open tty fd; FIONREAD writes one c_int.
            unsafe { libc::ioctl(slave.as_raw_fd(), libc::FIONREAD, &mut n) };
            n
        };
        // Fill the queue the way a stalled paste does: nonblocking writes until the kernel refuses.
        let block = [b'x'; 4096];
        // SAFETY: valid buffer; the session keeps the nonblocking master fd alive.
        while unsafe { libc::write(master_fd, block.as_ptr().cast(), block.len()) } > 0 {}
        // The kernel moves buffered bytes into the line-discipline queue asynchronously; wait,
        // bounded, for that queue to fill (4095 is N_TTY's limit), as after a cancelled paste.
        let filled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while pending() < 4095 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        let control = session.write_input_cancellable(&[0x03]).await;
        let interrupted = ready && control.is_ok() && wait_for(&mut output, "GOT_INT").await;
        manager.close_session(&id).await.ok();
        assert!(ready, "fixture never announced READY");
        assert!(filled, "line-discipline queue never filled: {}", pending());
        assert!(control.is_ok(), "Ctrl+C write failed: {control:?}");
        assert!(
            interrupted,
            "a 0x03 behind a full tty queue never raised SIGINT"
        );
    }

    #[cfg(unix)]
    #[test]
    fn refused_signal_never_discards_pending_input() {
        let flushed = std::cell::Cell::new(0);
        let refused = super::signal_then_flush(
            false,
            || Err(std::io::Error::from_raw_os_error(libc::EPERM)),
            || {
                flushed.set(flushed.get() + 1);
                Ok(())
            },
        );
        assert!(refused.is_err(), "a refused signal is reported");
        assert_eq!(
            flushed.get(),
            0,
            "pending input must survive a refused signal"
        );

        let delivered = super::signal_then_flush(
            false,
            || Ok(()),
            || {
                flushed.set(flushed.get() + 1);
                Ok(())
            },
        );
        assert!(delivered.is_ok());
        assert_eq!(
            flushed.get(),
            1,
            "a delivered signal discards pending input"
        );

        let kept = super::signal_then_flush(
            true,
            || Ok(()),
            || {
                flushed.set(flushed.get() + 1);
                Ok(())
            },
        );
        assert!(kept.is_ok());
        assert_eq!(flushed.get(), 1, "NOFLSH keeps pending input");
    }

    #[test]
    fn signal_frames_follow_the_terminal_settings() {
        let mut termios: libc::termios = unsafe { std::mem::zeroed() };
        termios.c_cc[libc::VINTR] = 0x03;
        termios.c_cc[libc::VQUIT] = 0x1c;
        termios.c_cc[libc::VSUSP] = 0x1a;
        let cc = &termios.c_cc[..];
        assert_eq!(
            signal_for_frame(b"\x03", libc::ISIG, cc),
            Some(libc::SIGINT)
        );
        assert_eq!(
            signal_for_frame(b"\x1b[201~\x03", libc::ISIG, cc),
            Some(libc::SIGINT)
        );
        assert_eq!(
            signal_for_frame(b"\x1c", libc::ISIG, cc),
            Some(libc::SIGQUIT)
        );
        assert_eq!(
            signal_for_frame(b"\x1a", libc::ISIG, cc),
            Some(libc::SIGTSTP)
        );
        assert_eq!(
            signal_for_frame(b"\x03", 0, cc),
            None,
            "ISIG off (raw mode, vim): Ctrl+C is ordinary input"
        );
        assert_eq!(
            signal_for_frame(b"\x03", libc::ISIG | libc::NOFLSH, cc),
            Some(libc::SIGINT)
        );
        assert_eq!(
            signal_for_frame(b"x\x03", libc::ISIG | libc::NOFLSH, cc),
            None,
            "NOFLSH would keep the prefix queued"
        );
        assert_eq!(signal_for_frame(b"\x03\x03", libc::ISIG, cc), None);
        assert_eq!(signal_for_frame(b"a", libc::ISIG, cc), None);
        assert_eq!(signal_for_frame(b"", libc::ISIG, cc), None);
        termios.c_cc[libc::VINTR] = 0;
        assert_eq!(
            signal_for_frame(b"\x00", libc::ISIG, &termios.c_cc[..]),
            None
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn process_stop_state_tracks_sigstop_and_sigcont() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let wait_for = |want: bool| {
            // Signal delivery is asynchronous; the kernel state settles within milliseconds.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while process_is_stopped(pid) != want {
                assert!(
                    std::time::Instant::now() < deadline,
                    "stop state never became {want}"
                );
                std::thread::yield_now();
            }
        };
        assert!(!process_is_stopped(pid));
        unsafe { libc::kill(pid as i32, libc::SIGSTOP) };
        wait_for(true);
        unsafe { libc::kill(pid as i32, libc::SIGCONT) };
        wait_for(false);
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn output_age_measures_elapsed_since_last_chunk() {
        assert_eq!(last_output_age_from(0), None, "no output yet");
        let now_millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let age =
            last_output_age_from(now_millis - 5_000).expect("age must be set for a stamped output");
        assert!(
            age >= 5_000,
            "age must count from the stamped output, got {age}"
        );
    }

    #[test]
    fn record_output_millis_stamps_a_fresh_timestamp() {
        let target = AtomicU64::new(0);
        record_output_millis(&target);
        assert_ne!(target.load(Ordering::Relaxed), 0);
    }

    #[cfg(unix)]
    #[test]
    fn test_adopted_process_liveness_observation() {
        // Real process (current test process) must be observed as alive
        let my_pid = std::process::id();
        let alive_proc = AdoptedProcess {
            pid: my_pid,
            process_group: None,
        };
        assert!(alive_proc.is_alive(), "current process must be alive");

        // Non-existent PID must be observed as dead (ESRCH)
        let dead_proc = AdoptedProcess {
            pid: 999_999_999,
            process_group: None,
        };
        assert!(
            !dead_proc.is_alive(),
            "non-existent process must not be alive"
        );
    }

    #[test]
    fn pane_liveness_suspension_receipt_handover_roundtrip_matches_identity() {
        let receipt = SuspensionReceiptWire {
            pid: 12345,
            incarnation: "owner-a".into(),
            actuated_at_unix_ms: 42,
            stop_observed: true,
        };
        let decoded: SuspensionReceiptWire =
            serde_json::from_slice(&serde_json::to_vec(&receipt).unwrap()).unwrap();
        assert!(decoded.matches(Some(12345), Some("owner-a")));
        assert!(!decoded.matches(Some(12346), Some("owner-a")));
        assert!(!decoded.matches(Some(12345), Some("owner-b")));
        assert_eq!(
            decoded.receipt().source,
            super::super::SuspensionSource::FerryxOwned
        );
        assert_eq!(
            decoded.receipt().guarantee,
            super::super::StopGuarantee::IdentityBoundObservedStop
        );
    }

    #[test]
    fn test_session_snapshot_serialization_roundtrip() {
        let snapshot = PtySessionSnapshot {
            session_id: "test-roundtrip-id".to_string(),
            incarnation: Some("uuid-incarnation-1".to_string()),
            pid: Some(12345),
            pgid: Some(12340),
            cols: 120,
            rows: 40,
            worktree_path: Some(PathBuf::from("/tmp/wt")),
            state: PtySessionState::Running,
            hub_snapshot: None,
            suspension_receipt: None,
            vault_principal: Some("ferryx:ws-roundtrip:test-roundtrip-id".to_string()),
        };

        let json = serde_json::to_string(&snapshot).expect("serialize snapshot");
        assert!(json.contains("ferryx:ws-roundtrip:test-roundtrip-id"));
        assert!(!json.contains("capability"));
        let decoded: PtySessionSnapshot =
            serde_json::from_str(&json).expect("deserialize snapshot");
        assert_eq!(decoded, snapshot);
    }

    #[test]
    fn test_write_input_with_deadline_times_out_when_writer_stalls() {
        use portable_pty::CommandBuilder;

        struct WouldBlockWriter;
        impl std::io::Write for WouldBlockWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let rt = tokio::runtime::Runtime::new().expect("create tokio runtime");
        let _guard = rt.enter();

        let manager = crate::PtyManager::new();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg("sleep 30");
        let (session_id, _rx) = manager.spawn(cmd, 80, 24).expect("spawn pty session");
        let session = manager.get_session(&session_id).expect("session exists");

        let (tx, rx) = std::sync::mpsc::channel();
        let session_clone = Arc::clone(&session);
        let handle = std::thread::spawn(move || {
            // A real slave input queue does not stall the master writer on this
            // platform, so install a writer that always reports WouldBlock to
            // reproduce the stall the deadline exists for.
            session_clone.set_writer_for_test(Box::new(WouldBlockWriter));
            let chunk = vec![b'A'; 4096];
            let deadline = Duration::from_millis(300);
            let call_start = std::time::Instant::now();
            let res = match session_clone.write_input_with_deadline(&chunk, deadline) {
                Ok(()) => panic!("bounded write succeeded while the writer reported WouldBlock"),
                Err(err) => (err, call_start.elapsed()),
            };
            let _ = tx.send(res);
        });

        let (err, call_elapsed) = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("worker thread must complete within 3 seconds");
        let join_result = handle.join();
        assert!(join_result.is_ok(), "worker thread join succeeded");
        let total_wall_time = call_elapsed;

        let err_msg = err.to_string();
        assert!(
            err_msg.contains("PTY_INPUT_TIMEOUT"),
            "expected error containing PTY_INPUT_TIMEOUT, got: {err_msg}"
        );
        assert!(
            total_wall_time < Duration::from_secs(3),
            "total wall time must stay under 3 seconds, got {total_wall_time:?}"
        );
        assert!(
            call_elapsed < Duration::from_secs(3),
            "call elapsed time must stay under 3 seconds, got {call_elapsed:?}"
        );

        let _ = session.kill();
    }

    #[test]
    fn test_write_input_with_deadline_times_out_when_writer_returns_interrupted() {
        use portable_pty::CommandBuilder;

        struct InterruptedWriter;
        impl std::io::Write for InterruptedWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from(std::io::ErrorKind::Interrupted))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let rt = tokio::runtime::Runtime::new().expect("create tokio runtime");
        let _guard = rt.enter();

        let manager = crate::PtyManager::new();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg("sleep 30");
        let (session_id, _rx) = manager.spawn(cmd, 80, 24).expect("spawn pty session");
        let session = manager.get_session(&session_id).expect("session exists");

        let (tx, rx) = std::sync::mpsc::channel();
        let session_clone = Arc::clone(&session);
        let handle = std::thread::spawn(move || {
            session_clone.set_writer_for_test(Box::new(InterruptedWriter));
            let chunk = vec![b'A'; 4096];
            let deadline = Duration::from_millis(300);
            let call_start = std::time::Instant::now();
            let res = match session_clone.write_input_with_deadline(&chunk, deadline) {
                Ok(()) => panic!("bounded write succeeded while the writer reported Interrupted"),
                Err(err) => (err, call_start.elapsed()),
            };
            let _ = tx.send(res);
        });

        let (err, call_elapsed) = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("worker thread must complete within 3 seconds");
        let join_result = handle.join();
        assert!(join_result.is_ok(), "worker thread join succeeded");

        let err_msg = err.to_string();
        assert!(
            err_msg.contains("PTY_INPUT_TIMEOUT"),
            "expected error containing PTY_INPUT_TIMEOUT, got: {err_msg}"
        );
        assert!(
            call_elapsed < Duration::from_secs(3),
            "call elapsed time must stay under 3 seconds, got {call_elapsed:?}"
        );

        let _ = session.kill();
    }
}

/// The cancellable Windows reader, exercised through the same public API the daemon uses: a real
/// ConPTY pair, its real output pipe, and the master's cancellation event.
///
/// Every read that could block is driven on its own thread and observed through a bounded channel
/// wait, so a reader that fails to return FAILS the test instead of hanging the suite.
#[cfg(all(test, windows))]
mod windows_reader_tests {
    use super::*;
    use portable_pty::{native_pty_system, CommandBuilder};

    fn size() -> PtySize {
        PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        }
    }

    /// A read issued after cancellation must return, and must not be read as EOF. The handle is
    /// what is retained, so the request goes through it rather than through the master.
    #[test]
    fn a_reader_cancelled_before_its_read_returns_instead_of_reading() {
        let system = native_pty_system();
        let pair = system.openpty(size()).expect("a ConPTY pair");
        let mut reader = pair.master.try_clone_reader().expect("a reader");
        let handle = pair
            .master
            .interrupt_handle()
            .expect("a cancellable master offers a handle");

        handle.request();
        let mut buf = [0u8; 64];
        let error = reader
            .read(&mut buf)
            .expect_err("a cancelled reader must not block on a read");
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);

        // Idempotent: asking twice is not an error, and the reader stays cancelled.
        handle.request();
        let mut buf = [0u8; 64];
        assert!(
            reader.read(&mut buf).is_err(),
            "a second read after cancellation must return an error rather than block"
        );
    }

    /// The hole this seam exists for: a session that has already given its master up - exactly what
    /// a failed handover export leaves behind - must still be able to end its reader when it closes.
    /// The master is gone, so only the retained handle can reach that reader, and here the stream is
    /// never going to end on its own, so the cancellation is what returns the parked read.
    ///
    /// The "closing must not stop the reader" half of the contract is asserted on unix, where it is
    /// deterministic (`a_failed_export_leaves_the_session_readable_by_the_predecessor`). Asserting it
    /// here would race the console host exiting and closing the pipe by itself, which is a correct
    /// way for this reader to end - a legitimate EOF, not a failure of the seam.
    #[tokio::test]
    async fn a_session_whose_master_is_gone_can_still_end_its_reader() {
        let manager = crate::PtyManager::new();
        let (session_id, mut rx) = manager
            .spawn(CommandBuilder::new("cmd.exe"), 80, 24)
            .expect("spawn a ConPTY session");
        let session = manager
            .get_session(&session_id)
            .expect("session registered");

        // ARMED BEFORE THE CLOSE: the gauge is subscribed to on a blocking thread, which waits on
        // the state itself - a read the kernel owns, right now - instead of polling for it.
        assert!(
            await_session_outstanding_read(&session).await,
            "the reader never parked in a read the kernel owns"
        );

        // The master goes away the way a failed export takes it, leaving the reader parked on a
        // pipe whose write end the console host still holds. Whether the host then exits by itself
        // or never does, this close must end the reader, and the assertions below are what prove it.
        session.close_io();

        session.request_reader_stop();

        // The reader holds the last output sender, so this channel closing is the exact moment the
        // reader thread exited - an event to await, not a delay to wait out.
        let ended = tokio::time::timeout(Duration::from_secs(10), async {
            while rx.recv().await.is_some() {}
        })
        .await;
        assert!(
            ended.is_ok(),
            "a close after a failed export left the reader running"
        );
        assert!(
            session.is_reader_finished(),
            "the reader must report finished once its read was ended"
        );
    }

    /// The close regression itself, on the platform it was found on: closing must end the reader
    /// rather than wait out a shutdown timeout, and the session must leave the registry.
    #[tokio::test]
    async fn closing_a_session_ends_its_reader_and_reports_no_timeout() {
        let manager = crate::PtyManager::new();
        let (session_id, mut rx) = manager
            .spawn(CommandBuilder::new("cmd.exe"), 80, 24)
            .expect("spawn a ConPTY session");
        let session = manager
            .get_session(&session_id)
            .expect("session registered");
        // ARMED BEFORE THE CLOSE, and driven off the runtime because the subscription blocks.
        assert!(
            await_session_outstanding_read(&session).await,
            "the reader never parked in a read the kernel owns"
        );

        tokio::time::timeout(Duration::from_secs(20), manager.close_session(&session_id))
            .await
            .expect("close must be bounded")
            .expect("close must not report a reader that would not stop");

        assert!(
            !manager.has_session(&session_id),
            "a closed session leaves the registry"
        );
        let ended = tokio::time::timeout(Duration::from_secs(10), async {
            while rx.recv().await.is_some() {}
        })
        .await;
        assert!(ended.is_ok(), "close left the reader running");
        assert!(
            session.is_reader_finished(),
            "close must end the session's reader"
        );
    }

    /// A handle to a process the test does not own, opened by PID before the close so the wait
    /// below is on that exact process and cannot be fooled by PID reuse. Terminates it on drop, so
    /// a failing run does not leave the grandchild behind.
    struct WatchedProcess(*mut std::ffi::c_void);

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn WaitForSingleObject(handle: *mut std::ffi::c_void, millis: u32) -> u32;
        fn TerminateProcess(handle: *mut std::ffi::c_void, code: u32) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }

    impl WatchedProcess {
        fn open(pid: u32) -> Self {
            const SYNCHRONIZE: u32 = 0x0010_0000;
            const PROCESS_TERMINATE: u32 = 0x0001;
            let handle = unsafe { OpenProcess(SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
            assert!(
                !handle.is_null(),
                "open grandchild {pid}: {}",
                std::io::Error::last_os_error()
            );
            Self(handle)
        }

        /// Waits on the process-exit signal itself, bounded; true when the process ended.
        fn exited_within(&self, limit: Duration) -> bool {
            const WAIT_OBJECT_0: u32 = 0;
            unsafe { WaitForSingleObject(self.0, limit.as_millis() as u32) == WAIT_OBJECT_0 }
        }
    }

    impl Drop for WatchedProcess {
        fn drop(&mut self) {
            unsafe {
                TerminateProcess(self.0, 1);
                CloseHandle(self.0);
            }
        }
    }

    /// GAP-1: a ConPTY close used to terminate only the shell, so anything the shell started off
    /// the console - here `Start-Process -WindowStyle Hidden ping -t`, which never exits on its own -
    /// outlived the session. The child now lives in a kill-on-close job, so closing the session
    /// must end the grandchild too.
    #[tokio::test]
    async fn closing_a_session_ends_processes_the_shell_started() {
        let manager = crate::PtyManager::new();
        let mut cmd = CommandBuilder::new("powershell.exe");
        cmd.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$p = Start-Process ping -ArgumentList '-t','127.0.0.1' -WindowStyle Hidden -PassThru; \
             Write-Output ('PINGPID=' + $p.Id + ';'); Wait-Process -Id $p.Id",
        ]);
        let (session_id, mut rx) = manager.spawn(cmd, 200, 24).expect("spawn a ConPTY session");

        // The shell reports the grandchild's PID on its own output: wait for that event, bounded.
        let pid_pattern = regex::Regex::new(r"PINGPID=(\d+);").expect("pattern");
        let mut output = String::new();
        let mut dsr_answered = false;
        let ping_pid = tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(chunk) = rx.recv().await {
                output.push_str(&String::from_utf8_lossy(&chunk));
                if !dsr_answered && output.contains("\x1b[6n") {
                    manager
                        .write_input(&session_id, b"\x1b[1;1R")
                        .expect("reply to ConPTY DSR");
                    dsr_answered = true;
                }
                if let Some(found) = pid_pattern.captures(&output) {
                    return found[1].parse::<u32>().ok();
                }
            }
            None
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| panic!("the shell never reported the ping PID; output: {output:?}"));
        let ping = WatchedProcess::open(ping_pid);

        tokio::time::timeout(Duration::from_secs(20), manager.close_session(&session_id))
            .await
            .expect("close must be bounded")
            .expect("close must succeed");

        assert!(
            ping.exited_within(Duration::from_secs(2)),
            "closing the session left the shell's grandchild ping ({ping_pid}) running"
        );
    }
}

/// Subscribe to a session's outstanding-read gauge and wait for it, bounded.
///
/// The wait blocks, so it runs on a blocking thread: the test thread is a runtime thread, and the
/// subscription is on the state itself rather than a poll loop, which is what keeps this a
/// subscription and not a spin.
#[cfg(all(test, windows))]
async fn await_session_outstanding_read(session: &Arc<PtySession>) -> bool {
    let session = Arc::clone(session);
    tokio::task::spawn_blocking(move || {
        session.await_outstanding_reader_for_test(Duration::from_secs(10))
    })
    .await
    .expect("the subscription thread ends")
}
