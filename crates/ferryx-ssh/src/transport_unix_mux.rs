//! Multiplexed Unix owner-death supervisor for spawned SSH bridge transports.
//!
//! Instead of spawning one `ferryx --ferryx-ssh-supervisor` process per SSH bridge connection,
//! this module maintains at most **one** long-lived supervisor process per daemon (lazily spawned
//! on the first SSH bridge, idle-exiting when zero children remain).
//!
//! ```text
//!   daemon process                         single mux supervisor             ssh children
//!   --------------                         ---------------------             ------------
//!   MuxSupervisorPool                      run_mux_supervisor()
//!     |-- control socketpair (AF_UNIX) -->   poll([control, sigchld])  --->  ssh #1 (stdio via SCM_RIGHTS)
//!     |   Spawn + SCM_RIGHTS [0,1,2]         HashMap<child_id, Child>  --->  ssh #2 (stdio via SCM_RIGHTS)
//!     |   Kill(child_id)                                               --->  ssh #N
//! ```
//!
//! * **Owner-death guarantee**: When the owning daemon dies for any reason (including `SIGKILL`),
//!   the kernel closes its end of the control `socketpair`. The mux supervisor immediately wakes
//!   from `poll()`, kills and reaps every managed `ssh` child, and exits.
//! * **Zero polling**: Child exits are reaped immediately via a `SIGCHLD` self-pipe.
//! * **Idle exit**: When zero children remain for `MUX_IDLE_TIMEOUT_MS`, the mux supervisor exits
//!   cleanly; the next `spawn_transport` transparently starts a fresh one.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child as StdChild, Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{
    clear_cloexec, libtest_supervision, pipe_cloexec, set_cloexec, supervisor_mode_available,
    supervisor_program, SUPERVISOR_ENTRY_TEST,
};

/// Hidden argv marker that puts a process into multiplexed transport-supervisor mode.
pub const MUX_SUPERVISOR_FLAG: &str = "--ferryx-ssh-supervisor-mux";

/// Test hook: control socket fd passed through the environment when running inside libtest.
const ENV_MUX_SUPERVISOR_FD: &str = "FERRYX_SSH_SUPERVISOR_MUX_FD";

/// Optional override for the mux supervisor idle exit timeout (in milliseconds), mainly for tests.
const ENV_MUX_IDLE_TIMEOUT_MS: &str = "FERRYX_SSH_SUPERVISOR_MUX_IDLE_MS";

/// Default idle timeout before an empty mux supervisor exits cleanly.
const DEFAULT_MUX_IDLE_TIMEOUT_MS: i32 = 5_000;

/// Maximum JSON control frame payload size (1 MiB).
const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Bounded wait for a Spawn/Kill/TryWait reply over the local Unix control socketpair.
const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum number of descriptors accepted in one SCM_RIGHTS control header.
const MAX_PASSED_FDS: usize = 8;

/// Bounded cache of exit codes for children that exited before the owner queried `TryWait` or `Kill`.
const MAX_REAPED_EXIT_CODES: usize = 512;

static SIGCHLD_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

