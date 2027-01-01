//! Daemon child processes, stub agents and the pairing relay the scenarios share.

use axum::extract::{ws::WebSocketUpgrade, FromRequestParts as _};
use ferryx_daemon::daemon::client::DaemonClient;
use ferryx_daemon::daemon::protocol::{DaemonRequest, DaemonResponse};
use ferryx_daemon_client::paired_host::client::OperationRequest;
use ferryx_paired_host_runtime::service::{RedeemGrantRequest, Secret};
use ferryx_paired_host_runtime::test_e2e_relay::MockE2eRelay;
use serde_json::{json, Value};
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

pub const CHILD_ENV: &str = "PCH_CHILD";
pub const HANDOVER_ENV: &str = "PCH_HANDOVER_FROM";
pub const READY_PREFIX: &str = "PCH_READY ";
pub const STUB_ADDR_ENV: &str = "PCH_STUB_ADDR";
pub const STUB_ROLE_ENV: &str = "PCH_STUB_ROLE";
pub const STUB_ARGS_ENV: &str = "PCH_STUB_ARGS";
pub const STUB_IGNORE_HUP_ENV: &str = "PCH_STUB_IGNORE_HUP";
pub const WAIT: Duration = Duration::from_secs(45);
/// How fast a change must reach the other machine (IS-2).
pub const PROPAGATION: Duration = Duration::from_secs(2);
pub const WORKSPACE: &str = "continuity";
/// Lines of a daemon's log printed when a scenario fails.
const LOG_TAIL: usize = 80;

/// Prints the step reached, with the seconds since this process's first step: a runner shows the
/// output only at the end, so its own timestamps do not tell a slow step from a hang.
pub fn step(what: &str) {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    eprintln!("step +{:.1}s: {what}", START.elapsed().as_secs_f32());
}

/// Every wait of the harness: bounded, and named both as the step reached and on timeout.
pub async fn bounded<T>(what: &str, future: impl std::future::Future<Output = T>) -> T {
    step(what);
    tokio::time::timeout(WAIT, future)
        .await
        .unwrap_or_else(|_| panic!("timed out after {WAIT:?} waiting for {what}"))
}

#[derive(Debug, Clone)]
pub struct Stub {
    pub pid: u64,
    pub role: String,
    pub args: String,
    pub cwd: String,
    pub alive: bool,
    /// Places in the list of the stubs still running when this one connected, so that no overlap
    /// goes unseen. Not their pids: Windows soon gives an ended stub's pid to another one.
    pub beside: Vec<usize>,
    /// The `Stubs::round` it connected in.
    pub round: u32,
    /// Parent, start time and command line as the OS reported them just after it connected.
    pub detail: Arc<Mutex<String>>,
}

fn describe(pid: u64) -> String {
    #[cfg(unix)]
    let mut command = {
        let mut command = Command::new("ps");
        command.args(["-o", "ppid=,lstart=,command=", "-p", &pid.to_string()]);
        command
    };
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("powershell.exe");
        let query = format!(
            "Get-CimInstance Win32_Process -Filter 'ProcessId={pid}' | ForEach-Object {{ \"parent=$($_.ParentProcessId) started=$($_.CreationDate.ToString('o')) $($_.CommandLine)\" }}"
        );
        command.args(["-NoProfile", "-Command", &query]);
        command
    };
    match command.output() {
        Ok(output) => String::from_utf8_lossy(&output.stdout).trim().to_string(),
        Err(error) => format!("unavailable: {error}"),
    }
}

/// Every stub process that ever connected. Readers wait on `changed`.
pub struct Stubs {
    address: String,
    /// The test's current round, stamped on each stub that connects.
    pub round: Arc<AtomicU32>,
    /// The connection is `None` for a real shell watched on Windows.
    list: Arc<Mutex<Vec<(Stub, Option<TcpStream>)>>>,
    changed: watch::Receiver<u64>,
    #[cfg(windows)]
    bump: Arc<watch::Sender<u64>>,
}

