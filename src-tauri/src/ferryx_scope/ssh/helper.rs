//! Standalone headless helper. No GUI initialization or existing daemon adoption.
use base64::prelude::*;
use portable_pty::{CommandBuilder, PtySize};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use crate::scoped_contracts::{Epoch, TargetRef};

pub use crate::dag_journal;
use crate::worktree_naming;

#[path = "dag_stream.rs"]
pub mod dag_stream;

#[path = "agent_state.rs"]
pub mod agent_state;

#[path = "reactor.rs"]
pub(crate) mod reactor;

#[cfg(unix)]
#[path = "upgrade.rs"]
pub(crate) mod upgrade;

pub const MAX_FRAME: usize = 1024 * 1024;
pub const RING_BYTES: usize = 512 * 1024;
const MAX_COMPLETED_SPAWNS: usize = 1024;
const EXITED_SESSION_TTL: std::time::Duration = std::time::Duration::from_secs(300);
const MAX_EXITED_SESSIONS: usize = 32;
/// How long an exited session waits for its child to become reapable: a PTY reports EOF a
/// moment before the kernel finishes the child's exit.
const EXIT_SETTLE: Duration = Duration::from_millis(100);
/// Default for how long a helper with no PTY and no connection stays up.
pub(crate) const IDLE_EXIT_AFTER: Duration = Duration::from_secs(600);

#[inline]
fn base64_encoded_len(raw_len: usize) -> usize {
    raw_len.div_ceil(3).saturating_mul(4)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Request {
    pub protocol: u32,
    pub token: String,
    pub op: String,
    #[serde(default)]
    pub params: Value,
}

pub fn read_frame(reader: &mut impl Read) -> Result<Option<Value>, String> {
    let mut header = [0; 4];
    match reader.read(&mut header[..1]) {
        Ok(0) => return Ok(None),
        Ok(_) => (),
        Err(e) => return Err(e.to_string()),
    }
    reader
        .read_exact(&mut header[1..])
        .map_err(|e| e.to_string())?;
    let len = u32::from_be_bytes(header) as usize;
    if len > MAX_FRAME {
        return Err("INVALID_REQUEST: frame exceeds 1 MiB".into());
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).map_err(|e| e.to_string())?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| e.to_string())
}

pub fn write_frame(writer: &mut impl Write, value: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_FRAME {
        return Err("INVALID_REQUEST: frame exceeds 1 MiB".into());
    }
    writer
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .and_then(|_| writer.write_all(&bytes))
        .and_then(|_| writer.flush())
        .map_err(|e| e.to_string())
}

pub(crate) struct Output {
    next: u64,
    bytes: usize,
    chunks: VecDeque<(u64, Vec<u8>)>,
    exited: bool,
    exited_at: Option<std::time::Instant>,
    pub(crate) agent_revision: u64,
    pub(crate) agent_state: Option<agent_state::AgentStateSnapshot>,
}

impl Output {
    fn new() -> Self {
        Self {
            next: 1,
            bytes: 0,
            chunks: VecDeque::new(),
            exited: false,
            exited_at: None,
            agent_revision: 0,
            agent_state: None,
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        let seq = self.next;
        self.next += 1;
        self.bytes += bytes.len();
        self.chunks.push_back((seq, bytes.to_vec()));
        while self.bytes > RING_BYTES {
            let Some((_, dropped)) = self.chunks.pop_front() else {
                break;
            };
            self.bytes -= dropped.len();
        }
    }

    fn mark_exited(&mut self) {
        self.exited = true;
        if self.exited_at.is_none() {
            self.exited_at = Some(std::time::Instant::now());
        }
    }

    /// True once a `pty.read` after `after` (and `agent_after`) would return without waiting.
    fn ready(&self, after: u64, agent_after: Option<u64>) -> bool {
        let no_output = self.next <= after.saturating_add(1);
        let revision_unchanged = match agent_after {
            None => true,
            Some(requested) => self.agent_revision == requested,
        };
        !(no_output && !self.exited && revision_unchanged)
    }
}

/// Input written to a PTY but not yet taken by it. A `pty.write` is answered once its bytes
/// are written, without a thread blocked on a child that is not reading.
#[derive(Default)]
struct PtyInput {
    queue: VecDeque<u8>,
    enqueued: u64,
    written: u64,
    failed: Option<String>,
    /// Windows: a writer thread owns the ConPTY input pipe right now.
    #[cfg(windows)]
    writer_running: bool,
    /// Test seam: holds queued input back, as a child that stopped reading would.
    #[cfg(test)]
    held: bool,
}

/// Windows: the ConPTY input pipe while no writer thread holds it, and the event-loop waker the
/// writer calls after each write.
#[cfg(windows)]
struct ConptyInput {
    pipe: Box<dyn Write + Send>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

/// Windows: how long a writer thread waits for more input before it hands the pipe back and
/// exits, so a burst of keystrokes reuses one thread and an idle pane holds none.
#[cfg(windows)]
const INPUT_WRITER_LINGER: Duration = Duration::from_secs(2);

/// Stack of the per-ConPTY reader and writer threads.
#[cfg(windows)]
const CONPTY_THREAD_STACK: usize = 64 * 1024;

/// The I/O side of one PTY session, shared by the session and whatever moves its bytes: the
/// event loop on Unix; on Windows one reader thread per ConPTY and a writer thread only while
/// input is pending.
pub(crate) struct PtyIo {
    session_id: String,
    output: Arc<(Mutex<Output>, Condvar)>,
    input: Mutex<PtyInput>,
    input_changed: Condvar,
    /// The master, non-blocking. Owned here, so it stays open while the loop watches it.
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
    /// `None` while a writer thread holds the pipe (or after it failed).
    #[cfg(windows)]
    writer: Mutex<Option<ConptyInput>>,
}

impl PtyIo {
    fn push_output(&self, bytes: &[u8]) {
        let (lock, signal) = &*self.output;
        if let Ok(mut state) = lock.lock() {
            state.append(bytes);
        }
        signal.notify_all();
    }

    /// The child side closed: readers see `exited`, its agent token stops working and pending
    /// input fails instead of waiting forever.
    fn exited(&self, agent: Option<&agent_state::AgentStateServer>) {
        let (lock, signal) = &*self.output;
        if let Ok(mut state) = lock.lock() {
            state.mark_exited();
        }
        signal.notify_all();
        if let Some(server) = agent {
            server.revoke(&self.session_id);
        }
        self.close_input("PTY closed");
    }

    /// Queues input and returns the ticket that is done once every byte up to it is written.
    /// On Windows this starts the session's writer thread when none is running.
    fn enqueue(self: &Arc<Self>, bytes: &[u8]) -> Result<u64, String> {
        let mut input = self.input.lock().map_err(|e| e.to_string())?;
        if let Some(error) = &input.failed {
            return Err(error.clone());
        }
        input.queue.extend(bytes);
        input.enqueued += bytes.len() as u64;
        let ticket = input.enqueued;
        #[cfg(windows)]
        let start_writer = !std::mem::replace(&mut input.writer_running, true);
        drop(input);
        self.input_changed.notify_all();
        #[cfg(windows)]
        if start_writer {
            let io = self.clone();
            if let Err(error) = std::thread::Builder::new()
                .name("ferryx-ssh-pty-input".into())
                .stack_size(CONPTY_THREAD_STACK)
                .spawn(move || io.pump_input())
            {
                let error = format!("RESOURCE_EXHAUSTED: ConPTY writer: {error}");
                self.close_input(&error);
                return Err(error);
            }
        }
        Ok(ticket)
    }

    fn ticket_done(&self, ticket: u64) -> Option<Result<(), String>> {
        let input = match self.input.lock() {
            Ok(input) => input,
            Err(error) => return Some(Err(error.to_string())),
        };
        if input.written >= ticket {
            return Some(Ok(()));
        }
        input.failed.clone().map(Err)
    }

    fn wait_ticket(&self, ticket: u64) -> Result<(), String> {
        let mut input = self.input.lock().map_err(|e| e.to_string())?;
        loop {
            if input.written >= ticket {
                return Ok(());
            }
            if let Some(error) = &input.failed {
                return Err(error.clone());
            }
            input = self.input_changed.wait(input).map_err(|e| e.to_string())?;
        }
    }

    fn close_input(&self, reason: &str) {
        if let Ok(mut input) = self.input.lock() {
            if input.failed.is_none() {
                input.failed = Some(reason.to_string());
            }
            input.queue.clear();
        }
        self.input_changed.notify_all();
    }

    /// Writes as much queued input as the PTY takes without blocking; true while some remains.
    #[cfg(unix)]
    fn flush(&self) -> bool {
        use std::os::fd::AsRawFd as _;
        let Ok(mut input) = self.input.lock() else {
            return false;
        };
        #[cfg(test)]
        if input.held {
            // Nothing to do until the test releases it; `release_input_for_test` flushes.
            return false;
        }
        let mut progressed = false;
        while !input.queue.is_empty() && input.failed.is_none() {
            let (chunk, _) = input.queue.as_slices();
            // SAFETY: the descriptor is open for the life of `self`, and `chunk` is valid for
            // reads of its whole length.
            let n = unsafe { libc::write(self.fd.as_raw_fd(), chunk.as_ptr().cast(), chunk.len()) };
            if n >= 0 {
                let n = n as usize;
                input.queue.drain(..n);
                input.written += n as u64;
                progressed = true;
                continue;
            }
            let error = std::io::Error::last_os_error();
            match error.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => break,
                _ => {
                    input.failed = Some(error.to_string());
                    input.queue.clear();
                    progressed = true;
                }
            }
        }
        let pending = !input.queue.is_empty() && input.failed.is_none();
        drop(input);
        if progressed {
            self.input_changed.notify_all();
        }
        pending
    }

    /// Windows: the writer thread's loop. ConPTY pipes cannot be watched by the event loop, so
    /// a thread blocks on the session's pipe while input is pending. Once the queue has stayed
    /// empty for `INPUT_WRITER_LINGER` it hands the pipe back and exits; the next `enqueue`
    /// starts a new one. Both happen under the input lock, so input is never left unwritten.
    #[cfg(windows)]
    fn pump_input(&self) {
        let Some(mut conpty) = self.writer.lock().ok().and_then(|mut slot| slot.take()) else {
            self.close_input("ConPTY input pipe unavailable");
            return;
        };
        loop {
            let batch: Vec<u8> = {
                let Ok(mut input) = self.input.lock() else {
                    return;
                };
                let mut idle_since: Option<Instant> = None;
                loop {
                    if input.failed.is_some() {
                        input.writer_running = false;
                        return;
                    }
                    #[cfg(test)]
                    let held = input.held;
                    #[cfg(not(test))]
                    let held = false;
                    if !input.queue.is_empty() && !held {
                        break;
                    }
                    if !input.queue.is_empty() {
                        idle_since = None;
                        input = match self.input_changed.wait(input) {
                            Ok(input) => input,
                            Err(_) => return,
                        };
                        continue;
                    }
                    let since = *idle_since.get_or_insert_with(Instant::now);
                    let left = INPUT_WRITER_LINGER.saturating_sub(since.elapsed());
                    if left.is_zero() {
                        if let Ok(mut slot) = self.writer.lock() {
                            *slot = Some(conpty);
                        }
                        input.writer_running = false;
                        drop(input);
                        self.input_changed.notify_all();
                        return;
                    }
                    input = match self.input_changed.wait_timeout(input, left) {
                        Ok((input, _)) => input,
                        Err(_) => return,
                    };
                }
                input.queue.iter().copied().collect()
            };
            let result = conpty
                .pipe
                .write_all(&batch)
                .and_then(|_| conpty.pipe.flush());
            if let Ok(mut input) = self.input.lock() {
                match result {
                    Ok(()) => {
                        let taken = batch.len().min(input.queue.len());
                        input.queue.drain(..taken);
                        input.written += batch.len() as u64;
                    }
                    Err(error) => {
                        input.failed = Some(error.to_string());
                        input.queue.clear();
                    }
                }
            }
            self.input_changed.notify_all();
            (conpty.wake)();
        }
    }