static DEFAULT_MUX_POOL: OnceLock<Arc<MuxSupervisorPool>> = OnceLock::new();

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum MuxRequest {
    Spawn {
        request_id: u64,
        program: String,
        args: Vec<String>,
        envs: Vec<(String, Option<String>)>,
        cwd: Option<String>,
    },
    TryWait {
        child_id: u64,
    },
    Kill {
        child_id: u64,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum MuxResponse {
    Spawned {
        request_id: u64,
        child_id: u64,
        pid: u32,
    },
    SpawnFailed {
        request_id: u64,
        error: String,
    },
    WaitStatus {
        child_id: u64,
        exited: bool,
        code: Option<i32>,
    },
    Killed {
        child_id: u64,
    },
}

/// Checks whether this process was launched in multiplexed supervisor mode and runs it if so.
pub(super) fn try_run_mux_supervisor_mode() -> Option<i32> {
    let control_fd = requested_mux_control_fd()?;
    Some(run_mux_supervisor(control_fd))
}

fn requested_mux_control_fd() -> Option<RawFd> {
    let mut args = std::env::args_os();
    let _program = args.next();
    if args.next().as_deref() == Some(OsStr::new(MUX_SUPERVISOR_FLAG)) {
        return args
            .next()
            .and_then(|s| s.to_str().and_then(|v| v.parse::<RawFd>().ok()));
    }
    #[cfg(test)]
    {
        std::env::var(ENV_MUX_SUPERVISOR_FD)
            .ok()
            .and_then(|v| v.parse::<RawFd>().ok())
    }
    #[cfg(not(test))]
    {
        None
    }
}

/// Returns the process-wide multiplexed SSH transport supervisor pool.
///
/// The pool honors the same libtest marker as [`super::Owner::prepare`]: a test binary that set
/// `FERRYX_SSH_SUPERVISOR_LIBTEST` re-enters its ignored supervisor entry test instead of
/// passing [`MUX_SUPERVISOR_FLAG`] to a libtest harness that never dispatches it. Outside
/// `cfg(test)` the marker is ignored and only a dispatched entry point may supervise.
pub fn default_mux_pool() -> Arc<MuxSupervisorPool> {
    DEFAULT_MUX_POOL
        .get_or_init(|| {
            Arc::new(MuxSupervisorPool::new(
                libtest_supervision(None),
                None,
                None,
            ))
        })
        .clone()
}

/// Owner-side handle for one SSH transport managed by a shared [`MuxSupervisorPool`].
pub struct MuxHandle {
    pool: Arc<MuxSupervisorPool>,
    child_id: u64,
    transport_pid: u32,
    supervisor_pid: u32,
    stdio: Option<(OwnedFd, OwnedFd, OwnedFd)>,
    released: bool,
}

impl MuxHandle {
    /// The transport (`ssh`) pid reported by the mux supervisor.
    pub fn transport_pid(&self) -> u32 {
        self.transport_pid
    }

    /// The shared mux supervisor pid hosting this transport.
    #[allow(dead_code)]
    pub fn supervisor_pid(&self) -> u32 {
        self.supervisor_pid
    }

    /// Takes the parent ends of the transport stdio: `(stdin_write, stdout_read, stderr_read)`.
    pub fn take_stdio(&mut self) -> Option<(OwnedFd, OwnedFd, OwnedFd)> {
        self.stdio.take()
    }

    /// Queries the exit code of this transport child if it has already exited.
    pub fn try_wait_code(&self) -> Option<i32> {
        self.pool.try_wait_child(self.child_id)
    }

    /// Ends only this transport child; the shared mux supervisor remains alive for other children.
    pub fn shutdown(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        self.pool.kill_child(self.child_id);
    }

    /// Gives up per-connection kill on drop without ending the transport.
    ///
    /// The child stays supervised by the shared mux process and is still terminated and reaped
    /// automatically when this daemon process exits (kernel closes the mux control socketpair).
    pub fn release(&mut self) {
        self.released = true;
    }
}

impl Drop for MuxHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct MuxProcess {
    exited: Arc<AtomicBool>,
    control: OwnedFd,
    supervisor_pid: u32,
}

impl MuxProcess {
    fn reap_dead(&mut self) -> bool {
        self.exited.load(Ordering::Acquire)
    }
}

struct MuxPoolState {
    process: Option<MuxProcess>,
    next_request_id: u64,
}

/// Manages at most one shared multiplexed SSH supervisor process and multiplexes Spawn/Kill RPCs.
pub struct MuxSupervisorPool {
    state: Mutex<MuxPoolState>,
    libtest_entry: bool,
    program_override: Option<PathBuf>,
    idle_timeout_ms: Option<i32>,
}

impl MuxSupervisorPool {
    pub(crate) fn new(
        libtest_entry: bool,
        program_override: Option<PathBuf>,
        idle_timeout_ms: Option<i32>,
    ) -> Self {
        Self {
            state: Mutex::new(MuxPoolState {
                process: None,
                next_request_id: 1,
            }),
            libtest_entry,
            program_override,
            idle_timeout_ms,
        }
    }

    /// Spawns one supervised transport through the shared mux supervisor process.
    pub fn spawn_transport(
        self: &Arc<Self>,
        program: &str,
        args: &[String],
        envs: &[(OsString, Option<OsString>)],
        cwd: Option<&Path>,
    ) -> io::Result<MuxHandle> {
        if !supervisor_mode_available() && !self.libtest_entry {
            return Err(io::Error::other(
                "transport supervision is unavailable: the process entry point did not dispatch \
                 ssh::transport_unix::run_supervisor_mode()",
            ));
        }

        let env_pairs: Vec<(String, Option<String>)> = envs
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.as_ref().map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        let cwd_str = cwd.map(|p| p.to_string_lossy().into_owned());

        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // Retry once if a previously idle mux supervisor exited right as we wrote to it.
        for attempt in 0..2 {
            let stdin_pipe = pipe_cloexec()?;
            let stdout_pipe = pipe_cloexec()?;
            let stderr_pipe = pipe_cloexec()?;

            self.ensure_process_locked(&mut guard)?;
            let request_id = guard.next_request_id;
            guard.next_request_id = guard.next_request_id.wrapping_add(1).max(1);

            let req = MuxRequest::Spawn {
                request_id,
                program: program.to_string(),
                args: args.to_vec(),
                envs: env_pairs.clone(),
                cwd: cwd_str.clone(),
            };

            let child_fds = [
                stdin_pipe.0.as_raw_fd(),
                stdout_pipe.1.as_raw_fd(),
                stderr_pipe.1.as_raw_fd(),
            ];

            let (control_fd, supervisor_pid) = {
                let proc = guard.process.as_ref().expect("ensured mux process");
                (proc.control.as_raw_fd(), proc.supervisor_pid)
            };

            let send_res = send_request(control_fd, &req, &child_fds);
            // Close the child pipe ends immediately in the parent once sent (or failed).
            drop(stdin_pipe.0);
            drop(stdout_pipe.1);
            drop(stderr_pipe.1);

            let reply = send_res.and_then(|()| recv_response(control_fd, CONTROL_IO_TIMEOUT));
            match reply {
                Ok(MuxResponse::Spawned {
                    request_id: resp_id,
                    child_id,
                    pid,
                }) if resp_id == request_id => {
                    return Ok(MuxHandle {
                        pool: Arc::clone(self),
                        child_id,
                        transport_pid: pid,
                        supervisor_pid,
                        stdio: Some((stdin_pipe.1, stdout_pipe.0, stderr_pipe.0)),
                        released: false,
                    });
                }
                Ok(MuxResponse::SpawnFailed { error, .. }) => {
                    return Err(io::Error::other(format!(
                        "mux supervisor spawn failed: {error}"
                    )));
                }
                Ok(other) => {
                    self.drop_process_locked(&mut guard);
                    return Err(io::Error::other(format!(
                        "unexpected mux supervisor response: {other:?}"
                    )));
                }
                Err(error) if attempt == 0 && is_disconnect_error(&error) => {
                    self.drop_process_locked(&mut guard);
                    continue;
                }
                Err(error) => {
                    if is_disconnect_error(&error) {
                        self.drop_process_locked(&mut guard);
                    }
                    return Err(error);
                }
            }
        }

        Err(io::Error::other("mux supervisor disconnected across retry"))
    }

    fn try_wait_child(&self, child_id: u64) -> Option<i32> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let proc = guard.process.as_mut()?;
        if proc.reap_dead() {
            guard.process = None;
            return None;
        }
        let control_fd = proc.control.as_raw_fd();
        let req = MuxRequest::TryWait { child_id };
        if send_request(control_fd, &req, &[]).is_err() {
            self.drop_process_locked(&mut guard);
            return None;
        }
        match recv_response(control_fd, CONTROL_IO_TIMEOUT) {
            Ok(MuxResponse::WaitStatus {
                child_id: resp_id,
                exited: true,
                code,
            }) if resp_id == child_id => code,
            Ok(MuxResponse::WaitStatus { .. }) => None,
            Ok(_) | Err(_) => {
                self.drop_process_locked(&mut guard);
                None
            }
        }
    }

    fn kill_child(&self, child_id: u64) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(proc) = guard.process.as_mut() else {
            return;
        };
        if proc.reap_dead() {
            guard.process = None;
            return;
        }
        let control_fd = proc.control.as_raw_fd();
        let req = MuxRequest::Kill { child_id };
        if send_request(control_fd, &req, &[]).is_err()
            || recv_response(control_fd, CONTROL_IO_TIMEOUT).is_err()
        {
            self.drop_process_locked(&mut guard);
        }
    }

    fn ensure_process_locked(&self, state: &mut MuxPoolState) -> io::Result<()> {
        if let Some(proc) = state.process.as_mut() {
            if !proc.reap_dead() {
                return Ok(());
            }
            state.process = None;
        }

        let (parent_sock, child_sock) = unix_socketpair_cloexec()?;
        let program = supervisor_program(self.program_override.as_deref())?;
        let child_fd = child_sock.as_raw_fd();

        let mut command = StdCommand::new(&program);
        if self.libtest_entry {
            command
                .args(["--ignored", "--nocapture", SUPERVISOR_ENTRY_TEST])
                .env(ENV_MUX_SUPERVISOR_FD, child_fd.to_string());
        } else {
            command.arg(MUX_SUPERVISOR_FLAG).arg(child_fd.to_string());
        }
        if let Some(idle_ms) = self.idle_timeout_ms {
            command.env(ENV_MUX_IDLE_TIMEOUT_MS, idle_ms.to_string());
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        // SAFETY: `pre_exec` runs after `fork` and calls only async-signal-safe `fcntl`.
        unsafe {
            command.pre_exec(move || {
                clear_cloexec(child_fd)?;
                Ok(())
            });
        }

        let mut child = command.spawn()?;
        let supervisor_pid = child.id();
        drop(child_sock);

        // Reap the mux supervisor as soon as it exits (e.g. after idle-exit) so it never lingers
        // as a `<defunct>` zombie waiting for the next `spawn_transport()` call.
        let exited = Arc::new(AtomicBool::new(false));
        let exited_flag = Arc::clone(&exited);
        let _ = std::thread::Builder::new()
            .name("ferryx-ssh-mux-reaper".to_string())
            .spawn(move || {
                let _ = child.wait();
                exited_flag.store(true, Ordering::Release);
            });

        state.process = Some(MuxProcess {
            exited,
            control: parent_sock,
            supervisor_pid,
        });
        Ok(())
    }

    fn drop_process_locked(&self, state: &mut MuxPoolState) {
        if let Some(proc) = state.process.take() {
            // Closing the parent end of the control socketpair wakes the mux supervisor's poll()
            // with EOF/POLLHUP, causing it to kill & reap every child and exit; the background
            // reaper thread immediately reaps the supervisor itself.
            drop(proc.control);
        }
    }
}

impl Drop for MuxSupervisorPool {
    fn drop(&mut self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.drop_process_locked(&mut guard);
    }
}

fn is_disconnect_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
    )
}