/// Whether the stub's end of `stream` is still open, asked of the kernel: the reader thread may
/// not have seen an end yet.
fn still_open(stream: Option<&TcpStream>) -> bool {
    #[cfg(unix)]
    if let Some(stream) = stream {
        use std::os::fd::AsRawFd as _;
        let mut byte = 0u8;
        // SAFETY: peeks at most one byte into a live buffer without blocking.
        let read = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        return read > 0
            || (read < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock);
    }
    #[cfg(windows)]
    if let Some(stream) = stream {
        // A shut down or reset peer has no address any more; an orderly end is left to the
        // reader thread.
        return stream.peer_addr().is_ok();
    }
    true
}

impl Stubs {
    fn listen() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let list: Arc<Mutex<Vec<(Stub, Option<TcpStream>)>>> = Arc::default();
        let (bump, changed) = watch::channel(0u64);
        let bump = Arc::new(bump);
        let accepted = Arc::clone(&list);
        #[cfg(windows)]
        let watched = Arc::clone(&bump);
        let round: Arc<AtomicU32> = Arc::default();
        let rounds = Arc::clone(&round);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                // No final newline: the peer died before finishing. A complete line must parse.
                if reader.read_line(&mut line).is_err() || !line.ends_with('\n') {
                    continue;
                }
                let hello: Value = serde_json::from_str(&line).unwrap();
                let text = |key: &str| hello[key].as_str().unwrap_or_default().to_string();
                let stub = Stub {
                    pid: hello["pid"].as_u64().unwrap(),
                    role: text("role"),
                    args: text("args"),
                    cwd: text("cwd"),
                    alive: true,
                    beside: Vec::new(),
                    round: rounds.load(Ordering::SeqCst),
                    detail: Arc::default(),
                };
                let (detail, pid) = (Arc::clone(&stub.detail), stub.pid);
                std::thread::spawn(move || *detail.lock().unwrap() = describe(pid));
                let index = {
                    let mut list = accepted.lock().unwrap();
                    let mut stub = stub;
                    stub.beside = list
                        .iter()
                        .enumerate()
                        .filter(|(_, (other, stream))| other.alive && still_open(stream.as_ref()))
                        .map(|(place, _)| place)
                        .collect();
                    list.push((stub, Some(stream)));
                    list.len() - 1
                };
                bump.send_modify(|value| *value += 1);
                let list = Arc::clone(&accepted);
                let bump = Arc::clone(&bump);
                std::thread::spawn(move || {
                    let mut rest = Vec::new();
                    let _ = std::io::Read::read_to_end(&mut reader, &mut rest);
                    list.lock().unwrap()[index].0.alive = false;
                    bump.send_modify(|value| *value += 1);
                });
            }
        });
        Self {
            address,
            round,
            list,
            changed,
            #[cfg(windows)]
            bump: watched,
        }
    }

    pub fn all(&self) -> Vec<Stub> {
        let list = self.list.lock().unwrap();
        list.iter().map(|(stub, _)| stub.clone()).collect()
    }

    /// Live processes running conversation `conversation`.
    pub fn live(&self, conversation: &str) -> Vec<Stub> {
        let mut all = self.all();
        all.retain(|stub| stub.alive && stub.args.contains(conversation));
        all
    }

    pub fn starts(&self, conversation: &str) -> usize {
        let all = self.all();
        all.iter()
            .filter(|stub| stub.args.contains(conversation))
            .count()
    }

    pub async fn until(&self, what: &str, done: impl Fn(&[Stub]) -> bool) {
        step(what);
        let mut changed = self.changed.clone();
        tokio::time::timeout(WAIT, async {
            while !done(&self.all()) {
                changed.changed().await.unwrap();
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}: {:?}", self.all()));
    }

    /// Windows panes run the real shell (a restored one ignores any stub), so its process is
    /// listed beside the stubs and marked ended when the OS reports its exit.
    #[cfg(windows)]
    pub fn watch(&self, pid: u64, cwd: String) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE,
        };
        // SAFETY: plain integers; a null handle means the process is already gone.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid as u32) };
        let stub = Stub {
            pid,
            role: "shell".into(),
            args: String::new(),
            cwd,
            alive: !handle.is_null(),
            beside: Vec::new(),
            round: self.round.load(Ordering::SeqCst),
            detail: Arc::default(),
        };
        let index = {
            let mut list = self.list.lock().unwrap();
            list.push((stub, None));
            list.len() - 1
        };
        self.bump.send_modify(|value| *value += 1);
        if handle.is_null() {
            return;
        }
        let handle = handle as usize;
        let list = Arc::clone(&self.list);
        let bump = Arc::clone(&self.bump);
        std::thread::spawn(move || {
            // SAFETY: this thread owns the handle and closes it once.
            unsafe {
                WaitForSingleObject(handle as _, INFINITE);
                CloseHandle(handle as _);
            }
            list.lock().unwrap()[index].0.alive = false;
            bump.send_modify(|value| *value += 1);
        });
    }

    pub fn tell(&self, pid: u64, line: &str) {
        let mut list = self.list.lock().unwrap();
        let stream = list
            .iter_mut()
            .find(|(stub, _)| stub.pid == pid && stub.alive)
            .and_then(|(_, stream)| stream.as_mut())
            .unwrap_or_else(|| panic!("no live stub {pid}"));
        writeln!(stream, "{line}").unwrap();
    }
}