    /// Test seam: waits until no writer thread holds the ConPTY input pipe.
    #[cfg(all(test, windows))]
    fn wait_input_writer_idle(&self, timeout: Duration) -> bool {
        let Ok(input) = self.input.lock() else {
            return false;
        };
        self.input_changed
            .wait_timeout_while(input, timeout, |input| input.writer_running)
            .map(|(input, _)| !input.writer_running)
            .unwrap_or(false)
    }

    #[cfg(test)]
    fn hold_input(&self, held: bool) {
        if let Ok(mut input) = self.input.lock() {
            input.held = held;
        }
        self.input_changed.notify_all();
    }

    /// Test seam: waits until some written input is still queued.
    #[cfg(test)]
    fn wait_input_pending(&self, timeout: std::time::Duration) -> bool {
        let Ok(input) = self.input.lock() else {
            return false;
        };
        self.input_changed
            .wait_timeout_while(input, timeout, |input| input.enqueued == input.written)
            .map(|(input, _)| input.enqueued > input.written)
            .unwrap_or(false)
    }
}

/// A duplicate of the PTY master for the event loop, switched to non-blocking. The flag is
/// shared with portable-pty's own descriptor, which on Unix is only used for resize.
#[cfg(unix)]
fn nonblocking_master(fd: std::os::fd::RawFd) -> Result<std::os::fd::OwnedFd, String> {
    use std::os::fd::FromRawFd as _;
    // SAFETY: fcntl on a descriptor this process owns; F_DUPFD_CLOEXEC returns a new one that
    // nothing else owns, so handing it to OwnedFd is sound.
    let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if duplicate < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    // SAFETY: `duplicate` is a fresh descriptor owned by nothing else.
    let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(duplicate) };
    // SAFETY: plain flag manipulation on the descriptor just created.
    let flags = unsafe { libc::fcntl(duplicate, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(duplicate, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(owned)
}

/// Windows: the ConPTY reader thread, with a small stack. It wakes the event loop after every
/// chunk so parked reads are answered. Input has no thread of its own until some is queued
/// (`PtyIo::enqueue`).
#[cfg(windows)]
fn start_conpty_reader(
    io: Arc<PtyIo>,
    mut reader: Box<dyn Read + Send>,
    agent: Option<Arc<agent_state::AgentStateServer>>,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Result<(), String> {
    std::thread::Builder::new()
        .name("ferryx-ssh-pty-output".into())
        .stack_size(CONPTY_THREAD_STACK)
        .spawn(move || {
            let mut buffer = [0; 8192];
            while let Ok(n) = reader.read(&mut buffer) {
                if n == 0 {
                    break;
                }
                io.push_output(&buffer[..n]);
                wake();
            }
            io.exited(agent.as_deref());
            wake();
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// The outcome of a request the event loop dispatched: answered, or parked until `Wait` is
/// ready or its deadline passes.
enum Handled {
    Done(Result<Value, String>),
    Park(Wait, Option<std::time::Instant>),
    /// `upgrade`: the event loop re-executes the helper once every connection is idle.
    #[cfg(unix)]
    Upgrade(upgrade::UpgradeRequest),
}

/// A request that cannot be answered yet. Each variant holds what answering needs, so a
/// session stopped while a read is parked still answers with `exited`.
enum Wait {
    Read {
        target: TargetRef,
        session: Arc<Session>,
        params: Value,
        after: u64,
        agent_after: Option<u64>,
    },
    Dag(dag_stream::DagWait),
    #[cfg_attr(windows, allow(dead_code))]
    Flush {
        io: Arc<PtyIo>,
        ticket: u64,
    },
}

impl Wait {
    fn ready(&self) -> bool {
        match self {
            Wait::Read {
                session,
                after,
                agent_after,
                ..
            } => session
                .output
                .0
                .lock()
                .map(|state| state.ready(*after, *agent_after))
                .unwrap_or(true),
            Wait::Dag(wait) => wait.ready(),
            Wait::Flush { io, ticket } => io.ticket_done(*ticket).is_some(),
        }
    }
}

struct Session {
    target: TargetRef,
    pid: u32,
    cwd: PathBuf,
    dimensions: Mutex<(u16, u16)>,
    /// A ConPTY is resized through its portable-pty master; on Unix `io.fd` is the master.
    #[cfg(windows)]
    master: Mutex<Box<dyn portable_pty::MasterPty + Send>>,
    child: Mutex<SessionChild>,
    output: Arc<(Mutex<Output>, Condvar)>,
    io: Arc<PtyIo>,
}

impl Session {
    fn output_exited(&self) -> bool {
        self.output
            .0
            .lock()
            .map(|state| state.exited)
            .unwrap_or(true)
    }

    /// The child's exit once it has been reaped; an exited session gets [`EXIT_SETTLE`] for
    /// its child to become reapable.
    fn exit_status(&self) -> Option<ChildExit> {
        let exited = self.output_exited();
        let mut child = self.child.lock().ok()?;
        if !exited {
            return child.try_exit().ok().flatten();
        }
        let deadline = Instant::now() + EXIT_SETTLE;
        loop {
            match child.try_exit() {
                Ok(Some(exit)) => return Some(exit),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                _ => return None,
            }
        }
    }

    /// The child's exit if it has already been reaped or can be now, without waiting.
    fn reaped(&self) -> Option<ChildExit> {
        self.child.lock().ok()?.try_exit().ok().flatten()
    }

    /// A session counts against idle exit and `retire` until its PTY closed or its child ended.
    fn live(&self) -> bool {
        !self.output_exited() && self.reaped().is_none()
    }
}

/// How a session's child ended, reported (as `exitCode` or `exitSignal`) once it was reaped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChildExit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exit_signal: Option<i32>,
}

impl ChildExit {
    #[cfg(unix)]
    fn from_wait_status(status: libc::c_int) -> Self {
        if libc::WIFSIGNALED(status) {
            Self {
                exit_code: None,
                exit_signal: Some(libc::WTERMSIG(status)),
            }
        } else {
            Self {
                exit_code: Some(libc::WEXITSTATUS(status)),
                exit_signal: None,
            }
        }
    }

    fn annotate(exit: Option<Self>, response: &mut Value) {
        let Some(exit) = exit else {
            return;
        };
        if let Some(code) = exit.exit_code {
            response["exitCode"] = json!(code);
        }
        if let Some(signal) = exit.exit_signal {
            response["exitSignal"] = json!(signal);
        }
    }
}

/// The process a session runs. On Unix it is tracked by PID alone, so a helper that re-executed
/// itself in place still reaps, and reports the exit of, children its previous image spawned.
struct SessionChild {
    #[cfg(unix)]
    pid: libc::pid_t,
    #[cfg(windows)]
    child: Box<dyn portable_pty::Child + Send + Sync>,
    exit: Option<ChildExit>,
}

impl SessionChild {
    /// Reaps the child if it has ended, without blocking.
    fn try_exit(&mut self) -> std::io::Result<Option<ChildExit>> {
        if self.exit.is_some() {
            return Ok(self.exit);
        }
        #[cfg(unix)]
        {
            let mut status = 0;
            // SAFETY: waitpid on this process's own child with a valid status pointer.
            let reaped = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
            if reaped < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if reaped == self.pid {
                self.exit = Some(ChildExit::from_wait_status(status));
            }
        }
        #[cfg(windows)]
        if let Some(status) = self.child.try_wait()? {
            self.exit = Some(ChildExit {
                exit_code: Some(status.exit_code() as i32),
                exit_signal: None,
            });
        }
        Ok(self.exit)
    }

    /// Ends the child and reaps it: `pty.stop`.
    fn stop(&mut self) -> std::io::Result<()> {
        if self.try_exit()?.is_some() {
            return Ok(());
        }
        #[cfg(unix)]
        {
            // portable-pty's order: SIGHUP, a short grace period, then SIGKILL.
            // SAFETY: kill takes no pointers; `pid` is this process's unreaped child.
            if unsafe { libc::kill(self.pid, libc::SIGHUP) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            for attempt in 0..5 {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_millis(50));
                }
                if self.try_exit()?.is_some() {
                    return Ok(());
                }
            }
            // SAFETY: as above.
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
            loop {
                let mut status = 0;
                // SAFETY: blocking waitpid on this process's own child.
                let reaped = unsafe { libc::waitpid(self.pid, &mut status, 0) };
                if reaped == self.pid {
                    self.exit = Some(ChildExit::from_wait_status(status));
                    return Ok(());
                }
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
        #[cfg(windows)]
        {
            self.child.kill()?;
            let status = self.child.wait()?;
            self.exit = Some(ChildExit {
                exit_code: Some(status.exit_code() as i32),
                exit_signal: None,
            });
            Ok(())
        }
    }
}

/// Resizes a Unix PTY through its master, as portable-pty does.
#[cfg(unix)]
fn resize_master(fd: &std::os::fd::OwnedFd, cols: u16, rows: u16) -> Result<(), String> {
    use std::os::fd::AsRawFd as _;
    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCSWINSZ reads one `winsize` from a valid pointer; the descriptor is open.
    if unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ as _, &size as *const _) } != 0 {
        return Err(format!(
            "failed to ioctl(TIOCSWINSZ): {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

#[derive(Clone)]
struct SpawnRecord {
    target: TargetRef,
    pid: u32,
    params: Value,
}

#[derive(Clone)]
enum SpawnState {
    InProgress { params: Value },
    Completed(SpawnRecord),
}

#[derive(Default)]
struct SpawnRegistry {
    entries: HashMap<String, SpawnState>,
    completed_order: VecDeque<String>,
}

impl SpawnRegistry {
    fn get(&self, req_id: &str) -> Option<&SpawnState> {
        self.entries.get(req_id)
    }

    fn insert_in_progress(&mut self, req_id: String, params: Value) {
        self.entries
            .insert(req_id, SpawnState::InProgress { params });
    }

    fn complete(&mut self, req_id: String, record: SpawnRecord) {
        self.entries
            .insert(req_id.clone(), SpawnState::Completed(record));
        self.completed_order.push_back(req_id);
        while self.completed_order.len() > MAX_COMPLETED_SPAWNS {
            if let Some(oldest) = self.completed_order.pop_front() {
                if matches!(self.entries.get(&oldest), Some(SpawnState::Completed(_))) {
                    self.entries.remove(&oldest);
                }
            }
        }
    }

    fn cancel_in_progress(&mut self, req_id: &str) -> bool {
        if matches!(
            self.entries.get(req_id),
            Some(SpawnState::InProgress { .. })
        ) {
            self.entries.remove(req_id);
            true
        } else {
            false
        }
    }
}

struct SpawnReservationGuard<'a> {
    req_id: String,
    spawns: &'a Mutex<SpawnRegistry>,
    cv: &'a Condvar,
    completed: bool,
}

impl<'a> Drop for SpawnReservationGuard<'a> {
    fn drop(&mut self) {
        if !self.completed {
            if let Ok(mut spawns) = self.spawns.lock() {
                if spawns.cancel_in_progress(&self.req_id) {
                    self.cv.notify_all();
                }
            }
        }
    }
}

#[cfg(test)]
type SpawnHook = Arc<dyn Fn(&str) + Send + Sync>;

pub struct Runtime {
    root: PathBuf,
    host: String,
    owner: String,
    epoch: Epoch,
    token: String,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    projects: Mutex<HashMap<String, PathBuf>>,
    spawns: Mutex<SpawnRegistry>,
    spawns_cv: Condvar,
    dag_streams: dag_stream::DagStreams,
    pub(crate) agent_state: Option<Arc<agent_state::AgentStateServer>>,
    reactor: Arc<reactor::Reactor>,
    /// Set by `retire`: no new sessions, and the helper exits once its last PTY has ended.
    retiring: AtomicBool,
    /// How many times this process re-executed itself in place.
    generation: u64,
    /// How long the helper stays up with no PTY and no connection; `None` never exits.
    idle_exit: Mutex<Option<Duration>>,
    stop: (Mutex<Option<StopReason>>, Condvar),
    /// The runtime roots this process serves, with the lock that makes each one its own.
    roots: Mutex<Vec<HeldRoot>>,
    #[cfg(test)]
    spawn_hook: Mutex<Option<SpawnHook>>,
}

/// Why the event loop asked the helper to exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopReason {
    /// No PTY and no connection for the idle-exit period.
    Idle,
    /// `retire` was requested and the last PTY ended.
    Retired,
}

impl std::fmt::Display for StopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            StopReason::Idle => "idle",
            StopReason::Retired => "retired",
        })
    }
}

/// A runtime root served by this process: its `runtime.lock` is held for the life of the
/// process (and across an in-place upgrade), and on Unix its listener is inherited by it.
pub(crate) struct HeldRoot {
    pub(crate) root: PathBuf,
    /// Held for its `runtime.lock`; Unix also hands its descriptor to the upgraded image.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) lock: std::fs::File,
    #[cfg(unix)]
    pub(crate) listener_fd: std::os::fd::RawFd,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.reactor.shutdown();
    }
}

impl Runtime {
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[cfg(test)]
    pub fn set_spawn_hook(&self, hook: Option<SpawnHook>) {
        *self.spawn_hook.lock().unwrap() = hook;
    }

    pub fn new(root: PathBuf, host: String, token: String) -> Result<Self, String> {
        let agent_state = match agent_state::AgentStateServer::bind() {
            Ok(server) => Some(Arc::new(server)),
            Err(err) => {
                eprintln!("Ferryx SSH helper agent state listener unavailable: {err}");
                None
            }
        };
        Self::assemble(
            root,
            host,
            token,
            uuid::Uuid::new_v4().to_string(),
            Epoch(rand::random()),
            agent_state,
            0,
        )
    }

    /// A runtime with the given identity and no sessions; `resume` restores the rest.
    fn assemble(
        root: PathBuf,
        host: String,
        token: String,
        owner: String,
        epoch: Epoch,
        agent_state: Option<Arc<agent_state::AgentStateServer>>,
        generation: u64,
    ) -> Result<Self, String> {
        super::private_file(&root)?;
        let reactor = reactor::Reactor::start(agent_state.clone())
            .map_err(|e| format!("REMOTE_RUNTIME_INVALID: helper event loop: {e}"))?;
        Ok(Self {
            root: root.canonicalize().map_err(|e| e.to_string())?,
            host,
            owner,
            epoch,
            token,
            sessions: Mutex::new(HashMap::new()),
            projects: Mutex::new(HashMap::new()),
            spawns: Mutex::new(SpawnRegistry::default()),
            spawns_cv: Condvar::new(),
            dag_streams: dag_stream::DagStreams::with_wake(reactor.waker()),
            agent_state,
            reactor,
            retiring: AtomicBool::new(false),
            generation,
            idle_exit: Mutex::new(None),
            stop: (Mutex::new(None), Condvar::new()),
            roots: Mutex::new(Vec::new()),
            #[cfg(test)]
            spawn_hook: Mutex::new(None),
        })
    }

    /// Exits the helper after `after` with no PTY and no connection; `None` never does.
    pub(crate) fn set_idle_exit(&self, after: Option<Duration>) {
        if let Ok(mut idle_exit) = self.idle_exit.lock() {
            *idle_exit = after;
        }
        (self.reactor.waker())();
    }

    pub(crate) fn idle_exit(&self) -> Option<Duration> {
        self.idle_exit.lock().ok().and_then(|idle_exit| *idle_exit)
    }

    pub(crate) fn retiring(&self) -> bool {
        self.retiring.load(Ordering::SeqCst)
    }

    /// Sessions whose PTY is still open and whose child is still running.
    pub(crate) fn live_sessions(&self) -> usize {
        let sessions: Vec<Arc<Session>> = match self.sessions.lock() {
            Ok(sessions) => sessions.values().cloned().collect(),
            Err(_) => return 0,
        };
        sessions.iter().filter(|session| session.live()).count()
    }

    /// Keeps `root` (and its lock) as one this process serves.
    pub(crate) fn hold_root(&self, held: HeldRoot) {
        if let Ok(mut roots) = self.roots.lock() {
            roots.push(held);
        }
    }

    pub(crate) fn held_roots(&self) -> Vec<PathBuf> {
        self.roots
            .lock()
            .map(|roots| roots.iter().map(|held| held.root.clone()).collect())
            .unwrap_or_default()
    }

    /// The event loop's decision that the helper should exit; the first reason stands.
    pub(crate) fn request_stop(&self, reason: StopReason) {
        let (lock, signal) = &self.stop;
        if let Ok(mut stop) = lock.lock() {
            stop.get_or_insert(reason);
        }
        signal.notify_all();
    }

    /// Blocks until the event loop asks the helper to exit, or `timeout` passes.
    pub(crate) fn wait_for_stop(&self, timeout: Option<Duration>) -> Option<StopReason> {
        let (lock, signal) = &self.stop;
        let stop = lock.lock().ok()?;
        match timeout {
            None => signal
                .wait_while(stop, |stop| stop.is_none())
                .ok()
                .and_then(|s| *s),
            Some(timeout) => signal
                .wait_timeout_while(stop, timeout, |stop| stop.is_none())
                .ok()
                .and_then(|(s, _)| *s),
        }
    }

    /// Serves every connection `listener` accepts on the event loop.
    pub(crate) fn listen(
        self: &Arc<Self>,
        listener: reactor::IpcListener,
        journal: reactor::Journal,
    ) {
        self.reactor.listen(listener, Arc::downgrade(self), journal);
    }

    /// Serves one accepted connection on the event loop; `closed` fires when it ends.
    #[cfg(test)]
    pub(crate) fn adopt(
        self: &Arc<Self>,
        stream: reactor::IpcStream,
        closed: Option<std::sync::mpsc::Sender<()>>,
    ) {
        self.reactor.adopt(stream, Arc::downgrade(self), closed);
    }

    #[cfg(test)]
    pub(crate) fn reactor_for_test(&self) -> &Arc<reactor::Reactor> {
        &self.reactor
    }

    fn authorize(&self, request: &Request) -> Result<(), String> {
        if request.protocol != 1 {
            return Err("UNSUPPORTED: helper protocol requires version 1".into());
        }
        if request.token != self.token {
            return Err("UNAUTHORIZED".into());
        }
        Ok(())
    }

    /// Authenticates a `mux.attach` request and returns the token its channels run under.
    fn attach_mux(&self, request: Value) -> Result<String, String> {
        let request: Request = serde_json::from_value(request).map_err(|e| e.to_string())?;
        self.authorize(&request)?;
        Ok(self.token.clone())
    }

    /// The event loop's entry: answers the request, or parks it when it would wait.
    fn handle_parkable(&self, request: Value, connection: u64) -> Handled {
        let request = match serde_json::from_value::<Request>(request) {
            Ok(request) => request,
            Err(error) => return Handled::Done(Err(error.to_string())),
        };
        if let Err(error) = self.authorize(&request) {
            return Handled::Done(Err(error));
        }
        match self.park(&request.op, &request.params) {
            Ok(Some(handled)) => handled,
            Ok(None) => {
                Handled::Done(self.dispatch_on_connection(&request.op, &request.params, connection))
            }
            Err(error) => Handled::Done(Err(error)),
        }
    }

    /// `Some` for the requests that would otherwise hold a thread while they wait.
    fn park(&self, op: &str, p: &Value) -> Result<Option<Handled>, String> {
        let now = std::time::Instant::now();
        let parked = match op {
            "pty.read" => {
                let wait = read_wait_ms(p);
                if wait == 0 {
                    return Ok(None);
                }
                let (target, session) = self.lookup_session(p)?;
                let after = parse_cursor(p)?;
                let agent_after = parse_agent_after_revision(p)?;
                let parked = Wait::Read {
                    target,
                    session,
                    params: p.clone(),
                    after,
                    agent_after,
                };
                (parked, Some(now + std::time::Duration::from_millis(wait)))
            }
            "dag.next" => {
                let wait_ms = p.get("waitMs").and_then(Value::as_u64).unwrap_or(0);
                if wait_ms == 0 {
                    return Ok(None);
                }
                let wait = self.dag_streams.begin_wait(text(p, "subscriptionId")?)?;
                (
                    Wait::Dag(wait),
                    Some(now + dag_stream::DagStreams::wait_bound(wait_ms)),
                )
            }
            #[cfg(unix)]
            "pty.write" => {
                let (_, session) = self.lookup_session(p)?;
                let ticket = session.io.enqueue(&write_payload(p)?)?;
                if session.io.flush() {
                    self.reactor.want_write(&session.io.session_id);
                }
                (
                    Wait::Flush {
                        io: session.io.clone(),
                        ticket,
                    },
                    None,
                )
            }
            #[cfg(unix)]
            "upgrade" => {
                return upgrade::UpgradeRequest::parse(p)
                    .map(|request| Some(Handled::Upgrade(request)))
            }
            #[cfg(not(unix))]
            "upgrade" => {
                return Err("UNSUPPORTED: in-place upgrade needs exec; send retire instead".into())
            }
            _ => return Ok(None),
        };
        let (wait, deadline) = parked;
        Ok(Some(if wait.ready() {
            Handled::Done(self.resume(wait))
        } else {
            Handled::Park(wait, deadline)
        }))
    }

    /// Answers a parked request once it is ready or its deadline passed.
    fn resume(&self, wait: Wait) -> Result<Value, String> {
        match wait {
            Wait::Read {
                target,
                session,
                params,
                ..
            } => self.read_session(&target, &session, &params, 0),
            Wait::Dag(wait) => self.dag_streams.finish_wait(wait),
            Wait::Flush { io, ticket } => match io.ticket_done(ticket) {
                Some(result) => result.map(|()| json!({ "accepted": true })),
                None => Err("REMOTE_UNAVAILABLE: PTY input still pending".into()),
            },
        }
    }

    fn lookup_session(&self, p: &Value) -> Result<(TargetRef, Arc<Session>), String> {
        let target: TargetRef = serde_json::from_value(
            p.get("target")
                .cloned()
                .ok_or("INVALID_REQUEST: target required")?,
        )
        .map_err(|e| e.to_string())?;

        if target.host_id != self.host
            || target.owner_id != self.owner
            || target.epoch != self.epoch
        {
            return Err("TARGET_EXPIRED".into());
        }

        let session = {
            let sessions = self.sessions.lock().map_err(|e| e.to_string())?;
            sessions
                .get(&target.backend_session_id)
                .cloned()
                .ok_or("NOT_FOUND")?
        };
        Ok((target, session))
    }

    pub fn handle(&self, request: Request) -> Result<Value, String> {
        self.handle_on_connection(request, dag_stream::DETACHED_CONNECTION)
    }

    /// Handles a request on behalf of a specific bridge connection. DAG
    /// subscriptions opened here are released when that connection closes.
    pub fn handle_on_connection(&self, request: Request, connection: u64) -> Result<Value, String> {
        self.authorize(&request)?;
        self.dispatch_on_connection(&request.op, &request.params, connection)
    }

    /// Releases every DAG subscription owned by a closed bridge connection.
    /// PTY sessions are untouched: they outlive their connection by design.
    pub fn release_connection(&self, connection: u64) {
        self.dag_streams.close_connection(connection);
    }

    /// Sweeps naturally exited sessions past [`EXITED_SESSION_TTL`] or [`MAX_EXITED_SESSIONS`]
    /// so their 512 KiB ring buffers and PTY descriptors cannot accumulate over helper lifetime.
    fn prune_exited_sessions(&self) {
        let now = std::time::Instant::now();
        let evicted: Vec<Arc<Session>> = {
            let Ok(mut sessions) = self.sessions.lock() else {
                return;
            };
            let mut exited_entries: Vec<(String, std::time::Instant)> = Vec::new();
            for (id, session) in sessions.iter() {
                let (lock, _) = &*session.output;
                if let Ok(state) = lock.lock() {
                    if state.exited {
                        exited_entries.push((id.clone(), state.exited_at.unwrap_or(now)));
                    }
                }
            }
            if exited_entries.is_empty() {
                return;
            }
            let mut to_remove = Vec::new();
            let mut surviving = Vec::new();
            for (id, at) in exited_entries {
                if now.saturating_duration_since(at) >= EXITED_SESSION_TTL {
                    to_remove.push(id);
                } else {
                    surviving.push((id, at));
                }
            }
            if surviving.len() > MAX_EXITED_SESSIONS {
                surviving.sort_by_key(|(_, at)| *at);
                let excess = surviving.len() - MAX_EXITED_SESSIONS;
                for (id, _) in surviving.into_iter().take(excess) {
                    to_remove.push(id);
                }
            }
            to_remove
                .into_iter()
                .filter_map(|id| sessions.remove(&id))
                .collect()
        };
        for session in evicted {
            self.reactor.forget_pty(&session.io.session_id);
            if let Ok(mut child) = session.child.lock() {
                // Reaps a child that ended, so evicted sessions leave no zombie behind.
                let _ = child.try_exit();
            }
            let (lock, _) = &*session.output;
            if let Ok(mut state) = lock.lock() {
                state.chunks.clear();
                state.chunks.shrink_to_fit();
                state.bytes = 0;
            }
        }
    }

    #[cfg(test)]
    pub fn dag_streams(&self) -> &dag_stream::DagStreams {
        &self.dag_streams
    }

    #[cfg(test)]
    pub fn agent_state_server(&self) -> Option<&Arc<agent_state::AgentStateServer>> {
        self.agent_state.as_ref()
    }

    /// Test seam: holds a session's queued input back, as a child that stopped reading would.
    #[cfg(test)]
    pub(crate) fn hold_input_for_test(&self, session_id: &str) -> Arc<PtyIo> {
        let io = self.sessions.lock().unwrap()[session_id].io.clone();
        io.hold_input(true);
        io
    }

    /// Test seam: lets held input through and writes it.
    #[cfg(test)]
    pub(crate) fn release_input_for_test(&self, io: &PtyIo) {
        io.hold_input(false);
        #[cfg(unix)]
        if io.flush() {
            self.reactor.want_write(&io.session_id);
        }
    }

    /// Test seam: waits until some written input is queued behind a held session.
    #[cfg(all(test, unix))]
    pub(crate) fn wait_input_pending_for_test(&self, io: &PtyIo, timeout: Duration) -> bool {
        io.wait_input_pending(timeout)
    }

    /// Test seam: true once no ConPTY writer thread runs for the session, waiting up to `timeout`.
    #[cfg(all(test, windows))]
    pub(crate) fn input_writer_idle_for_test(&self, session_id: &str, timeout: Duration) -> bool {
        let io = self.sessions.lock().unwrap()[session_id].io.clone();
        io.wait_input_writer_idle(timeout)
    }

    #[cfg(test)]
    pub fn session_token(&self, session_id: &str) -> Option<String> {
        self.agent_state
            .as_ref()
            .and_then(|s| s.get_token(session_id))
    }

    /// `pty.read` on a resolved session, waiting up to `wait` ms on this thread.
    fn read_session(
        &self,
        target: &TargetRef,
        session: &Arc<Session>,
        p: &Value,
        wait: u64,
    ) -> Result<Value, String> {
        let output = session.output.clone();
        let pid = session.pid;
        let cwd = session.cwd.clone();

        let after = parse_cursor(p)?;
        let agent_after_revision = parse_agent_after_revision(p)?;

        let (first, next, exited, agent_state_snapshot, raw_chunks) = {
            let (lock, signal) = &*output;
            let state = lock.lock().map_err(|e| e.to_string())?;

            if let Some(requested) = agent_after_revision {
                if requested > state.agent_revision {
                    return Err(
                        "INVALID_REQUEST: agentAfterRevision exceeds current revision".into(),
                    );
                }
            }

            let (state, _) = signal
                .wait_timeout_while(state, std::time::Duration::from_millis(wait), |s| {
                    !s.ready(after, agent_after_revision)
                })
                .map_err(|e| e.to_string())?;

            let first = state
                .chunks
                .front()
                .map(|(seq, _)| *seq)
                .unwrap_or(state.next);
            let next = state.next;
            let exited = state.exited;
            let agent_state_snapshot = match agent_after_revision {
                Some(requested) if state.agent_revision > requested => state.agent_state.clone(),
                _ => None,
            };

            // Copy only bounded raw chunks under the lock using exact Base64
            // size math; Base64 encoding and JSON assembly run after unlock.
            let max_response_len: usize = 900 * 1024;
            let mut raw_chunks: Vec<(u64, Vec<u8>)> = Vec::new();
            let mut current_size_estimate: usize = 256;

            for (seq, chunk_bytes) in state.chunks.iter().filter(|(seq, _)| *seq > after) {
                let chunk_est = base64_encoded_len(chunk_bytes.len()) + 80;
                if !raw_chunks.is_empty() && current_size_estimate + chunk_est > max_response_len {
                    break;
                }
                current_size_estimate += chunk_est;
                raw_chunks.push((*seq, chunk_bytes.clone()));
            }

            (first, next, exited, agent_state_snapshot, raw_chunks)
        };

        let gap = after.saturating_add(1) < first;
        let agent_state_json = agent_state_snapshot.map(|s| s.to_response_json());
        let initial_cursor = after.max(next.saturating_sub(1));

        let mut response = json!({
            "target": target,
            "pid": pid,
            "cwd": cwd,
            "cursor": initial_cursor.to_string(),
            "afterSequence": initial_cursor,
            "gap": gap,
            "exited": exited,
            "chunks": [],
        });
        if let Some(agent_state) = agent_state_json {
            response["agentState"] = agent_state;
        }
        if exited {
            ChildExit::annotate(session.exit_status(), &mut response);
        }

        // Measure empty-chunks envelope once outside the lock (+40B slack for
        // u64 decimal cursor/afterSequence width) and bound chunks in O(N).
        let envelope_len = serde_json::to_vec(&response).map(|v| v.len()).unwrap_or(0) + 40;
        let chunk_budget = MAX_FRAME.saturating_sub(1).saturating_sub(envelope_len);

        let mut response_chunks = Vec::with_capacity(raw_chunks.len());
        let mut used_chunk_bytes: usize = 0;
        let mut last_seq = after;

        for (seq, chunk_bytes) in raw_chunks {
            let seq_str = seq.to_string();
            let b64 = BASE64_STANDARD.encode(&chunk_bytes);
            // Exact JSON bytes for {"cursor":"<s1>","sequence":<s1>,"data":"<b64>"}
            // plus 1 byte for the comma separator after the first element.
            let item_len =
                35 + seq_str.len() * 2 + b64.len() + usize::from(!response_chunks.is_empty());
            if used_chunk_bytes + item_len > chunk_budget {
                break;
            }
            used_chunk_bytes += item_len;
            last_seq = seq;
            response_chunks.push(json!({
                "cursor": seq_str,
                "sequence": seq,
                "data": b64,
            }));
        }

        let cursor_num = if response_chunks.is_empty() {
            initial_cursor
        } else {
            last_seq
        };
        response["cursor"] = json!(cursor_num.to_string());
        response["afterSequence"] = json!(cursor_num);
        response["chunks"] = Value::Array(response_chunks);

        Ok(response)
    }

    fn dispatch_on_connection(
        &self,
        op: &str,
        p: &Value,
        connection: u64,
    ) -> Result<Value, String> {
        match op {
            "handshake" => {
                // Shared with the `--capabilities` CLI: the compile surface is the
                // constant, and the runtime-conditional token is advertised only
                // when the agent-state listener actually bound.
                let capabilities: Vec<String> = super::process::HELPER_CAPABILITIES
                    .iter()
                    .filter(|capability| {
                        self.agent_state.is_some()
                            || **capability != super::process::CONDITIONAL_AGENT_STATE
                    })
                    .map(|capability| (*capability).to_string())
                    .collect();
                Ok(json!({
                    "protocol": 1,
                    "capabilities": capabilities,
                    "hostId": self.host,
                    "ownerId": self.owner,
                    "epoch": self.epoch,
                    "os": std::env::consts::OS,
                    "arch": std::env::consts::ARCH,
                    "helperVersion": super::process::reported_version(),
                    "pid": std::process::id(),
                    "generation": self.generation,
                }))
            }
            "retire" => {
                // Sessions keep running; the event loop exits the helper once the last one ends.
                self.retiring.store(true, Ordering::SeqCst);
                (self.reactor.waker())();
                Ok(json!({ "retiring": true, "liveSessions": self.live_sessions() }))
            }
            "project.register" => {
                let id = text(p, "id")?;
                let raw_path = text(p, "path")?;
                let path = Path::new(raw_path)
                    .canonicalize()
                    .map_err(|e| format!("INVALID_REQUEST: invalid project path: {e}"))?;
                if !path.is_dir() {
                    return Err(
                        "INVALID_REQUEST: project path must be an existing directory".into(),
                    );
                }
                let mut projects = self.projects.lock().map_err(|e| e.to_string())?;
                if projects.get(id).is_some_and(|old| old != &path) {
                    return Err("REQUEST_CONFLICT: project target is immutable".into());
                }
                projects.insert(id.to_string(), path);
                Ok(json!({ "projectId": id }))
            }
            "project.list" => Ok(json!(self
                .projects
                .lock()
                .map_err(|e| e.to_string())?
                .keys()
                .collect::<Vec<_>>())),
            "worktree.create" => {
                let projects = self.projects.lock().map_err(|e| e.to_string())?;
                let repo = projects.get(text(p, "projectId")?).ok_or("NOT_FOUND")?;
                let slug = text(p, "slug")?;
                if slug.is_empty() || !slug.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return Err("INVALID_REQUEST: invalid slug".into());
                }
                // `wsId` is optional so requests from older desktops (projectId + slug only)
                // keep working; they land in the `remote` namespace.
                let ws = p.get("wsId").and_then(Value::as_str).unwrap_or("remote");
                if ws.is_empty()
                    || ws.starts_with('-')
                    || !ws
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                {
                    return Err("INVALID_REQUEST: invalid wsId".into());
                }
                let layout = worktree_naming::layout_for_repo(
                    worktree_naming::settings_path().as_deref(),
                    repo,
                );
                let base = repo.join(layout.worktree_dir).join(ws);
                std::fs::create_dir_all(&base).map_err(|e| e.to_string())?;
                if !base
                    .canonicalize()
                    .map_err(|e| e.to_string())?
                    .starts_with(repo)
                {
                    return Err("FORBIDDEN".into());
                }
                exclude_managed_dir(repo, layout.worktree_dir);
                let destination = base.join(slug);
                // git rejects Windows verbatim (`\\?\`) paths that come from the canonicalized repo.
                let repo_str = repo.to_string_lossy();
                let repo_arg = repo_str.strip_prefix(r"\\?\").unwrap_or(&repo_str);
                let dest_str = destination.to_string_lossy();
                let dest_arg = dest_str.strip_prefix(r"\\?\").unwrap_or(&dest_str);
                let branch = format!("{}/{ws}/{slug}", layout.branch_prefix);
                let mut command = std::process::Command::new("git");
                #[cfg(windows)]
                std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000); // CREATE_NO_WINDOW
                let output = command
                    .arg("-C")
                    .arg(repo_arg)
                    .args(["worktree", "add", "-b", &branch, "--"])
                    .arg(dest_arg)
                    .arg("HEAD")
                    .output()
                    .map_err(|e| e.to_string())?;
                if !output.status.success() {
                    return Err(format!(
                        "REMOTE_GIT_FAILED: {}",
                        String::from_utf8_lossy(&output.stderr)
                    ));
                }
                Ok(json!({
                    "projectId": text(p, "projectId")?,
                    "worktree": worktree_naming::worktree_rel_path(layout.worktree_dir, ws, slug),
                    "branch": branch,
                }))
            }
            "dag.subscribe" => {
                let project_id = text(p, "projectId")?;
                let root = {
                    let projects = self.projects.lock().map_err(|e| e.to_string())?;
                    projects.get(project_id).cloned()
                };
                let root = root.ok_or_else(|| "NOT_FOUND".to_string())?;
                let runs_dir = dag_journal::resolve_dag_runs_dir(&root);
                let mut frame = self.dag_streams.subscribe(runs_dir, connection)?;
                frame["projectId"] = json!(project_id);
                Ok(frame)
            }
            "dag.next" => {
                let id = text(p, "subscriptionId")?;
                let wait_ms = p.get("waitMs").and_then(Value::as_u64).unwrap_or(0);
                self.dag_streams.next(id, wait_ms)
            }
            "dag.unsubscribe" => {
                let id = text(p, "subscriptionId")?;
                self.dag_streams.unsubscribe(id)
            }
            "dag.inventory" => {
                let project_id = text(p, "projectId")?;
                let root = {
                    let projects = self.projects.lock().map_err(|e| e.to_string())?;
                    projects.get(project_id).cloned()
                };
                let root = root.ok_or_else(|| "NOT_FOUND".to_string())?;
                let runs_dir = dag_journal::resolve_dag_runs_dir(&root);
                let mut runs = Vec::new();
                if let Ok(entries) = std::fs::read_dir(&runs_dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_file() && path.extension().is_some_and(|e| e == "json") {
                            if let Ok(content) = std::fs::read_to_string(&path) {
                                if let Ok(val) = serde_json::from_str::<Value>(&content) {
                                    runs.push(val);
                                }
                            }
                        }
                    }
                }
                Ok(json!({
                    "projectId": project_id,
                    "runs": runs,
                }))
            }
            "dag.poll" => {
                let project_id = text(p, "projectId")?;
                let after_mtime_ms = p.get("afterMtimeMs").and_then(Value::as_u64).unwrap_or(0);
                let known_runs = p.get("knownRuns").and_then(Value::as_array);
                let root = {
                    let projects = self.projects.lock().map_err(|e| e.to_string())?;
                    projects.get(project_id).cloned()
                };
                let root = root.ok_or_else(|| "NOT_FOUND".to_string())?;
                let runs_dir = dag_journal::resolve_dag_runs_dir(&root);
                let mut runs = Vec::new();
                let mut max_mtime = after_mtime_ms;
                if let Ok(entries) = std::fs::read_dir(&runs_dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_file() && path.extension().is_some_and(|e| e == "json") {
                            if let Ok(meta) = entry.metadata() {
                                let mtime_ms = meta
                                    .modified()
                                    .ok()
                                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                    .map(|d| d.as_millis() as u64)
                                    .unwrap_or(0);
                                if mtime_ms >= after_mtime_ms {
                                    if let Ok(content) = std::fs::read_to_string(&path) {
                                        if let Ok(val) = serde_json::from_str::<Value>(&content) {
                                            // A known run can change within the cursor's
                                            // timestamp tick. Replay the boundary rather
                                            // than treating run identity as a revision.
                                            if mtime_ms > max_mtime {
                                                max_mtime = mtime_ms;
                                            }
                                            if !known_runs.is_some_and(|known| known.contains(&val))
                                            {
                                                runs.push(val);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Ok(json!({
                    "projectId": project_id,
                    "maxMtimeMs": max_mtime,
                    "runs": runs,
                }))
            }
            "pty.spawn" => {
                if self.retiring() {
                    return Err(
                        "REMOTE_RETIRED: helper is retiring and accepts no new sessions".into(),
                    );
                }
                self.prune_exited_sessions();
                let client_req_id = p.get("clientRequestId").and_then(Value::as_str);
                let mut reservation_guard = if let Some(req_id) = client_req_id {
                    let mut spawns = self.spawns.lock().map_err(|e| e.to_string())?;
                    loop {
                        match spawns.get(req_id) {
                            Some(SpawnState::Completed(existing)) => {
                                if spawn_params_match(&existing.params, p) {
                                    return Ok(json!({
                                        "target": existing.target,
                                        "pid": existing.pid,
                                    }));
                                } else {
                                    return Err("REQUEST_CONFLICT: clientRequestId already used with different parameters".into());
                                }
                            }
                            Some(SpawnState::InProgress { params }) => {
                                if !spawn_params_match(params, p) {
                                    return Err("REQUEST_CONFLICT: clientRequestId already used with different parameters".into());
                                }
                                spawns = self
                                    .spawns_cv
                                    .wait_timeout(spawns, std::time::Duration::from_secs(10))
                                    .map_err(|e| e.to_string())?
                                    .0;
                            }
                            None => {
                                spawns.insert_in_progress(req_id.to_string(), p.clone());
                                break;
                            }
                        }
                    }
                    drop(spawns);

                    #[cfg(test)]
                    {
                        let hook_opt = self.spawn_hook.lock().unwrap().clone();
                        if let Some(hook) = hook_opt {
                            hook(req_id);
                        }
                    }

                    Some(SpawnReservationGuard {
                        req_id: req_id.to_string(),
                        spawns: &self.spawns,
                        cv: &self.spawns_cv,
                        completed: false,
                    })
                } else {
                    None
                };

                let projects = self.projects.lock().map_err(|e| e.to_string())?;
                let root = projects.get(text(p, "projectId")?).ok_or("NOT_FOUND")?;
                let worktree_rel = p.get("worktree").and_then(Value::as_str).unwrap_or(".");
                let cwd = resolve_managed_worktree_rel(root, worktree_rel)
                    .canonicalize()
                    .map_err(|e| format!("INVALID_REQUEST: invalid cwd: {e}"))?;
                if !cwd.starts_with(root) {
                    return Err("FORBIDDEN: cwd outside project".into());
                }
                let cwd = prepare_spawn_cwd(&cwd);
                ensure_cwd_spawnable(&cwd)?;

                let cols = parse_u16_dim(p.get("cols"), 80, "cols")?;
                let rows = parse_u16_dim(p.get("rows"), 24, "rows")?;
                let (program, args) = resolve_program_and_args(p)?;

                let pair = portable_pty::native_pty_system()
                    .openpty(PtySize {
                        rows,
                        cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    })
                    .map_err(|e| e.to_string())?;

                let id = uuid::Uuid::new_v4().to_string();

                let output = Arc::new((Mutex::new(Output::new()), Condvar::new()));

                // The daemon's integration opt-out arrives as `agentIntegration: false`; the pane
                // then gets no agent-state registration, port, or token.
                let agent_state = if agent_integration_requested(p) {
                    self.agent_state.as_ref()
                } else {
                    None
                };
                let (agent_token_opt, mut registration_guard) = if let Some(server) = agent_state {
                    let tok = format!("{:032x}", rand::random::<u128>());
                    server.register(&id, &tok, output.clone());
                    let guard =
                        agent_state::AgentRegistrationGuard::new(server.clone(), id.clone());
                    (Some(tok), Some(guard))
                } else {
                    (None, None)
                };

                let mut command = CommandBuilder::new(&program);
                for arg in &args {
                    command.arg(arg);
                }
                command.cwd(&cwd);

                scrub_reserved_env_vars(&mut command);

                if std::env::var("TERM")
                    .map(|t| t == "dumb" || t.is_empty())
                    .unwrap_or(true)
                {
                    command.env("TERM", "xterm-256color");
                }
                apply_pane_spawn_env(&mut command, p);
                apply_terminal_capability_env(&mut command);

                scrub_reserved_env_vars(&mut command);

                command.env("FERRYX_SESSION_ID", &id);
                if let (Some(server), Some(tok)) = (agent_state, &agent_token_opt) {
                    command.env("FERRYX_AGENT_STATE_PORT", server.port().to_string());
                    command.env("FERRYX_AGENT_STATE_TOKEN", tok);
                } else {
                    command.env_remove("FERRYX_AGENT_STATE_PORT");
                    command.env_remove("FERRYX_AGENT_STATE_TOKEN");
                }

                let child = match pair.slave.spawn_command(command) {
                    Ok(c) => c,
                    Err(e) => return Err(e.to_string()),
                };
                drop(pair.slave);
                let pid = match child.process_id() {
                    Some(p) => p,
                    None => return Err("REMOTE_SPAWN_FAILED: no PID".into()),
                };

                if let Some(guard) = registration_guard.as_mut() {
                    guard.defuse();
                }

                #[cfg(unix)]
                let io = {
                    let master = pair
                        .master
                        .as_raw_fd()
                        .ok_or("REMOTE_SPAWN_FAILED: PTY master has no descriptor")?;
                    Arc::new(PtyIo {
                        session_id: id.clone(),
                        output: output.clone(),
                        input: Mutex::new(PtyInput::default()),
                        input_changed: Condvar::new(),
                        fd: nonblocking_master(master)?,
                    })
                };
                #[cfg(unix)]
                self.reactor.add_pty(io.clone());
                #[cfg(windows)]
                let io = {
                    let io = Arc::new(PtyIo {
                        session_id: id.clone(),
                        output: output.clone(),
                        input: Mutex::new(PtyInput::default()),
                        input_changed: Condvar::new(),
                        writer: Mutex::new(Some(ConptyInput {
                            pipe: pair.master.take_writer().map_err(|e| e.to_string())?,
                            wake: self.reactor.waker(),
                        })),
                    });
                    start_conpty_reader(
                        io.clone(),
                        pair.master.try_clone_reader().map_err(|e| e.to_string())?,
                        self.agent_state.clone(),
                        self.reactor.waker(),
                    )?;
                    io
                };

                let target = TargetRef {
                    host_id: self.host.clone(),
                    owner_id: self.owner.clone(),
                    epoch: self.epoch,
                    backend_session_id: id.clone(),
                };

                // On Unix the PID alone tracks the child (see `SessionChild`), and `io.fd` is the
                // master; portable-pty's handles are released here.
                #[cfg(unix)]
                let child = SessionChild {
                    pid: pid as libc::pid_t,
                    exit: None,
                };
                #[cfg(windows)]
                let child = SessionChild { child, exit: None };

                self.sessions.lock().map_err(|e| e.to_string())?.insert(
                    id,
                    Arc::new(Session {
                        target: target.clone(),
                        pid,
                        cwd,
                        dimensions: Mutex::new((cols, rows)),
                        #[cfg(windows)]
                        master: Mutex::new(pair.master),
                        child: Mutex::new(child),
                        output,
                        io,
                    }),
                );

                if let Some(guard) = reservation_guard.as_mut() {
                    let mut spawns = self.spawns.lock().map_err(|e| e.to_string())?;
                    spawns.complete(
                        guard.req_id.clone(),
                        SpawnRecord {
                            target: target.clone(),
                            pid,
                            params: p.clone(),
                        },
                    );
                    guard.completed = true;
                    self.spawns_cv.notify_all();
                }

                Ok(json!({ "target": target, "pid": pid }))
            }
            "pty.list" => {
                self.prune_exited_sessions();
                let sessions: Vec<Arc<Session>> = {
                    let sessions = self.sessions.lock().map_err(|e| e.to_string())?;
                    sessions.values().cloned().collect()
                };
                let list: Vec<_> = sessions
                    .iter()
                    .map(|s| {
                        let (cols, rows) = *s.dimensions.lock().map_err(|e| e.to_string())?;
                        let (lock, _) = &*s.output;
                        let (cursor, exited) = if let Ok(state) = lock.lock() {
                            (state.next.saturating_sub(1).to_string(), state.exited)
                        } else {
                            ("0".to_string(), false)
                        };
                        Ok::<_, String>({
                            let mut entry = json!({
                                "target": s.target,
                                "pid": s.pid,
                                "cwd": s.cwd,
                                "cols": cols,
                                "rows": rows,
                                "cursor": cursor,
                                "exited": exited,
                            });
                            ChildExit::annotate(s.reaped(), &mut entry);
                            entry
                        })
                    })
                    .collect::<Result<_, _>>()?;
                Ok(json!(list))
            }
            "pty.read" | "pty.write" | "pty.resize" | "pty.stop" | "pty.describe" => {
                let (target, session) = self.lookup_session(p)?;

                match op {
                    "pty.describe" => {
                        let (cols, rows) = *session.dimensions.lock().map_err(|e| e.to_string())?;
                        let (cursor, exited) = {
                            let state = session.output.0.lock().map_err(|e| e.to_string())?;
                            (state.next.saturating_sub(1).to_string(), state.exited)
                        };
                        let mut described = json!({
                            "target": target,
                            "pid": session.pid,
                            "cwd": session.cwd,
                            "cols": cols,
                            "rows": rows,
                            "cursor": cursor,
                            "exited": exited,
                        });
                        if exited {
                            ChildExit::annotate(session.exit_status(), &mut described);
                        }
                        Ok(described)
                    }
                    "pty.write" => {
                        let ticket = session.io.enqueue(&write_payload(p)?)?;
                        #[cfg(unix)]
                        if session.io.flush() {
                            self.reactor.want_write(&session.io.session_id);
                        }
                        session.io.wait_ticket(ticket)?;
                        Ok(json!({ "accepted": true }))
                    }
                    "pty.resize" => {
                        let cols = parse_u16_dim(p.get("cols"), 0, "cols")?;
                        let rows = parse_u16_dim(p.get("rows"), 0, "rows")?;
                        if cols == 0 || rows == 0 {
                            return Err(
                                "INVALID_REQUEST: cols and rows must be between 1 and 65535".into(),
                            );
                        }
                        #[cfg(unix)]
                        resize_master(&session.io.fd, cols, rows)?;
                        #[cfg(windows)]
                        session
                            .master
                            .lock()
                            .map_err(|e| e.to_string())?
                            .resize(PtySize {
                                rows,
                                cols,
                                pixel_width: 0,
                                pixel_height: 0,
                            })
                            .map_err(|e| e.to_string())?;
                        *session.dimensions.lock().map_err(|e| e.to_string())? = (cols, rows);
                        Ok(json!({ "cols": cols, "rows": rows }))
                    }
                    "pty.stop" => {
                        session
                            .child
                            .lock()
                            .map_err(|e| e.to_string())?
                            .stop()
                            .map_err(|e| e.to_string())?;
                        {
                            let (lock, signal) = &*session.output;
                            if let Ok(mut state) = lock.lock() {
                                state.chunks.clear();
                                state.chunks.shrink_to_fit();
                                state.bytes = 0;
                                state.exited = true;
                                if state.exited_at.is_none() {
                                    state.exited_at = Some(std::time::Instant::now());
                                }
                                signal.notify_all();
                            }
                        }
                        if let Some(server) = &self.agent_state {
                            server.revoke(&target.backend_session_id);
                        }
                        session.io.close_input("PTY stopped");
                        self.reactor.forget_pty(&target.backend_session_id);
                        if let Ok(mut sessions) = self.sessions.lock() {
                            sessions.remove(&target.backend_session_id);
                        }
                        Ok(json!({ "stopped": true }))
                    }
                    _ => self.read_session(&target, &session, p, read_wait_ms(p)),
                }
            }
            _ => Err("UNSUPPORTED: operation not allowlisted".into()),
        }
    }
}

#[path = "../../terminal/spawn_env.rs"]
mod pane_spawn_env;

/// The keys a pane is allowed to place on a remote spawn at all. `apply_pane_spawn_env` copies
/// the identity subset verbatim and passes the rest through `PaneEnvInputs`, so this list is the
/// single written record of the boundary and is asserted by the tests below.
#[cfg(test)]
fn is_allowed_pane_env(key: &str) -> bool {
    matches!(
        key,
        "FERRYX_WORKTREE_PATH"
            | "FERRYX_WORKSPACE_ID"
            | "FERRYX_PTY_INCARNATION"
            | "FERRYX_GUARD_SNAPSHOT"
            | "FERRYX_REAL_GIT"
            | "FERRYX_GIT_SHIM_DIR"
            | "FERRYX_GIT_HOOKS_DIR"
            | "FERRYX_ATTRIBUTION_BIN"
            | "FERRYX_GIT_CONFIG_START"
            | "FERRYX_GIT_CONFIG_LEN"
            | "CLAUDE_CONFIG_DIR"
            | "CODEX_HOME"
            | "TERM_PROGRAM"
            | "PI_IMAGE_PROTOCOL"
    )
}

fn apply_pane_spawn_env(command: &mut CommandBuilder, params: &Value) {
    let incoming = params.get("env").and_then(Value::as_object);
    let value = |key: &str| {
        incoming
            .and_then(|env| env.get(key))
            .and_then(Value::as_str)
    };
    let path = |key: &str| value(key).map(PathBuf::from);
    let home = match (path("CLAUDE_CONFIG_DIR"), path("CODEX_HOME")) {
        (Some(home), None) => Some(pane_spawn_env::AccountHomeEnv::Claude(home)),
        (None, Some(home)) => Some(pane_spawn_env::AccountHomeEnv::Codex(home)),
        _ => None,
    };
    let inputs = pane_spawn_env::PaneEnvInputs {
        agent_integration_enabled: agent_integration_requested(params),
        resolved_account_home: home,
        guard_snapshot_path: path("FERRYX_GUARD_SNAPSHOT"),
        git_shim_dir: path("FERRYX_GIT_SHIM_DIR"),
        real_git_path: path("FERRYX_REAL_GIT"),
        git_hooks_dir: path("FERRYX_GIT_HOOKS_DIR"),
        attribution_bin: path("FERRYX_ATTRIBUTION_BIN"),
    };
    // Identity, plus the terminal capabilities the client advertises for the renderer it draws
    // the pane with; `apply_terminal_capability_env` only fills them in when absent.
    if let Some(incoming) = incoming {
        for (key, value) in incoming {
            if matches!(
                key.as_str(),
                "FERRYX_WORKTREE_PATH"
                    | "FERRYX_WORKSPACE_ID"
                    | "FERRYX_PTY_INCARNATION"
                    | "TERM_PROGRAM"
                    | "PI_IMAGE_PROTOCOL"
            ) {
                if let Some(value) = value.as_str() {
                    command.env(key, value);
                }
            }
        }
    }
    let inherited: Vec<_> = command
        .iter_full_env_as_str()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    let composed = pane_spawn_env::compose_pane_env(&inherited, &inputs, cfg!(windows));
    if composed.shim_rejected_self_referential {
        eprintln!("Rejected Git shim pointing to itself");
    }
    for (key, _) in &inherited {
        if !composed.env.iter().any(|(name, _)| name == key) {
            command.env_remove(key);
        }
    }
    for (key, value) in composed.env {
        command.env(key, value);
    }
}

#[cfg(test)]
mod pane_env_tests {
    use super::*;

    #[test]
    fn arbitrary_spawn_environment_is_stripped() {
        let mut command = CommandBuilder::new("shell");
        command.env_remove("UNTRUSTED_PANE_CANARY");
        command.env("PATH", "/chosen/path");
        let params = json!({"env": {
            "UNTRUSTED_PANE_CANARY": "injected",
            "PATH": "/evil",
            "GIT_CONFIG_COUNT": "99",
            "FERRYX_GIT_HOOK_ACTIVE": "stale",
            "FERRYX_GIT_SHIM_DEPTH": "9",
            "FERRYX_SESSION_ID": "spoofed",
            "FERRYX_WORKSPACE_ID": "workspace",
            "FERRYX_GUARD_SNAPSHOT": "/remote/guard",
            "FERRYX_GIT_HOOKS_DIR": "/remote/hooks",
            "FERRYX_ATTRIBUTION_BIN": "/remote/helper"
        }});
        apply_pane_spawn_env(&mut command, &params);
        assert!(command.get_env("UNTRUSTED_PANE_CANARY").is_none());
        assert_eq!(command.get_env("PATH").unwrap(), "/chosen/path");
        assert_ne!(
            command.get_env("GIT_CONFIG_COUNT"),
            Some(std::ffi::OsStr::new("99"))
        );
        assert!(command.get_env("FERRYX_GIT_HOOK_ACTIVE").is_none());
        assert!(command.get_env("FERRYX_GIT_SHIM_DEPTH").is_none());
        assert_ne!(
            command.get_env("FERRYX_SESSION_ID"),
            Some(std::ffi::OsStr::new("spoofed"))
        );
        assert_eq!(command.get_env("FERRYX_WORKSPACE_ID").unwrap(), "workspace");
        assert_eq!(
            command.get_env("FERRYX_GUARD_SNAPSHOT").unwrap(),
            "/remote/guard"
        );
    }

    #[test]
    fn allowlist_rejects_near_matches_and_reserved_identity() {
        for key in [
            "FERRYX_REAL_GIT",
            "FERRYX_GIT_SHIM_DIR",
            "FERRYX_GIT_HOOKS_DIR",
            "FERRYX_ATTRIBUTION_BIN",
            "FERRYX_GIT_CONFIG_START",
            "FERRYX_GIT_CONFIG_LEN",
            "TERM_PROGRAM",
            "PI_IMAGE_PROTOCOL",
        ] {
            assert!(is_allowed_pane_env(key));
        }
        for key in [
            "LD_PRELOAD",
            "BASH_ENV",
            "FERRYX_SECRET",
            "ferryx_real_git",
            "FERRYX_SESSION_ID",
            "FERRYX_AGENT_STATE_TOKEN",
        ] {
            assert!(!is_allowed_pane_env(key));
        }
    }
}

fn is_reserved_agent_var(key: &str) -> bool {
    key.eq_ignore_ascii_case("FERRYX_AGENT_STATE_SOCKET")
        || key.eq_ignore_ascii_case("FERRYX_AGENT_STATE_PORT")
        || key.eq_ignore_ascii_case("FERRYX_AGENT_STATE_TOKEN")
        || key.eq_ignore_ascii_case("FERRYX_SESSION_ID")
}

/// A remote pane is drawn by the Ferryx client's libghostty-vt renderer, exactly like a local
/// one, so it must advertise the same capabilities `PtyManager` gives local panes. Without
/// them a helper started by launchd/systemd/ssh hands its shells no `TERM_PROGRAM`, and
/// Pi/Senpi-style clients turn inline Kitty images off and drop to a reduced palette.
/// A value already present (inherited or sent by the client) wins.
fn apply_terminal_capability_env(cmd: &mut CommandBuilder) {
    cmd.env("COLORTERM", "truecolor");
    if cmd.get_env("PI_IMAGE_PROTOCOL").is_none() {
        cmd.env("PI_IMAGE_PROTOCOL", "kitty");
    }
    if cmd.get_env("TERM_PROGRAM").is_none() {
        cmd.env("TERM_PROGRAM", "ghostty");
    }
}

fn scrub_reserved_env_vars(cmd: &mut CommandBuilder) {
    for (k, _) in std::env::vars() {
        if is_reserved_agent_var(&k) {
            cmd.env_remove(&k);
        }
    }
    for var in [
        "FERRYX_AGENT_STATE_SOCKET",
        "ferryx_agent_state_socket",
        "FERRYX_AGENT_STATE_PORT",
        "ferryx_agent_state_port",
        "FERRYX_AGENT_STATE_TOKEN",
        "ferryx_agent_state_token",
        "FERRYX_SESSION_ID",
        "ferryx_session_id",
    ] {
        cmd.env_remove(var);
    }
}

fn parse_agent_after_revision(p: &Value) -> Result<Option<u64>, String> {
    match p.get("agentAfterRevision") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let n = s.parse::<u64>().map_err(|e| {
                format!("INVALID_REQUEST: agentAfterRevision must be canonical decimal u64: {e}")
            })?;
            if n.to_string() != *s {
                return Err(
                    "INVALID_REQUEST: agentAfterRevision must be canonical decimal u64 string"
                        .into(),
                );
            }
            Ok(Some(n))
        }
        Some(_) => {
            Err("INVALID_REQUEST: agentAfterRevision must be canonical decimal u64 string".into())
        }
    }
}

/// `waitMs` of a `pty.read`, capped at ten seconds.
fn read_wait_ms(p: &Value) -> u64 {
    p.get("waitMs")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(10000)
}

/// The bytes a `pty.write` carries: base64 `data`, else UTF-8 `text`.
fn write_payload(p: &Value) -> Result<Vec<u8>, String> {
    if let Some(b64) = p.get("data").and_then(Value::as_str) {
        BASE64_STANDARD
            .decode(b64)
            .map_err(|e| format!("INVALID_REQUEST: invalid base64 data: {e}"))
    } else if let Some(txt) = p.get("text").and_then(Value::as_str) {
        Ok(txt.as_bytes().to_vec())
    } else {
        Err("INVALID_REQUEST: data (base64) or text required".into())
    }
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("INVALID_REQUEST: {key}"))
}

fn parse_u16_dim(val: Option<&Value>, default: u16, name: &str) -> Result<u16, String> {
    match val {
        None => Ok(default),
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| format!("INVALID_REQUEST: {name} must be integer"))?;
            if n == 0 || n > 65535 {
                return Err(format!(
                    "INVALID_REQUEST: {name} must be between 1 and 65535"
                ));
            }
            Ok(n as u16)
        }
    }
}

fn parse_cursor(p: &Value) -> Result<u64, String> {
    if let Some(val) = p.get("cursor") {
        return parse_canonical_u64(val, "cursor");
    }
    if let Some(val) = p.get("afterCursor") {
        return parse_canonical_u64(val, "afterCursor");
    }
    if let Some(val) = p.get("afterSequence") {
        return parse_canonical_u64(val, "afterSequence");
    }
    Ok(0)
}

fn parse_canonical_u64(val: &Value, name: &str) -> Result<u64, String> {
    match val {
        Value::String(s) => {
            let n = s.parse::<u64>().map_err(|e| {
                format!("INVALID_REQUEST: {name} must be canonical decimal u64: {e}")
            })?;
            if n.to_string() != *s {
                return Err(format!(
                    "INVALID_REQUEST: {name} must be canonical decimal u64 string"
                ));
            }
            Ok(n)
        }
        Value::Number(n) => n
            .as_u64()
            .ok_or_else(|| format!("INVALID_REQUEST: {name} must be non-negative integer")),
        _ => Err(format!("INVALID_REQUEST: {name} must be string or integer")),
    }
}

/// Whether a `pty.spawn` request wants agent-state forwarding. Only an explicit
/// `agentIntegration: false` turns it off, so requests from older daemons keep forwarding.
fn agent_integration_requested(p: &Value) -> bool {
    p.get("agentIntegration")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn spawn_params_match(a: &Value, b: &Value) -> bool {
    let eq_field = |k: &str| a.get(k) == b.get(k);
    let worktree_a = a.get("worktree").and_then(Value::as_str).unwrap_or(".");
    let worktree_b = b.get("worktree").and_then(Value::as_str).unwrap_or(".");
    let cols_a = a.get("cols").and_then(Value::as_u64).unwrap_or(80);
    let cols_b = b.get("cols").and_then(Value::as_u64).unwrap_or(80);
    let rows_a = a.get("rows").and_then(Value::as_u64).unwrap_or(24);
    let rows_b = b.get("rows").and_then(Value::as_u64).unwrap_or(24);
    eq_field("projectId")
        && worktree_a == worktree_b
        && eq_field("program")
        && eq_field("args")
        && cols_a == cols_b
        && rows_a == rows_b
        && eq_field("env")
}

fn resolve_program_and_args(p: &Value) -> Result<(String, Vec<String>), String> {
    let program_opt = p
        .get("program")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match program_opt {
        Some(prog) => {
            let args = if let Some(args_val) = p.get("args") {
                let arr = args_val
                    .as_array()
                    .ok_or("INVALID_REQUEST: args must be an array")?;
                let mut out = Vec::with_capacity(arr.len());
                for a in arr {
                    out.push(
                        a.as_str()
                            .ok_or("INVALID_REQUEST: argv element must be string")?
                            .to_string(),
                    );
                }
                out
            } else {
                Vec::new()
            };
            Ok((prog.to_string(), args))
        }
        None => {
            let (prog, default_args) = default_platform_login_shell();
            let args = if let Some(args_val) = p.get("args") {
                let arr = args_val
                    .as_array()
                    .ok_or("INVALID_REQUEST: args must be an array")?;
                let mut out = Vec::with_capacity(arr.len());
                for a in arr {
                    out.push(
                        a.as_str()
                            .ok_or("INVALID_REQUEST: argv element must be string")?
                            .to_string(),
                    );
                }
                out
            } else {
                default_args
            };
            Ok((prog, args))
        }
    }
}

/// Picks the default login shell for a remote Windows pane.
///
/// COMSPEC only names the legacy command interpreter, so taking it verbatim made every
/// remote Windows pane open cmd.exe while a local pane on the same host opened pwsh.exe
/// (see terminal::shell::resolve_shell_command_pure). A COMSPEC that names anything other
/// than cmd.exe is an explicit user choice (Git Bash, a custom interpreter) and is kept;
/// when it is absent or still points at cmd.exe, PowerShell 7 wins, then Windows
/// PowerShell, and cmd.exe stays last because it always exists.
#[cfg(any(windows, test))]
fn resolve_windows_default_shell<F>(comspec: Option<&str>, on_path: F) -> (String, Vec<String>)
where
    F: Fn(&str) -> bool,
{
    let comspec = comspec.map(str::trim).filter(|s| !s.is_empty());
    let comspec_is_cmd = comspec.is_some_and(|shell| {
        let name = shell.rsplit(['\\', '/']).next().unwrap_or(shell);
        name.eq_ignore_ascii_case("cmd.exe") || name.eq_ignore_ascii_case("cmd")
    });
    if let Some(shell) = comspec.filter(|_| !comspec_is_cmd) {
        return (shell.to_string(), Vec::new());
    }
    // Mirrors terminal::shell::resolve_shell_command_pure: a host that carries pwsh under
    // either spelling gets PowerShell 7, and only its absence falls back.
    if on_path("pwsh.exe") || on_path("pwsh") {
        return ("pwsh.exe".to_string(), Vec::new());
    }
    if on_path("powershell.exe") {
        return ("powershell.exe".to_string(), Vec::new());
    }
    (comspec.unwrap_or("cmd.exe").to_string(), Vec::new())
}

/// Presence probe for one executable name along PATH. The PTY child inherits this same
/// PATH, so a name found here is the name CreateProcess resolves when the pane spawns.
#[cfg(windows)]
fn windows_exe_on_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths)
                .any(|dir| !dir.as_os_str().is_empty() && dir.join(name).is_file())
        })
        .unwrap_or(false)
}

