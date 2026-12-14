//! The helper daemon's single event loop.
//!
//! One thread owns every socket the daemon serves - the IPC listener, each bridge connection,
//! the agent-state listener and its report connections - and, on Unix, every PTY master. Work
//! that can block (spawning, git, file I/O) runs on a pool of at most [`WORKERS`] threads, and
//! a long poll (`pty.read`/`dag.next` with `waitMs`, a `pty.write` the child is not reading)
//! is parked here instead of holding a thread until it can be answered.
//!
//! Invariants the code alone does not convey:
//! - Requests on one connection (or one mux channel) are answered strictly in order: the next
//!   frame is not dispatched until the previous reply is queued. The bridge relies on it.
//! - A parked request is re-checked after every loop iteration, and every state change made
//!   off this thread (a worker, a DAG watcher, a ConPTY reader) wakes the poller after the
//!   change, so a change can never fall between the check and the park.
//! - Ending a connection never ends a PTY. Sessions belong to the runtime, not the connection.
//! - Interest is one-shot: every source is re-armed after its event is handled.

use super::super::process::mux::{
    decode_mux_frame, write_mux_frame, Inbound, Kind, MuxFrame, Outbox, MUX_ATTACH_OP,
    MUX_MAX_CHANNELS, MUX_PROTOCOL,
};
use super::super::process::BRIDGE_OPS;
use super::agent_state::{
    AgentStateServer, MAX_CONCURRENT_HANDLERS, MAX_REPORT_BYTES, TOTAL_DEADLINE,
};
#[cfg(unix)]
use super::PtyIo;
use super::{Handled, Runtime, StopReason, Wait, MAX_FRAME};
use polling::{Event, Events, Poller};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

#[cfg(unix)]
pub(crate) type IpcListener = std::os::unix::net::UnixListener;
#[cfg(unix)]
pub(crate) type IpcStream = std::os::unix::net::UnixStream;
#[cfg(not(unix))]
pub(crate) type IpcListener = TcpListener;
#[cfg(not(unix))]
pub(crate) type IpcStream = TcpStream;

/// Most threads handling requests at once.
pub(crate) const WORKERS: usize = 4;
/// A connection stops being read while this much unprocessed input is buffered.
const READ_LIMIT: usize = 2 * (MAX_FRAME + 4);
/// PTY reads per readiness event, so one chatty pane cannot starve the others.
#[cfg(unix)]
const PTY_READS_PER_EVENT: usize = 16;

/// Records a lifecycle line next to the runtime's endpoint.
pub(crate) type Journal = Box<dyn Fn(&str) + Send>;

/// Non-zero, unique per accepted connection and per mux channel: DAG subscriptions are owned
/// by the connection that opened them and released when it closes.
fn next_connection_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn accept_retry_delay(consecutive_failures: u32) -> Duration {
    Duration::from_millis(10u64 << consecutive_failures.min(6))
}

/// A failed `accept` (EMFILE when a reconnect storm outruns the descriptor limit,
/// ECONNABORTED, EINTR) only loses that one connection: ending the loop would end the process
/// and every PTY it owns. Descriptor exhaustion clears only when a connection closes, so the
/// listener is left alone for a growing delay instead of spinning on it.
#[derive(Default)]
pub(crate) struct AcceptBackoff {
    failures: u32,
}

impl AcceptBackoff {
    /// Records one failed accept and returns how long to leave the listener alone.
    pub(crate) fn failed(&mut self, error: &std::io::Error, journal: &dyn Fn(&str)) -> Duration {
        self.failures = self.failures.saturating_add(1);
        if self.failures == 1 || self.failures.is_power_of_two() {
            journal(&format!(
                "accept failed (x{}), still serving: {error}",
                self.failures
            ));
        }
        accept_retry_delay(self.failures)
    }

    pub(crate) fn succeeded(&mut self) {
        self.failures = 0;
    }
}

enum Command {
    Listen {
        listener: IpcListener,
        runtime: Weak<Runtime>,
        journal: Journal,
    },
    #[cfg(test)]
    Adopt {
        stream: IpcStream,
        runtime: Weak<Runtime>,
        closed: Option<mpsc::Sender<()>>,
    },
    #[cfg(unix)]
    AddPty(Arc<PtyIo>),
    #[cfg(unix)]
    WantWrite(String),
    #[cfg(unix)]
    ForgetPty(String),
    /// The connection that asked for an in-place upgrade, carried across `execve`: it gets the
    /// new image's answer and is then served like any other.
    #[cfg(unix)]
    Resumed {
        stream: IpcStream,
        runtime: Weak<Runtime>,
        reply: Vec<u8>,
    },
    #[cfg(unix)]
    Carried {
        stream: IpcStream,
        runtime: Weak<Runtime>,
        mux: Option<(String, Vec<u32>)>,
    },
    Handled {
        conn: usize,
        channel: Option<u32>,
        connection: u64,
        handled: Handled,
    },
}

pub(crate) struct Reactor {
    poller: Arc<Poller>,
    commands: Mutex<Vec<Command>>,
    stopped: AtomicBool,
    pool: Arc<Pool>,
    exited: Arc<(Mutex<bool>, Condvar)>,
}

impl Reactor {
    /// Starts the loop thread. The agent-state listener, when there is one, is served from the
    /// first iteration.
    pub(crate) fn start(agent: Option<Arc<AgentStateServer>>) -> std::io::Result<Arc<Self>> {
        let poller = Arc::new(Poller::new()?);
        let reactor = Arc::new(Self {
            pool: Arc::new(Pool::new(poller.clone())),
            poller,
            commands: Mutex::new(Vec::new()),
            stopped: AtomicBool::new(false),
            exited: Arc::new((Mutex::new(false), Condvar::new())),
        });
        let event_loop = Loop::new(reactor.clone(), agent)?;
        std::thread::Builder::new()
            .name("ferryx-ssh-reactor".into())
            .spawn(move || event_loop.run())?;
        Ok(reactor)
    }

    /// A handle that wakes the loop, for code that changes state the loop may be waiting on.
    pub(crate) fn waker(&self) -> Arc<dyn Fn() + Send + Sync> {
        let poller = self.poller.clone();
        Arc::new(move || {
            let _ = poller.notify();
        })
    }

    fn send(&self, command: Command) {
        if let Ok(mut commands) = self.commands.lock() {
            commands.push(command);
        }
        let _ = self.poller.notify();
    }

    /// Serves every connection `listener` accepts until the runtime stops.
    pub(crate) fn listen(&self, listener: IpcListener, runtime: Weak<Runtime>, journal: Journal) {
        self.send(Command::Listen {
            listener,
            runtime,
            journal,
        });
    }