impl Drop for Stubs {
    /// Also reaches a stub that outlived its killed daemon.
    fn drop(&mut self) {
        for (stub, stream) in self.list.lock().unwrap().iter_mut() {
            if let (true, Some(stream)) = (stub.alive, stream) {
                let _ = writeln!(stream, "exit 0");
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
    }
}

struct Process {
    child: Child,
    ready: Value,
}

impl Process {
    /// Waits, bounded, until the OS has ended this process after `cause`.
    fn reap(mut self, cause: &str) {
        let (sender, exited) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(self.child.wait());
        });
        exited
            .recv_timeout(WAIT)
            .unwrap_or_else(|_| panic!("timed out waiting for the daemon to exit on {cause}"))
            .unwrap();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One machine: its directories and at most one serving daemon (two during a handover).
pub struct Machine {
    pub root: PathBuf,
    stubs_address: String,
    switches: Vec<(&'static str, &'static str)>,
    boot_ms: u64,
    process: Option<Process>,
    /// The daemon before `process`, while it still serves the sessions it kept.
    previous: Option<Process>,
}

impl Drop for Machine {
    fn drop(&mut self) {
        // Reap first, so the log is complete.
        self.process = None;
        self.previous = None;
        if !std::thread::panicking() {
            return;
        }
        let log = std::fs::read(self.log()).unwrap_or_default();
        let log = String::from_utf8_lossy(&log);
        let lines: Vec<&str> = log.lines().collect();
        let tail = &lines[lines.len().saturating_sub(LOG_TAIL)..];
        eprintln!("--- {} ---\n{}", self.log().display(), tail.join("\n"));
        // The daemon's verdict on each pane, which its log does not hold.
        for (id, record) in pane_records(&self.root) {
            eprintln!("record {id}: {record}");
        }
    }
}

/// Every pane record stored below `root`.
pub fn pane_records(root: &Path) -> Vec<(String, Value)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            found.extend(pane_records(&path));
        } else if entry.file_name() == "pane-records.v1.json" {
            let mut file: Value = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default();
            if let Some(records) = file["records"].as_object_mut() {
                found.extend(std::mem::take(records));
            }
        }
    }
    found
}

impl Machine {
    fn log(&self) -> PathBuf {
        self.root.join("daemon.log")
    }

