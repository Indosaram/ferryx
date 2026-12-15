//! In-place upgrade of a live helper (Unix).
//!
//! `upgrade{binary, root}` re-executes this very process. The session table and ring contents
//! go to a private state file under the runtime root; every descriptor the sessions need (PTY
//! masters, each root's listener and `runtime.lock`, the agent-state listener and the connection
//! that asked) stays open across `execve`; and the new image re-adopts them with
//! `daemon --resume-state <file>`.
//!
//! Invariants the code alone does not convey:
//! - The PID never changes. PTY children stay children of the process that reaps them, so a
//!   child that exits after the upgrade still reports its real exit code. Handing descriptors to
//!   a different process (SCM_RIGHTS) could not keep that.
//! - Identity survives: host, owner, epoch and token are carried over, so every persisted
//!   session descriptor and `endpoint.json` keeps resolving, and the old root keeps its socket.
//! - The event loop only gets here with no request in flight; output a PTY produces meanwhile
//!   waits in the kernel's PTY buffer, so no byte is lost.
//! - A binary that cannot resume (`--resume-state-format` is not [`STATE_FORMAT`]) is never
//!   executed: after `execve` there is no way back, and a new image that fails to resume would
//!   take every PTY down with it.
//! - The new image does everything that can fail ([`resume`]) before it takes ownership of a
//!   single inherited descriptor ([`Resumed::commit`], which cannot fail). Until then the
//!   descriptors stay open at the numbers the state file names, so a failure re-executes the
//!   previous binary ([`fall_back`]) with every PTY still open.

use super::*;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};

/// Version of the resume-state file; `--resume-state-format` prints it.
pub(crate) const STATE_FORMAT: u32 = 1;
/// Longest an upgrade waits for every connection to go idle before it gives up for now.
pub(crate) const UPGRADE_WAIT: Duration = Duration::from_secs(30);
/// Bound on the preflight run of the new binary.
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(5);

/// A checked `upgrade` request.
pub(crate) struct UpgradeRequest {
    pub(crate) binary: PathBuf,
    /// The current version's runtime root, bound by the new image next to the roots it keeps.
    pub(crate) root: Option<PathBuf>,
    /// How long to wait for idle connections, at most [`UPGRADE_WAIT`].
    pub(crate) wait: Duration,
}

impl UpgradeRequest {
    /// Validates the request and runs the new binary's preflight. Runs on a worker, never on the
    /// event loop: the preflight spawns a process.
    pub(crate) fn parse(p: &Value) -> Result<Self, String> {
        let binary = PathBuf::from(text(p, "binary")?);
        if !binary.is_absolute() {
            return Err("INVALID_REQUEST: binary must be an absolute path".into());
        }
        let root = match p.get("root") {
            None | Some(Value::Null) => None,
            Some(root) => Some(PathBuf::from(
                root.as_str()
                    .ok_or("INVALID_REQUEST: root must be a string")?,
            )),
        };
        if root.as_ref().is_some_and(|root| !root.is_absolute()) {
            return Err("INVALID_REQUEST: root must be an absolute path".into());
        }
        let wait = p
            .get("waitMs")
            .and_then(Value::as_u64)
            .map_or(UPGRADE_WAIT, |ms| {
                Duration::from_millis(ms).min(UPGRADE_WAIT)
            });
        preflight(&binary)?;
        Ok(Self { binary, root, wait })
    }
}