    /// Serves one already accepted connection; `closed` fires when the loop lets it go.
    #[cfg(test)]
    pub(crate) fn adopt(
        &self,
        stream: IpcStream,
        runtime: Weak<Runtime>,
        closed: Option<mpsc::Sender<()>>,
    ) {
        self.send(Command::Adopt {
            stream,
            runtime,
            closed,
        });
    }

    #[cfg(unix)]
    pub(crate) fn add_pty(&self, io: Arc<PtyIo>) {
        self.send(Command::AddPty(io));
    }

    /// Serves the connection an in-place upgrade carried over, answering it with `reply` first.
    #[cfg(unix)]
    pub(crate) fn adopt_resumed(&self, stream: IpcStream, runtime: Weak<Runtime>, reply: Vec<u8>) {
        self.send(Command::Resumed {
            stream,
            runtime,
            reply,
        });
    }

    /// Serves an idle client connection an in-place upgrade carried over, in the mode (plain or
    /// mux with its open channels) it had in the previous image.
    #[cfg(unix)]
    pub(crate) fn adopt_carried(
        &self,
        stream: IpcStream,
        runtime: Weak<Runtime>,
        mux: Option<(String, Vec<u32>)>,
    ) {
        self.send(Command::Carried {
            stream,
            runtime,
            mux,
        });
    }

    /// The PTY has input the child has not taken yet: write it as the PTY drains.
    #[cfg(unix)]
    pub(crate) fn want_write(&self, session_id: &str) {
        self.send(Command::WantWrite(session_id.to_string()));
    }

    /// Stops watching a PTY whose session was stopped or evicted.
    pub(crate) fn forget_pty(&self, session_id: &str) {
        #[cfg(unix)]
        self.send(Command::ForgetPty(session_id.to_string()));
        #[cfg(not(unix))]
        let _ = session_id;
    }

    /// Ends the loop and the worker pool without waiting for either.
    pub(crate) fn shutdown(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.pool.stop();
        let _ = self.poller.notify();
    }

    /// Test seam: bounded wait until the loop thread has released every source.
    #[cfg(test)]
    pub(crate) fn wait_exited_for_test(&self, timeout: Duration) -> bool {
        let (lock, signal) = &*self.exited;
        let Ok(state) = lock.lock() else {
            return false;
        };
        signal
            .wait_timeout_while(state, timeout, |exited| !*exited)
            .map(|(exited, _)| *exited)
            .unwrap_or(false)
    }

    /// Runs one request on the pool and hands its outcome back to the loop.
    fn submit(
        self: &Arc<Self>,
        runtime: &Weak<Runtime>,
        target: (usize, Option<u32>, u64),
        work: Work,
    ) {
        let reactor = self.clone();
        let runtime = runtime.clone();
        let (conn, channel, connection) = target;
        self.pool.submit(Box::new(move || {
            let handled = match runtime.upgrade() {
                Some(runtime) => {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match work {
                        Work::Request(request) => runtime.handle_parkable(request, connection),
                        Work::Resume(wait) => Handled::Done(runtime.resume(wait)),
                    }))
                    .unwrap_or_else(|_| {
                        Handled::Done(Err("INTERNAL: request handler panicked".into()))
                    })
                }
                None => Handled::Done(Err("REMOTE_UNAVAILABLE: helper runtime stopped".into())),
            };
            reactor.send(Command::Handled {
                conn,
                channel,
                connection,
                handled,
            });
        }));
    }
}

enum Work {
    Request(Value),
    Resume(Wait),
}

type Job = Box<dyn FnOnce() + Send>;

/// Bounded worker pool: threads are started on demand up to [`WORKERS`] and kept.
struct Pool {
    state: Mutex<PoolState>,
    ready: Condvar,
    poller: Arc<Poller>,
    /// Set while an upgrade waits for the pool to go idle: the last job to finish wakes the loop.
    quiescing: AtomicBool,
}

#[derive(Default)]
struct PoolState {
    jobs: VecDeque<Job>,
    threads: usize,
    idle: usize,
    running: usize,
    stopped: bool,
}

impl Pool {
    fn new(poller: Arc<Poller>) -> Self {
        Self {
            state: Mutex::default(),
            ready: Condvar::new(),
            poller,
            quiescing: AtomicBool::new(false),
        }
    }

    /// True while a job is queued or running.
    #[cfg(unix)]
    fn busy(&self) -> bool {
        self.state
            .lock()
            .map(|state| state.running > 0 || !state.jobs.is_empty())
            .unwrap_or(true)
    }

    fn submit(self: &Arc<Self>, job: Job) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.stopped {
            return;
        }
        state.jobs.push_back(job);
        if state.idle == 0 && state.threads < WORKERS {
            let pool = self.clone();
            let spawned = std::thread::Builder::new()
                .name("ferryx-ssh-worker".into())
                .spawn(move || pool.work());
            if spawned.is_ok() {
                state.threads += 1;
            }
        }
        drop(state);
        self.ready.notify_one();
    }

    fn work(&self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        loop {
            if let Some(job) = state.jobs.pop_front() {
                state.running += 1;
                drop(state);
                job();
                state = match self.state.lock() {
                    Ok(state) => state,
                    Err(_) => return,
                };
                state.running -= 1;
                if state.running == 0
                    && state.jobs.is_empty()
                    && self.quiescing.load(Ordering::SeqCst)
                {
                    let _ = self.poller.notify();
                }
                continue;
            }
            if state.stopped {
                state.threads -= 1;
                return;
            }
            state.idle += 1;
            state = match self.ready.wait(state) {
                Ok(state) => state,
                Err(_) => return,
            };
            state.idle -= 1;
        }
    }

    fn stop(&self) {
        let jobs = match self.state.lock() {
            Ok(mut state) => {
                state.stopped = true;
                std::mem::take(&mut state.jobs)
            }
            Err(_) => VecDeque::new(),
        };
        drop(jobs);
        self.ready.notify_all();
    }
}

fn interest(key: usize, readable: bool, writable: bool) -> Event {
    match (readable, writable) {
        (true, true) => Event::all(key),
        (true, false) => Event::readable(key),
        (false, true) => Event::writable(key),
        (false, false) => Event::none(key),
    }
}

struct Acceptor<L> {
    listener: L,
    backoff: AcceptBackoff,
    resume_at: Option<Instant>,
}

struct Listening {
    acceptor: Acceptor<IpcListener>,
    runtime: Weak<Runtime>,
    journal: Journal,
}

struct Report {
    stream: TcpStream,
    buf: Vec<u8>,
    deadline: Instant,
}