extern "C" fn sigchld_handler(_sig: libc::c_int) {
    let fd = SIGCHLD_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte: u8 = b'c';
        let _ = unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
    }
}

fn validate_socket_fd(fd: RawFd) -> io::Result<()> {
    if fd < 0 {
        return Err(io::Error::other("negative descriptor"));
    }
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (stat.st_mode & libc::S_IFMT) != libc::S_IFSOCK {
        return Err(io::Error::other("not a socket"));
    }
    Ok(())
}

fn run_mux_supervisor(control_fd: RawFd) -> i32 {
    if validate_socket_fd(control_fd).is_err() || set_cloexec(control_fd).is_err() {
        return 1;
    }
    let _ = disable_sigpipe(control_fd);
    let control = unsafe { OwnedFd::from_raw_fd(control_fd) };

    let Ok((sig_read, sig_write)) = pipe_cloexec() else {
        return 1;
    };
    if set_nonblocking(sig_read.as_raw_fd()).is_err()
        || set_nonblocking(sig_write.as_raw_fd()).is_err()
    {
        return 1;
    }

    SIGCHLD_WRITE_FD.store(sig_write.as_raw_fd(), Ordering::SeqCst);
    install_sigchld_handler();

    let idle_timeout_ms = std::env::var(ENV_MUX_IDLE_TIMEOUT_MS)
        .ok()
        .and_then(|v| v.parse::<i32>().ok())
        .filter(|v| *v >= 10)
        .unwrap_or(DEFAULT_MUX_IDLE_TIMEOUT_MS);

    let mut children: HashMap<u64, StdChild> = HashMap::new();
    let mut reaped_codes: HashMap<u64, Option<i32>> = HashMap::new();
    let mut next_child_id: u64 = 1;

    loop {
        reap_exited_children(&mut children, &mut reaped_codes);

        let timeout_ms = if children.is_empty() {
            idle_timeout_ms
        } else {
            -1
        };
        let mut poll_fds = [
            libc::pollfd {
                fd: control.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sig_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        let ready = unsafe { libc::poll(poll_fds.as_mut_ptr(), 2, timeout_ms) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if ready == 0 {
            // Idle timeout with zero live children: exit cleanly so no process lingers.
            reap_exited_children(&mut children, &mut reaped_codes);
            if children.is_empty() {
                break;
            }
            continue;
        }

        if (poll_fds[1].revents & libc::POLLIN) != 0 {
            drain_nonblocking_pipe(sig_read.as_raw_fd());
            reap_exited_children(&mut children, &mut reaped_codes);
        }

        if poll_fds[0].revents != 0 {
            if (poll_fds[0].revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                break;
            }
            match recv_request(control.as_raw_fd()) {
                Ok(Some((req, fds))) => {
                    handle_mux_request(
                        control.as_raw_fd(),
                        req,
                        fds,
                        &mut children,
                        &mut reaped_codes,
                        &mut next_child_id,
                    );
                }
                Ok(None) | Err(_) => {
                    // Owner closed the control socket (normal exit, panic, or SIGKILL).
                    break;
                }
            }
        }
    }

    // Owner is gone or idle exit: kill and reap every remaining child before exiting.
    for (_, mut child) in children.drain() {
        let _ = child.kill();
        let _ = child.wait();
    }
    SIGCHLD_WRITE_FD.store(-1, Ordering::SeqCst);
    0
}

fn handle_mux_request(
    control_fd: RawFd,
    req: MuxRequest,
    fds: Vec<OwnedFd>,
    children: &mut HashMap<u64, StdChild>,
    reaped_codes: &mut HashMap<u64, Option<i32>>,
    next_child_id: &mut u64,
) {
    match req {
        MuxRequest::Spawn {
            request_id,
            program,
            args,
            envs,
            cwd,
        } => {
            if fds.len() != 3 {
                let _ = send_response(
                    control_fd,
                    &MuxResponse::SpawnFailed {
                        request_id,
                        error: format!("expected 3 stdio descriptors, got {}", fds.len()),
                    },
                );
                return;
            }
            let mut fds = fds.into_iter();
            let stdin_fd = fds.next().unwrap();
            let stdout_fd = fds.next().unwrap();
            let stderr_fd = fds.next().unwrap();

            for fd in [&stdin_fd, &stdout_fd, &stderr_fd] {
                let _ = set_cloexec(fd.as_raw_fd());
            }

            let mut cmd = StdCommand::new(&program);
            cmd.args(&args)
                .stdin(Stdio::from(stdin_fd))
                .stdout(Stdio::from(stdout_fd))
                .stderr(Stdio::from(stderr_fd));
            for (k, v) in envs {
                match v {
                    Some(val) => {
                        cmd.env(k, val);
                    }
                    None => {
                        cmd.env_remove(k);
                    }
                }
            }
            if let Some(dir) = cwd {
                cmd.current_dir(dir);
            }
            #[cfg(target_os = "linux")]
            // SAFETY: runs after `fork` and calls only async-signal-safe `prctl`.
            unsafe {
                cmd.pre_exec(|| {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                    Ok(())
                });
            }

            let spawn_result = cmd.spawn();
            // `StdCommand` retains its configured stdio descriptors after `spawn()`. Drop it
            // before replying so only the spawned child holds the pipe ends when the owner reads.
            drop(cmd);

            match spawn_result {
                Ok(child) => {
                    let pid = child.id();
                    let child_id = *next_child_id;
                    *next_child_id = next_child_id.wrapping_add(1).max(1);
                    children.insert(child_id, child);
                    let _ = send_response(
                        control_fd,
                        &MuxResponse::Spawned {
                            request_id,
                            child_id,
                            pid,
                        },
                    );
                }
                Err(error) => {
                    let _ = send_response(
                        control_fd,
                        &MuxResponse::SpawnFailed {
                            request_id,
                            error: format!("spawn {program} failed: {error}"),
                        },
                    );
                }
            }
        }
        MuxRequest::TryWait { child_id } => {
            if let Some(code) = reaped_codes.get(&child_id).copied() {
                let _ = send_response(
                    control_fd,
                    &MuxResponse::WaitStatus {
                        child_id,
                        exited: true,
                        code,
                    },
                );
                return;
            }
            let status = if let Some(child) = children.get_mut(&child_id) {
                match child.try_wait() {
                    Ok(Some(exit_status)) => {
                        let code = exit_status.code();
                        children.remove(&child_id);
                        record_reaped_exit_code(reaped_codes, child_id, code);
                        Some(code)
                    }
                    Ok(None) => None,
                    Err(_) => {
                        children.remove(&child_id);
                        record_reaped_exit_code(reaped_codes, child_id, None);
                        Some(None)
                    }
                }
            } else {
                Some(None)
            };
            let (exited, code) = match status {
                Some(code) => (true, code),
                None => (false, None),
            };
            let _ = send_response(
                control_fd,
                &MuxResponse::WaitStatus {
                    child_id,
                    exited,
                    code,
                },
            );
        }
        MuxRequest::Kill { child_id } => {
            reaped_codes.remove(&child_id);
            if let Some(mut child) = children.remove(&child_id) {
                let _ = child.kill();
                let _ = child.wait();
            }
            let _ = send_response(control_fd, &MuxResponse::Killed { child_id });
        }
    }
}

fn record_reaped_exit_code(
    reaped_codes: &mut HashMap<u64, Option<i32>>,
    child_id: u64,
    code: Option<i32>,
) {
    if reaped_codes.len() >= MAX_REAPED_EXIT_CODES {
        if let Some(&evict_id) = reaped_codes.keys().next() {
            reaped_codes.remove(&evict_id);
        }
    }
    reaped_codes.insert(child_id, code);
}

fn reap_exited_children(
    children: &mut HashMap<u64, StdChild>,
    reaped_codes: &mut HashMap<u64, Option<i32>>,
) {
    let mut finished: Vec<(u64, Option<i32>)> = Vec::new();
    children.retain(|&child_id, child| match child.try_wait() {
        Ok(None) => true,
        Ok(Some(status)) => {
            finished.push((child_id, status.code()));
            false
        }
        Err(_) => {
            finished.push((child_id, None));
            false
        }
    });
    for (child_id, code) in finished {
        record_reaped_exit_code(reaped_codes, child_id, code);
    }
}

fn install_sigchld_handler() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = sigchld_handler as *const () as usize;
        sa.sa_flags = libc::SA_RESTART | libc::SA_NOCLDSTOP;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGCHLD, &sa, std::ptr::null_mut());
    }
}

