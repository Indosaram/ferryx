//! Refuses owner-mutating supervisor requests from processes running inside Ferryx panes.
//!
//! The owner socket admits any same-uid peer, including a worker agent in one of this daemon's
//! panes, and the CLI's `FERRYX_SESSION_ID` guard is advisory (`env -u`, or writing to the
//! socket directly). So the daemon reads the peer's pid from the kernel at accept time, binds
//! it to the process start time, and on every gated request checks three signals against the
//! daemon's pane children:
//! 1. the peer's session id: a pane child calls `setsid`, so every process it starts shares
//!    that session unless it calls `setsid` itself; this survives reparenting (`(cli &)`,
//!    `nohup`, a double fork to pid 1 or a subreaper);
//! 2. the peer's controlling terminal: a pane's pty, kept across reparenting and by
//!    `sudo`-style children of another uid;
//! 3. the parent chain up to pid 1.
//!
//! Fail closed: a peer whose pid or start time cannot be read, whose start time changed since
//! accept (the pid was reused), or an ancestor that vanished mid-walk (the chain changed under
//! the walk) is refused. An ancestor that exists but cannot be read (another uid's process,
//! e.g. a root sshd, including one `hidepid` hides from /proc, told apart from an exited one
//! by `kill(pid, 0)`) ends the walk; pane descendants of another uid are still caught by the
//! session and terminal signals above.
//!
//! Not caught by these three signals: a pane process that both calls `setsid` and gives up the
//! pane's terminal (or takes a new one) and is then reparented away from the pane. The daemon's
//! pane gates and the vault hold such a process by its [`Kinship`] instead (`vault_gate`): one
//! that may have left a pane is served only what a vault-off pane may have.
//!
//! What is gated (see `server.rs`): `SupervisorRequestV1` (including every write
//! `ferryx-cli mcp` forwards: submit, adopt, a message with work, goal control, memory), a
//! mutating `SupervisorDispatch` and the supervisor-owned branch of `SupervisorSetPaused`. The pre-existing lane-goal (`SupervisorGoal`) and legacy lane pause
//! requests keep their semantics for the owner's own shell in a Ferryx pane; a supervisor
//! goal's lane already refuses them with `SUPERVISOR_OWNED`.
//!
//! POSIX: Linux reads `SO_PEERCRED` and `/proc/<pid>/stat`; macOS reads `LOCAL_PEERPID`,
//! `proc_pidinfo(PROC_PIDTBSDINFO)` and `getsid`. Every read is a blocking syscall and runs
//! on a blocking thread, never on a Tokio worker.
//!
//! Windows: the daemon listens on loopback TCP, which carries no peer pid, and the transport
//! token only proves the peer can read a file a pane process of the same user can read too.
//! So the accept path resolves the connection's owning process from the kernel's TCP table and
//! classifies it by the same rule plus pane Job Object membership (`supervisor_peer_win`). A
//! connection whose owner cannot be resolved stays `TokenAuthenticated` and is refused every
//! gated request with `FORBIDDEN`, like an `Unknown` peer. Reads stay served.
use std::collections::HashSet;

/// How a process outside every pane is related to this daemon, by a record the kernel keeps for
/// it across `setsid`, a new or dropped terminal and reparenting, so a process that left a pane
/// cannot shed it (decision 7, C1-11, B2-3): on Linux its cgroup, on macOS the process launchd or
/// the kernel holds responsible for it. A terminal says nothing here: a pane's descendant can take
/// a new one (`tmux`, `script`). Windows keeps such a process in its pane's job instead.
///
/// Escaping the record takes a broker that starts the process for it (`systemd-run`, a cgroup
/// write, `launchctl`, a spawn that disclaims responsibility): the deliberate escape this module
/// documents, as on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kinship {
    /// Its record differs from the daemon's: it was not started below this daemon (the owner's
    /// app, a terminal of his, an ssh login).
    Separate,
    /// It shares the daemon's record and that record is the daemon's own (its systemd unit, or
    /// launchd made it responsible for itself): only a process started below this daemon has it.
    Descendant,
    /// It shares the daemon's record, which is not the daemon's own (the daemon was started from a
    /// shell or by another program, with which it shares it), or a record could not be read: it
    /// may be the owner's process as well as one that left a pane.
    Unknown,
}

/// [`Kinship`] of `pid` (never this daemon itself). Blocking.
pub fn kinship(pid: u32) -> Kinship {
    kin::of(pid)
}