fn default_platform_login_shell() -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        let comspec = std::env::var("COMSPEC").ok();
        resolve_windows_default_shell(comspec.as_deref(), windows_exe_on_path)
    }
    #[cfg(target_os = "macos")]
    {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "/bin/zsh".to_string());
        (shell, vec!["-l".to_string()])
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if Path::new("/bin/bash").exists() {
                    "/bin/bash".to_string()
                } else {
                    "/bin/sh".to_string()
                }
            });
        (shell, vec!["-l".to_string()])
    }
}

/// Resolves a requested worktree path under `root`. A managed path `<dir>/<ws>/<slug>` that does
/// not exist falls back to the same worktree in a legacy layout: `<legacy-dir>/<ws>/<slug>` or the
/// old SSH `<legacy-dir>/wt-<slug>`. Any other request resolves exactly as given.
/// Best-effort: lists the managed worktree dir (and any legacy dir present) in the repository's
/// `info/exclude` so remote worktrees stay out of `git status`. Failures are reported on stderr
/// and never block creation.
fn exclude_managed_dir(repo: &Path, worktree_dir: &str) {
    let repo_str = repo.to_string_lossy();
    let repo_arg = repo_str.strip_prefix(r"\\?\").unwrap_or(&repo_str);
    let mut command = std::process::Command::new("git");
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000); // CREATE_NO_WINDOW
    let result = command
        .arg("-C")
        .arg(repo_arg)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .map_err(|e| e.to_string())
        .and_then(|output| {
            if !output.status.success() {
                return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
            }
            let file = worktree_naming::exclude_file(
                Path::new(repo_arg),
                &String::from_utf8_lossy(&output.stdout),
            );
            let patterns = worktree_naming::managed_exclude_patterns(repo, worktree_dir);
            worktree_naming::ensure_excluded(&file, &patterns)
                .map_err(|e| format!("{}: {e}", file.display()))
        });
    if let Err(error) = result {
        eprintln!("WORKTREE_EXCLUDE_FAILED: {error}");
    }
}