fn drain_nonblocking_pipe(fd: RawFd) {
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn disable_sigpipe(fd: RawFd) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let on: libc::c_int = 1;
        if unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&on as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = fd;
    Ok(())
}

fn ensure_above_stdio(fd: OwnedFd) -> io::Result<OwnedFd> {
    if fd.as_raw_fd() >= 3 {
        return Ok(fd);
    }
    let duped = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if duped < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(duped) })
}

fn unix_socketpair_cloexec() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let a = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let b = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    set_cloexec(a.as_raw_fd())?;
    set_cloexec(b.as_raw_fd())?;
    let a = ensure_above_stdio(a)?;
    let b = ensure_above_stdio(b)?;
    disable_sigpipe(a.as_raw_fd())?;
    disable_sigpipe(b.as_raw_fd())?;
    Ok((a, b))
}

fn send_flags() -> libc::c_int {
    #[cfg(target_os = "linux")]
    {
        libc::MSG_NOSIGNAL
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

fn send_request(fd: RawFd, req: &MuxRequest, fds: &[RawFd]) -> io::Result<()> {
    let payload = serde_json::to_vec(req)
        .map_err(|e| io::Error::other(format!("encode mux request: {e}")))?;
    send_frame(fd, &payload, fds)
}

fn send_response(fd: RawFd, resp: &MuxResponse) -> io::Result<()> {
    let payload = serde_json::to_vec(resp)
        .map_err(|e| io::Error::other(format!("encode mux response: {e}")))?;
    send_frame(fd, &payload, &[])
}

fn send_frame(fd: RawFd, payload: &[u8], fds: &[RawFd]) -> io::Result<()> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::other("mux frame too large"));
    }
    let header = (payload.len() as u32).to_be_bytes();
    send_header_with_fds(fd, &header, fds)?;
    write_all_fd(fd, payload)
}