/// Runs `binary --resume-state-format` and requires this helper's state format.
fn preflight(binary: &Path) -> Result<(), String> {
    let failed = |detail: String| {
        format!(
            "UPGRADE_FAILED: {} cannot resume this helper: {detail}",
            binary.display()
        )
    };
    let mut child = std::process::Command::new(binary)
        .arg("--resume-state-format")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| failed(e.to_string()))?;
    let deadline = Instant::now() + PREFLIGHT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed("preflight timed out".into()));
            }
            Err(error) => return Err(failed(error.to_string())),
        }
    };
    let mut stdout = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut stdout);
    }
    if !status.success() || stdout.trim() != STATE_FORMAT.to_string() {
        return Err(failed(format!(
            "preflight exited {status} with {:?}",
            stdout.trim()
        )));
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResumeState {
    format: u32,
    host: String,
    owner: String,
    epoch: u64,
    token: String,
    generation: u64,
    roots: Vec<ResumeRoot>,
    agent_listener_fd: Option<RawFd>,
    requester_fd: RawFd,
    /// Every other idle client connection, restored as a connection in the new image.
    #[serde(default)]
    clients: Vec<ResumeClient>,
    /// The binary of the image that wrote this state, re-executed if the new one cannot resume.
    #[serde(default)]
    previous_binary: Option<PathBuf>,
    projects: Vec<(String, PathBuf)>,
    spawns: Vec<ResumeSpawn>,
    sessions: Vec<ResumeSession>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResumeClient {
    pub(crate) fd: RawFd,
    /// A connection attached as a mux bridge: its token and open channel ids.
    pub(crate) mux: Option<(String, Vec<u32>)>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResumeRoot {
    root: PathBuf,
    listener_fd: RawFd,
    lock_fd: RawFd,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResumeSpawn {
    request_id: String,
    session_id: String,
    pid: u32,
    params: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResumeSession {
    id: String,
    pid: u32,
    cwd: PathBuf,
    cols: u16,
    rows: u16,
    fd: RawFd,
    next: u64,
    /// Ring contents as `(sequence, base64)`.
    chunks: Vec<(u64, String)>,
    exited: bool,
    exited_ms_ago: Option<u64>,
    exit: Option<ChildExit>,
    agent_token: Option<String>,
    agent_revision: u64,
    agent_state: Option<agent_state::AgentStateSnapshot>,
    /// Input queued for a child that had not read it yet, base64.
    pending_input: String,
}

fn lock<'a, T>(mutex: &'a Mutex<T>) -> Result<std::sync::MutexGuard<'a, T>, String> {
    mutex
        .lock()
        .map_err(|_| "UPGRADE_FAILED: helper state lock poisoned".to_string())
}

/// Snapshot of everything the new image needs. The event loop calls it with no request in
/// flight, so nothing else changes the session table meanwhile.
fn capture(
    runtime: &Runtime,
    requester_fd: RawFd,
    agent_listener_fd: Option<RawFd>,
    clients: Vec<ResumeClient>,
) -> Result<ResumeState, String> {
    let tokens: HashMap<String, String> = runtime
        .agent_state
        .as_ref()
        .map(|agent| agent.registrations().into_iter().collect())
        .unwrap_or_default();
    let sessions: Vec<Arc<Session>> = lock(&runtime.sessions)?.values().cloned().collect();
    let mut captured = Vec::with_capacity(sessions.len());
    for session in sessions {
        let id = session.target.backend_session_id.clone();
        let (cols, rows) = *lock(&session.dimensions)?;
        let exit = lock(&session.child)?.exit;
        let pending_input: Vec<u8> = lock(&session.io.input)?.queue.iter().copied().collect();
        let state = lock(&session.output.0)?;
        captured.push(ResumeSession {
            agent_token: tokens.get(&id).cloned(),
            id,
            pid: session.pid,
            cwd: session.cwd.clone(),
            cols,
            rows,
            fd: session.io.fd.as_raw_fd(),
            next: state.next,
            chunks: state
                .chunks
                .iter()
                .map(|(seq, bytes)| (*seq, BASE64_STANDARD.encode(bytes)))
                .collect(),
            exited: state.exited,
            exited_ms_ago: state
                .exited_at
                .map(|at| at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64),
            exit,
            agent_revision: state.agent_revision,
            agent_state: state.agent_state.clone(),
            pending_input: BASE64_STANDARD.encode(pending_input),
        });
    }
    let roots = lock(&runtime.roots)?
        .iter()
        .map(|held| ResumeRoot {
            root: held.root.clone(),
            listener_fd: held.listener_fd,
            lock_fd: held.lock.as_raw_fd(),
        })
        .collect();
    let spawns = {
        let registry = lock(&runtime.spawns)?;
        registry
            .completed_order
            .iter()
            .filter_map(|request_id| match registry.entries.get(request_id) {
                Some(SpawnState::Completed(record)) => Some(ResumeSpawn {
                    request_id: request_id.clone(),
                    session_id: record.target.backend_session_id.clone(),
                    pid: record.pid,
                    params: record.params.clone(),
                }),
                _ => None,
            })
            .collect()
    };
    Ok(ResumeState {
        format: STATE_FORMAT,
        host: runtime.host.clone(),
        owner: runtime.owner.clone(),
        epoch: runtime.epoch.0,
        token: runtime.token.clone(),
        generation: runtime.generation,
        roots,
        agent_listener_fd,
        requester_fd,
        clients,
        previous_binary: previous_binary(),
        projects: lock(&runtime.projects)?
            .iter()
            .map(|(id, path)| (id.clone(), path.clone()))
            .collect(),
        spawns,
        sessions: captured,
    })
}

/// The binary a new image that cannot resume hands the sessions back to: this one.
fn previous_binary() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(stub) = std::env::var_os(PREVIOUS_BINARY_TEST_ENV) {
        return Some(stub.into());
    }
    std::env::current_exe().ok()
}

/// Test seam: a helper started from the test binary cannot be re-executed as itself with helper
/// arguments, so the fallback goes through the stub this names.
#[cfg(test)]
pub(crate) const PREVIOUS_BINARY_TEST_ENV: &str = "FERRYX_SSH_HELPER_TEST_PREVIOUS_BINARY";
/// Test seam: makes [`resume`] fail at its last fallible step, after the event loop started.
#[cfg(test)]
pub(crate) const RESUME_FAILURE_TEST_ENV: &str = "FERRYX_SSH_HELPER_TEST_RESUME_FAILURE";
/// Set by [`fall_back`] for the previous binary: why the new image could not resume. The
/// previous binary then answers the upgrade as failed and never falls back again.
const FALLBACK_ENV: &str = "FERRYX_HELPER_RESUME_FALLBACK";

fn set_cloexec(fd: RawFd, on: bool) -> std::io::Result<()> {
    // SAFETY: descriptor flag manipulation on a descriptor this process owns.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let flags = if on {
        flags | libc::FD_CLOEXEC
    } else {
        flags & !libc::FD_CLOEXEC
    };
    // SAFETY: as above.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn c_string(value: &std::ffi::OsStr) -> Result<std::ffi::CString, String> {
    use std::os::unix::ffi::OsStrExt as _;
    std::ffi::CString::new(value.as_bytes())
        .map_err(|_| "UPGRADE_FAILED: argument contains a NUL byte".to_string())
}

/// Re-executes this process as `request.binary`. Returns only when that failed, with the error
/// to report; the helper is then exactly as it was and keeps serving.
pub(crate) fn exec(
    runtime: &Runtime,
    request: &UpgradeRequest,
    requester_fd: RawFd,
    agent_listener_fd: Option<RawFd>,
    clients: Vec<ResumeClient>,
) -> String {
    let state = match capture(runtime, requester_fd, agent_listener_fd, clients) {
        Ok(state) => state,
        Err(error) => return error,
    };
    let Some(primary) = state.roots.first().map(|held| held.root.clone()) else {
        return "UPGRADE_FAILED: this helper holds no runtime root".into();
    };
    let target_root = request.root.clone().unwrap_or_else(|| primary.clone());
    let mut inherited: Vec<RawFd> = vec![state.requester_fd];
    inherited.extend(state.agent_listener_fd);
    inherited.extend(state.clients.iter().map(|client| client.fd));
    for held in &state.roots {
        inherited.extend([held.listener_fd, held.lock_fd]);
    }
    inherited.extend(state.sessions.iter().map(|session| session.fd));

    let path = primary.join(format!("resume-{}.json", uuid::Uuid::new_v4()));
    let written = (|| {
        use std::os::unix::fs::OpenOptionsExt as _;
        let bytes = serde_json::to_vec(&state).map_err(|e| e.to_string())?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|e| e.to_string())?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&path);
        return format!("UPGRADE_FAILED: cannot write resume state: {error}");
    }

    let argv = (|| {
        Ok::<_, String>(vec![
            c_string(request.binary.as_os_str())?,
            c_string("daemon".as_ref())?,
            c_string("--root".as_ref())?,
            c_string(target_root.as_os_str())?,
            c_string("--host-id".as_ref())?,
            c_string(runtime.host.as_ref())?,
            c_string("--resume-state".as_ref())?,
            c_string(path.as_os_str())?,
        ])
    })();
    let fork = super::super::hygiene::FORK_GUARD.lock();
    let error = match argv {
        Err(error) => error,
        Ok(argv) => {
            let mut pointers: Vec<*const libc::c_char> =
                argv.iter().map(|arg| arg.as_ptr()).collect();
            pointers.push(std::ptr::null());
            match inherited.iter().try_for_each(|fd| set_cloexec(*fd, false)) {
                Err(error) => format!("UPGRADE_FAILED: cannot keep descriptors open: {error}"),
                Ok(()) => {
                    // Not `Command::exec`: on failure it would leave SIGPIPE at its default, and
                    // the next write to a vanished client would kill this helper and its PTYs.
                    // SAFETY: `pointers` is a NULL-terminated array of NUL-terminated strings
                    // that outlive the call; execv returns only on failure.
                    unsafe { libc::execv(pointers[0], pointers.as_ptr()) };
                    format!(
                        "UPGRADE_FAILED: execve {}: {}",
                        request.binary.display(),
                        std::io::Error::last_os_error()
                    )
                }
            }
        }
    };
    for fd in &inherited {
        let _ = set_cloexec(*fd, true);
    }
    drop(fork);
    let _ = std::fs::remove_file(&path);
    error
}