fn resolve_managed_worktree_rel(root: &Path, worktree_rel: &str) -> PathBuf {
    let requested = root.join(worktree_rel);
    if requested.exists() {
        return requested;
    }
    let parts: Vec<&str> = worktree_rel
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() < 3 || !worktree_naming::is_worktree_dir(parts[0]) {
        return requested;
    }
    let (ws, slug, rest) = (parts[1], parts[2], &parts[3..]);
    for dir in worktree_naming::all_worktree_dirs() {
        let wt = format!("{}{slug}", worktree_naming::LEGACY_SLUG_DIR_PREFIX);
        for base in [root.join(dir).join(ws).join(slug), root.join(dir).join(&wt)] {
            if base.is_dir() {
                return rest.iter().fold(base, |path, part| path.join(part));
            }
        }
    }
    requested
}

// Normalize a process cwd so that callers handing the path to a platform shell
// (e.g. Windows `cmd.exe` via COMSPEC) do not pass a Win32 verbatim
// (`\\?\C:\...`) or verbatim-UNC (`\\?\UNC\server\share`) form that the shell
// rejects and silently falls back to the Windows directory. POSIX paths and
// already-canonical Windows drive paths pass through unchanged.
fn prepare_spawn_cwd(path: &Path) -> PathBuf {
    let Some(path_str) = path.to_str() else {
        return path.to_path_buf();
    };

    if let Some(rest) = path_str.strip_prefix(r"\\?\") {
        if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(r"UNC\") {
            return PathBuf::from(format!(r"\\{}", &rest[4..]));
        }

        let bytes = rest.as_bytes();
        if bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2 || bytes[2] == b'\\' || bytes[2] == b'/')
        {
            return PathBuf::from(rest);
        }
    }

    path.to_path_buf()
}

