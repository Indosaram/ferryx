//! Windows peer identification for the loopback TCP daemon transport (see `supervisor_peer`).
//!
//! A TCP connection carries no peer credentials, so at accept the daemon looks the connection up
//! in the kernel's TCP table (`GetExtendedTcpTable`, `TCP_TABLE_OWNER_PID_CONNECTIONS`): the
//! client's row is the one whose local endpoint is the peer address `accept` reported and whose
//! remote endpoint is the daemon's listening address, exactly. Its owning pid is then bound to
//! that process's creation time, like `identify` on unix, and the table is read a second time
//! after the process handle is open, so the pid was the connection's owner while it was held.
//!
//! The pid is then classified by the unix rule (`supervisor_peer::refusal`): a pane child, or a
//! parent chain that reaches one, is refused. Windows does not reparent: an orphan keeps the pid
//! of its exited parent, which may be reused. So a parent counts only while its creation time is
//! not later than its child's ([`chain_parent`]), and a parent that is gone or unreadable ends
//! the chain. What the unix session id does for a reparented pane process, the pane Job Objects
//! do here: every pane child is placed in a daemon-owned job of its own right after it is
//! created, and every process it starts afterwards is in that job whatever happens to its
//! parents ([`classify`]).
//!
//! A job sets no limits, so it forbids `CREATE_BREAKAWAY_FROM_JOB`: a pane process cannot
//! leave it directly. A process started for it by a broker (explorer, Task Scheduler, WMI, an
//! out-of-process COM server) is outside both the job and the parent chain and passes: the
//! Windows counterpart of the unix `setsid` escape `supervisor_peer` accepts as a deliberate
//! one. A process a pane child starts in the instant between its creation and its job assignment (portable-pty cannot create it suspended)
//! is not in the job either; the parent chain still catches it while the pane child lives.
//!
//! Fail closed: no unique owning row, a pid that cannot be opened, a creation time that changed
//! (pid reused), a pane that could not be placed in the job, or a job that could not be made all
//! refuse, as `TokenAuthenticated` did before.
//!
//! The decoding and classification here are platform-neutral and tested everywhere; the FFI is
//! in the `cfg(windows)` `sys` module below.
use super::supervisor_peer::{PaneSet, PeerOrigin, PeerProcess, ProcTable};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// `MIB_TCP_STATE_ESTAB`.
pub const TCP_STATE_ESTABLISHED: u32 = 5;

/// One row of the kernel's TCP connection table, decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpRow {
    pub local: SocketAddr,
    pub remote: SocketAddr,
    pub state: u32,
    pub pid: u32,
}

/// A port as `MIB_TCPROW_OWNER_PID` stores it: network byte order in the low two bytes of the
/// DWORD's memory.
pub fn row_port(raw: u32) -> u16 {
    let bytes = raw.to_ne_bytes();
    u16::from_be_bytes([bytes[0], bytes[1]])
}

/// An IPv4 address as `MIB_TCPROW_OWNER_PID` stores it: an `in_addr` (network order) in a DWORD.
pub fn row_v4(raw: u32) -> Ipv4Addr {
    Ipv4Addr::from(raw.to_ne_bytes())
}

/// An IPv4 row (`MIB_TCPROW_OWNER_PID` fields, raw).
pub fn v4_row(state: u32, local: (u32, u32), remote: (u32, u32), pid: u32) -> TcpRow {
    TcpRow {
        local: SocketAddr::new(IpAddr::V4(row_v4(local.0)), row_port(local.1)),
        remote: SocketAddr::new(IpAddr::V4(row_v4(remote.0)), row_port(remote.1)),
        state,
        pid,
    }
}

/// An IPv6 row (`MIB_TCP6ROW_OWNER_PID` fields, raw: address bytes, scope id, port).
pub fn v6_row(
    state: u32,
    local: ([u8; 16], u32, u32),
    remote: ([u8; 16], u32, u32),
    pid: u32,
) -> TcpRow {
    let addr = |(ip, scope, port): ([u8; 16], u32, u32)| {
        SocketAddr::V6(std::net::SocketAddrV6::new(
            Ipv6Addr::from(ip),
            row_port(port),
            0,
            u32::from_be(scope),
        ))
    };
    TcpRow {
        local: addr(local),
        remote: addr(remote),
        state,
        pid,
    }
}

