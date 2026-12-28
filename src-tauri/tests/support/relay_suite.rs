//! What the relay suites share: real processes that say why they failed, waits that end, and a
//! control relay with its operator commands.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::time::{timeout, MissedTickBehavior};

pub use super::free_port::free_port;

pub fn relay_bin() -> PathBuf {
    let value = std::env::var_os("FERRYX_RELAY_BIN").unwrap_or_else(|| {
        panic!(
            "FERRYX_RELAY_BIN must be set to the path of a built ferryx-relay binary \
             (build with `cargo build --manifest-path crates/ferryx-relay/Cargo.toml --bin ferryx-relay`)"
        )
    });
    let path = PathBuf::from(value);
    assert!(
        path.is_file(),
        "FERRYX_RELAY_BIN does not point to an existing file: {}",
        path.display()
    );
    path
}

/// Bounds one step that should take a moment.
pub const WAIT: Duration = Duration::from_secs(20);
/// Bounds the start of a process. A daemon asks the login shell for its PATH first.
const START: Duration = Duration::from_secs(60);
/// Bounds one attempt to open a session, as a terminal bounds its own.
pub const DIAL: Duration = Duration::from_secs(10);
/// Control announces a change within 10 s, and a drain gives each machine 30 s to leave.
const MOVE: Duration = Duration::from_secs(90);

/// A command that sees nothing of the caller's environment but `env`.
pub fn command(program: impl AsRef<OsStr>, home: &Path, env: &[(&str, &str)]) -> Command {
    std::fs::create_dir_all(home).unwrap();
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("RUST_LOG", "info")
        .envs(env.iter().copied())
        .kill_on_drop(true);
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command
}

/// Runs a command to its end and returns what it printed. A failure says how it ended and what it
/// wrote to standard error.
pub async fn run(mut command: Command) -> Result<String, String> {
    let output = timeout(START, command.stdin(Stdio::null()).output())
        .await
        .map_err(|_| format!("it did not end within {START:?}"))?
        .map_err(|error| format!("it did not start: {error}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let error = String::from_utf8_lossy(&output.stderr);
    Err(format!("{}: {}", output.status, error.trim()))
}

/// A server that runs until it is killed or dropped, and everything it wrote.
pub struct Process {
    name: String,
    child: Child,
    log: Arc<Mutex<Vec<String>>>,
    /// The length of the log. It closes when the process has closed both of its outputs.
    lines: watch::Receiver<usize>,
}

impl Process {
    /// Starts `command` and returns once it wrote a line that contains `ready`.
    pub async fn start(name: &str, command: Command, ready: &str) -> Self {
        Self::start_with_stdin(name, command, ready, Stdio::null()).await
    }

    /// Starts a child relay with a live stdin pipe so kernel FD teardown stops it even if the test
    /// runner is SIGKILL'd.
    pub async fn start_stdin_guarded(name: &str, mut command: Command, ready: &str) -> Self {
        command.env("FERRYX_RELAY_EXIT_ON_STDIN_EOF", "1");
        Self::start_with_stdin(name, command, ready, Stdio::piped()).await
    }

    async fn start_with_stdin(name: &str, mut command: Command, ready: &str, stdin: Stdio) -> Self {
        let mut child = command
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|error| panic!("{name} did not start: {error}"));
        let log = Arc::new(Mutex::new(Vec::new()));
        let (length, lines) = watch::channel(0);
        let length = Arc::new(length);
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (out_log, err_log) = (Arc::clone(&log), Arc::clone(&log));
        tokio::spawn(record(name.into(), stdout, out_log, Arc::clone(&length)));
        tokio::spawn(record(name.into(), stderr, err_log, length));
        let mut process = Self {
            name: name.into(),
            child,
            log,
            lines,
        };
        process.said(ready, START).await;
        process
    }

    /// Waits until the process wrote a line that contains `text`. When it does not, this fails with
    /// how the process ended and the last lines it wrote.
    pub async fn said(&mut self, text: &str, limit: Duration) {
        let log = Arc::clone(&self.log);
        let written = |_: &usize| log.lock().unwrap().iter().any(|line| line.contains(text));
        let cause = match timeout(limit, self.lines.wait_for(written)).await {
            Ok(Ok(_)) => return,
            Ok(Err(_)) => "it ended before".to_owned(),
            Err(_) => format!("nothing within {limit:?}"),
        };
        let status = match timeout(Duration::from_secs(5), self.child.wait()).await {
            Ok(Ok(status)) => status.to_string(),
            Ok(Err(error)) => error.to_string(),
            Err(_) => "it still runs".into(),
        };
        let log = self.log.lock().unwrap();
        let tail = log[log.len().saturating_sub(40)..].join("\n");
        panic!(
            "{} did not write {text:?}: {cause}; {status}; its last lines:\n{tail}",
            self.name
        );
    }

    /// Kills the process (SIGKILL on Unix) and returns once it is gone.
    pub async fn kill(mut self) {
        timeout(WAIT, self.child.kill())
            .await
            .unwrap_or_else(|_| panic!("{} did not end", self.name))
            .unwrap_or_else(|error| panic!("{} was not killed: {error}", self.name));
    }
}

async fn record(
    name: String,
    output: impl AsyncRead + Unpin + Send + 'static,
    log: Arc<Mutex<Vec<String>>>,
    length: Arc<watch::Sender<usize>>,
) {
    let mut lines = BufReader::new(output).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        println!("  [{name}] {line}");
        log.lock().unwrap().push(line);
        length.send_modify(|length| *length += 1);
    }
}