// Rejects UNC working directories before spawning. cmd.exe (still the fallback
// login shell) cannot hold a UNC cwd and silently falls back to the Windows
// directory, so a UNC project would launch outside the requested path. The
// refusal stays shell-independent: PowerShell does tolerate a UNC cwd, but no
// remote pane has been measured there, so a mapped drive letter remains the
// supported route. POSIX canonical paths always start with '/', so this check
// never fires on unix hosts.
fn ensure_cwd_spawnable(cwd: &Path) -> Result<(), String> {
    if cwd.as_os_str().to_string_lossy().starts_with(r"\\") {
        return Err(
            r"UNSUPPORTED: UNC cwd is unsupported for remote panes; map a drive letter (net use X: \\server\share) instead"
                .to_string(),
        );
    }
    Ok(())
}

#[path = "helper_core_tests.rs"]
#[cfg(test)]
mod helper_core_tests;

#[cfg(test)]
mod ferryx_scope {
    pub mod ssh {
        pub mod helper {
            pub mod prepare_spawn_cwd_tests {
                use super::super::super::super::*;
                use std::path::{Path, PathBuf};

                #[test]
                fn verbatim_drive_path_strips_prefix() {
                    assert_eq!(
                        prepare_spawn_cwd(Path::new(r"\\?\C:\Users\sook\.ferryx\project")),
                        PathBuf::from(r"C:\Users\sook\.ferryx\project")
                    );
                }