#[cfg(unix)]
struct PtySource {
    io: Arc<PtyIo>,
    writing: bool,
}

enum Mode {
    Plain { busy: bool },
    Mux(MuxConn),
}

struct MuxConn {
    token: String,
    channels: HashMap<u32, Channel>,
    outbox: Outbox,
}

struct Channel {
    connection: u64,
    inbound: Inbound,
    queue: VecDeque<Value>,
    busy: bool,
}

struct Conn {
    stream: IpcStream,
    connection: u64,
    runtime: Weak<Runtime>,
    rbuf: Vec<u8>,
    wbuf: Vec<u8>,
    wpos: usize,
    eof: bool,
    mode: Mode,
    closed: Option<mpsc::Sender<()>>,
}

impl Conn {
    fn new(stream: IpcStream, runtime: Weak<Runtime>, closed: Option<mpsc::Sender<()>>) -> Self {
        Self {
            stream,
            connection: next_connection_id(),
            runtime,
            rbuf: Vec::new(),
            wbuf: Vec::new(),
            wpos: 0,
            eof: false,
            mode: Mode::Plain { busy: false },
            closed,
        }
    }

    fn wants_read(&self) -> bool {
        !self.eof && self.rbuf.len() < READ_LIMIT
    }

    fn wants_write(&self) -> bool {
        self.wpos < self.wbuf.len()
            || matches!(&self.mode, Mode::Mux(mux) if !mux.outbox.is_empty())
    }