impl Runtime {
    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    pub(crate) fn generation_count(&self) -> u64 {
        self.generation
    }

    /// Answers the connection that asked for this upgrade from the new image, then serves it
    /// like any other.
    pub(crate) fn adopt_carried(
        self: &Arc<Self>,
        stream: reactor::IpcStream,
        mux: Option<(String, Vec<u32>)>,
    ) {
        self.reactor
            .adopt_carried(stream, Arc::downgrade(self), mux);
    }

    /// Answers the connection that asked for this upgrade, then serves it like any other.
    /// `handed_back` is set when this is the previous binary taking its sessions back from a new
    /// image that could not resume: the upgrade did not happen, and the requester is told so.
    pub(crate) fn answer_upgrade(
        self: &Arc<Self>,
        requester: reactor::IpcStream,
        handed_back: Option<String>,
    ) -> Result<(), String> {
        let reply = match handed_back {
            None => json!({
                "ok": true,
                "data": {
                    "upgraded": true,
                    "pid": std::process::id(),
                    "helperVersion": super::super::process::reported_version(),
                    "generation": self.generation,
                    "liveSessions": self.live_sessions(),
                    "roots": self.held_roots(),
                },
            }),
            Some(reason) => json!({
                "ok": false,
                "error": format!(
                    "UPGRADE_FAILED: the new helper could not resume ({reason}); helper {} \
                     took every session back",
                    super::super::process::reported_version()
                ),
            }),
        };
        let mut frame = Vec::new();
        write_frame(&mut frame, &reply)?;
        self.reactor
            .adopt_resumed(requester, Arc::downgrade(self), frame);
        Ok(())
    }
}

