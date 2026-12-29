//! Resumed connections across versions and faults (plan relay-path-quality, todo 12).
//!
//! Real `ferryx` daemons, `ferryx-cli` and `ferryx-relay` on loopback, every combination of the
//! base and current builds of client, host and relay, with faults injected by TCP proxies in
//! front of the relay. Build the base set from the base revision in its own worktree as a debug
//! build (release daemons refuse a plain-HTTP relay), build the current `ferryx-relay` binary
//! (`cargo build --manifest-path crates/ferryx-relay/Cargo.toml --bin ferryx-relay`), then:
//!
//! FERRYX_RELAY_BIN=<target>/debug/ferryx-relay FERRYX_BASE_BIN_DIR=<base target>/debug \
//!   cargo test --manifest-path src-tauri/Cargo.toml --test integration relay_resume_matrix:: -- --ignored --nocapture
//!
//! `detached_streams_are_held_until_their_limit_and_then_freed` needs no base set (only
//! `FERRYX_RELAY_BIN`); run it alone by giving its name as the test filter.
//!
//! Host daemons of the base set are normal builds and listen on the fixed gateway port, so no other
//! Ferryx daemon may run beside `connections_resume_across_versions_and_faults`. Current daemons are
//! built with the crate's test features and take any free port.

use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ferryx_lib::daemon::protocol::{DaemonRequest, DaemonResponse, DaemonStreamMessage};
use ferryx_lib::daemon::{DaemonAttachment, DaemonClient};
use ferryx_lib::paired_host::client::{Operation, OperationRequest, OperationResult};
use ferryx_lib::paired_host::inventory::HostView;
use ferryx_lib::paired_host::service::{RedeemGrantRequest, Secret};
use ferryx_lib::remote::machine_protocol::{CreateSessionRequest, RegisterRequest, Startup};
use ferryx_lib::remote::state::{RemoteGatewayConfig, RemoteNetworkMode, REMOTE_GATEWAY_PORT};
use ferryx_lib::terminal::paired_daemon::Descriptor;

#[allow(unused_imports)]
use crate::support::account_grant;
use crate::support::free_port::free_port;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use tokio::time::{timeout, Instant};

/// Bound on any step that has no fault in it.
const LIMIT: Duration = Duration::from_secs(60);
/// Bound on a resumed stream answering after its path is usable again; the client's own
/// detach limit is 25 s.
const RECOVERY: Duration = Duration::from_secs(30);
/// How long a connection without resume gets to end after a fault.
const OLD_WAIT: Duration = Duration::from_secs(45);
const BLACKHOLE: Duration = Duration::from_secs(8);
/// A control session this old resets the host's reconnect backoff (`HEALTHY_SESSION_UPTIME`).
const HEALTHY_LINK: Duration = Duration::from_secs(31);
const ITERATIONS: usize = 20;
const SHORT_SESSION_SECS: u64 = 5;
const STREAM_LINES: u64 = 1_000_000;
const EXIT_TRANSPORT: i32 = 255;
const DEVICES: usize = 4;
/// A pairing also holds a stream for bulk transfers, and the host keeps 64 in all.
const STREAMS_PER_DEVICE: usize = 7;
/// Age of the detached streams when the host is measured, below its 45 s detach limit.
const DETACHED_FOR: Duration = Duration::from_secs(40);
/// Bound on the host having dropped every detached stream: it notices a lost attachment within
/// 45 s at the latest and keeps the stream for 45 s more.
const EXPIRY: Duration = Duration::from_secs(120);
/// Looks, one second apart, at the host's memory once the last stream is gone.
const SETTLE_LOOKS: usize = 15;
/// Times all streams are started, detached and expired.
const ROUNDS: usize = 3;
/// How far the last round may raise the host's resident memory. Twelve rounds stayed level while
/// single ones moved by up to 20 MiB; a round holds about 80 MiB, so keeping it still fails.
const SLACK_KIB: u64 = 32 * 1024;
/// Prints about 640 KiB/s for as long as it runs; a trailing argument identifies the process.
const PACED_OUTPUT: &str = "while :; do head -c 65536 /dev/zero; sleep 0.1; done";
/// The gateway port of a normal build. `REMOTE_GATEWAY_PORT` is 0 in this test build.
const BASE_GATEWAY_PORT: u16 = 43821;
/// Held by each test while it runs: both are timed, and one measures its host's memory.
static EXCLUSIVE: Mutex<()> = Mutex::const_new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    Close,
    Blackhole,
    AddressChange,
    RelayRestart,
}

const FAULTS: [Fault; 4] = [
    Fault::Close,
    Fault::Blackhole,
    Fault::AddressChange,
    Fault::RelayRestart,
];

/// One build of the three binaries.
struct Set {
    daemon: PathBuf,
    cli: PathBuf,
    relay: PathBuf,
}

impl Set {
    fn current() -> Self {
        let built = |name: &str, path: Option<&str>| {
            PathBuf::from(path.unwrap_or_else(|| {
                panic!("CARGO_BIN_EXE_{name} is unset; build this test with the `{name}` binary")
            }))
        };
        let relay = PathBuf::from(std::env::var_os("FERRYX_RELAY_BIN").unwrap_or_else(|| {
            panic!(
                "FERRYX_RELAY_BIN must be set to the path of a built ferryx-relay binary \
                 (build with `cargo build --manifest-path crates/ferryx-relay/Cargo.toml --bin ferryx-relay`)"
            )
        }));
        assert!(
            relay.is_file(),
            "FERRYX_RELAY_BIN does not point to an existing file: {}",
            relay.display()
        );
        Self {
            daemon: built("ferryx", option_env!("CARGO_BIN_EXE_ferryx")),
            cli: built("ferryx-cli", option_env!("CARGO_BIN_EXE_ferryx-cli")),
            relay,
        }
    }