                #[test]
                fn verbatim_unc_strips_prefix() {
                    assert_eq!(
                        prepare_spawn_cwd(Path::new(r"\\?\UNC\server\share\repo")),
                        PathBuf::from(r"\\server\share\repo")
                    );
                }

                #[test]
                fn posix_path_unchanged() {
                    assert_eq!(
                        prepare_spawn_cwd(Path::new("/home/sook/repo")),
                        PathBuf::from("/home/sook/repo")
                    );
                }

                #[test]
                fn plain_drive_path_unchanged() {
                    assert_eq!(
                        prepare_spawn_cwd(Path::new(r"C:\Users\sook\repo")),
                        PathBuf::from(r"C:\Users\sook\repo")
                    );
                }

                #[test]
                fn unc_cwd_rejected_with_explicit_error() {
                    let err = ensure_cwd_spawnable(Path::new(r"\\server\share\repo")).unwrap_err();
                    assert!(
                        err.contains("UNSUPPORTED: UNC cwd"),
                        "expected UNC rejection, got: {err}"
                    );
                }

                #[test]
                fn verbatim_unc_normalizes_then_rejects() {
                    let normalized = prepare_spawn_cwd(Path::new(r"\\?\UNC\server\share\repo"));
                    assert_eq!(normalized, PathBuf::from(r"\\server\share\repo"));
                    let err = ensure_cwd_spawnable(&normalized).unwrap_err();
                    assert!(
                        err.contains("UNSUPPORTED: UNC cwd"),
                        "expected UNC rejection after normalization, got: {err}"
                    );
                }