    fn new(root: PathBuf, stubs_address: &str) -> Self {
        for dir in [
            "data", "runtime", "sessions", "home", "tmp", "bin", "project",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let exe = std::env::current_exe().unwrap();
        write_stubs(&root.join("bin"), &exe, stubs_address);
        Self {
            root,
            stubs_address: stubs_address.to_string(),
            switches: Vec::new(),
            boot_ms: 1_700_000_000_000,
            process: None,
            previous: None,
        }
    }

    fn command(&self) -> Command {
        let root = &self.root;
        let bin = root.join("bin");
        let mut paths = vec![bin.clone()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .env_clear()
            .args(["--exact", "daemon_child", "--nocapture", "--test-threads=1"])
            .env(CHILD_ENV, "1")
            .env(STUB_ADDR_ENV, &self.stubs_address)
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("HOME", root.join("home"))
            .env("USERPROFILE", root.join("home"))
            .env("FERRYX_TEST_HOME", root.join("home"))
            .env("FERRYX_DATA_DIR", root.join("data"))
            .env("FERRYX_RUNTIME_DIR", root.join("runtime"))
            .env("FERRYX_SESSION_DIR", root.join("sessions"))
            .env("FERRYX_AGENT_STATE_SOCKET", root.join("runtime/agent.sock"))
            .env("XDG_CONFIG_HOME", root.join("home/.config"))
            .env("XDG_CACHE_HOME", root.join("home/.cache"))
            .env("XDG_DATA_HOME", root.join("home/.local/share"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("TMPDIR", root.join("tmp"))
            .env("TMP", root.join("tmp"))
            .env("TEMP", root.join("tmp"))
            .env("FERRYX_QA_RUN_ID", "pane-continuity")
            .env("FERRYX_QA_HOST_BOOT_TIME_MS", self.boot_ms.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(self.log())
                    .unwrap(),
            );
        for key in [
            "DYLD_FALLBACK_LIBRARY_PATH",
            "DYLD_LIBRARY_PATH",
            "LD_LIBRARY_PATH",
            "SystemRoot",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        #[cfg(unix)]
        command.env("SHELL", bin.join("stub-shell"));
        #[cfg(windows)]
        command.env("COMSPEC", bin.join("stub-shell.cmd"));
        for (switch, value) in &self.switches {
            command.env(switch, value);
        }
        command
    }

    async fn launch(mut command: Command) -> Process {
        let mut child = command.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        // Owned by `Process` from here on, so a failed readiness wait still reaps it.
        let mut process = Process {
            child,
            ready: Value::Null,
        };
        let (sender, receiver) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let mut sender = Some(sender);
            // Keep draining so the child never blocks on a full pipe.
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(json) = line.strip_prefix(READY_PREFIX) {
                    if let Some(sender) = sender.take() {
                        let _ = sender.send(serde_json::from_str::<Value>(json).unwrap());
                    }
                }
            }
        });
        process.ready = tokio::time::timeout(WAIT, receiver)
            .await
            .expect("daemon readiness timed out")
            .expect("daemon exited before readiness");
        process
    }

    pub async fn start(&mut self) {
        assert!(self.process.is_none(), "daemon already running");
        step(&format!("start daemon {}", self.root.display()));
        self.process = Some(Self::launch(self.command()).await);
    }

    /// SIGKILL on Unix, TerminateProcess on Windows.
    pub fn kill(&mut self) {
        step(&format!("kill daemon {}", self.root.display()));
        let mut process = self.process.take().expect("a running daemon");
        process.child.kill().unwrap();
        process.reap("a kill");
    }

    pub fn reboot_clock(&mut self) {
        self.boot_ms += 60_000_000;
    }

    pub fn switch_off(&mut self, switch: &'static str) {
        self.switches.retain(|(on, _)| *on != switch);
    }

    /// Sets a test switch for every daemon started from now on, and the processes it spawns.
    pub fn switch_on(&mut self, switch: &'static str) {
        self.switches.push((switch, "1"));
    }

    #[cfg(unix)]
    pub fn terminate(&mut self) {
        let process = self.process.take().expect("a running daemon");
        // SAFETY: signals the child this harness spawned and has not reaped.
        unsafe { libc::kill(process.child.id() as i32, libc::SIGTERM) };
        process.reap("SIGTERM");
    }

    /// Stops the daemon where it is, its sockets open, until `resume`.
    #[cfg(unix)]
    pub fn pause(&self) {
        self.signal(libc::SIGSTOP);
    }

    #[cfg(unix)]
    pub fn resume(&self) {
        self.signal(libc::SIGCONT);
    }

    #[cfg(unix)]
    fn signal(&self, signal: i32) {
        let process = self.process.as_ref().expect("a running daemon");
        // SAFETY: signals the child this harness spawned and has not reaped.
        assert_eq!(unsafe { libc::kill(process.child.id() as i32, signal) }, 0);
    }

    /// Starts a successor that takes the running daemon's sessions over.
    #[cfg(unix)]
    pub async fn handover(&mut self) {
        let (mut predecessor, _) = self.succeed().await;
        tokio::time::timeout(WAIT, async {
            tokio::task::spawn_blocking(move || predecessor.child.wait().map(|_| predecessor))
                .await
                .unwrap()
                .unwrap()
        })
        .await
        .expect("predecessor did not exit");
    }

    /// Starts a successor to which the running daemon leaves new sessions only, and returns a
    /// client of the one that goes on with the others.
    #[cfg(unix)]
    pub async fn handover_keeping_sessions(&mut self) -> DaemonClient {
        let (predecessor, socket) = self.succeed().await;
        self.previous = Some(predecessor);
        DaemonClient::new_with_socket(socket)
    }

    /// Starts a successor; returns its predecessor and the socket that one still answers on.
    #[cfg(unix)]
    async fn succeed(&mut self) -> (Process, PathBuf) {
        // As an update does: the running daemon prepares first, and refuses while a restore is
        // spawning, which is retried.
        step("prepare the handover");
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        let legacy_socket = tokio::time::timeout(WAIT, async {
            loop {
                tick.tick().await;
                match self.request(json!({"type": "prepareHandover"})).await {
                    DaemonResponse::PrepareHandoverOk {
                        legacy_socket_path, ..
                    } => return legacy_socket_path,
                    refused => eprintln!("handover not prepared: {refused:?}"),
                }
            }
        })
        .await
        .expect("timed out waiting for the daemon to prepare a handover");
        let mut command = self.command();
        command.env(HANDOVER_ENV, &legacy_socket);
        let predecessor = self.process.take().expect("a running daemon");
        self.process = Some(Self::launch(command).await);
        (predecessor, PathBuf::from(legacy_socket))
    }

    fn ready(&self) -> &Value {
        &self.process.as_ref().expect("a running daemon").ready
    }

    pub fn socket(&self) -> PathBuf {
        PathBuf::from(self.ready()["socket"].as_str().unwrap())
    }

    pub fn client(&self) -> DaemonClient {
        DaemonClient::new_with_socket(self.socket())
    }

    pub fn project(&self) -> PathBuf {
        self.root.join("project")
    }

    pub async fn request(&self, request: Value) -> DaemonResponse {
        let request: DaemonRequest = serde_json::from_value(request).expect("daemon request");
        let what = format!("an answer to {request:?}");
        bounded(&what, self.client().send_request(request))
            .await
            .expect("daemon answer")
    }
}

fn write_stubs(bin: &Path, exe: &Path, address: &str) {
    for (name, role) in [("claude", "agent"), ("stub-shell", "shell")] {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            // The agent runs under its own program name, which is how the daemon observes it.
            let run = if role == "agent" {
                let dir = bin.join("agent");
                std::fs::create_dir_all(&dir).unwrap();
                let run = dir.join(name);
                if std::fs::hard_link(exe, &run).is_err() {
                    std::fs::copy(exe, &run).unwrap();
                }
                run
            } else {
                exe.to_path_buf()
            };
            // The daemon also runs the login shell itself, to resolve PATH (`-lic`) and to run
            // commands (`-c`); answer those for real, so that only a pane connects.
            let script = format!(
                "#!/bin/sh\ncase \" $* \" in *\" -c \"*|*\" -lc \"*|*\" -ilc \"*|*\" -lic \"*) exec /bin/sh \"$@\";; esac\n{STUB_ADDR_ENV}='{address}' {STUB_ROLE_ENV}={role} {STUB_ARGS_ENV}=\"$*\" exec '{run}' --exact stub_process --nocapture\n",
                run = run.display()
            );
            let path = bin.join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        // The agent runs under its own program name here too.
        #[cfg(windows)]
        let run = if role == "agent" {
            let dir = bin.join("agent");
            std::fs::create_dir_all(&dir).unwrap();
            let run = dir.join(format!("{name}.exe"));
            if std::fs::hard_link(exe, &run).is_err() {
                std::fs::copy(exe, &run).unwrap();
            }
            run
        } else {
            exe.to_path_buf()
        };
        #[cfg(windows)]
        std::fs::write(
            bin.join(format!("{name}.cmd")),
            format!(
                "@set {STUB_ADDR_ENV}={address}\r\n@set {STUB_ROLE_ENV}={role}\r\n@set {STUB_ARGS_ENV}=%*\r\n@\"{run}\" --exact stub_process --nocapture\r\n",
                run = run.display()
            ),
        )
        .unwrap();
    }
}

/// Where the relay forwards to: the owner gateway of the moment, or nowhere while cut.
#[derive(Default)]
pub struct Route {
    port: Mutex<u16>,
    pub cut: watch::Sender<bool>,
}

fn relay_router(route: Arc<Route>) -> axum::Router {
    axum::Router::new().fallback(move |request: axum::extract::Request| {
        let route = Arc::clone(&route);
        async move {
            use axum::http::StatusCode;
            use axum::response::IntoResponse as _;
            if *route.cut.borrow() {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            let (mut parts, body) = request.into_parts();
            let port = *route.port.lock().unwrap();
            let url = format!(
                "http://127.0.0.1:{port}{}",
                parts
                    .uri
                    .path_and_query()
                    .map_or("/", |value| value.as_str())
            );
            if let Ok(upgrade) = WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
                let url = url.replacen("http", "ws", 1);
                return forward_socket(upgrade, &parts.headers, url, route.cut.subscribe()).await;
            }
            let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let mut forward = reqwest::Client::new()
                .request(parts.method.as_str().parse().unwrap(), url)
                .body(body.to_vec());
            for (name, value) in &parts.headers {
                if name != "host" && name != "content-length" {
                    forward = forward.header(name.as_str(), value.as_bytes());
                }
            }
            let Ok(answer) = forward.send().await else {
                return StatusCode::BAD_GATEWAY.into_response();
            };
            let status = StatusCode::from_u16(answer.status().as_u16()).unwrap();
            let kind = answer
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let bytes = answer.bytes().await.unwrap_or_default();
            let mut response = (status, bytes.to_vec()).into_response();
            if let Some(kind) = kind {
                response
                    .headers_mut()
                    .insert("content-type", kind.parse().unwrap());
            }
            response
        }
    })
}

/// Forwards a terminal socket to the owner until either side ends it or the route is cut.
async fn forward_socket(
    upgrade: WebSocketUpgrade,
    headers: &axum::http::HeaderMap,
    url: String,
    mut cut: watch::Receiver<bool>,
) -> axum::response::Response {
    use axum::extract::ws::Message as Down;
    use axum::http::StatusCode;
    use axum::response::IntoResponse as _;
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest as _, Message as Up};

    const PROTOCOL: &str = "sec-websocket-protocol";
    let mut request = url.into_client_request().unwrap();
    for (name, value) in headers {
        let handshake = name == "host"
            || name == "connection"
            || name == "upgrade"
            || (name.as_str().starts_with("sec-websocket-") && name.as_str() != PROTOCOL);
        if !handshake {
            request.headers_mut().append(name.clone(), value.clone());
        }
    }
    let (owner, answer) = match tokio_tungstenite::connect_async(request).await {
        Ok(connected) => connected,
        Err(tokio_tungstenite::tungstenite::Error::Http(refused)) => {
            return refused.status().into_response();
        }
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let chosen = answer
        .headers()
        .get(PROTOCOL)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let upgrade = match chosen {
        Some(protocol) => upgrade.protocols([protocol]),
        None => upgrade,
    };
    upgrade.on_upgrade(move |client| async move {
        let (mut to_client, mut from_client) = client.split();
        let (mut to_owner, mut from_owner) = owner.split();
        loop {
            tokio::select! {
                _ = async { let _ = cut.wait_for(|cut| *cut).await; } => break,
                message = from_client.next() => {
                    let message = match message {
                        Some(Ok(Down::Text(text))) => Up::Text(text.as_str().into()),
                        Some(Ok(Down::Binary(bytes))) => Up::Binary(bytes),
                        Some(Ok(Down::Ping(bytes))) => Up::Ping(bytes),
                        Some(Ok(Down::Pong(bytes))) => Up::Pong(bytes),
                        _ => break,
                    };
                    if to_owner.send(message).await.is_err() {
                        break;
                    }
                }
                message = from_owner.next() => {
                    let message = match message {
                        Some(Ok(Up::Text(text))) => Down::Text(text.as_str().into()),
                        Some(Ok(Up::Binary(bytes))) => Down::Binary(bytes),
                        Some(Ok(Up::Ping(bytes))) => Down::Ping(bytes),
                        Some(Ok(Up::Pong(bytes))) => Down::Pong(bytes),
                        _ => break,
                    };
                    if to_client.send(message).await.is_err() {
                        break;
                    }
                }
            }
        }
    })
}

/// The owner machine, a second machine paired to it through the relay, and the stubs.
pub struct Pair {
    // Field order is drop order: daemons first, then the stubs that may outlive them.
    pub owner: Machine,
    pub viewer: Machine,
    pub stubs: Stubs,
    pub route: Arc<Route>,
    _relay: MockE2eRelay,
    host_id: String,
    generation: Value,
    /// Random part of this pair's conversation ids.
    conversations: String,
    _root: tempfile::TempDir,
}

impl Pair {
    /// Conversation `index` of this pair. Windows looks for a surviving agent machine-wide by its
    /// conversation, so scenarios running side by side must not share ids.
    pub fn conversation(&self, index: u32) -> String {
        format!("c0ffee00-{}-8000-{index:012}", self.conversations)
    }

    pub async fn start() -> Self {
        Self::start_with(&[]).await
    }

    /// The owner runs with `switches` in its environment.
    pub async fn start_with(switches: &[(&'static str, &'static str)]) -> Self {
        // Short, so the daemon socket fits in a Unix socket address.
        let mut builder = tempfile::Builder::new();
        builder.prefix("pc");
        // The sockets live below this, and macOS's own temporary directory leaves no room for
        // their names within SUN_LEN.
        let root = if cfg!(target_os = "macos") {
            builder.tempdir_in("/tmp")
        } else {
            builder.tempdir()
        }
        .unwrap();
        let stubs = Stubs::listen();
        let mut owner = Machine::new(root.path().join("a"), &stubs.address);
        let mut viewer = Machine::new(root.path().join("b"), &stubs.address);
        owner.switches.extend(switches);
        owner.start().await;
        viewer.start().await;
        let route = Arc::new(Route::default());
        *route.port.lock().unwrap() = owner.ready()["port"].as_u64().unwrap() as u16;
        let machine_id = owner.ready()["machineId"].as_str().unwrap().to_string();
        let pairing = owner.ready()["pairing"].as_str().unwrap().to_string();
        let relay =
            MockE2eRelay::spawn_enrolled(&machine_id, "1", relay_router(Arc::clone(&route))).await;
        let response = owner
            .request(
                json!({"type": "registerWorkspace", "workspaceId": WORKSPACE,
                "repoRoot": owner.project()}),
            )
            .await;
        assert!(
            matches!(response, DaemonResponse::RegisterWorkspaceOk),
            "{response:?}"
        );
        let client = viewer.client();
        let redeem = client.paired_host_redeem_grant(RedeemGrantRequest {
            relay_origin: relay.origin.clone(),
            machine_id,
            display_label: "owner".into(),
            pairing_token: Secret(pairing),
            machine_attach_public_key: relay.attach_public_key.clone(),
            enrollment_epoch: "1".into(),
            account_session_token: Secret("session".into()),
        });
        let host = bounded("the pairing", redeem).await.expect("pairing");
        let (_, middle, version, _) = uuid::Uuid::new_v4().as_fields();
        Self {
            owner,
            viewer,
            stubs,
            route,
            _relay: relay,
            host_id: host.host_id.clone(),
            generation: serde_json::to_value(host.generation).unwrap(),
            conversations: format!("{middle:04x}-{version:04x}"),
            _root: root,
        }
    }

    /// The id the second machine knows the owner by.
    pub fn host_id(&self) -> &str {
        &self.host_id
    }

    /// Cuts the network and waits until every socket through it has ended.
    pub async fn cut_route(&self) {
        self.route.cut.send_replace(true);
        bounded("every forwarded socket to end", self.route.cut.closed()).await;
    }

    fn publish_route(&self) {
        *self.route.port.lock().unwrap() = self.owner.ready()["port"].as_u64().unwrap() as u16;
    }

    /// Attaches the second machine to an owner session the way its desktop does, and returns
    /// the local proxy session.
    pub async fn attach_on_viewer(&self, target: &Value) -> String {
        let response = self
            .viewer
            .request(json!({"type": "pairedTerminalReattach", "descriptor": {
                "hostId": self.host_id, "generation": self.generation, "target": target,
                "afterSequence": null}}))
            .await;
        let DaemonResponse::PairedTerminalReattachOk { session_id, .. } = response else {
            panic!("attach: {response:?}");
        };
        session_id
    }

    /// Starts the owner again and points the relay at its new gateway.
    pub async fn restart_owner(&mut self) {
        self.owner.start().await;
        self.publish_route();
    }

    #[cfg(unix)]
    pub async fn handover_owner(&mut self) {
        self.owner.handover().await;
        self.publish_route();
    }

    #[cfg(unix)]
    pub async fn handover_owner_keeping_sessions(&mut self) -> DaemonClient {
        let previous = self.owner.handover_keeping_sessions().await;
        self.publish_route();
        previous
    }

    /// One paired operation from the second machine, as the UI sends it.
    pub async fn operation(&self, operation: Value) -> Result<Value, String> {
        let request: OperationRequest = serde_json::from_value(json!({
            "hostId": self.host_id, "generation": self.generation, "operation": operation,
        }))
        .expect("operation request JSON");
        let what = format!("paired operation {:?}", request.operation);
        bounded(&what, self.viewer.client().paired_host_operation(request))
            .await
            .map(|response| serde_json::to_value(response).unwrap())
            .map_err(|error| format!("{error:?}"))
    }

    /// A request on the owner's gateway, as a client connecting for the first time.
    pub async fn gateway(&self, path: &str) -> (u16, Value) {
        self.gateway_as("token", path).await
    }

    /// The same request from a phone paired to mirror the owner's desktop.
    pub async fn phone(&self, path: &str) -> (u16, Value) {
        self.gateway_as("phone", path).await
    }

    /// The address of a phone's WebSocket at `target`, with the ticket the phone asks for first.
    pub async fn phone_socket(&self, target: &str, query: &str) -> String {
        let port = *self.route.port.lock().unwrap();
        let answer: Value = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/api/v1/socket-ticket"))
            .bearer_auth(self.owner.ready()["phone"].as_str().unwrap())
            .json(&json!({ "target": target }))
            .timeout(WAIT)
            .send()
            .await
            .expect("ticket answer")
            .json()
            .await
            .expect("a ticket");
        let ticket = answer["ticket"].as_str().unwrap();
        format!("ws://127.0.0.1:{port}{target}?{query}&ticket={ticket}")
    }

    async fn gateway_as(&self, device: &str, path: &str) -> (u16, Value) {
        let port = *self.route.port.lock().unwrap();
        let token = self.owner.ready()[device].as_str().unwrap().to_string();
        let answer = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}{path}"))
            .bearer_auth(token)
            .timeout(WAIT)
            .send()
            .await
            .expect("gateway answer");
        let status = answer.status().as_u16();
        (status, answer.json().await.unwrap_or(Value::Null))
    }
}