/// Whether `pid`'s parent chain still reaches `ancestor`: `Some(true)` for a process the daemon
/// started itself and still parents (the hub's headless model call, its MCP tools, a helper
/// command), `Some(false)` for one reparented away from it (an orphan that left its pane), `None`
/// when the chain could not be read to the end.
pub fn descends_from(pid: u32, ancestor: u32, table: &impl ProcTable) -> Option<bool> {
    let mut current = pid;
    for _ in 0..MAX_ANCESTRY {
        if current == ancestor {
            return Some(true);
        }
        if current <= 1 {
            return Some(false);
        }
        let parent = table.info(current).ok()?.ppid;
        if parent == current {
            return Some(false);
        }
        current = parent;
    }
    None
}

/// Whether `cgroup` (a `/proc/<pid>/cgroup` path) is the daemon's own systemd unit: the one
/// `supervisor_linux` writes for the daemon of `base`, `<base>.service` or
/// `<base>-<generation key>.service`. Any other unit, even one whose name starts with `ferryx`
/// (a QA script's, a relay's), is not: whoever started the daemon in it may share it (LV-2).
#[cfg(unix)]
pub fn is_daemon_unit(cgroup: &str, base: &str) -> bool {
    let Some(unit) = cgroup
        .rsplit('/')
        .next()
        .and_then(|unit| unit.strip_suffix(".service"))
    else {
        return false;
    };
    unit == base
        || unit
            .strip_prefix(base)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(crate::daemon::supervisor_linux::is_generation_key)
}

/// Whether `pid` runs below a pane child the daemon has started and not recorded yet: its
/// session's leader, or the ancestor the daemon started, is a session leader the daemon (`daemon`)
/// started that is not in `recorded`. A pane child calls `setsid`; the daemon's own helpers stay
/// in its session, so they are not taken for it (B2-4). Unreadable means no.
pub fn below_unrecorded_session(
    pid: u32,
    daemon: u32,
    recorded: &HashSet<u32>,
    table: &impl ProcTable,
) -> bool {
    let daemon_session = table.info(daemon).ok().and_then(|info| info.session);
    let unrecorded_leader = |leader: u32| {
        !recorded.contains(&leader)
            && Some(leader) != daemon_session
            && table
                .info(leader)
                .is_ok_and(|info| info.ppid == daemon && info.session == Some(leader))
    };
    let Ok(info) = table.info(pid) else {
        return false;
    };
    if info.session.is_some_and(unrecorded_leader) {
        return true;
    }
    let mut current = pid;
    for _ in 0..MAX_ANCESTRY {
        let Ok(info) = table.info(current) else {
            return false;
        };
        if info.ppid == daemon {
            return unrecorded_leader(current);
        }
        if info.ppid <= 1 || info.ppid == current {
            return false;
        }
        current = info.ppid;
    }
    false
}

#[cfg(target_os = "linux")]
mod kin {
    use super::Kinship;

    fn cgroup(process: &str) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{process}/cgroup"))
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("0::").map(str::to_owned))
    }

    pub(super) fn of(pid: u32) -> Kinship {
        let (Some(own), Some(peer)) = (cgroup("self"), cgroup(&pid.to_string())) else {
            return Kinship::Unknown;
        };
        if own != peer {
            return Kinship::Separate;
        }
        let base = crate::daemon::supervisor_linux::unit_name(
            std::env::var_os(crate::daemon::supervisor::SUPERVISOR_NAME_ENV).as_deref(),
        )
        .unwrap_or_else(|_| crate::daemon::supervisor_linux::DEFAULT_UNIT_NAME.to_owned());
        if super::is_daemon_unit(&own, &base) {
            Kinship::Descendant
        } else {
            Kinship::Unknown
        }
    }
}

#[cfg(target_os = "macos")]
mod kin {
    use super::Kinship;

    extern "C" {
        // libSystem; the process launchd or the kernel holds responsible for `pid`.
        fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
    }

    fn responsible(pid: u32) -> Option<u32> {
        let pid = libc::pid_t::try_from(pid).ok()?;
        // SAFETY: a plain query by pid; it reads no caller memory.
        let responsible = unsafe { responsibility_get_pid_responsible_for_pid(pid) };
        u32::try_from(responsible).ok().filter(|pid| *pid > 0)
    }