    fn fill(&mut self) -> std::io::Result<()> {
        let mut chunk = [0u8; 16 * 1024];
        while self.rbuf.len() < READ_LIMIT {
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => self.rbuf.extend_from_slice(&chunk[..n]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn drain(&mut self) -> std::io::Result<()> {
        loop {
            if self.wpos == self.wbuf.len() {
                self.wbuf.clear();
                self.wpos = 0;
                // One mux frame at a time, so channels take turns on the wire.
                let Mode::Mux(mux) = &mut self.mode else {
                    return Ok(());
                };
                let Some(frame) = mux.outbox.pop() else {
                    return Ok(());
                };
                write_mux_frame(&mut self.wbuf, &frame)?;
            }
            match self.stream.write(&self.wbuf[self.wpos..]) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => self.wpos += n,
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }

    /// Every connection id this socket carries: itself, or each open mux channel.
    fn connection_ids(&self) -> Vec<u64> {
        match &self.mode {
            Mode::Plain { .. } => vec![self.connection],
            Mode::Mux(mux) => mux.channels.values().map(|c| c.connection).collect(),
        }
    }
}

fn encode_reply(result: Result<Value, String>) -> Result<Vec<u8>, String> {
    let value = match result {
        Ok(data) => json!({"ok":true,"data":data}),
        Err(error) => json!({"ok":false,"error":error}),
    };
    let mut frame = Vec::new();
    super::write_frame(&mut frame, &value)?;
    Ok(frame)
}

/// Splits one helper frame off the front of `buf`: its JSON body and the bytes it used.
fn take_frame(buf: &[u8]) -> Result<Option<(Value, usize)>, String> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len > MAX_FRAME {
        return Err("INVALID_REQUEST: frame exceeds 1 MiB".into());
    }
    if buf.len() < 4 + len {
        return Ok(None);
    }
    let value = serde_json::from_slice(&buf[4..4 + len]).map_err(|e| e.to_string())?;
    Ok(Some((value, 4 + len)))
}

enum Source {
    Listener(Listening),
    AgentListener(Acceptor<TcpListener>),
    Conn(Conn),
    Report(Report),
    #[cfg(unix)]
    Pty(PtySource),
}

impl Source {
    fn interest(&self, key: usize) -> Event {
        match self {
            Source::Listener(l) => interest(key, l.acceptor.resume_at.is_none(), false),
            Source::AgentListener(a) => interest(key, a.resume_at.is_none(), false),
            Source::Conn(c) => interest(key, c.wants_read(), c.wants_write()),
            Source::Report(_) => Event::readable(key),
            #[cfg(unix)]
            Source::Pty(p) => interest(key, true, p.writing),
        }
    }

    fn register(&self, poller: &Poller, key: usize) -> std::io::Result<()> {
        let event = self.interest(key);
        // SAFETY: every source is deleted from the poller (`Loop::remove`, `Loop::teardown`)
        // before it is dropped.
        unsafe {
            match self {
                Source::Listener(l) => poller.add(&l.acceptor.listener, event),
                Source::AgentListener(a) => poller.add(&a.listener, event),
                Source::Conn(c) => poller.add(&c.stream, event),
                Source::Report(r) => poller.add(&r.stream, event),
                #[cfg(unix)]
                Source::Pty(p) => poller.add(&p.io.fd, event),
            }
        }
    }

    fn rearm(&self, poller: &Poller, key: usize) -> std::io::Result<()> {
        let event = self.interest(key);
        match self {
            Source::Listener(l) => poller.modify(&l.acceptor.listener, event),
            Source::AgentListener(a) => poller.modify(&a.listener, event),
            Source::Conn(c) => poller.modify(&c.stream, event),
            Source::Report(r) => poller.modify(&r.stream, event),
            #[cfg(unix)]
            Source::Pty(p) => poller.modify(&p.io.fd, event),
        }
    }

    fn deregister(&self, poller: &Poller) {
        let _ = match self {
            Source::Listener(l) => poller.delete(&l.acceptor.listener),
            Source::AgentListener(a) => poller.delete(&a.listener),
            Source::Conn(c) => poller.delete(&c.stream),
            Source::Report(r) => poller.delete(&r.stream),
            #[cfg(unix)]
            Source::Pty(p) => poller.delete(&p.io.fd),
        };
    }
}

struct Parked {
    conn: usize,
    channel: Option<u32>,
    connection: u64,
    wait: Wait,
    deadline: Option<Instant>,
}

struct Loop {
    reactor: Arc<Reactor>,
    agent: Option<Arc<AgentStateServer>>,
    sources: HashMap<usize, Source>,
    next_key: usize,
    #[cfg(unix)]
    ptys: HashMap<String, usize>,
    parked: Vec<Parked>,
    reports: usize,
    /// The runtime the listeners serve, for idle exit and `retire`.
    runtime: Weak<Runtime>,
    /// Something that can change the live-session count happened since the last check.
    lifecycle_dirty: bool,
    /// When the next lifecycle check is due: the idle-exit deadline, or (Windows) a recheck
    /// for a child exit no ConPTY reader reported.
    lifecycle_at: Option<Instant>,
    idle_since: Option<Instant>,
    /// Exit was requested; nothing new is accepted.
    stopping: bool,
    #[cfg(unix)]
    upgrade: Option<PendingUpgrade>,
}

/// An `upgrade` waiting for every other connection to go idle.
#[cfg(unix)]
struct PendingUpgrade {
    conn: usize,
    connection: u64,
    request: super::upgrade::UpgradeRequest,
    deadline: Instant,
}

/// How often a helper with live sessions and no connection rechecks them on Windows, where a
/// ConPTY does not report its child's exit.
#[cfg(windows)]
const LIFECYCLE_RECHECK: Duration = Duration::from_secs(5);

impl Loop {
    fn new(reactor: Arc<Reactor>, agent: Option<Arc<AgentStateServer>>) -> std::io::Result<Self> {
        let mut event_loop = Self {
            reactor,
            agent,
            sources: HashMap::new(),
            next_key: 0,
            #[cfg(unix)]
            ptys: HashMap::new(),
            parked: Vec::new(),
            reports: 0,
            runtime: Weak::new(),
            lifecycle_dirty: true,
            lifecycle_at: None,
            idle_since: None,
            stopping: false,
            #[cfg(unix)]
            upgrade: None,
        };
        if let Some(listener) = event_loop.agent.as_ref().and_then(|a| a.take_listener()) {
            event_loop.insert(Source::AgentListener(Acceptor {
                listener,
                backoff: AcceptBackoff::default(),
                resume_at: None,
            }))?;
        }
        Ok(event_loop)
    }

    fn insert(&mut self, source: Source) -> std::io::Result<usize> {
        let key = self.next_key;
        self.next_key += 1;
        source.register(&self.reactor.poller, key)?;
        self.sources.insert(key, source);
        Ok(key)
    }

    fn remove(&mut self, key: usize) -> Option<Source> {
        let source = self.sources.remove(&key)?;
        source.deregister(&self.reactor.poller);
        Some(source)
    }

    fn rearm(&mut self, key: usize) {
        let failed = match self.sources.get(&key) {
            Some(source) => source.rearm(&self.reactor.poller, key).is_err(),
            None => false,
        };
        if failed {
            self.close(key);
        }
    }

    fn run(mut self) {
        let mut events = Events::new();
        while !self.reactor.stopped.load(Ordering::SeqCst) {
            events.clear();
            let timeout = self
                .next_deadline()
                .map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if let Err(error) = self.reactor.poller.wait(&mut events, timeout) {
                if error.kind() != ErrorKind::Interrupted {
                    eprintln!("SSH_HELPER_REACTOR: {error}");
                }
            }
            let ready: Vec<(usize, bool, bool)> = events
                .iter()
                .map(|event| (event.key, event.readable, event.writable))
                .collect();
            self.drain_commands();
            for (key, readable, writable) in ready {
                self.on_event(key, readable, writable);
            }
            self.service_timers();
            self.service_parked();
            self.service_lifecycle();
            #[cfg(unix)]
            self.service_upgrade();
        }
        self.teardown();
    }

    fn teardown(&mut self) {
        let keys: Vec<usize> = self.sources.keys().copied().collect();
        for key in keys {
            self.remove(key);
        }
        self.parked.clear();
        let (lock, signal) = &*self.reactor.exited;
        if let Ok(mut exited) = lock.lock() {
            *exited = true;
        }
        signal.notify_all();
    }

    fn next_deadline(&self) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        let mut consider = |at: Option<Instant>| {
            if let Some(at) = at {
                next = Some(next.map_or(at, |n| n.min(at)));
            }
        };
        for source in self.sources.values() {
            match source {
                Source::Listener(l) => consider(l.acceptor.resume_at),
                Source::AgentListener(a) => consider(a.resume_at),
                Source::Report(r) => consider(Some(r.deadline)),
                _ => {}
            }
        }
        for parked in &self.parked {
            consider(parked.deadline);
        }
        consider(self.lifecycle_at);
        #[cfg(unix)]
        consider(self.upgrade.as_ref().map(|pending| pending.deadline));
        next
    }

    fn drain_commands(&mut self) {
        let commands = match self.reactor.commands.lock() {
            Ok(mut commands) => std::mem::take(&mut *commands),
            Err(_) => return,
        };
        if !commands.is_empty() {
            self.lifecycle_dirty = true;
        }
        for command in commands {
            match command {
                Command::Listen {
                    listener,
                    runtime,
                    journal,
                } => {
                    if let Err(error) = listener.set_nonblocking(true) {
                        journal(&format!("listener setup failed: {error}"));
                        continue;
                    }
                    self.runtime = runtime.clone();
                    let source = Source::Listener(Listening {
                        acceptor: Acceptor {
                            listener,
                            backoff: AcceptBackoff::default(),
                            resume_at: None,
                        },
                        runtime,
                        journal,
                    });
                    if let Err(error) = self.insert(source) {
                        eprintln!("SSH_HELPER_REACTOR: cannot watch listener: {error}");
                    }
                }
                #[cfg(test)]
                Command::Adopt {
                    stream,
                    runtime,
                    closed,
                } => self.add_conn(stream, runtime, closed),
                #[cfg(unix)]
                Command::AddPty(io) => {
                    let id = io.session_id.clone();
                    match self.insert(Source::Pty(PtySource { io, writing: false })) {
                        Ok(key) => {
                            self.ptys.insert(id, key);
                        }
                        Err(error) => eprintln!("SSH_HELPER_REACTOR: cannot watch PTY: {error}"),
                    }
                }
                #[cfg(unix)]
                Command::WantWrite(id) => {
                    if let Some(&key) = self.ptys.get(&id) {
                        if let Some(Source::Pty(pty)) = self.sources.get_mut(&key) {
                            pty.writing = true;
                        }
                        self.rearm(key);
                    }
                }
                #[cfg(unix)]
                Command::ForgetPty(id) => {
                    if let Some(key) = self.ptys.remove(&id) {
                        if let Some(Source::Pty(pty)) = self.remove(key) {
                            pty.io.close_input("PTY closed");
                        }
                    }
                }
                #[cfg(unix)]
                Command::Resumed {
                    stream,
                    runtime,
                    reply,
                } => {
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    let mut conn = Conn::new(stream, runtime, None);
                    conn.wbuf = reply;
                    match self.insert(Source::Conn(conn)) {
                        Ok(key) => self.refresh(key),
                        Err(error) => eprintln!("SSH_HELPER_CONNECTION: {error}"),
                    }
                }
                #[cfg(unix)]
                Command::Carried {
                    stream,
                    runtime,
                    mux,
                } => {
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    let mut conn = Conn::new(stream, runtime, None);
                    if let Some((token, channels)) = mux {
                        conn.mode = Mode::Mux(MuxConn {
                            token,
                            channels: channels
                                .into_iter()
                                .map(|id| {
                                    let channel = Channel {
                                        connection: next_connection_id(),
                                        inbound: Inbound::default(),
                                        queue: VecDeque::new(),
                                        busy: false,
                                    };
                                    (id, channel)
                                })
                                .collect(),
                            outbox: Outbox::default(),
                        });
                    }
                    match self.insert(Source::Conn(conn)) {
                        Ok(key) => self.refresh(key),
                        Err(error) => eprintln!("SSH_HELPER_CONNECTION: {error}"),
                    }
                }
                Command::Handled {
                    conn,
                    channel,
                    connection,
                    handled,
                } => match handled {
                    Handled::Done(result) => self.reply(conn, channel, connection, result),
                    #[cfg(unix)]
                    Handled::Upgrade(request) => {
                        self.begin_upgrade(conn, channel, connection, request)
                    }
                    Handled::Park(wait, deadline) => {
                        if self.target_alive(conn, channel, connection) {
                            self.parked.push(Parked {
                                conn,
                                channel,
                                connection,
                                wait,
                                deadline,
                            });
                        }
                    }
                },
            }
        }
    }

    fn add_conn(
        &mut self,
        stream: IpcStream,
        runtime: Weak<Runtime>,
        closed: Option<mpsc::Sender<()>>,
    ) {
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        if let Err(error) = self.insert(Source::Conn(Conn::new(stream, runtime, closed))) {
            eprintln!("SSH_HELPER_CONNECTION: {error}");
        }
    }

    fn target_alive(&self, conn: usize, channel: Option<u32>, connection: u64) -> bool {
        match (self.sources.get(&conn), channel) {
            (Some(Source::Conn(c)), None) => c.connection == connection,
            (
                Some(Source::Conn(Conn {
                    mode: Mode::Mux(mux),
                    ..
                })),
                Some(channel),
            ) => mux
                .channels
                .get(&channel)
                .is_some_and(|c| c.connection == connection),
            _ => false,
        }
    }

    fn on_event(&mut self, key: usize, readable: bool, writable: bool) {
        match self.sources.get(&key) {
            Some(Source::Listener(_)) => self.accept_ipc(key),
            Some(Source::AgentListener(_)) => self.accept_reports(key),
            Some(Source::Conn(_)) => {
                let failed = match self.sources.get_mut(&key) {
                    Some(Source::Conn(conn)) => {
                        readable && conn.wants_read() && conn.fill().is_err()
                    }
                    _ => false,
                };
                if failed {
                    self.close(key);
                    return;
                }
                // Writability needs no handling of its own: `refresh` always drains.
                let _ = writable;
                self.refresh(key);
            }
            Some(Source::Report(_)) => self.read_report(key),
            #[cfg(unix)]
            Some(Source::Pty(_)) => self.on_pty(key, readable, writable),
            None => {}
        }
    }

    fn accept_ipc(&mut self, key: usize) {
        let mut accepted = Vec::new();
        if let Some(Source::Listener(listening)) = self.sources.get_mut(&key) {
            loop {
                match listening.acceptor.listener.accept() {
                    Ok((stream, _)) => {
                        listening.acceptor.backoff.succeeded();
                        accepted.push((stream, listening.runtime.clone()));
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) => {
                        let delay = listening
                            .acceptor
                            .backoff
                            .failed(&error, &*listening.journal);
                        listening.acceptor.resume_at = Some(Instant::now() + delay);
                        break;
                    }
                }
            }
        }
        for (stream, runtime) in accepted {
            self.add_conn(stream, runtime, None);
        }
        self.rearm(key);
    }

    fn accept_reports(&mut self, key: usize) {
        let mut accepted = Vec::new();
        if let Some(Source::AgentListener(acceptor)) = self.sources.get_mut(&key) {
            loop {
                match acceptor.listener.accept() {
                    Ok((stream, _)) => {
                        acceptor.backoff.succeeded();
                        accepted.push(stream);
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) => {
                        let delay = acceptor
                            .backoff
                            .failed(&error, &|line| eprintln!("SSH_HELPER_AGENT_STATE: {line}"));
                        acceptor.resume_at = Some(Instant::now() + delay);
                        break;
                    }
                }
            }
        }
        for stream in accepted {
            // Over the limit, the report is closed unread, as the thread-per-report server did.
            if self.reports >= MAX_CONCURRENT_HANDLERS || stream.set_nonblocking(true).is_err() {
                continue;
            }
            let report = Report {
                stream,
                buf: Vec::new(),
                deadline: Instant::now() + TOTAL_DEADLINE,
            };
            if self.insert(Source::Report(report)).is_ok() {
                self.reports += 1;
            }
        }
        self.rearm(key);
    }

    fn read_report(&mut self, key: usize) {
        let mut finished = false;
        let mut complete = false;
        if let Some(Source::Report(report)) = self.sources.get_mut(&key) {
            let mut chunk = [0u8; 1024];
            loop {
                match report.stream.read(&mut chunk) {
                    Ok(0) => {
                        finished = true;
                        complete = true;
                        break;
                    }
                    Ok(n) => {
                        if report.buf.len() + n > MAX_REPORT_BYTES {
                            finished = true;
                            break;
                        }
                        report.buf.extend_from_slice(&chunk[..n]);
                        if report.buf.contains(&b'\n') {
                            finished = true;
                            complete = true;
                            break;
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => {
                        finished = true;
                        break;
                    }
                }
            }
        }
        if !finished {
            self.rearm(key);
            return;
        }
        if let Some(Source::Report(report)) = self.remove(key) {
            self.reports -= 1;
            if complete {
                if let Some(agent) = &self.agent {
                    agent.ingest(&report.buf);
                }
            }
        }
    }

    #[cfg(unix)]
    fn on_pty(&mut self, key: usize, readable: bool, writable: bool) {
        let Some(Source::Pty(pty)) = self.sources.get_mut(&key) else {
            return;
        };
        let mut exited = false;
        if readable {
            use std::os::fd::AsRawFd as _;
            let mut buffer = [0u8; 8192];
            for _ in 0..PTY_READS_PER_EVENT {
                // SAFETY: the descriptor stays open while `pty.io` is alive, and `buffer` is
                // valid for writes of its whole length.
                let n = unsafe {
                    libc::read(
                        pty.io.fd.as_raw_fd(),
                        buffer.as_mut_ptr().cast(),
                        buffer.len(),
                    )
                };
                if n > 0 {
                    pty.io.push_output(&buffer[..n as usize]);
                    continue;
                }
                if n == 0 {
                    exited = true;
                    break;
                }
                let error = std::io::Error::last_os_error();
                match error.kind() {
                    ErrorKind::Interrupted => continue,
                    ErrorKind::WouldBlock => break,
                    // EIO: every slave descriptor is closed, the child is gone.
                    _ => {
                        exited = true;
                        break;
                    }
                }
            }
        }
        if writable || pty.writing {
            pty.writing = pty.io.flush();
        }
        if !exited {
            self.rearm(key);
            return;
        }
        if let Some(Source::Pty(pty)) = self.remove(key) {
            self.ptys.remove(&pty.io.session_id);
            pty.io.exited(self.agent.as_deref());
            self.lifecycle_dirty = true;
        }
    }

    /// Processes what a connection has buffered, writes what it can, and closes it once it
    /// has nothing left to do.
    fn refresh(&mut self, key: usize) {
        let reactor = self.reactor.clone();
        let mut released = Vec::new();
        let outcome = match self.sources.get_mut(&key) {
            Some(Source::Conn(conn)) => process(&reactor, key, conn, &mut released),
            _ => return,
        };
        if !released.is_empty() {
            self.release(key, &released);
        }
        let Some(Source::Conn(conn)) = self.sources.get_mut(&key) else {
            return;
        };
        let done = outcome.is_err()
            || conn.drain().is_err()
            || (conn.eof
                && !conn.wants_write()
                && match &conn.mode {
                    Mode::Plain { busy } => !*busy,
                    Mode::Mux(_) => true,
                });
        if done {
            self.close(key);
        } else {
            self.rearm(key);
        }
    }

    /// Lets go of connection ids (a closed mux channel): their DAG subscriptions and any
    /// request of theirs still parked.
    fn release(&mut self, conn: usize, connections: &[u64]) {
        let runtime = match self.sources.get(&conn) {
            Some(Source::Conn(c)) => c.runtime.upgrade(),
            _ => None,
        };
        self.parked
            .retain(|p| !(p.conn == conn && connections.contains(&p.connection)));
        if let Some(runtime) = runtime {
            for connection in connections {
                runtime.release_connection(*connection);
            }
        }
    }

    fn close(&mut self, key: usize) {
        let Some(Source::Conn(conn)) = self.remove(key) else {
            return;
        };
        self.lifecycle_dirty = true;
        self.parked.retain(|p| p.conn != key);
        if let Some(runtime) = conn.runtime.upgrade() {
            for connection in conn.connection_ids() {
                runtime.release_connection(connection);
            }
        }
        if let Some(closed) = conn.closed {
            let _ = closed.send(());
        }
    }

    fn reply(
        &mut self,
        conn: usize,
        channel: Option<u32>,
        connection: u64,
        result: Result<Value, String>,
    ) {
        if !self.target_alive(conn, channel, connection) {
            return;
        }
        let encoded = encode_reply(result);
        let mut close_conn = false;
        let mut released = None;
        if let Some(Source::Conn(c)) = self.sources.get_mut(&conn) {
            match (&mut c.mode, channel) {
                (Mode::Plain { busy }, None) => {
                    *busy = false;
                    match encoded {
                        Ok(frame) => c.wbuf.extend_from_slice(&frame),
                        // A reply the frame limit cannot carry ends the connection, as a
                        // failed write always did.
                        Err(_) => close_conn = true,
                    }
                }
                (Mode::Mux(mux), Some(channel)) => {
                    if let Some(state) = mux.channels.get_mut(&channel) {
                        state.busy = false;
                    }
                    match encoded {
                        Ok(frame) => mux.outbox.push_data(channel, &frame),
                        Err(error) => {
                            if let Some(state) = mux.channels.remove(&channel) {
                                released = Some(state.connection);
                                mux.outbox.push(MuxFrame {
                                    channel,
                                    kind: Kind::Close,
                                    payload: error.into_bytes(),
                                });
                            }
                        }
                    }
                }
                _ => return,
            }
        }
        if close_conn {
            self.close(conn);
            return;
        }
        if let Some(id) = released {
            self.release(conn, &[id]);
        }
        self.refresh(conn);
    }

    fn service_timers(&mut self) {
        let now = Instant::now();
        let mut rearm = Vec::new();
        let mut expired = Vec::new();
        for (key, source) in self.sources.iter_mut() {
            let resume_at = match source {
                Source::Listener(l) => &mut l.acceptor.resume_at,
                Source::AgentListener(a) => &mut a.resume_at,
                Source::Report(r) => {
                    if r.deadline <= now {
                        expired.push(*key);
                    }
                    continue;
                }
                _ => continue,
            };
            if resume_at.is_some_and(|at| at <= now) {
                *resume_at = None;
                rearm.push(*key);
            }
        }
        for key in rearm {
            self.rearm(key);
        }
        for key in expired {
            if self.remove(key).is_some() {
                self.reports -= 1;
            }
        }
    }

    fn service_parked(&mut self) {
        let now = Instant::now();
        // An upgrade waits for idle connections: a parked read or `dag.next` is answered now,
        // as its deadline would have; a parked write still needs its child to read.
        let hurry = self.holding();
        let mut index = 0;
        while index < self.parked.len() {
            let parked = &self.parked[index];
            let due = parked.deadline.is_some_and(|d| d <= now)
                || parked.wait.ready()
                || (hurry && !matches!(parked.wait, Wait::Flush { .. }));
            if !due {
                index += 1;
                continue;
            }
            let parked = self.parked.swap_remove(index);
            let runtime = match self.sources.get(&parked.conn) {
                Some(Source::Conn(c)) => c.runtime.clone(),
                _ => continue,
            };
            self.reactor.submit(
                &runtime,
                (parked.conn, parked.channel, parked.connection),
                Work::Resume(parked.wait),
            );
        }
    }
    /// True while an upgrade holds new requests back.
    fn holding(&self) -> bool {
        #[cfg(unix)]
        let holding = self.upgrade.is_some();
        #[cfg(not(unix))]
        let holding = false;
        holding
    }

    fn has_connections(&self) -> bool {
        self.sources
            .values()
            .any(|source| matches!(source, Source::Conn(_)))
    }

    /// Idle exit and `retire`: asks the runtime to exit once it owns no live PTY and, for idle
    /// exit, no connection either for its idle-exit period.
    fn service_lifecycle(&mut self) {
        if self.stopping || self.holding() {
            return;
        }
        let Some(runtime) = self.runtime.upgrade() else {
            return;
        };
        let retiring = runtime.retiring();
        let idle_exit = runtime.idle_exit();
        let connected = self.has_connections();
        if !retiring && (idle_exit.is_none() || connected) {
            // Checked again once that changes: a connection closing, or the idle period set.
            self.lifecycle_dirty = true;
            self.idle_since = None;
            self.lifecycle_at = None;
            return;
        }
        let now = Instant::now();
        if !self.lifecycle_dirty && self.lifecycle_at.is_none_or(|at| at > now) {
            return;
        }
        self.lifecycle_dirty = false;
        self.lifecycle_at = None;
        let live = runtime.live_sessions();
        let flushed = self
            .sources
            .values()
            .all(|source| !matches!(source, Source::Conn(c) if c.wants_write()));
        let reason = if retiring && live == 0 {
            if !flushed {
                // The `retire` answer is still on its way out; writability brings us back.
                self.lifecycle_dirty = true;
                return;
            }
            Some(StopReason::Retired)
        } else if let (Some(after), false, 0) = (idle_exit, connected, live) {
            let since = *self.idle_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= after {
                Some(StopReason::Idle)
            } else {
                self.lifecycle_at = Some(since + after);
                None
            }
        } else {
            self.idle_since = None;
            #[cfg(windows)]
            if live > 0 {
                self.lifecycle_at = Some(now + LIFECYCLE_RECHECK);
            }
            None
        };
        let Some(reason) = reason else {
            return;
        };
        self.stopping = true;
        // From here nothing new is accepted; the runtime removes the sockets and exits.
        let listeners: Vec<usize> = self
            .sources
            .iter()
            .filter(|(_, source)| matches!(source, Source::Listener(_)))
            .map(|(key, _)| *key)
            .collect();
        for key in listeners {
            if let Some(Source::Listener(listening)) = self.remove(key) {
                (listening.journal)(&format!("exit requested: {reason}"));
            }
        }
        runtime.request_stop(reason);
    }

    #[cfg(unix)]
    fn begin_upgrade(
        &mut self,
        conn: usize,
        channel: Option<u32>,
        connection: u64,
        request: super::upgrade::UpgradeRequest,
    ) {
        let refused = if channel.is_some() {
            Some("UNSUPPORTED: upgrade is not a bridge operation")
        } else if self.upgrade.is_some() {
            Some("REMOTE_BUSY: an upgrade is already in progress")
        } else if self.stopping {
            Some("REMOTE_UNAVAILABLE: helper is exiting")
        } else {
            None
        };
        if let Some(error) = refused {
            self.reply(conn, channel, connection, Err(error.into()));
            return;
        }
        self.journal(&format!("upgrade requested: {}", request.binary.display()));
        self.reactor.pool.quiescing.store(true, Ordering::SeqCst);
        self.upgrade = Some(PendingUpgrade {
            conn,
            connection,
            deadline: Instant::now() + request.wait,
            request,
        });
    }

    /// Re-executes the helper once nothing is in flight: no job on the pool, no parked request,
    /// no request or reply on any other connection. Gives up after the request's wait.
    #[cfg(unix)]
    fn service_upgrade(&mut self) {
        let Some(pending) = &self.upgrade else {
            return;
        };
        let (conn, connection) = (pending.conn, pending.connection);
        let expired = (Instant::now() >= pending.deadline).then(|| {
            format!(
                "REMOTE_BUSY: connections stayed busy for {}s; retry the upgrade later",
                pending.request.wait.as_secs()
            )
        });
        if !self.target_alive(conn, None, connection) {
            self.finish_upgrade(None);
            return;
        }
        if expired.is_some() {
            self.finish_upgrade(expired);
            return;
        }
        if self.reactor.pool.busy() || !self.parked.is_empty() {
            return;
        }
        // An agent-state report still being read would be lost with this image: its connection
        // is not carried. Each one ends within `TOTAL_DEADLINE`.
        if self.reports > 0 {
            return;
        }
        // Checked in the same loop turn as the exec, so nothing is read in between: bytes a
        // client sends from here on stay in its socket, which the new image inherits.
        let mut clients = Vec::new();
        for (key, source) in &self.sources {
            let Source::Conn(c) = source else {
                continue;
            };
            if !c.rbuf.is_empty() || c.wants_write() {
                return;
            }
            if *key == conn {
                continue;
            }
            let mux = match &c.mode {
                Mode::Plain { busy: true } => return,
                Mode::Plain { busy: false } => None,
                Mode::Mux(mux) => {
                    let quiet = mux.outbox.is_empty()
                        && mux.channels.values().all(|channel| {
                            !channel.busy && channel.queue.is_empty() && channel.inbound.is_empty()
                        });
                    if !quiet {
                        return;
                    }
                    Some((mux.token.clone(), mux.channels.keys().copied().collect()))
                }
            };
            if !c.eof {
                clients.push(super::upgrade::ResumeClient {
                    fd: std::os::fd::AsRawFd::as_raw_fd(&c.stream),
                    mux,
                });
            }
        }
        let Some(runtime) = self.runtime.upgrade() else {
            self.finish_upgrade(Some("REMOTE_UNAVAILABLE: helper runtime stopped".into()));
            return;
        };
        let requester = match self.sources.get(&conn) {
            Some(Source::Conn(c)) => std::os::fd::AsRawFd::as_raw_fd(&c.stream),
            _ => return,
        };
        let agent_listener = self.sources.values().find_map(|source| match source {
            Source::AgentListener(a) => Some(std::os::fd::AsRawFd::as_raw_fd(&a.listener)),
            _ => None,
        });
        // Returns only when the new image could not be started.
        let Some(pending) = &self.upgrade else {
            return;
        };
        let error = super::upgrade::exec(
            &runtime,
            &pending.request,
            requester,
            agent_listener,
            clients,
        );
        self.journal(&error);
        self.finish_upgrade(Some(error));
    }

    /// Ends a pending upgrade that did not happen: answers the requester (when `error` is set and
    /// it is still connected) and lets every held request through.
    #[cfg(unix)]
    fn finish_upgrade(&mut self, error: Option<String>) {
        let Some(pending) = self.upgrade.take() else {
            return;
        };
        self.reactor.pool.quiescing.store(false, Ordering::SeqCst);
        if let Some(error) = error {
            self.reply(pending.conn, None, pending.connection, Err(error));
        }
        let conns: Vec<usize> = self
            .sources
            .iter()
            .filter(|(_, source)| matches!(source, Source::Conn(_)))
            .map(|(key, _)| *key)
            .collect();
        for key in conns {
            self.refresh(key);
        }
    }

    /// Records a line in the lifecycle journal of the first root this loop serves.
    #[cfg(unix)]
    fn journal(&self, line: &str) {
        if let Some(Source::Listener(listening)) = self
            .sources
            .values()
            .find(|source| matches!(source, Source::Listener(_)))
        {
            (listening.journal)(line);
        }
    }
}

/// Dispatches every complete request a connection has buffered. `Err` ends the connection.
/// Requests keep being dispatched while an upgrade waits; the upgrade waits for them instead.
fn process(
    reactor: &Arc<Reactor>,
    key: usize,
    conn: &mut Conn,
    released: &mut Vec<u64>,
) -> Result<(), String> {
    if let Mode::Plain { busy } = &mut conn.mode {
        while !*busy {
            let Some((request, used)) = take_frame(&conn.rbuf)? else {
                if conn.eof && !conn.rbuf.is_empty() {
                    return Err("INVALID_REQUEST: connection closed inside a frame".into());
                }
                return Ok(());
            };
            conn.rbuf.drain(..used);
            if request.get("op").and_then(Value::as_str) == Some(MUX_ATTACH_OP) {
                let attached = conn
                    .runtime
                    .upgrade()
                    .ok_or_else(|| "REMOTE_UNAVAILABLE: helper runtime stopped".to_string())
                    .and_then(|runtime| runtime.attach_mux(request));
                let token = attached.as_ref().ok().cloned();
                let reply = encode_reply(attached.map(|_| json!({"protocol": MUX_PROTOCOL})))?;
                conn.wbuf.extend_from_slice(&reply);
                if let Some(token) = token {
                    // Everything after the attach is mux framing, owned by this connection's
                    // channels; the connection itself owns no subscription.
                    released.push(conn.connection);
                    conn.mode = Mode::Mux(MuxConn {
                        token,
                        channels: HashMap::new(),
                        outbox: Outbox::default(),
                    });
                    break;
                }
                continue;
            }
            *busy = true;
            reactor.submit(
                &conn.runtime,
                (key, None, conn.connection),
                Work::Request(request),
            );
        }
    }
    let Mode::Mux(mux) = &mut conn.mode else {
        return Ok(());
    };
    while let Some((frame, used)) = decode_mux_frame(&conn.rbuf)? {
        conn.rbuf.drain(..used);
        let channel = frame.channel;
        match frame.kind {
            Kind::Ping => mux.outbox.push(MuxFrame {
                channel: 0,
                kind: Kind::Pong,
                payload: frame.payload,
            }),
            Kind::Pong | Kind::Hello => {}
            Kind::Open => {
                let refused = if channel == 0 {
                    Some("PROTOCOL_ERROR: channel 0 is reserved".to_string())
                } else if mux.channels.contains_key(&channel) {
                    Some(format!("PROTOCOL_ERROR: channel {channel} already open"))
                } else if mux.channels.len() >= MUX_MAX_CHANNELS {
                    Some("RESOURCE_EXHAUSTED: too many mux channels".to_string())
                } else {
                    None
                };
                match refused {
                    Some(error) => mux.outbox.push(MuxFrame {
                        channel,
                        kind: Kind::Close,
                        payload: error.into_bytes(),
                    }),
                    None => {
                        mux.channels.insert(
                            channel,
                            Channel {
                                connection: next_connection_id(),
                                inbound: Inbound::default(),
                                queue: VecDeque::new(),
                                busy: false,
                            },
                        );
                    }
                }
            }
            Kind::Data => {
                let Some(state) = mux.channels.get_mut(&channel) else {
                    continue;
                };
                let parsed = state.inbound.push(&frame.payload).and_then(|bodies| {
                    bodies
                        .iter()
                        .map(|body| {
                            serde_json::from_slice::<Value>(body)
                                .map_err(|e| format!("INVALID_REQUEST: {e}"))
                        })
                        .collect::<Result<Vec<_>, _>>()
                });
                match parsed {
                    Ok(requests) => state.queue.extend(requests),
                    Err(error) => {
                        if let Some(state) = mux.channels.remove(&channel) {
                            released.push(state.connection);
                        }
                        mux.outbox.push(MuxFrame {
                            channel,
                            kind: Kind::Close,
                            payload: error.into_bytes(),
                        });
                    }
                }
            }
            Kind::Close => {
                if let Some(state) = mux.channels.remove(&channel) {
                    released.push(state.connection);
                }
            }
        }
    }
    for (&channel, state) in mux.channels.iter_mut() {
        while !state.busy {
            let Some(mut request) = state.queue.pop_front() else {
                break;
            };
            let op = request.get("op").and_then(Value::as_str).unwrap_or("");
            if !BRIDGE_OPS.contains(&op) {
                // Same allowlist as `bridge --stdio`, answered in request order.
                let reply = encode_reply(Err("UNSUPPORTED: operation not allowlisted".into()))?;
                mux.outbox.push_data(channel, &reply);
                continue;
            }
            request["token"] = json!(mux.token);
            state.busy = true;
            reactor.submit(
                &conn.runtime,
                (key, Some(channel), state.connection),
                Work::Request(request),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_backoff_journals_first_and_power_of_two_failures() {
        let lines = std::cell::RefCell::new(Vec::new());
        let journal = |line: &str| lines.borrow_mut().push(line.to_string());
        let mut backoff = AcceptBackoff::default();
        let error = std::io::Error::other("EMFILE");
        let delays: Vec<Duration> = (0..4).map(|_| backoff.failed(&error, &journal)).collect();
        assert!(
            delays.windows(2).all(|pair| pair[0] < pair[1]),
            "{delays:?}"
        );
        let lines = lines.borrow().clone();
        assert_eq!(lines.len(), 3, "x1, x2 and x4 are journaled: {lines:?}");
        assert!(lines[0].contains("accept failed (x1), still serving"));
        assert!(lines[1].contains("accept failed (x2), still serving"));
        assert!(lines[2].contains("accept failed (x4), still serving"));

        backoff.succeeded();
        let after = std::cell::RefCell::new(Vec::new());
        backoff.failed(&error, &|line: &str| {
            after.borrow_mut().push(line.to_string())
        });
        let after = after.into_inner();
        assert!(
            after[0].contains("(x1)"),
            "a success resets the count: {after:?}"
        );
    }

    #[test]
    fn take_frame_waits_for_a_whole_frame_and_bounds_its_length() {
        let mut frame = Vec::new();
        super::super::write_frame(&mut frame, &json!({"op":"handshake"})).unwrap();
        assert!(take_frame(&frame[..3]).unwrap().is_none());
        assert!(take_frame(&frame[..frame.len() - 1]).unwrap().is_none());
        let (value, used) = take_frame(&frame).unwrap().unwrap();
        assert_eq!(
            (value["op"].clone(), used),
            (json!("handshake"), frame.len())
        );

        let oversized = ((MAX_FRAME + 1) as u32).to_be_bytes();
        assert!(take_frame(&oversized).is_err());
    }
}