    fn base() -> Self {
        let dir = PathBuf::from(
            std::env::var_os("FERRYX_BASE_BIN_DIR")
                .expect("FERRYX_BASE_BIN_DIR must name the base revision's binaries"),
        );
        let binary = |name: &str| {
            let path = dir.join(name);
            assert!(path.is_file(), "{} is missing", path.display());
            path
        };
        Self {
            daemon: binary("ferryx"),
            cli: binary("ferryx-cli"),
            relay: binary("ferryx-relay"),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Gate {
    paused: bool,
    /// Connections accepted before this number are dropped.
    cut_below: u64,
    /// Connections accepted before this number never carry another byte.
    dead_below: u64,
}

/// A TCP hop in front of the relay.
struct Proxy {
    port: u16,
    accepted: Arc<AtomicU64>,
    gate: watch::Sender<Gate>,
    accept: JoinHandle<()>,
}

impl Proxy {
    async fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind a proxy");
        let port = listener.local_addr().expect("proxy address").port();
        let accepted = Arc::new(AtomicU64::new(0));
        let (gate, gates) = watch::channel(Gate::default());
        let count = Arc::clone(&accepted);
        let accept = tokio::spawn(async move {
            loop {
                let (inbound, _) = listener.accept().await.expect("proxy accept");
                let id = count.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(proxy_connection(inbound, upstream, id, gates.clone()));
            }
        });
        Self {
            port,
            accepted,
            gate,
            accept,
        }
    }

    fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn accepted(&self) -> u64 {
        self.accepted.load(Ordering::SeqCst)
    }

    fn pause(&self, paused: bool) {
        self.gate.send_modify(|gate| gate.paused = paused);
    }

    fn close(&self) {
        let accepted = self.accepted();
        self.gate.send_modify(|gate| gate.cut_below = accepted);
    }

    fn change_address(&self) {
        let accepted = self.accepted();
        self.gate.send_modify(|gate| gate.dead_below = accepted);
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

async fn proxy_connection(
    inbound: TcpStream,
    upstream: SocketAddr,
    id: u64,
    gate: watch::Receiver<Gate>,
) {
    let mut cut = gate.clone();
    let piped = async {
        let outbound = TcpStream::connect(upstream).await?;
        let (client_read, client_write) = inbound.into_split();
        let (relay_read, relay_write) = outbound.into_split();
        tokio::try_join!(
            pump(client_read, relay_write, id, gate.clone()),
            pump(relay_read, client_write, id, gate.clone()),
        )
    };
    tokio::select! {
        // A refused or reset connection is what the peers of a faulted relay see.
        result = piped => if let Err(error) = result {
            eprintln!("proxy connection {id}: {error}");
        },
        _ = async { cut.wait_for(|gate| gate.cut_below > id).await.is_ok() } => {}
    }
}

async fn pump(
    mut from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
    id: u64,
    mut gate: watch::Receiver<Gate>,
) -> std::io::Result<()> {
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        let read = from.read(&mut chunk).await?;
        if read == 0 {
            return to.shutdown().await;
        }
        if gate
            .wait_for(|gate| !gate.paused && gate.dead_below <= id)
            .await
            .is_err()
        {
            return Ok(());
        }
        to.write_all(&chunk[..read]).await?;
    }
}

/// Starts `command` and returns once its stdout carries `ready`; its output goes to `log`.
async fn start(mut command: Command, ready: &str, log: &Path) -> Child {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .expect("open a process log");
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(file.try_clone().expect("clone the log handle"))
        .kill_on_drop(true);
    let mut child = command.spawn().expect("start a process");
    let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut sink = tokio::fs::File::from_std(file);
    let announced = timeout(LIMIT, async {
        let mut line = String::new();
        loop {
            line.clear();
            if stdout.read_line(&mut line).await.expect("read stdout") == 0 {
                return false;
            }
            sink.write_all(line.as_bytes())
                .await
                .expect("write the log");
            if line.contains(ready) {
                return true;
            }
        }
    })
    .await;
    assert!(
        matches!(announced, Ok(true)),
        "no {ready:?} within {LIMIT:?}; see {}",
        log.display()
    );
    tokio::spawn(async move {
        if let Err(error) = tokio::io::copy(&mut stdout, &mut sink).await {
            eprintln!("process log copy failed: {error}");
        }
    });
    child
}

fn isolate(command: &mut Command, home: &Path) {
    command
        .env("HOME", home)
        .env("SHELL", "/bin/sh")
        .env("FERRYX_DATA_DIR", home.join("data"))
        .env("FERRYX_RUNTIME_DIR", home.join("run"))
        .env("FERRYX_ALLOW_INSECURE_RELAY", "1")
        .env("FERRYX_ENROLL_DEVICE_KEY", "0")
        // glibc then returns freed memory at once, so a process's size follows what it holds.
        .env("MALLOC_ARENA_MAX", "1")
        .env("MALLOC_MMAP_THRESHOLD_", "65536")
        .env("MALLOC_TRIM_THRESHOLD_", "65536");
    for name in [
        "FERRYX_MACHINE_TOKEN",
        "FERRYX_RELAY_URL",
        "FERRYX_RELAY_MUX",
        "FERRYX_RELAY_MUX_RESUME",
        "FERRYX_ACCOUNT_ORIGIN",
        "FERRYX_ACCOUNT_SESSION_TOKEN",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
    ] {
        command.env_remove(name);
    }
}

struct RelayProcess {
    binary: PathBuf,
    port: u16,
    token: String,
    home: PathBuf,
    session_secs: Option<u64>,
    log: PathBuf,
}

impl RelayProcess {
    async fn start(&self) -> Child {
        let port = self.port.to_string();
        let mut command = Command::new(&self.binary);
        command
            .args(["--port", &port, "--machine-token", &self.token])
            .env("HOME", &self.home)
            .env("FERRYX_DEPLOYMENT_MODE", "selfhost")
            .env("FERRYX_ACCOUNT_ORIGIN", format!("http://127.0.0.1:{port}"));
        for name in [
            "FERRYX_ACCOUNT_DATA_DIR",
            "FERRYX_ACCOUNT_RELAY_ORIGIN",
            "FERRYX_RELAY_DATA_DIR",
            "FERRYX_RELAY_MACHINE_TOKENS",
            "FERRYX_RELAY_PORT",
            "RESEND_API_KEY",
            "FERRYX_MAIL_WEBHOOK_URL",
            "FERRYX_MAIL_WEBHOOK_TOKEN",
        ] {
            command.env_remove(name);
        }
        // The relay announces its listener at this level.
        command.env("RUST_LOG", "info");
        match self.session_secs {
            Some(seconds) => command.env("FERRYX_TEST_RELAY_SESSION_SECS", seconds.to_string()),
            None => command.env_remove("FERRYX_TEST_RELAY_SESSION_SECS"),
        };
        start(command, "listening on", &self.log).await
    }
}

/// Sends one daemon request and waits for its answer.
async fn ask(daemon: &DaemonClient, request: DaemonRequest) -> DaemonResponse {
    timeout(LIMIT, daemon.send_request(request))
        .await
        .expect("the daemon answered in time")
        .expect("daemon request")
}

/// A daemon with its own `home`, ready to serve its socket.
async fn start_daemon(binary: &Path, home: &Path, log: &Path) -> Child {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home.join("run"))
        .expect("create a home");
    let mut command = Command::new(binary);
    command.arg("--daemon");
    isolate(&mut command, home);
    start(command, "FERRYX_DAEMON_READY", log).await
}

fn daemon_client(home: &Path) -> DaemonClient {
    DaemonClient::existing_only_at(home.join("run/daemon.sock"), Duration::from_secs(10))
}

struct AccountHost {
    http: reqwest::Client,
    account_origin: String,
    session_token: String,
    machine_id: String,
    machine_record_id: String,
    enrollment_epoch: String,
}

async fn enroll_host(
    cli: &Path,
    home: &Path,
    account_origin: &str,
    code: &str,
) -> (String, String, String) {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home)
        .expect("create host home");
    let code_file = home.join("enroll.code");
    std::fs::write(&code_file, code).expect("write enroll code file");
    let mut command = Command::new(cli);
    command
        .args(["account", "enroll", "--code-file"])
        .arg(&code_file)
        .args(["--origin", account_origin]);
    isolate(&mut command, home);
    let output = timeout(LIMIT, command.output())
        .await
        .expect("account enroll finished in time")
        .expect("run account enroll");
    let _ = std::fs::remove_file(&code_file);
    assert!(
        output.status.success(),
        "account enroll failed ({:?}): stdout={:?} stderr={:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("utf-8 enroll stdout");
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(
        lines.len() >= 4,
        "unexpected account enroll output: {stdout:?}"
    );
    let identity_bytes =
        std::fs::read(home.join("data/remote/identity.json")).expect("read enrolled identity.json");
    let identity: serde_json::Value =
        serde_json::from_slice(&identity_bytes).expect("parse identity.json");
    let machine_id = identity["machineId"]
        .as_str()
        .expect("identity.json missing machineId")
        .to_string();
    (
        machine_id,
        lines[1].trim().to_string(),
        lines[3].trim().to_string(),
    )
}

/// Pairs `client` with `account` through the relay at `relay_origin` using a Machine grant.
async fn pair(account: &AccountHost, client: &DaemonClient, relay_origin: String) -> HostView {
    let attach_public_key = match ask(client, DaemonRequest::PairedHostClientAttachKey).await {
        DaemonResponse::PairedHostClientAttachKeyOk { public_key } => public_key,
        other => panic!("client attach key failed: {other:?}"),
    };
    let grant = account_grant::issue_machine_grant(
        &account.http,
        &account.account_origin,
        &account.session_token,
        &account.machine_record_id,
        &account.enrollment_epoch,
        "matrix-host",
        &format!("matrix-{}", uuid::Uuid::new_v4()),
        &attach_public_key,
        LIMIT,
    )
    .await
    .expect("host grant issuance failed");
    let request = RedeemGrantRequest {
        relay_origin,
        machine_id: account.machine_id.clone(),
        display_label: "matrix-host".into(),
        pairing_token: Secret(grant.pairing_token),
        account_session_token: Secret(account.session_token.clone()),
        machine_attach_public_key: grant.machine_attach_public_key,
        enrollment_epoch: grant.enrollment_epoch,
    };
    let redeem = DaemonRequest::PairedHostRedeemGrant {
        request,
        saved_session: false,
    };
    match ask(client, redeem).await {
        DaemonResponse::PairedHostPairOk { host } => host,
        other => panic!("pairing failed: {other:?}"),
    }
}

/// `ferryx-cli exec` from the client daemon at `home`, with stdin piped or closed.
fn spawn_exec(cli: &Path, home: &Path, host_id: &str, stdin: bool, command: &[&str]) -> Exec {
    let mut cli = Command::new(cli);
    cli.args(["exec", "--host", host_id]);
    if !stdin {
        cli.arg("-n");
    }
    cli.arg("--").args(command);
    isolate(&mut cli, home);
    cli.stdin(if stdin { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cli.spawn().expect("start ferryx-cli exec");
    let mut stderr = child.stderr.take().expect("piped stderr");
    Exec {
        stdin: child.stdin.take(),
        stdout: BufReader::new(child.stdout.take().expect("piped stdout")),
        stderr: tokio::spawn(async move {
            let mut text = String::new();
            if let Err(error) = stderr.read_to_string(&mut text).await {
                text.push_str(&format!("stderr read failed: {error}"));
            }
            text
        }),
        child,
        next: 0,
    }
}

/// A paired client and host around one relay.
struct Rig {
    relay_process: RelayProcess,
    relay: Child,
    host_daemon: Child,
    _client_daemon: Child,
    _host_proxy: Proxy,
    client_proxy: Proxy,
    host: DaemonClient,
    account: AccountHost,
    client: DaemonClient,
    paired: HostView,
    cli: PathBuf,
    client_home: PathBuf,
    link_since: Instant,
    /// Holds every home directory; short, because unix socket paths are limited.
    root: tempfile::TempDir,
}

impl Rig {
    async fn start(
        client: &Set,
        host: &Set,
        relay: &Set,
        logs: &Path,
        session_secs: Option<u64>,
    ) -> Self {
        std::fs::create_dir_all(logs).expect("create the log directory");
        let root = tempfile::Builder::new()
            .prefix("rpq")
            .tempdir_in("/tmp")
            .expect("temporary directory");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(root.path().join("relay"))
            .expect("create a home");
        let port = free_port();
        let relay_process = RelayProcess {
            binary: relay.relay.clone(),
            port,
            token: uuid::Uuid::new_v4().to_string(),
            home: root.path().join("relay"),
            session_secs,
            log: logs.join("relay.log"),
        };
        let relay = relay_process.start().await;
        let link_since = Instant::now();
        let upstream = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let host_proxy = Proxy::start(upstream).await;
        let client_proxy = Proxy::start(upstream).await;
        let account_origin = format!("http://127.0.0.1:{port}");
        let http = reqwest::Client::new();
        let mail_dir = root.path().join("relay/.ferryx/account-data/mail");
        let session_token =
            account_grant::sign_in(&http, &account_origin, &mail_dir, "matrix@ferryx.test")
                .await
                .expect("account sign-in");
        let enrollment_code =
            account_grant::issue_enrollment_code(&http, &account_origin, &session_token)
                .await
                .expect("issue enrollment code");

        let host_home = root.path().join("host");
        let (machine_id, machine_record_id, enrollment_epoch) =
            enroll_host(&host.cli, &host_home, &account_origin, &enrollment_code).await;
        let host_daemon = start_daemon(&host.daemon, &host_home, &logs.join("host.log")).await;
        let client_home = root.path().join("client");
        let client_daemon =
            start_daemon(&client.daemon, &client_home, &logs.join("client.log")).await;
        let host = daemon_client(&host_home);
        let client_side = daemon_client(&client_home);

        let configured = ask(
            &host,
            DaemonRequest::RemoteConfigure {
                config: RemoteGatewayConfig {
                    mode: RemoteNetworkMode::Relay,
                    port: REMOTE_GATEWAY_PORT,
                    allow_control: true,
                    relay_url: Some(host_proxy.origin()),
                },
            },
        )
        .await;
        assert!(
            matches!(configured, DaemonResponse::RemoteConfigureOk),
            "{configured:?}"
        );
        let account = AccountHost {
            http,
            account_origin,
            session_token,
            machine_id,
            machine_record_id,
            enrollment_epoch,
        };
        let paired = pair(&account, &client_side, client_proxy.origin()).await;
        Self {
            relay_process,
            relay,
            host_daemon,
            _client_daemon: client_daemon,
            _host_proxy: host_proxy,
            client_proxy,
            host,
            account,
            client: client_side,
            paired,
            cli: client.cli.clone(),
            client_home,
            link_since,
            root,
        }
    }

    /// `ferryx-cli exec` on the paired host, with stdin piped or closed.
    fn exec(&self, stdin: bool, command: &[&str]) -> Exec {
        let host_id = &self.paired.host_id;
        spawn_exec(&self.cli, &self.client_home, host_id, stdin, command)
    }

    /// Injects `fault` and returns when the path was usable again.
    async fn inject(&mut self, fault: Fault) -> Instant {
        match fault {
            Fault::Close => self.client_proxy.close(),
            Fault::Blackhole => {
                self.client_proxy.pause(true);
                // The outage's length is what is under test.
                tokio::time::sleep(BLACKHOLE).await;
                self.client_proxy.pause(false);
            }
            Fault::AddressChange => self.client_proxy.change_address(),
            Fault::RelayRestart => {
                // Otherwise the host's reconnect backoff grows from restart to restart.
                tokio::time::sleep_until(self.link_since + HEALTHY_LINK).await;
                self.relay.kill().await.expect("stop the relay");
                self.relay = self.relay_process.start().await;
                self.link_since = Instant::now();
            }
        }
        Instant::now()
    }

    /// A new command succeeds, waiting for the host to reconnect first if it has to.
    async fn next_request_works(&self) {
        timeout(LIMIT, async {
            let mut retry = tokio::time::interval(Duration::from_millis(200));
            loop {
                retry.tick().await;
                let done = self.exec(false, &["echo", "ready"]).finish(LIMIT).await;
                if done.exit == Some(0) && done.stdout == "ready\n" {
                    return;
                }
            }
        })
        .await
        .expect("a new command succeeded after the fault");
    }

    async fn operate(&self, operation: Operation) -> OperationResult {
        let request = OperationRequest {
            host_id: self.paired.host_id.clone(),
            generation: self.paired.generation,
            operation,
        };
        match ask(&self.client, DaemonRequest::PairedHostOperation { request }).await {
            DaemonResponse::PairedHostOperationOk { response } => response.result,
            other => panic!("host operation failed: {other:?}"),
        }
    }

    /// A shell pane on the paired host, attached through the client daemon like a desktop pane.
    async fn terminal(&self) -> Terminal {
        let repo = self.root.path().join("repo");
        let git = Command::new("git")
            .args(["init", "-q"])
            .arg(&repo)
            .status()
            .await
            .expect("run git");
        assert!(git.success(), "git init failed");
        let project = match self
            .operate(Operation::RegisterProject {
                request: RegisterRequest {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    repo_path: repo.display().to_string(),
                },
            })
            .await
        {
            OperationResult::RegisterProject(project) => project,
            other => panic!("project registration answered {other:?}"),
        };
        let session = match self
            .operate(Operation::CreateSession {
                request: CreateSessionRequest {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    workspace_id: project.remote_workspace_id,
                    worktree: None,
                    worktree_path: None,
                    cols: 80,
                    rows: 24,
                    inherit_from_session_id: None,
                    cwd_relative: None,
                    startup: Startup::Shell,
                    shell: None,
                    opener: None,
                },
            })
            .await
        {
            OperationResult::CreateSession(session) => session,
            other => panic!("session creation answered {other:?}"),
        };
        let descriptor = Descriptor {
            host_id: self.paired.host_id.clone(),
            generation: self.paired.generation,
            target: session.target,
            after_sequence: None,
        };
        let session_id = match ask(
            &self.client,
            DaemonRequest::PairedTerminalReattach {
                descriptor,
                workspace_id: None,
            },
        )
        .await
        {
            DaemonResponse::PairedTerminalReattachOk { session_id, .. } => session_id,
            other => panic!("terminal attach answered {other:?}"),
        };
        // The reattach answers before the pane has reached its host, and until then input is
        // refused: ask until a resize is accepted.
        timeout(LIMIT, async {
            let mut retry = tokio::time::interval(Duration::from_millis(100));
            loop {
                retry.tick().await;
                let resize = DaemonRequest::Resize {
                    session_id: session_id.clone(),
                    cols: 80,
                    rows: 24,
                };
                if matches!(ask(&self.client, resize).await, DaemonResponse::ResizeOk) {
                    return;
                }
            }
        })
        .await
        .expect("the pane reached its host");
        let attachment = timeout(LIMIT, self.client.attach(&session_id, None))
            .await
            .expect("attached in time")
            .expect("attach the pane");
        Terminal {
            client: self.client.clone(),
            output: String::from_utf8_lossy(&attachment.history).into_owned(),
            session_id,
            attachment,
            marker: 0,
        }
    }
}

struct Terminal {
    client: DaemonClient,
    session_id: String,
    attachment: DaemonAttachment,
    output: String,
    marker: u64,
}

impl Terminal {
    /// Runs one numbered command and waits for what it prints.
    async fn round_trip(&mut self, limit: Duration) {
        self.marker += 1;
        // The typed line shows `RPQ-%s`, so only the command's output can match.
        let command = format!("printf 'RPQ-%s\\n' {}\n", self.marker);
        let written = ask(
            &self.client,
            DaemonRequest::Write {
                expected_conversation_id: None,
                session_id: self.session_id.clone(),
                data: command.into_bytes(),
            },
        )
        .await;
        assert!(matches!(written, DaemonResponse::WriteOk), "{written:?}");
        let expected = format!("RPQ-{}\r\n", self.marker);
        while !self.output.contains(&expected) {
            let message = timeout(limit, self.attachment.messages.recv())
                .await
                .expect("terminal output in time")
                .expect("the terminal stream stays open");
            match message {
                DaemonStreamMessage::Output { data, .. } => {
                    self.output.push_str(&String::from_utf8_lossy(&data));
                }
                DaemonStreamMessage::Gap { .. } | DaemonStreamMessage::Lagged { .. } => {
                    panic!("the terminal output has a visible break")
                }
                _ => {}
            }
        }
    }

    fn assert_each_marker_once(&self) {
        for marker in 1..=self.marker {
            assert_eq!(
                self.output.matches(&format!("RPQ-{marker}\r\n")).count(),
                1,
                "terminal output {marker} was repeated"
            );
        }
    }
}

struct Exec {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr: JoinHandle<String>,
    next: u64,
}

#[derive(Debug)]
enum Line {
    Text(String),
    End,
    Silent,
}

struct Finished {
    /// `None` when the command had to be killed.
    exit: Option<i32>,
    /// The typed code of a refusal or transport failure.
    code: Option<String>,
    stdout: String,
}

impl Exec {
    /// Writes the next numbered line; fails once the CLI has exited.
    async fn send(&mut self) -> std::io::Result<u64> {
        let number = self.next;
        self.next += 1;
        let stdin = self.stdin.as_mut().expect("stdin is piped");
        stdin.write_all(format!("{number}\n").as_bytes()).await?;
        stdin.flush().await?;
        Ok(number)
    }

    async fn line(&mut self, limit: Duration) -> Line {
        let mut line = String::new();
        match timeout(limit, self.stdout.read_line(&mut line)).await {
            Err(_) => Line::Silent,
            Ok(read) => match read.expect("read exec stdout") {
                0 => Line::End,
                _ => Line::Text(line),
            },
        }
    }

    async fn expect(&mut self, number: u64, limit: Duration) {
        match self.line(limit).await {
            Line::Text(line) if line == format!("{number}\n") => {}
            other => panic!("expected line {number}, got {other:?}"),
        }
    }

    async fn round_trip(&mut self, limit: Duration) {
        let number = self.send().await.expect("write to exec");
        self.expect(number, limit).await;
    }

    /// Reads a counting stream from `next` until it ends or stalls; no number may be skipped
    /// or repeated. Returns the number after the last complete one.
    async fn count(&mut self, mut next: u64, limit: Duration) -> (u64, Line) {
        loop {
            match self.line(limit).await {
                Line::Text(line) if line.ends_with('\n') => {
                    assert_eq!(line.trim_end(), next.to_string(), "output lost or repeated");
                    next += 1;
                }
                // A stream cut mid-line still has to be a prefix of the right number.
                Line::Text(tail) => {
                    assert!(next.to_string().starts_with(&tail), "corrupt tail {tail:?}");
                }
                other => return (next, other),
            }
        }
    }

    /// Closes stdin and waits for the command to end.
    async fn finish(mut self, limit: Duration) -> Finished {
        self.stdin = None;
        let mut stdout = String::new();
        let ended = timeout(limit, async {
            self.stdout.read_to_string(&mut stdout).await?;
            self.child.wait().await
        })
        .await;
        let exit = match ended {
            Ok(status) => status.expect("wait for exec").code(),
            Err(_) => {
                self.child.kill().await.expect("kill a stuck exec");
                None
            }
        };
        let stderr = self.stderr.await.expect("stderr reader");
        let code = stderr.lines().find_map(|line| {
            let rest = line.strip_prefix("ferryx-cli exec (")?;
            rest.split_once(')').map(|(code, _)| code.to_string())
        });
        Finished { exit, code, stdout }
    }
}

/// Current client and host: every stream and pane continues through each fault.
async fn check_resumed(rig: &mut Rig, combo: &str) {
    let mut typing = rig.exec(true, &["cat"]);
    typing.round_trip(LIMIT).await;
    let mut idle = rig.exec(true, &["cat"]);
    idle.round_trip(LIMIT).await;
    let mut terminal = rig.terminal().await;
    terminal.round_trip(LIMIT).await;
    for iteration in 0..ITERATIONS {
        for fault in FAULTS {
            let total = STREAM_LINES.to_string();
            let mut output = rig.exec(false, &["seq", "1", &total]);
            // Still mid-stream at the fault: the unread rest backs up to the host.
            for number in 1..=1000 {
                output.expect(number, LIMIT).await;
            }
            let restored = rig.inject(fault).await;
            let keystrokes = async {
                let mut sent = Vec::new();
                for _ in 0..5 {
                    sent.push(typing.send().await.expect("write across the fault"));
                }
                let mut first = None;
                for number in sent {
                    typing.expect(number, RECOVERY).await;
                    first.get_or_insert_with(|| restored.elapsed());
                }
                first.expect("five lines were sent")
            };
            let (recovery, (next, end)) = tokio::join!(keystrokes, output.count(1001, RECOVERY));
            assert!(
                matches!(end, Line::End),
                "output stalled at {next}: {fault:?}"
            );
            assert_eq!(next, STREAM_LINES + 1, "output was cut short: {fault:?}");
            assert_eq!(output.finish(LIMIT).await.exit, Some(0));
            idle.round_trip(RECOVERY).await;
            terminal.round_trip(RECOVERY).await;
            println!(
                "{}",
                serde_json::json!({
                    "combo": combo,
                    "fault": format!("{fault:?}"),
                    "iteration": iteration,
                    "recoveryMs": recovery.as_millis() as u64,
                })
            );
        }
    }
    terminal.assert_each_marker_once();
    for exec in [typing, idle] {
        let done = exec.finish(LIMIT).await;
        assert_eq!(done.exit, Some(0), "{:?}", done.code);
        assert_eq!(done.stdout, "", "output was repeated");
    }
}

/// A base client or host: a fault may end the stream, but only with the transport's typed
/// failure and never with wrong output, and the next request works.
async fn check_compatible(rig: &mut Rig, combo: &str) {
    for fault in FAULTS {
        rig.next_request_works().await;
        let mut typing = rig.exec(true, &["cat"]);
        typing.round_trip(LIMIT).await;
        rig.inject(fault).await;
        let mut sent = Vec::new();
        for _ in 0..5 {
            match typing.send().await {
                Ok(number) => sent.push(number),
                // The CLI already exited; its status is checked below.
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => break,
                Err(error) => panic!("write across the fault: {error}"),
            }
        }
        let all_sent = sent.len() == 5;
        let mut end = None;
        for number in sent {
            match typing.line(OLD_WAIT).await {
                Line::Text(line) if line == format!("{number}\n") => {}
                Line::Text(tail) if format!("{number}\n").starts_with(&tail) => {}
                Line::Text(other) => panic!("wrong output {other:?} after {fault:?}"),
                other => {
                    end = Some(other);
                    break;
                }
            }
        }
        let outcome = if matches!(end, Some(Line::Silent)) {
            // A real socket on a lost address can stay silent far longer than this.
            assert_eq!(
                fault,
                Fault::AddressChange,
                "{combo}: exec hung after {fault:?}"
            );
            "stalled"
        } else {
            let echoed_all = all_sent && end.is_none();
            let done = typing.finish(OLD_WAIT).await;
            match done.exit {
                Some(0) if echoed_all => {
                    assert_eq!(done.stdout, "", "output was repeated");
                    "survived"
                }
                Some(EXIT_TRANSPORT) => "failed",
                exit => panic!("{combo} {fault:?}: exit {exit:?}, code {:?}", done.code),
            }
        };
        rig.next_request_works().await;
        println!(
            "{}",
            serde_json::json!({
                "combo": combo,
                "fault": format!("{fault:?}"),
                "outcome": outcome,
            })
        );
    }
}

/// A device revoked during an outage gets what a new connection gets, and nothing else.
async fn check_revoked_during_outage(current: &Set, logs: &Path) {
    let rig = Rig::start(current, current, current, logs, None).await;
    let mut typing = rig.exec(true, &["cat"]);
    typing.round_trip(LIMIT).await;
    rig.client_proxy.pause(true);
    rig.client_proxy.close();
    let devices = match ask(&rig.host, DaemonRequest::RemoteListDevices).await {
        DaemonResponse::RemoteListDevicesOk { devices } => devices,
        other => panic!("device list answered {other:?}"),
    };
    assert!(!devices.is_empty(), "the client is not listed");
    for device in devices {
        let revoked = ask(
            &rig.host,
            DaemonRequest::RemoteRevokeDevice {
                device_id: device.id,
            },
        )
        .await;
        assert!(
            matches!(revoked, DaemonResponse::RemoteRevokeDeviceOk),
            "{revoked:?}"
        );
    }
    typing.send().await.expect("write during the outage");
    rig.client_proxy.pause(false);
    let resumed = typing.finish(OLD_WAIT).await;
    assert_eq!(resumed.stdout, "", "a revoked device received output");
    let fresh = rig.exec(false, &["echo", "ready"]).finish(LIMIT).await;
    assert_eq!(fresh.stdout, "", "a revoked device received output");
    // The command had started, so its CLI cannot know how it ended; a new one is refused.
    assert_eq!(resumed.exit, Some(EXIT_TRANSPORT), "{:?}", resumed.code);
    assert_eq!(resumed.code.as_deref(), Some("TRANSPORT_LOST"));
    assert!(fresh.code.is_some(), "the refusal has no typed code");
    assert!(![Some(0), Some(EXIT_TRANSPORT)].contains(&fresh.exit));
}

/// An exec and a pane cross the relay's (shortened) session limit without a visible break.
async fn check_session_limit(current: &Set, logs: &Path) {
    let rig = Rig::start(current, current, current, logs, Some(SHORT_SESSION_SECS)).await;
    let mut typing = rig.exec(true, &["cat"]);
    typing.round_trip(LIMIT).await;
    let mut terminal = rig.terminal().await;
    terminal.round_trip(LIMIT).await;
    let connections = rig.client_proxy.accepted();
    // The limit is elapsed time, so the streams stay in use for three of them.
    let until = Instant::now() + Duration::from_secs(3 * SHORT_SESSION_SECS);
    let mut pace = tokio::time::interval(Duration::from_millis(100));
    while Instant::now() < until {
        pace.tick().await;
        typing.round_trip(RECOVERY).await;
        terminal.round_trip(RECOVERY).await;
    }
    assert!(
        rig.client_proxy.accepted() > connections,
        "the relay never cut a session, so the limit was not crossed"
    );
    terminal.assert_each_marker_once();
    let done = typing.finish(LIMIT).await;
    assert_eq!(done.exit, Some(0), "{:?}", done.code);
    assert_eq!(done.stdout, "", "output was repeated");
}

async fn ps(args: &[&str]) -> String {
    let output = Command::new("ps")
        .args(args)
        .output()
        .await
        .expect("run ps");
    assert!(output.status.success(), "ps {args:?} failed");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

async fn resident_kib(pid: u32) -> u64 {
    ps(&["-o", "rss=", "-p", &pid.to_string()])
        .await
        .trim()
        .parse()
        .expect("a resident size")
}

/// The commands carrying `marker` that `parent` started and that still run.
async fn running(parent: u32, marker: &str) -> usize {
    let parent = parent.to_string();
    ps(&["-A", "-ww", "-o", "ppid=,args="])
        .await
        .lines()
        .filter_map(|line| line.trim().split_once(' '))
        .filter(|(ppid, args)| *ppid == parent && args.ends_with(marker))
        .count()
}

/// Streams of several devices whose clients vanish: the host holds them until its detach limit,
/// then ends their commands and gives the memory back.
async fn check_detached_resources(current: &Set, logs: &Path) {
    let rig = Rig::start(current, current, current, logs, None).await;
    // One relay origin is one paired host, so this many origins give a device as many streams.
    let upstream = SocketAddr::from((Ipv4Addr::LOCALHOST, rig.relay_process.port));
    let mut proxies = Vec::new();
    for _ in 0..STREAMS_PER_DEVICE {
        proxies.push(Proxy::start(upstream).await);
    }
    let mut daemons = Vec::new();
    let mut paired = Vec::new();
    for device in 0..DEVICES {
        let home = rig.root.path().join(format!("device{device}"));
        let log = logs.join(format!("device{device}.log"));
        daemons.push(start_daemon(&current.daemon, &home, &log).await);
        let client = daemon_client(&home);
        for proxy in &proxies {
            let host = pair(&rig.account, &client, proxy.origin()).await;
            paired.push((home.clone(), host.host_id));
        }
    }
    let pid = rig.host_daemon.id().expect("the host daemon is running");
    let start_kib = resident_kib(pid).await;
    // Early rounds also load code and fill caches the host keeps for good, so memory a stream
    // leaves behind shows as growth over the last of them.
    let mut expired_kib = Vec::new();
    for round in 0..ROUNDS {
        if round > 0 {
            for device in 0..DEVICES {
                let home = rig.root.path().join(format!("device{device}"));
                let log = logs.join(format!("device{device}-round{round}.log"));
                daemons.push(start_daemon(&current.daemon, &home, &log).await);
            }
        }
        let round_daemons = std::mem::take(&mut daemons);
        expired_kib.push(check_expiry(current, pid, &paired, round_daemons).await);
    }
    println!(
        "{}",
        serde_json::json!({
            "check": "detached-resources",
            "startKib": start_kib,
            "expiredKib": expired_kib,
        })
    );
    assert!(
        expired_kib[ROUNDS - 1] <= expired_kib[ROUNDS - 2] + SLACK_KIB,
        "the host's memory grows with every round: {expired_kib:?} KiB"
    );
}

/// Starts one stream per pairing, kills the clients and returns the host's resident memory once
/// every stream has expired.
async fn check_expiry(
    current: &Set,
    pid: u32,
    paired: &[(PathBuf, String)],
    mut daemons: Vec<Child>,
) -> u64 {
    let marker = format!("rpq-{}", uuid::Uuid::new_v4());
    let mut commands = Vec::new();
    for (home, host_id) in paired {
        let command = ["sh", "-c", PACED_OUTPUT, &marker];
        let mut exec = spawn_exec(&current.cli, home, host_id, false, &command);
        let mut first = [0u8; 1];
        timeout(LIMIT, exec.stdout.read_exact(&mut first))
            .await
            .expect("output in time")
            .expect("read exec stdout");
        let mut stdout = exec.stdout;
        // An unread pipe would stall the stream and leave the host nothing to hold.
        tokio::spawn(async move {
            if let Err(error) = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await {
                eprintln!("exec drain failed: {error}");
            }
        });
        commands.push(exec.child);
    }
    assert_eq!(
        running(pid, &marker).await,
        paired.len(),
        "not every stream started"
    );

    // A killed client sends no Close, so its streams are detached rather than ended.
    for daemon in &mut daemons {
        daemon.kill().await.expect("stop a client daemon");
    }
    let detached = Instant::now();
    // The age of the detached streams is what is under test.
    tokio::time::sleep_until(detached + DETACHED_FOR).await;
    let held_kib = resident_kib(pid).await;
    assert_eq!(
        running(pid, &marker).await,
        paired.len(),
        "a detached stream was dropped before its limit"
    );

    // Neither expiry nor the memory it returns has an event: look until the last stream is gone,
    // then for the lowest size within the allocator's settling time.
    let mut look = tokio::time::interval(Duration::from_secs(1));
    while running(pid, &marker).await > 0 {
        assert!(
            detached.elapsed() < EXPIRY,
            "detached streams never expired"
        );
        look.tick().await;
    }
    let mut after_kib = resident_kib(pid).await;
    for _ in 0..SETTLE_LOOKS {
        look.tick().await;
        after_kib = after_kib.min(resident_kib(pid).await);
    }
    println!(
        "{}",
        serde_json::json!({
            "check": "detached-resources",
            "streams": paired.len(),
            "detached40sKib": held_kib,
            "afterExpiryKib": after_kib,
        })
    );
    after_kib
}

fn assert_base_gateway_port_free() {
    std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, BASE_GATEWAY_PORT))
        .expect("the gateway port is taken: stop the Ferryx daemon on this machine");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "starts real daemons and a relay and waits out the 45 s detach limit"]
async fn detached_streams_are_held_until_their_limit_and_then_freed() {
    let _turn = EXCLUSIVE.lock().await;
    let logs = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("relay-resume-resources");
    check_detached_resources(&Set::current(), &logs).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "starts real daemons and relays for tens of minutes and needs FERRYX_BASE_BIN_DIR"]
async fn connections_resume_across_versions_and_faults() {
    let base = Set::base();
    let current = Set::current();
    let _turn = EXCLUSIVE.lock().await;
    assert_base_gateway_port_free();
    let logs = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("relay-resume-matrix");

    for combo in 0..8u8 {
        let pick = |bit: u8| {
            if combo & bit == 0 {
                (&base, "old")
            } else {
                (&current, "new")
            }
        };
        let ((client, client_age), (host, host_age), (relay, relay_age)) =
            (pick(1), pick(2), pick(4));
        let name = format!("client-{client_age}-host-{host_age}-relay-{relay_age}");
        println!("{name}");
        let mut rig = Rig::start(client, host, relay, &logs.join(&name), None).await;
        // Resume is end to end: it needs both ends and nothing from the relay.
        if client_age == "new" && host_age == "new" {
            check_resumed(&mut rig, &name).await;
        } else {
            check_compatible(&mut rig, &name).await;
        }
    }
    check_revoked_during_outage(&current, &logs.join("revoked")).await;
    // The base relay has no setting that shortens its limit.
    check_session_limit(&current, &logs.join("session-limit")).await;
}