    pub(super) fn of(pid: u32) -> Kinship {
        let own = std::process::id();
        let (Some(daemon), Some(peer)) = (responsible(own), responsible(pid)) else {
            return Kinship::Unknown;
        };
        if peer != daemon {
            Kinship::Separate
        } else if daemon == own {
            Kinship::Descendant
        } else {
            Kinship::Unknown
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod kin {
    pub(super) fn of(_pid: u32) -> super::Kinship {
        super::Kinship::Unknown
    }
}

/// How deep a parent chain is followed before the walk gives up (and refuses).
const MAX_ANCESTRY: usize = 128;

/// The wire code a refused peer gets.
pub const FORBIDDEN: &str = "FORBIDDEN";

/// A peer process as the kernel reported it at accept: its pid and that process's start time,
/// so a later check notices a reused pid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerProcess {
    pub pid: u32,
    pub start: u64,
}

/// What the daemon knows about one connection's peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerOrigin {
    /// A process connected; its pid and start time were read at accept.
    Process(PeerProcess),
    /// The transport carries no peer pid (in-process pairs in tests, a platform without peer
    /// credentials, or a peer that exited before accept finished). Gated requests are refused.
    Unknown,
    /// The peer presented the transport token but its process could not be resolved (Windows
    /// loopback TCP, documented above). Gated requests are refused.
    TokenAuthenticated,
}

/// One process as the checks need it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcInfo {
    pub ppid: u32,
    pub session: Option<u32>,
    /// Controlling terminal device; `None` when the process has none.
    pub tty: Option<u64>,
    pub start: u64,
}

/// Why a process could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcError {
    /// It does not exist (any more).
    Vanished,
    /// It exists but this process may not read it.
    Unreadable,
}

/// Reads processes. [`SystemProcs`] is the kernel; tests use a table.
pub trait ProcTable {
    fn info(&self, pid: u32) -> Result<ProcInfo, ProcError>;
}

/// The kernel's process table.
pub struct SystemProcs;

impl ProcTable for SystemProcs {
    fn info(&self, pid: u32) -> Result<ProcInfo, ProcError> {
        proc_info(pid)
    }
}

/// The pid of the peer on a connected unix socket.
#[cfg(unix)]
pub fn peer_pid(fd: std::os::unix::io::RawFd) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: cred and len are valid for the duration of the call.
        let ok = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        } == 0;
        (ok && cred.pid > 0).then_some(cred.pid as u32)
    }
    #[cfg(target_os = "macos")]
    {
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        // SAFETY: pid and len are valid for the duration of the call.
        let ok = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            )
        } == 0;
        (ok && pid > 0).then_some(pid as u32)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = fd;
        None
    }
}

/// The peer identity to keep for a connection: its pid bound to its start time, or `Unknown`.
pub fn identify(pid: Option<u32>) -> PeerOrigin {
    match pid.map(|pid| (pid, proc_info(pid))) {
        Some((pid, Ok(info))) => PeerOrigin::Process(PeerProcess {
            pid,
            start: info.start,
        }),
        _ => PeerOrigin::Unknown,
    }
}