/// Address, port and (IPv6) scope equal; flow info is not part of a connection's identity.
fn same_endpoint(a: SocketAddr, b: SocketAddr) -> bool {
    match (a, b) {
        (SocketAddr::V4(a), SocketAddr::V4(b)) => a == b,
        (SocketAddr::V6(a), SocketAddr::V6(b)) => {
            a.ip() == b.ip() && a.port() == b.port() && a.scope_id() == b.scope_id()
        }
        _ => false,
    }
}

/// The pid owning the client end of the connection the daemon accepted from `peer` on
/// `listening`: the one established row whose local endpoint is `peer` and whose remote endpoint
/// is `listening`. `None` unless exactly one row matches and its pid is a real process (not the
/// idle process 0 or System 4).
pub fn owning_pid(rows: &[TcpRow], peer: SocketAddr, listening: SocketAddr) -> Option<u32> {
    let mut owners = rows.iter().filter(|row| {
        row.state == TCP_STATE_ESTABLISHED
            && same_endpoint(row.local, peer)
            && same_endpoint(row.remote, listening)
    });
    let row = owners.next()?;
    if owners.next().is_some() {
        return None;
    }
    (row.pid > 4).then_some(row.pid)
}

/// The parent a chain walk may follow: `ppid` only while that process exists and was created no
/// later than its child, so an exited parent whose pid was reused is not mistaken for it. `0`
/// ends the walk.
pub fn chain_parent(ppid: u32, child_start: u64, parent_start: Option<u64>) -> u32 {
    match parent_start {
        Some(start) if ppid > 0 && start <= child_start => ppid,
        _ => 0,
    }
}

/// The process table the Windows rule needs on top of [`ProcTable`]: pane job membership.
pub trait WinProcTable: ProcTable {
    /// Whether `peer` (still the process created at `peer.start`) is in a pane job. `Err` when
    /// that cannot be told, which refuses.
    fn in_pane_job(&self, peer: PeerProcess) -> Result<bool, String>;
}

/// Why a Windows peer may not mutate supervisor state, or `None` when it may: the unix rule
/// (pane process, parent chain), then pane job membership.
pub fn classify(origin: PeerOrigin, panes: &PaneSet, table: &impl WinProcTable) -> Option<String> {
    if let Some(why) = super::supervisor_peer::refusal(origin, panes, table) {
        return Some(why);
    }
    let PeerOrigin::Process(peer) = origin else {
        return Some("the daemon cannot identify this connection's process, so it may not change the supervisor".into());
    };
    match table.in_pane_job(peer) {
        Ok(false) => None,
        Ok(true) => Some(format!(
            "process {} runs inside a Ferryx pane (pane job); a pane process may not change the supervisor",
            peer.pid
        )),
        Err(why) => Some(format!(
            "process {} could not be checked against the Ferryx panes ({why}); it may not change the supervisor",
            peer.pid
        )),
    }
}