fn send_header_with_fds(fd: RawFd, header: &[u8; 4], fds: &[RawFd]) -> io::Result<()> {
    if fds.is_empty() {
        return write_all_fd(fd, header);
    }
    let fds_bytes = std::mem::size_of_val(fds);
    let cmsg_space = unsafe { libc::CMSG_SPACE(fds_bytes as _) } as usize;
    let usize_len = cmsg_space.max(1).div_ceil(std::mem::size_of::<usize>());
    // `usize` backing guarantees `cmsghdr` alignment on both Linux and macOS.
    let mut cmsg_storage = vec![0usize; usize_len];

    let mut iov = libc::iovec {
        iov_base: header.as_ptr() as *mut libc::c_void,
        iov_len: header.len(),
    };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1 as _;
    msg.msg_control = cmsg_storage.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space as _;

    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() {
            return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(fds_bytes as _) as _;
        let data = libc::CMSG_DATA(cmsg) as *mut RawFd;
        for (index, value) in fds.iter().enumerate() {
            data.add(index).write(*value);
        }
    }

    loop {
        let sent = unsafe { libc::sendmsg(fd, &msg, send_flags()) };
        if sent < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        let sent = sent as usize;
        if sent == 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "zero-byte sendmsg on mux socket",
            ));
        }
        if sent < header.len() {
            write_all_fd(fd, &header[sent..])?;
        }
        return Ok(());
    }
}