/// A control relay whose account store is `<dir>/account`.
pub struct Control {
    relay: PathBuf,
    dir: PathBuf,
    pub port: u16,
    pub origin: String,
    process: Option<Process>,
}

impl Control {
    pub async fn start(relay: &Path, dir: &Path) -> Self {
        Self::start_with_env(relay, dir, &[]).await
    }

    pub async fn start_with_env(relay: &Path, dir: &Path, env: &[(&str, &str)]) -> Self {
        ferryx_lib::install_crypto_provider();
        std::fs::create_dir_all(dir.join("account")).unwrap();
        let port = free_port();
        let mut control = Self {
            relay: relay.into(),
            dir: dir.into(),
            port,
            origin: format!("http://127.0.0.1:{port}"),
            process: None,
        };
        control.restart(env).await;
        control
    }

    /// The relay program with the settings of this control relay and `env`.
    fn command(&self, env: &[(&str, &str)]) -> Command {
        let (port, data) = (self.port.to_string(), self.dir.join("account"));
        let mut command = command(&self.relay, &self.dir.join("control"), &[]);
        command
            .env("FERRYX_RELAY_PORT", port)
            .env("FERRYX_DEPLOYMENT_MODE", "commercial")
            .env("FERRYX_ACCOUNT_DATA_DIR", data)
            .env("FERRYX_ACCOUNT_ORIGIN", &self.origin)
            .envs(env.iter().copied());
        command
    }

    /// Starts control on the same port and store, with `env` on top, after killing a running one.
    pub async fn restart(&mut self, env: &[(&str, &str)]) {
        self.stop().await;
        let mut command = self.command(env);
        command
            .env("FERRYX_RELAY_ROLE", "control")
            .env("FERRYX_RELAY_AUDIENCE", "127.0.0.1");
        let process = Process::start_stdin_guarded("control", command, "listening on");
        self.process = Some(process.await);
    }

    pub async fn stop(&mut self) {
        if let Some(process) = self.process.take() {
            process.kill().await;
        }
    }

    /// Runs an operator command and returns its JSON answer, or how it was refused.
    pub async fn admin(&self, args: &[&str]) -> Result<Value, String> {
        let mut command = self.command(&[]);
        command
            .args(args)
            .args(["--control-origin", self.origin.as_str()]);
        let answer = run(command).await?;
        serde_json::from_str(&answer).map_err(|error| format!("{args:?} is not JSON: {error}"))
    }

    /// Registers `id` at `origin` and starts that node on `port`. It reaches control at `uplink`.
    pub async fn node(&self, id: &str, origin: &str, port: u16, uplink: &str) -> Process {
        self.node_with_env(id, origin, port, uplink, &[]).await
    }