                #[test]
                fn drive_and_posix_cwd_spawnable() {
                    assert!(ensure_cwd_spawnable(Path::new(r"C:\Users\sook\repo")).is_ok());
                    assert!(ensure_cwd_spawnable(Path::new("/home/sook/repo")).is_ok());
                }

                #[test]
                fn rejection_of_cwd_outside_root_forbidden() {
                    let runtime_dir = tempfile::tempdir().unwrap();
                    let project_dir = tempfile::tempdir().unwrap();
                    let runtime = Runtime::new(
                        runtime_dir.path().to_path_buf(),
                        "test-host".to_string(),
                        "tok".to_string(),
                    )
                    .unwrap();
                    runtime
                        .handle(Request {
                            protocol: 1,
                            token: "tok".to_string(),
                            op: "project.register".to_string(),
                            params: json!({
                                "id": "proj-out",
                                "path": project_dir.path().to_string_lossy(),
                            }),
                        })
                        .unwrap();

                    let res = runtime.handle(Request {
                        protocol: 1,
                        token: "tok".to_string(),
                        op: "pty.spawn".to_string(),
                        params: json!({
                            "projectId": "proj-out",
                            "worktree": "..",
                        }),
                    });
                    assert!(res.is_err());
                    let err = res.unwrap_err();
                    assert!(
                        err.contains("FORBIDDEN: cwd outside project"),
                        "expected FORBIDDEN error, got: {err}"
                    );
                }