/// The kernel side. Every `unsafe` block is a single documented FFI call; handles are owned by
/// `OwnedHandle` and closed on drop.
#[cfg(windows)]
pub mod sys {
    use super::{chain_parent, owning_pid, v4_row, v6_row, TcpRow, WinProcTable};
    use crate::daemon::supervisor_peer::{PeerOrigin, PeerProcess, ProcError, ProcInfo, ProcTable};
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, MutexGuard};
    use windows_sys::Win32::Foundation::{
        DuplicateHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_INSUFFICIENT_BUFFER,
        ERROR_INVALID_PARAMETER, FILETIME, HANDLE, INVALID_HANDLE_VALUE, NO_ERROR, STILL_ACTIVE,
    };
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID, MIB_TCPROW_OWNER_PID,
        MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
        JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList, OpenJobObjectW,
        QueryInformationJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JOBOBJECT_BASIC_PROCESS_ID_LIST,
    };
    /// winnt.h: the right to query a job's information and its processes (`IsProcessInJob`,
    /// `QueryInformationJobObject`), nothing more.
    const JOB_OBJECT_QUERY: u32 = 0x0004;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_DUP_HANDLE,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    /// The kernel's TCP connections of one address family, decoded. `None` when the table cannot
    /// be read.
    fn tcp_rows(v6: bool) -> Option<Vec<TcpRow>> {
        let family = u32::from(if v6 { AF_INET6 } else { AF_INET });
        let mut wanted: u32 = 4096;
        // The table can grow between the size probe and the read; a few retries settle it.
        for _ in 0..8 {
            // u64 storage: 8-byte aligned, more than the 4 the row types need.
            let mut buf = vec![0u64; (wanted as usize).div_ceil(8)];
            let mut len = u32::try_from(buf.len() * 8).ok()?;
            // SAFETY: `buf` is writable for `len` bytes and outlives the call; `len` is a valid
            // in/out pointer; the class/family pair selects MIB_TCP(6)TABLE_OWNER_PID, which the
            // kernel writes within `len` bytes or answers ERROR_INSUFFICIENT_BUFFER.
            let status = unsafe {
                GetExtendedTcpTable(
                    buf.as_mut_ptr().cast(),
                    &mut len,
                    0,
                    family,
                    TCP_TABLE_OWNER_PID_CONNECTIONS,
                    0,
                )
            };
            if status == ERROR_INSUFFICIENT_BUFFER {
                wanted = len.max(wanted.saturating_mul(2));
                continue;
            }
            if status != NO_ERROR {
                return None;
            }
            let filled = (len as usize).min(buf.len() * 8);
            // SAFETY: the first `filled` bytes of `buf` are initialised (zeroed, then written).
            let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), filled) };
            return if v6 {
                rows::<MIB_TCP6ROW_OWNER_PID>(
                    bytes,
                    std::mem::offset_of!(MIB_TCP6TABLE_OWNER_PID, table),
                    |r| {
                        v6_row(
                            r.dwState,
                            (r.ucLocalAddr, r.dwLocalScopeId, r.dwLocalPort),
                            (r.ucRemoteAddr, r.dwRemoteScopeId, r.dwRemotePort),
                            r.dwOwningPid,
                        )
                    },
                )
            } else {
                rows::<MIB_TCPROW_OWNER_PID>(
                    bytes,
                    std::mem::offset_of!(MIB_TCPTABLE_OWNER_PID, table),
                    |r| {
                        v4_row(
                            r.dwState,
                            (r.dwLocalAddr, r.dwLocalPort),
                            (r.dwRemoteAddr, r.dwRemotePort),
                            r.dwOwningPid,
                        )
                    },
                )
            };
        }
        None
    }

    /// The `dwNumEntries` rows after the header, bounds-checked against the bytes written.
    fn rows<R: Copy>(
        bytes: &[u8],
        first: usize,
        decode: impl Fn(R) -> TcpRow,
    ) -> Option<Vec<TcpRow>> {
        let count = u32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
        let size = std::mem::size_of::<R>();
        let end = count.checked_mul(size)?.checked_add(first)?;
        if end > bytes.len() {
            return None;
        }
        Some(
            (0..count)
                .map(|i| {
                    // SAFETY: `first + i * size + size <= end <= bytes.len()`, and R is a plain
                    // C struct of integers and byte arrays, valid for any bit pattern; the read
                    // is unaligned-safe.
                    decode(unsafe {
                        std::ptr::read_unaligned(bytes.as_ptr().add(first + i * size).cast::<R>())
                    })
                })
                .collect(),
        )
    }

    /// `pid` opened for limited query. While the handle is open the pid cannot be reused.
    fn open(pid: u32) -> Result<OwnedHandle, ProcError> {
        // SAFETY: OpenProcess takes plain values and returns a new handle or null.
        let handle: HANDLE = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            // SAFETY: reads this thread's last-error value.
            return Err(if unsafe { GetLastError() } == ERROR_INVALID_PARAMETER {
                ProcError::Vanished
            } else {
                ProcError::Unreadable
            });
        }
        // SAFETY: `handle` is a fresh, valid process handle owned by nobody else.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    /// The process's creation time (FILETIME ticks).
    fn creation_time(process: &OwnedHandle) -> Option<u64> {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: `process` is a valid handle with query access; the four out pointers are valid.
        let ok = unsafe {
            GetProcessTimes(
                process.as_raw_handle(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        };
        if ok == 0 {
            return None;
        }
        Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }

    fn still_running(process: RawHandle) -> bool {
        let mut code = 0u32;
        // SAFETY: `process` is a valid process handle the caller holds; `code` is a valid out pointer.
        let ok = unsafe { GetExitCodeProcess(process, &mut code) };
        ok == 0 || code == STILL_ACTIVE as u32
    }

    /// The peer of an accepted loopback connection: `peer` is `accept`'s peer address and
    /// `listening` the accepted socket's local address. `TokenAuthenticated` (refused) unless
    /// the owner is found and bound to its creation time.
    pub fn identify(peer: SocketAddr, listening: SocketAddr) -> PeerOrigin {
        identified(peer, listening).map_or(PeerOrigin::TokenAuthenticated, PeerOrigin::Process)
    }

    fn identified(peer: SocketAddr, listening: SocketAddr) -> Option<PeerProcess> {
        let v6 = peer.is_ipv6();
        let pid = owning_pid(&tcp_rows(v6)?, peer, listening)?;
        let process = open(pid).ok()?;
        let start = creation_time(&process)?;
        // The pid was read before the handle pinned it: read the table again now that it cannot
        // be reused, so `start` belongs to the process that owns the connection.
        (owning_pid(&tcp_rows(v6)?, peer, listening)? == pid).then_some(PeerProcess { pid, start })
    }

    /// One job per pane child (no limits, so no breakaway: a pane's descendants stay in it). A
    /// process that already runs in a job (the daemon inherits its launcher's job, and every pane
    /// child inherits the daemon's) can only join an empty job, so one job shared by every pane
    /// takes the first pane and refuses the next with ERROR_ACCESS_DENIED.
    static PANE_JOBS: Mutex<Vec<PaneJob>> = Mutex::new(Vec::new());
    /// Set once a live pane could not be placed in the job: from then on no peer can be told
    /// apart from a pane descendant, so every gated request is refused.
    static ADOPTION_FAILED: AtomicBool = AtomicBool::new(false);
    /// Set while a recorded vault-off pane whose child still runs has a job this daemon could not
    /// open by its name: a process in that job cannot be told from one outside every pane, so a
    /// process in a job this daemon does not know is refused ([`SystemWinProcs::pane_job_of`]).
    static RECORDED_JOB_LOST: AtomicBool = AtomicBool::new(false);

    /// A pane's job, its name, the pid its pane child had when it was placed there, and the
    /// processes of the job that were given a handle to it (pid, creation time).
    struct PaneJob {
        pane: Option<u32>,
        name: String,
        job: OwnedHandle,
        kept: Vec<(u32, u64)>,
    }

    /// A fresh, unguessable name for a pane job in this logon session's namespace. A daemon that
    /// takes over (handover, restart) opens the job by the name its vault-off record keeps, so a
    /// process that left the pane is still found in it (review round 4, M3).
    fn new_job_name() -> String {
        format!("Local\\ferryx-pane-{}", uuid::Uuid::new_v4().simple())
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// The name of the job the pane child running as `pane` was placed in by this daemon.
    pub fn pane_job_name(pane: u32) -> Option<String> {
        pane_jobs()
            .iter()
            .find(|entry| entry.pane == Some(pane))
            .map(|entry| entry.name.clone())
    }

    /// Opens the jobs of recorded vault-off panes (pid, job name) that this daemon does not hold
    /// yet: those an earlier daemon created. A job's name resolves only while some handle to the
    /// job is open; the processes in it do not keep the name. The pane child holds one (see
    /// [`adopt_pane`]) and every daemon that opened the job holds one, so the name survives a
    /// handover and a restart while the pane runs, and a handover after it exited (the successor
    /// opens it during its boot sweep, while its predecessor still holds it). A job whose name no
    /// longer resolves is gone from the namespace, and its processes would be outside every known
    /// job. So every process of a known job is given a handle of its own ([`keep_names`]): the
    /// name then resolves while any process of the pane lives, also after the pane child exited
    /// and the daemon died before a successor opened the job (sps n1). A recorded job that still
    /// cannot be opened while its pane child runs refuses every process in a job this daemon does
    /// not know ([`RECORDED_JOB_LOST`]). `records` are the pane child's pid, start time and job
    /// name. Blocking.
    pub fn open_recorded_jobs(records: &[(u32, Option<u64>, String)]) {
        let mut jobs = pane_jobs();
        let mut lost = false;
        for (pane, started, name) in records {
            if jobs.iter().any(|entry| &entry.name == name) {
                continue;
            }
            let wide_name = wide(name);
            // SAFETY: `wide_name` is NUL-terminated and outlives the call; the handle is null
            // on failure and owned here otherwise.
            let job: HANDLE = unsafe { OpenJobObjectW(JOB_OBJECT_QUERY, 0, wide_name.as_ptr()) };
            if job.is_null() {
                lost |= started.is_some()
                    && ferryx_foundation::util::process_start_time(*pane) == *started;
                continue;
            }
            jobs.push(PaneJob {
                pane: Some(*pane),
                name: name.clone(),
                // SAFETY: a fresh, valid job handle owned by nobody else.
                job: unsafe { OwnedHandle::from_raw_handle(job) },
                kept: Vec::new(),
            });
        }
        RECORDED_JOB_LOST.store(lost, Ordering::SeqCst);
        keep_names(&mut jobs);
    }

    /// Gives every process of every known pane job that has none yet a query-only handle to its
    /// job, so the job's name outlives this daemon for as long as one of them runs. A process
    /// started since the last call and a pane child that exits before the next one, with this
    /// daemon dying in between, is the window left.
    fn keep_names(jobs: &mut [PaneJob]) {
        for entry in jobs.iter_mut() {
            for pid in job_processes(&entry.job) {
                // SAFETY: OpenProcess takes plain values and returns a new handle or null.
                let handle: HANDLE = unsafe {
                    OpenProcess(
                        PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION,
                        0,
                        pid,
                    )
                };
                if handle.is_null() {
                    continue;
                }
                // SAFETY: a fresh, valid process handle owned by nobody else.
                let process = unsafe { OwnedHandle::from_raw_handle(handle) };
                let Some(created) = creation_time(&process) else {
                    continue;
                };
                if entry.kept.contains(&(pid, created)) {
                    continue;
                }
                let mut kept: HANDLE = std::ptr::null_mut();
                // SAFETY: all handles are valid for the call; `kept` is a valid out pointer; the
                // duplicate lives in that process and is never used here.
                let given = unsafe {
                    DuplicateHandle(
                        GetCurrentProcess(),
                        entry.job.as_raw_handle(),
                        process.as_raw_handle(),
                        &mut kept,
                        JOB_OBJECT_QUERY,
                        0,
                        0,
                    )
                };
                if given != 0 {
                    entry.kept.push((pid, created));
                }
            }
            entry.kept.retain(|(pid, created)| {
                open(*pid).ok().and_then(|process| creation_time(&process)) == Some(*created)
            });
        }
    }

    /// The pids of the processes in `job` (up to 1024).
    fn job_processes(job: &OwnedHandle) -> Vec<u32> {
        const MAX: usize = 1024;
        // The list header (two u32) is one usize wide, then the ids.
        let mut buffer = vec![0usize; 1 + MAX];
        // SAFETY: `buffer` is writable for the size passed, aligned for the struct, and outlives
        // the call; a null return-length pointer is allowed.
        let ok = unsafe {
            QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectBasicProcessIdList,
                buffer.as_mut_ptr().cast(),
                (buffer.len() * std::mem::size_of::<usize>()) as u32,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Vec::new();
        }
        // SAFETY: the call filled the header; the ids it counts follow it inside `buffer`.
        let list = unsafe { &*buffer.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
        let count = (list.NumberOfProcessIdsInList as usize).min(MAX);
        buffer[1..=count].iter().map(|pid| *pid as u32).collect()
    }

    /// Which pane job a process is in.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum JobMembership {
        /// In no pane job.
        Outside,
        /// In the job of the pane whose child, still in that job, runs as this pid.
        Pane(u32),
        /// In the job of a pane whose child is gone, with the pid that child had (`None` when it
        /// was not known).
        ExitedPane(Option<u32>),
    }

    /// Drops this daemon's handle to the job named `name`, as a daemon that died would.
    #[cfg(test)]
    pub fn forget_job(name: &str) {
        pane_jobs().retain(|entry| entry.name != name);
    }

    /// Whether a job named `name` can be opened.
    #[cfg(test)]
    pub fn job_resolves(name: &str) -> bool {
        let wide_name = wide(name);
        // SAFETY: `wide_name` is NUL-terminated and outlives the call; a returned handle is
        // owned here and closed at once.
        let job: HANDLE = unsafe { OpenJobObjectW(JOB_OBJECT_QUERY, 0, wide_name.as_ptr()) };
        if job.is_null() {
            return false;
        }
        // SAFETY: a fresh, valid job handle owned by nobody else.
        drop(unsafe { OwnedHandle::from_raw_handle(job) });
        true
    }

    fn pane_jobs() -> MutexGuard<'static, Vec<PaneJob>> {
        PANE_JOBS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether `job` is known to hold no process. No process can join it again then, since only
    /// its own processes start processes inside it. `false` when the count cannot be read.
    fn job_is_empty(job: &OwnedHandle) -> bool {
        // SAFETY: the struct is plain integers; all-zero is valid.
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `job` is a valid job handle; `info` is writable for the size passed and outlives
        // the call; a null return-length pointer is allowed.
        let ok = unsafe {
            QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        ok != 0 && info.ActiveProcesses == 0
    }

    /// Places a newly spawned pane child in a pane job of its own. A child that already exited is
    /// skipped.
    pub fn adopt_pane(child: &dyn portable_pty::Child) {
        // The child owns its process handle and keeps it open while it is borrowed here.
        let Some(process) = child.as_raw_handle() else {
            ADOPTION_FAILED.store(true, Ordering::SeqCst);
            return;
        };
        // `None` when assigned; otherwise the OS error of the failed call.
        let failure = {
            let name = new_job_name();
            let wide_name = wide(&name);
            // SAFETY: null attributes give default security; `wide_name` is NUL-terminated and
            // outlives the call; the returned handle is null on failure and owned here otherwise.
            let job: HANDLE = unsafe { CreateJobObjectW(std::ptr::null(), wide_name.as_ptr()) };
            // SAFETY: reads this thread's last-error value, set by the call just above.
            let created = unsafe { GetLastError() };
            if job.is_null() {
                Some(created)
            } else if created == ERROR_ALREADY_EXISTS {
                // Somebody made a job of this name first: it is not ours to vouch for.
                // SAFETY: a valid handle owned here, closed once.
                drop(unsafe { OwnedHandle::from_raw_handle(job) });
                Some(created)
            } else {
                // SAFETY: `job` is a fresh, valid job handle owned by nobody else. No limits are
                // set, so the job forbids breakaway: a pane's descendants cannot leave it.
                let job = unsafe { OwnedHandle::from_raw_handle(job) };
                // SAFETY: both handles are valid for the call; the caller keeps `process` open.
                if unsafe { AssignProcessToJobObject(job.as_raw_handle(), process) } == 0 {
                    // SAFETY: reads this thread's last-error value, set by the failed call above.
                    Some(unsafe { GetLastError() })
                } else {
                    // The pane child keeps a query-only handle, so the job's name resolves for a
                    // successor daemon while the pane runs, whatever happened to this daemon.
                    let mut kept: HANDLE = std::ptr::null_mut();
                    // SAFETY: all handles are valid for the call; `kept` is a valid out pointer;
                    // the duplicate lives in the pane child and is never used here.
                    unsafe {
                        DuplicateHandle(
                            GetCurrentProcess(),
                            job.as_raw_handle(),
                            process,
                            &mut kept,
                            JOB_OBJECT_QUERY,
                            0,
                            0,
                        )
                    };
                    let mut jobs = pane_jobs();
                    jobs.retain(|entry| !job_is_empty(&entry.job));
                    jobs.push(PaneJob {
                        pane: child.process_id(),
                        name,
                        job,
                        kept: Vec::new(),
                    });
                    None
                }
            }
        };
        if let Some(os_error) = failure {
            if still_running(process) {
                tracing::warn!(
                    os_error,
                    "a pane could not be placed in the pane job; supervisor changes are refused from now on"
                );
                ADOPTION_FAILED.store(true, Ordering::SeqCst);
            }
        }
    }

    /// The live process table: parents from one Toolhelp snapshot, each process bound to its
    /// creation time when read.
    pub struct SystemWinProcs {
        parents: HashMap<u32, u32>,
    }

    impl SystemWinProcs {
        pub fn snapshot() -> Option<Self> {
            // SAFETY: plain values; returns INVALID_HANDLE_VALUE on failure.
            let snapshot: HANDLE = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
            if snapshot == INVALID_HANDLE_VALUE {
                return None;
            }
            // SAFETY: a fresh, valid snapshot handle owned by nobody else.
            let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
            // SAFETY: PROCESSENTRY32W is plain data; all-zero is valid.
            let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut parents = HashMap::new();
            // SAFETY: valid snapshot handle and an entry whose dwSize is set.
            let mut more = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } != 0;
            while more {
                parents.insert(entry.th32ProcessID, entry.th32ParentProcessID);
                // SAFETY: as above.
                more = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } != 0;
            }
            Some(Self { parents })
        }
    }

    impl ProcTable for SystemWinProcs {
        fn info(&self, pid: u32) -> Result<ProcInfo, ProcError> {
            let process = open(pid)?;
            let start = creation_time(&process).ok_or(ProcError::Unreadable)?;
            let ppid = *self.parents.get(&pid).ok_or(ProcError::Unreadable)?;
            let parent_start = open(ppid).ok().and_then(|parent| creation_time(&parent));
            Ok(ProcInfo {
                ppid: chain_parent(ppid, start, parent_start),
                session: None,
                tty: None,
                start,
            })
        }
    }

    /// Whether `process` is in any job; `Err` when that cannot be read.
    fn in_any_job(process: &OwnedHandle) -> Result<bool, String> {
        let mut inside = 0;
        // SAFETY: a valid process handle, a null job (any job) and a valid out pointer.
        let ok =
            unsafe { IsProcessInJob(process.as_raw_handle(), std::ptr::null_mut(), &mut inside) };
        if ok == 0 {
            return Err("its job membership could not be read".into());
        }
        Ok(inside != 0)
    }

    /// Whether `process` is in `job`; `Err` when that cannot be read.
    fn in_job(process: &OwnedHandle, job: &OwnedHandle) -> Result<bool, String> {
        let mut inside = 0;
        // SAFETY: both handles are valid for the call; `inside` is a valid out pointer.
        let ok =
            unsafe { IsProcessInJob(process.as_raw_handle(), job.as_raw_handle(), &mut inside) };
        if ok == 0 {
            return Err("its job membership could not be read".into());
        }
        Ok(inside != 0)
    }

    /// Whether the job of the pane whose child had `pane` as its pid still holds a process: the
    /// pane, or a process that left it. A successor knows its predecessor's jobs once it opened
    /// them by name ([`open_recorded_jobs`]).
    pub fn pane_job_holds_processes(pane: u32) -> bool {
        pane_jobs()
            .iter()
            .any(|entry| entry.pane == Some(pane) && !job_is_empty(&entry.job))
    }

    impl SystemWinProcs {
        /// Which pane job `peer` (still the process created at `peer.start`) is in, and whose.
        /// `Err` when that cannot be told.
        pub fn pane_job_of(&self, peer: PeerProcess) -> Result<JobMembership, String> {
            if ADOPTION_FAILED.load(Ordering::SeqCst) {
                return Err("a pane could not be placed in the pane job".into());
            }
            let jobs = pane_jobs();
            let lost = RECORDED_JOB_LOST.load(Ordering::SeqCst);
            if jobs.is_empty() && !lost {
                return Ok(JobMembership::Outside);
            }
            let process =
                open(peer.pid).map_err(|_| "the process could not be opened".to_string())?;
            if creation_time(&process) != Some(peer.start) {
                return Err("its pid was reused".into());
            }
            for entry in jobs.iter() {
                if !in_job(&process, &entry.job)? {
                    continue;
                }
                // The pane child's pid names that pane only while the child is in this job: a
                // reused pid is another process, outside it.
                let running = entry.pane.filter(|pane| {
                    open(*pane)
                        .ok()
                        .is_some_and(|child| in_job(&child, &entry.job) == Ok(true))
                });
                return Ok(
                    running.map_or(JobMembership::ExitedPane(entry.pane), JobMembership::Pane)
                );
            }
            if lost && in_any_job(&process)? {
                return Err("a vault-off pane's job could not be reopened".into());
            }
            Ok(JobMembership::Outside)
        }
    }

    impl WinProcTable for SystemWinProcs {
        fn in_pane_job(&self, peer: PeerProcess) -> Result<bool, String> {
            self.pane_job_of(peer)
                .map(|membership| membership != JobMembership::Outside)
        }
    }
}