    pub async fn node_with_env(
        &self,
        id: &str,
        origin: &str,
        port: u16,
        uplink: &str,
        extra_env: &[(&str, &str)],
    ) -> Process {
        let added = self.admin(&["node", "add", id, origin]).await.unwrap();
        let home = self.dir.join(id);
        std::fs::create_dir_all(&home).unwrap();
        let token = home.join("token");
        std::fs::write(&token, added["token"].as_str().unwrap()).unwrap();
        // Only signed account tokens need the right key, and no client here has one.
        let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]).verifying_key();
        let (key, port) = (STANDARD.encode(key.to_bytes()), port.to_string());
        let mut env = vec![
            ("FERRYX_RELAY_ROLE", "node"),
            ("FERRYX_RELAY_PORT", port.as_str()),
            ("FERRYX_RELAY_CONTROL_ORIGIN", uplink),
            ("FERRYX_RELAY_NODE_ID", id),
            ("FERRYX_RELAY_NODE_TOKEN_FILE", token.to_str().unwrap()),
            ("FERRYX_RELAY_AUDIENCE", "127.0.0.1"),
            ("FERRYX_RELAY_ACCOUNT_PUBLIC_KEY", key.as_str()),
        ];
        env.extend_from_slice(extra_env);
        Process::start_stdin_guarded(id, command(&self.relay, &home, &env), "listening on").await
    }

    /// The account's machine list.
    pub async fn machines(&self, login: &str) -> Result<Vec<Value>, String> {
        let list = http()
            .get(format!("{}/api/account/v1/machines", self.origin))
            .bearer_auth(login);
        match answer(list).await? {
            Value::Array(machines) => Ok(machines),
            other => Err(format!("the machine list is no list: {other}")),
        }
    }

    /// The caller's machine `machine_id` as the account's machine list shows it.
    pub async fn machine(&self, login: &str, machine_id: &str) -> Result<Value, String> {
        let machines = self.machines(login).await?;
        machines
            .into_iter()
            .find(|machine| machine["machineId"] == machine_id)
            .ok_or_else(|| "the machine is not listed".into())
    }

    /// Waits until control publishes `home` for the machine, or no home at all.
    pub async fn homed(&self, login: &str, machine_id: &str, home: Option<&str>) {
        let published = async || {
            let machine = self.machine(login, machine_id).await?;
            let found = machine["homeOrigin"].as_str();
            match found == home {
                true => Ok(()),
                false => Err(format!("its home is {found:?}")),
            }
        };
        until(&format!("the home {home:?}"), MOVE, published).await;
    }
}

/// Asks every two seconds until the answer is `Ok`, and returns it with the time that took. Two
/// seconds keep several askers below the 120 sessions a minute that a relay admits per address.
pub async fn until<T>(
    what: &str,
    limit: Duration,
    mut ask: impl AsyncFnMut() -> Result<T, String>,
) -> (T, Duration) {
    let started = Instant::now();
    let mut pace = tokio::time::interval(Duration::from_secs(2));
    pace.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last = String::from("nothing");
    let answered = timeout(limit, async {
        loop {
            pace.tick().await;
            match ask().await {
                Ok(answer) => return answer,
                Err(refusal) => last = refusal,
            }
        }
    })
    .await;
    match answered {
        Ok(answer) => (answer, started.elapsed()),
        Err(_) => panic!("{what} did not come within {limit:?}; the last answer was: {last}"),
    }
}

pub fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(DIAL)
        .build()
        .unwrap()
}

/// The JSON of a successful answer, or the status and code of a refusal: `409 MACHINE_OFFLINE`.
pub async fn answer(request: reqwest::RequestBuilder) -> Result<Value, String> {
    let gone = |error: reqwest::Error| format!("no answer: {error}");
    let response = request.send().await.map_err(gone)?;
    let status = response.status();
    let body = response.bytes().await.map_err(gone)?;
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    match status.is_success() {
        true => Ok(body),
        false => Err(refusal(status.as_u16(), &body)),
    }
}

/// The status and the code of a refusal. The machine API nests its code, the relay's own does not.
pub fn refusal(status: u16, body: &Value) -> String {
    let code = body.pointer("/error/code").or_else(|| body.get("code"));
    format!("{status} {}", code.and_then(Value::as_str).unwrap_or("-"))
}

/// Prints one piece of evidence and, when `FERRYX_EVIDENCE_DIR` is set, writes it there.
pub fn evidence(file: &str, value: &Value) {
    let text = serde_json::to_string_pretty(value).unwrap();
    println!("EVIDENCE {file} {text}");
    if let Some(dir) = std::env::var_os("FERRYX_EVIDENCE_DIR") {
        let path = Path::new(&dir).join(file);
        std::fs::write(&path, text + "\n")
            .unwrap_or_else(|error| panic!("cannot write {}: {error}", path.display()));
    }
}