fn write_all_fd(fd: RawFd, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let written = unsafe { libc::send(fd, buf.as_ptr().cast(), buf.len(), send_flags()) };
        if written < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "zero-byte send on mux socket",
            ));
        }
        buf = &buf[written as usize..];
    }
    Ok(())
}

fn recv_request(fd: RawFd) -> io::Result<Option<(MuxRequest, Vec<OwnedFd>)>> {
    let Some((header, fds)) = recv_header_with_fds(fd)? else {
        return Ok(None);
    };
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::other(format!("invalid mux frame length: {len}")));
    }
    let mut payload = vec![0u8; len];
    read_exact_fd(fd, &mut payload, Some(CONTROL_IO_TIMEOUT))?;
    let req: MuxRequest = serde_json::from_slice(&payload)
        .map_err(|e| io::Error::other(format!("decode mux request: {e}")))?;
    Ok(Some((req, fds)))
}

fn recv_response(fd: RawFd, timeout: Duration) -> io::Result<MuxResponse> {
    let mut header = [0u8; 4];
    read_exact_fd(fd, &mut header, Some(timeout))?;
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::other(format!(
            "invalid mux response length: {len}"
        )));
    }
    let mut payload = vec![0u8; len];
    read_exact_fd(fd, &mut payload, Some(timeout))?;
    serde_json::from_slice(&payload)
        .map_err(|e| io::Error::other(format!("decode mux response: {e}")))
}