/// One process from the kernel.
pub fn proc_info(pid: u32) -> Result<ProcInfo, ProcError> {
    #[cfg(target_os = "linux")]
    {
        let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            // Under `hidepid` another uid's process has no /proc entry for us, so ENOENT alone
            // does not mean it exited: `kill(pid, 0)` (not affected by hidepid) tells them apart.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(absent_or_hidden(pid))
            }
            Err(_) => return Err(ProcError::Unreadable),
        };
        // Fields after the command name: index n-3 is field n of proc(5).
        let (_, rest) = stat.rsplit_once(')').ok_or(ProcError::Unreadable)?;
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let field = |index: usize| {
            fields
                .get(index)
                .and_then(|value| value.parse::<i64>().ok())
        };
        let ppid = field(1).ok_or(ProcError::Unreadable)?;
        let session = field(3).ok_or(ProcError::Unreadable)?;
        let tty = field(4).ok_or(ProcError::Unreadable)?;
        let start = field(19).ok_or(ProcError::Unreadable)?;
        Ok(ProcInfo {
            ppid: u32::try_from(ppid).unwrap_or(0),
            session: u32::try_from(session).ok().filter(|session| *session > 0),
            tty: u64::try_from(tty).ok().filter(|tty| *tty != 0),
            start: u64::try_from(start).unwrap_or(0),
        })
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: a zeroed proc_bsdinfo is a valid out-buffer of exactly `size` bytes.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as i32;
        // SAFETY: info is a valid buffer of `size` bytes for the call.
        let read = unsafe {
            libc::proc_pidinfo(
                pid as i32,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        if read != size {
            let errno = std::io::Error::last_os_error().raw_os_error();
            return Err(if errno == Some(libc::ESRCH) {
                ProcError::Vanished
            } else {
                ProcError::Unreadable
            });
        }
        // SAFETY: getsid only reads the process table.
        let session = unsafe { libc::getsid(pid as libc::pid_t) };
        const NODEV: u32 = u32::MAX;
        Ok(ProcInfo {
            ppid: info.pbi_ppid,
            session: (session > 0).then_some(session as u32),
            tty: (info.e_tdev != NODEV && info.e_tdev != 0).then_some(u64::from(info.e_tdev)),
            start: info
                .pbi_start_tvsec
                .saturating_mul(1_000_000)
                .saturating_add(info.pbi_start_tvusec),
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        Err(ProcError::Unreadable)
    }
}

/// A pid without a readable /proc entry: `Vanished` only when the kernel says no such process
/// (`ESRCH`); a live process hidden by `hidepid` (`EPERM`, or signalable but unlisted) is
/// `Unreadable`, which ends an ancestor walk like any other uid's process instead of refusing
/// the owner for good.
#[cfg(target_os = "linux")]
pub fn absent_or_hidden(pid: u32) -> ProcError {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return ProcError::Vanished;
    };
    // SAFETY: signal 0 only checks that the process exists and may be signalled.
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    match (alive, std::io::Error::last_os_error().raw_os_error()) {
        (true, _) => ProcError::Unreadable,
        (false, Some(libc::ESRCH)) => ProcError::Vanished,
        (false, _) => ProcError::Unreadable,
    }
}

/// The daemon's pane children and the sessions and terminals they own.
#[derive(Debug, Default, Clone)]
pub struct PaneSet {
    pub pids: HashSet<u32>,
    pub sessions: HashSet<u32>,
    pub ttys: HashSet<u64>,
}

impl PaneSet {
    /// The pane children `pids`, with their sessions (a pane child is its own session leader)
    /// and controlling terminals as `table` reports them.
    pub fn of(pids: impl IntoIterator<Item = u32>, table: &impl ProcTable) -> Self {
        let mut set = PaneSet::default();
        for pid in pids {
            set.pids.insert(pid);
            set.sessions.insert(pid);
            if let Ok(info) = table.info(pid) {
                set.sessions.extend(info.session);
                set.ttys.extend(info.tty);
            }
        }
        set
    }
}

/// Why a peer may not mutate supervisor state, or `None` when it may.
pub fn refusal(origin: PeerOrigin, panes: &PaneSet, table: &impl ProcTable) -> Option<String> {
    let peer = match origin {
        PeerOrigin::TokenAuthenticated => {
            return Some("this connection proved only the transport token, which a Ferryx pane process can read too, and the daemon cannot identify its process, so it may not change the supervisor".into())
        }
        PeerOrigin::Unknown => {
            return Some("the daemon cannot identify this connection's process, so it may not change the supervisor".into())
        }
        PeerOrigin::Process(peer) => peer,
    };
    let pid = peer.pid;
    let info = match table.info(pid) {
        Ok(info) if info.start == peer.start => info,
        Ok(_) => return Some(format!("process {pid} is not the process that connected (its pid was reused); it may not change the supervisor")),
        Err(_) => return Some(format!("process {pid} could not be read; it may not change the supervisor")),
    };
    let inside = |why: String| {
        Some(format!("process {pid} runs inside a Ferryx pane ({why}); a pane process may not change the supervisor"))
    };
    if panes.pids.contains(&pid) {
        return inside(format!("pane process {pid}"));
    }
    if let Some(session) = info
        .session
        .filter(|session| panes.sessions.contains(session))
    {
        return inside(format!("pane session {session}"));
    }
    if let Some(tty) = info.tty.filter(|tty| panes.ttys.contains(tty)) {
        return inside(format!("pane terminal {tty}"));
    }
    let mut current = info.ppid;
    for _ in 0..MAX_ANCESTRY {
        if current <= 1 {
            return None;
        }
        if panes.pids.contains(&current) {
            return inside(format!("pane process {current}"));
        }
        match table.info(current) {
            Ok(next) if next.ppid == current => return None,
            Ok(next) => current = next.ppid,
            // Another uid's process (a root sshd or login): pane descendants of another uid
            // were already caught by session and terminal.
            Err(ProcError::Unreadable) => return None,
            Err(ProcError::Vanished) => {
                return Some(format!(
                    "the parent chain of process {pid} changed while it was checked (process {current} exited); retry"
                ))
            }
        }
    }
    Some(format!(
        "the parent chain of process {pid} is deeper than {MAX_ANCESTRY}"
    ))
}