/// A session read back from the state file, waiting for [`Resumed::commit`] to adopt its PTY.
struct PreparedSession {
    state: ResumeSession,
    output: Output,
    pending: Vec<u8>,
}

/// What `daemon --resume-state` rebuilt without touching an inherited descriptor: the runtime
/// with its event loop, and every session decoded. [`Resumed::commit`] adopts the rest.
pub(crate) struct Resumed {
    runtime: Arc<Runtime>,
    agent: Option<Arc<agent_state::AgentStateServer>>,
    agent_listener_fd: Option<RawFd>,
    requester_fd: RawFd,
    clients: Vec<ResumeClient>,
    roots: Vec<ResumeRoot>,
    projects: Vec<(String, PathBuf)>,
    spawns: Vec<ResumeSpawn>,
    sessions: Vec<PreparedSession>,
}

/// The resumed helper after [`Resumed::commit`]: the listeners of the roots it keeps serving
/// and every connection it carried.
pub(crate) struct Committed {
    pub(crate) runtime: Arc<Runtime>,
    pub(crate) listeners: Vec<reactor::IpcListener>,
    pub(crate) requester: reactor::IpcStream,
    pub(crate) clients: Vec<(reactor::IpcStream, Option<(String, Vec<u32>)>)>,
}

/// Takes ownership of a descriptor the previous image left open and closes it on the next exec.
fn adopt(fd: RawFd) -> OwnedFd {
    let _ = set_cloexec(fd, true);
    // SAFETY: the previous image of this process left `fd` open for exactly this, and nothing
    // else in this image owns it.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

/// A close-on-exec copy of an inherited descriptor, for setup that can still fail: dropping the
/// copy leaves the inherited descriptor open.
fn duplicate(fd: RawFd) -> std::io::Result<OwnedFd> {
    // SAFETY: F_DUPFD_CLOEXEC takes no pointers and returns a new descriptor or -1.
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if copy < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `copy` was just created and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

/// Why the image this one replaces could not resume, when this process is the previous binary
/// taking its sessions back. Read once, at the start of `daemon --resume-state`, and removed so
/// a later upgrade starts clean.
pub(crate) fn take_fallback_reason() -> Option<String> {
    let reason = std::env::var_os(FALLBACK_ENV)?;
    std::env::remove_var(FALLBACK_ENV);
    Some(reason.to_string_lossy().into_owned())
}

/// Called when this image cannot resume `state`: re-executes the binary that wrote it, once, on
/// its own runtime root, so it takes its sessions back instead of this process exiting with
/// them. Every inherited descriptor is still open: [`resume`] fails before it owns any. Returns
/// only if that is impossible.
pub(crate) fn fall_back(bytes: &[u8], state: &Path, reason: &str, handed_back: bool) -> String {
    use std::os::unix::process::CommandExt as _;
    if handed_back {
        return "the previous binary could not resume it either".into();
    }
    let recorded = serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|state| {
            Some((
                PathBuf::from(state.get("previousBinary")?.as_str()?),
                state.get("host")?.as_str()?.to_string(),
                PathBuf::from(state.get("roots")?.get(0)?.get("root")?.as_str()?),
            ))
        });
    let Some((binary, host, root)) = recorded else {
        return "it names no previous binary".into();
    };
    let error = std::process::Command::new(&binary)
        .arg("daemon")
        .arg("--root")
        .arg(root)
        .args(["--host-id", &host, "--resume-state"])
        .arg(state)
        .env(FALLBACK_ENV, reason)
        .exec();
    format!("re-exec {}: {error}", binary.display())
}

/// Rebuilds the runtime from the state file the previous image wrote. Everything that can fail
/// happens here, and nothing here takes, closes or reads an inherited descriptor: on `Err` they
/// are all still open for [`fall_back`].
pub(crate) fn resume(bytes: &[u8]) -> Result<Resumed, String> {
    let state: ResumeState = serde_json::from_slice(bytes)
        .map_err(|e| format!("REMOTE_RUNTIME_INVALID: resume state: {e}"))?;
    if state.format != STATE_FORMAT {
        return Err(format!(
            "REMOTE_RUNTIME_INVALID: resume state format {} is not {STATE_FORMAT}",
            state.format
        ));
    }
    let primary = state
        .roots
        .first()
        .map(|held| held.root.clone())
        .ok_or("REMOTE_RUNTIME_INVALID: resume state holds no runtime root")?;
    let mut seen = std::collections::HashSet::new();
    let mut sessions = Vec::with_capacity(state.sessions.len());
    for mut session in state.sessions {
        if !seen.insert(session.id.clone()) {
            return Err("REMOTE_RUNTIME_INVALID: duplicate session in resume state".into());
        }
        let mut output = Output::new();
        output.next = session.next;
        for (seq, data) in std::mem::take(&mut session.chunks) {
            let bytes = BASE64_STANDARD
                .decode(data)
                .map_err(|e| format!("REMOTE_RUNTIME_INVALID: resume state chunk: {e}"))?;
            output.bytes += bytes.len();
            output.chunks.push_back((seq, bytes));
        }
        output.exited = session.exited;
        output.exited_at = session
            .exited_ms_ago
            .and_then(|ms| Instant::now().checked_sub(Duration::from_millis(ms)));
        output.agent_revision = session.agent_revision;
        output.agent_state = session.agent_state.take();
        let pending = BASE64_STANDARD
            .decode(std::mem::take(&mut session.pending_input))
            .map_err(|e| format!("REMOTE_RUNTIME_INVALID: resume state input: {e}"))?;
        sessions.push(PreparedSession {
            state: session,
            output,
            pending,
        });
    }
    // The report server works on a copy: if it or anything after it fails, the inherited
    // listener is still open for the previous binary. `commit` closes the original.
    let agent = match state.agent_listener_fd {
        Some(fd) => match duplicate(fd)
            .map_err(|e| e.to_string())
            .and_then(|copy| agent_state::AgentStateServer::from_listener(copy.into()))
        {
            Ok(server) => Some(Arc::new(server)),
            Err(error) => {
                eprintln!("Ferryx SSH helper agent state listener unavailable: {error}");
                None
            }
        },
        None => None,
    };
    let runtime = Runtime::assemble(
        primary,
        state.host,
        state.token,
        state.owner,
        Epoch(state.epoch),
        agent.clone(),
        state.generation + 1,
    )?;
    #[cfg(test)]
    if std::env::var_os(RESUME_FAILURE_TEST_ENV).is_some() {
        drop(runtime);
        return Err("REMOTE_RUNTIME_INVALID: helper event loop: failure injected by test".into());
    }
    Ok(Resumed {
        runtime: Arc::new(runtime),
        agent,
        agent_listener_fd: state.agent_listener_fd,
        requester_fd: state.requester_fd,
        clients: state.clients,
        roots: state.roots,
        projects: state.projects,
        spawns: state.spawns,
        sessions,
    })
}

fn unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Resumed {
    /// Takes ownership of every inherited descriptor and starts serving the sessions. Cannot
    /// fail: from here on this image is the helper.
    pub(crate) fn commit(self) -> Committed {
        let Self {
            runtime,
            agent,
            agent_listener_fd,
            requester_fd,
            clients,
            roots,
            projects,
            spawns,
            sessions,
        } = self;
        // The report server serves a copy of this listener (or none could be made).
        drop(agent_listener_fd.map(adopt));
        let requester = reactor::IpcStream::from(adopt(requester_fd));
        let clients = clients
            .into_iter()
            .map(|client| (reactor::IpcStream::from(adopt(client.fd)), client.mux))
            .collect();
        for PreparedSession {
            state: session,
            output,
            pending,
        } in sessions
        {
            let output = Arc::new((Mutex::new(output), Condvar::new()));
            let has_pending = !pending.is_empty();
            let input = PtyInput {
                enqueued: pending.len() as u64,
                queue: pending.into(),
                failed: session.exited.then(|| "PTY closed".to_string()),
                ..PtyInput::default()
            };
            let io = Arc::new(PtyIo {
                session_id: session.id.clone(),
                output: output.clone(),
                input: Mutex::new(input),
                input_changed: Condvar::new(),
                fd: adopt(session.fd),
            });
            if let (Some(agent), Some(token), false) =
                (&agent, &session.agent_token, session.exited)
            {
                agent.register(&session.id, token, output.clone());
            }
            let target = TargetRef {
                host_id: runtime.host.clone(),
                owner_id: runtime.owner.clone(),
                epoch: runtime.epoch,
                backend_session_id: session.id.clone(),
            };
            if !session.exited {
                runtime.reactor.add_pty(io.clone());
                if has_pending {
                    runtime.reactor.want_write(&session.id);
                }
            }
            unpoisoned(&runtime.sessions).insert(
                session.id,
                Arc::new(Session {
                    target,
                    pid: session.pid,
                    cwd: session.cwd,
                    dimensions: Mutex::new((session.cols, session.rows)),
                    child: Mutex::new(SessionChild {
                        pid: session.pid as libc::pid_t,
                        exit: session.exit,
                    }),
                    output,
                    io,
                }),
            );
        }
        unpoisoned(&runtime.projects).extend(projects);
        {
            let mut registry = unpoisoned(&runtime.spawns);
            for spawn in spawns {
                registry.complete(
                    spawn.request_id,
                    SpawnRecord {
                        target: TargetRef {
                            host_id: runtime.host.clone(),
                            owner_id: runtime.owner.clone(),
                            epoch: runtime.epoch,
                            backend_session_id: spawn.session_id,
                        },
                        pid: spawn.pid,
                        params: spawn.params,
                    },
                );
            }
        }
        let mut listeners = Vec::with_capacity(roots.len());
        for held in roots {
            let listener = reactor::IpcListener::from(adopt(held.listener_fd));
            runtime.hold_root(HeldRoot {
                root: held.root,
                lock: std::fs::File::from(adopt(held.lock_fd)),
                listener_fd: listener.as_raw_fd(),
            });
            listeners.push(listener);
        }
        Committed {
            runtime,
            listeners,
            requester,
            clients,
        }
    }
}