fn recv_header_with_fds(fd: RawFd) -> io::Result<Option<([u8; 4], Vec<OwnedFd>)>> {
    let mut header = [0u8; 4];
    let mut read_total = 0usize;
    let mut received_fds: Vec<OwnedFd> = Vec::new();
    let cmsg_space =
        unsafe { libc::CMSG_SPACE((std::mem::size_of::<RawFd>() * MAX_PASSED_FDS) as _) } as usize;
    let usize_len = cmsg_space.max(1).div_ceil(std::mem::size_of::<usize>());
    let mut cmsg_storage = vec![0usize; usize_len];
    let capacity = cmsg_space.saturating_sub(unsafe { libc::CMSG_LEN(0) } as usize)
        / std::mem::size_of::<RawFd>();

    while read_total < 4 {
        let mut iov = libc::iovec {
            iov_base: header[read_total..].as_mut_ptr().cast(),
            iov_len: 4 - read_total,
        };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1 as _;
        msg.msg_control = cmsg_storage.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space as _;

        let flags = {
            #[cfg(target_os = "linux")]
            {
                libc::MSG_CMSG_CLOEXEC
            }
            #[cfg(not(target_os = "linux"))]
            {
                0
            }
        };

        let n = unsafe { libc::recvmsg(fd, &mut msg, flags) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            if read_total == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated mux header",
            ));
        }

        let mut raw_fds: Vec<RawFd> = Vec::new();
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let data_start = libc::CMSG_DATA(cmsg) as *const RawFd;
                    let header_len = libc::CMSG_LEN(0) as usize;
                    let data_len = ((*cmsg).cmsg_len as usize).saturating_sub(header_len);
                    let count = (data_len / std::mem::size_of::<RawFd>())
                        .min(capacity.saturating_sub(raw_fds.len()));
                    for i in 0..count {
                        raw_fds.push(data_start.add(i).read());
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }
        if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
            for raw_fd in raw_fds {
                if raw_fd >= 0 {
                    unsafe {
                        libc::close(raw_fd);
                    }
                }
            }
            return Err(io::Error::other("truncated SCM_RIGHTS control message"));
        }
        for raw_fd in raw_fds {
            if raw_fd >= 0 {
                let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                set_cloexec(owned.as_raw_fd())?;
                received_fds.push(owned);
            }
        }
        read_total += n as usize;
    }

    Ok(Some((header, received_fds)))
}