                #[test]
                fn base64_encoded_len_matches_standard_encoder() {
                    for n in 0..=64 {
                        let sample = vec![0xABu8; n];
                        assert_eq!(
                            base64_encoded_len(n),
                            BASE64_STANDARD.encode(&sample).len(),
                            "mismatch at raw length {n}"
                        );
                    }
                }

                #[test]
                fn spawn_registry_bounds_completed_entries_fifo() {
                    let mut reg = SpawnRegistry::default();
                    reg.insert_in_progress("in-flight".to_string(), json!({"k": 1}));
                    for i in 0..(MAX_COMPLETED_SPAWNS + 5) {
                        reg.complete(
                            format!("req-{i}"),
                            SpawnRecord {
                                target: TargetRef {
                                    host_id: "h".to_string(),
                                    owner_id: "o".to_string(),
                                    epoch: Epoch(1),
                                    backend_session_id: format!("s-{i}"),
                                },
                                pid: i as u32 + 1,
                                params: json!({}),
                            },
                        );
                    }
                    assert_eq!(reg.completed_order.len(), MAX_COMPLETED_SPAWNS);
                    assert!(matches!(
                        reg.get("in-flight"),
                        Some(SpawnState::InProgress { .. })
                    ));
                    assert!(reg.get("req-0").is_none());
                    assert!(reg.get("req-4").is_none());
                    assert!(matches!(reg.get("req-5"), Some(SpawnState::Completed(_))));
                    assert!(matches!(
                        reg.get(&format!("req-{}", MAX_COMPLETED_SPAWNS + 4)),
                        Some(SpawnState::Completed(_))
                    ));
                }

                #[test]
                fn pty_stop_clears_ring_and_evicts_session() {
                    let runtime_dir = tempfile::tempdir().unwrap();
                    let project_dir = tempfile::tempdir().unwrap();
                    let runtime = Runtime::new(
                        runtime_dir.path().to_path_buf(),
                        "test-host".to_string(),
                        "tok-stop".to_string(),
                    )
                    .unwrap();
                    runtime
                        .handle(Request {
                            protocol: 1,
                            token: "tok-stop".to_string(),
                            op: "project.register".to_string(),
                            params: json!({
                                "id": "proj-stop",
                                "path": project_dir.path().to_string_lossy(),
                            }),
                        })
                        .unwrap();
                    let spawn = runtime
                        .handle(Request {
                            protocol: 1,
                            token: "tok-stop".to_string(),
                            op: "pty.spawn".to_string(),
                            params: json!({ "projectId": "proj-stop" }),
                        })
                        .unwrap();
                    let target = spawn["target"].clone();
                    let session_id = target["backendSessionId"].as_str().unwrap().to_string();
                    let output = {
                        let sessions = runtime.sessions.lock().unwrap();
                        let session = sessions.get(&session_id).expect("session present");
                        let (lock, _) = &*session.output;
                        let mut st = lock.lock().unwrap();
                        st.chunks.push_back((999, vec![b'x'; 4096]));
                        st.bytes += 4096;
                        session.output.clone()
                    };

                    runtime
                        .handle(Request {
                            protocol: 1,
                            token: "tok-stop".to_string(),
                            op: "pty.stop".to_string(),
                            params: json!({ "target": target }),
                        })
                        .unwrap();

                    assert!(
                        !runtime.sessions.lock().unwrap().contains_key(&session_id),
                        "stopped session must be removed from Runtime.sessions"
                    );
                    let state = output.0.lock().unwrap();
                    assert!(state.chunks.is_empty());
                    assert_eq!(state.bytes, 0);
                    assert!(state.exited);
                }
            }
        }
    }
}