fn read_exact_fd(fd: RawFd, buf: &mut [u8], timeout: Option<Duration>) -> io::Result<()> {
    let deadline = timeout.map(|t| std::time::Instant::now() + t);
    let mut offset = 0usize;
    while offset < buf.len() {
        if let Some(end) = deadline {
            let remaining = end.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for mux supervisor response",
                ));
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let millis = remaining.as_millis().min(i32::MAX as u128) as i32;
            let ready = unsafe { libc::poll(&mut pfd, 1, millis) };
            if ready == 0 {
                continue;
            }
            if ready < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
        }

        let n = unsafe { libc::read(fd, buf[offset..].as_mut_ptr().cast(), buf.len() - offset) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "mux supervisor closed control socket",
            ));
        }
        offset += n as usize;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn pid_alive(pid: u32) -> bool {
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }

    fn wait_until_gone(pid: u32, timeout: Duration) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed() < timeout {
            if !pid_alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        !pid_alive(pid)
    }

    #[test]
    fn mux_supervisor_shares_one_process_across_many_transports_and_reaps_cleanly() {
        let pool = Arc::new(MuxSupervisorPool::new(true, None, Some(300)));

        let mut h1 = pool
            .spawn_transport("/bin/sh", &["-c".into(), "cat".into()], &[], None)
            .expect("spawn h1");
        let h2 = pool
            .spawn_transport("/bin/sh", &["-c".into(), "cat".into()], &[], None)
            .expect("spawn h2");
        let h3 = pool
            .spawn_transport("/bin/sh", &["-c".into(), "cat".into()], &[], None)
            .expect("spawn h3");

        // All 3 transports share exactly 1 mux supervisor process.
        assert_eq!(h1.supervisor_pid(), h2.supervisor_pid());
        assert_eq!(h2.supervisor_pid(), h3.supervisor_pid());
        let mux_pid = h1.supervisor_pid();
        assert!(pid_alive(mux_pid));

        // Verify stdio round-trip through SCM_RIGHTS pipes works on each transport.
        let (stdin1, stdout1, _stderr1) = h1.take_stdio().expect("h1 stdio");
        let mut w1 = std::fs::File::from(stdin1);
        let mut r1 = std::fs::File::from(stdout1);
        w1.write_all(b"hello-mux\n").unwrap();
        let mut buf = [0u8; 10];
        r1.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello-mux\n");

        let pid1 = h1.transport_pid();
        let pid2 = h2.transport_pid();
        let pid3 = h3.transport_pid();
        assert!(pid_alive(pid1) && pid_alive(pid2) && pid_alive(pid3));

        // Stopping h1 kills ONLY pid1; pid2, pid3, and mux_pid remain alive.
        h1.shutdown();
        assert!(wait_until_gone(pid1, Duration::from_secs(3)));
        assert!(pid_alive(pid2));
        assert!(pid_alive(pid3));
        assert!(pid_alive(mux_pid));

        // Dropping h2 and h3 kills pid2 and pid3, and then mux idle-exits after 300ms.
        drop(h2);
        drop(h3);
        assert!(wait_until_gone(pid2, Duration::from_secs(3)));
        assert!(wait_until_gone(pid3, Duration::from_secs(3)));
        assert!(
            wait_until_gone(mux_pid, Duration::from_secs(3)),
            "empty mux supervisor must idle-exit"
        );

        // Next spawn after idle-exit transparently starts a fresh mux supervisor.
        let mut h4 = pool
            .spawn_transport("/bin/sh", &["-c".into(), "sleep 30".into()], &[], None)
            .expect("spawn h4 after idle exit");
        let pid4 = h4.transport_pid();
        let mux_pid2 = h4.supervisor_pid();
        assert_ne!(mux_pid, mux_pid2);
        assert!(pid_alive(pid4));
        assert_eq!(
            h4.try_wait_code(),
            None,
            "live child must report no exit code yet"
        );

        // Verify non-zero exit status (e.g. exit 127 helper missing) is preserved via TryWait.
        let mut h5 = pool
            .spawn_transport("/bin/sh", &["-c".into(), "exit 127".into()], &[], None)
            .expect("spawn h5 exit 127");
        let (_stdin5, stdout5, _stderr5) = h5.take_stdio().expect("h5 stdio");
        let mut r5 = std::fs::File::from(stdout5);
        let mut eof_buf = Vec::new();
        r5.read_to_end(&mut eof_buf).unwrap();
        assert!(wait_until_gone(h5.transport_pid(), Duration::from_secs(3)));
        assert_eq!(h5.try_wait_code(), Some(127));
        h5.shutdown();

        h4.shutdown();
        assert!(wait_until_gone(pid4, Duration::from_secs(3)));
    }
}
