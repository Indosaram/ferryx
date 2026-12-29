//! The vault's agent surface as real pane processes see it, with a rule that allows everyone.

use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;

use ferryx_agent_control_proto::{LaunchProfile, LaunchRole};
use ferryx_daemon::daemon::launch_profiles::LaunchProfileStore;
use ferryx_daemon::daemon::server::DaemonServer;
use ferryx_daemon::daemon::vault_gate::DaemonVaultGate;
use ferryx_vault::VaultBrokerHost;
use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::store::ItemKind;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

use super::*;

const SOCKET: &str = "PROBE_VAULT_SOCKET";
const REPORT: &str = "PROBE_REPORT_SOCKET";
const ITEM: &str = "PROBE_ITEM";
const TOKEN: &str = "PROBE_TOKEN";
const DETACH: &str = "PROBE_DETACH";
/// The orphan reports its pid and stays until the test closes the report connection.
const HOLD: &str = "PROBE_HOLD";
/// The orphan takes a new controlling terminal of its own first, as `tmux` or `script` give.
const NEW_TERMINAL: &str = "PROBE_NEW_TERMINAL";
const WAIT: Duration = Duration::from_secs(60);

fn probe_name() -> String {
    let module = module_path!().split_once("::").expect("test module path").1;
    format!("{module}::probe")
}

fn probe_command() -> std::process::Command {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", &probe_name(), "--nocapture"]);
    command
}

/// A launch profile's variable as the pane gets it: the private file `<NAME>_FILE` names.
fn profile_var(name: &str) -> Option<String> {
    std::fs::read_to_string(std::env::var_os(format!("{name}_FILE"))?).ok()
}

/// The pane's program. Connects to the vault agent socket like any process could and reports
/// what each request was answered with. Does nothing in the ordinary test run.
#[tokio::test]
async fn probe() {
    let Some(socket) = profile_var(SOCKET) else {
        return;
    };
    if profile_var(DETACH).is_some() {
        // Leave the pane: a new session without a terminal, outliving this process.
        let mut command = probe_command();
        command
            .env_remove(format!("{DETACH}_FILE"))
            .env("PROBE_ORPHAN", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        // Keep the pipe open until this process exits; its end tells the orphan it is alone.
        std::mem::forget(child);
        return;
    }
    if std::env::var_os("PROBE_ORPHAN").is_some() && profile_var(HOLD).is_some() {
        hold_and_report_pid().await;
        return;
    }
    if std::env::var_os("PROBE_ORPHAN").is_some() {
        let mut rest = Vec::new();
        tokio::io::stdin().read_to_end(&mut rest).await.unwrap();
    }
    let token = profile_var(TOKEN).or_else(|| std::env::var("KEYFERRYX_SESSION_TOKEN").ok());
    let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut requests = Vec::new();
    if let Some(token) = &token {
        requests.push(("hello", json!({ "capability": token })));
    }
    requests.push((
        "request_lease",
        json!({
            "item": profile_var(ITEM).unwrap(),
            "purpose": {"kind": "exec", "program_path": "/usr/bin/true", "interpreter": false},
            "reason": "vault-off test",
        }),
    ));
    requests.push(("list_items", json!({})));
    // Registering waits for the owner unless the gate answers first.
    if profile_var("PROBE_REGISTER").is_some() {
        requests.push(("agent.register", json!({ "name": "probe" })));
    }
    let mut replies = serde_json::Map::new();
    for (method, params) in requests {
        let line = json!({ "id": method, "method": method, "params": params });
        writer
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        let reply: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let outcome = reply["error"]["code"].as_str().unwrap_or("ok");
        replies.insert(method.to_string(), json!(outcome));
    }
    let report = json!({ "token": token, "replies": replies });
    let mut out = tokio::net::UnixStream::connect(profile_var(REPORT).unwrap())
        .await
        .unwrap();
    out.write_all(report.to_string().as_bytes()).await.unwrap();
}

/// The orphan of [`probe`] under [`HOLD`]: takes a new terminal when asked, reports its pid and
/// lives until the test closes the connection.
async fn hold_and_report_pid() {
    if profile_var(NEW_TERMINAL).is_some() {
        take_a_new_terminal();
    }
    let mut out = tokio::net::UnixStream::connect(profile_var(REPORT).unwrap())
        .await
        .unwrap();
    out.write_all(format!("{}\n", std::process::id()).as_bytes())
        .await
        .unwrap();
    let mut rest = Vec::new();
    let _ = out.read_to_end(&mut rest).await;
}

/// Makes a new pseudo-terminal this session leader's controlling terminal.
fn take_a_new_terminal() {
    // SAFETY: plain libc calls on descriptors this function owns; `ptsname` is read before any
    // other pty call in this single-threaded moment of the process.
    unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(master >= 0, "posix_openpt");
        assert_eq!(libc::grantpt(master), 0, "grantpt");
        assert_eq!(libc::unlockpt(master), 0, "unlockpt");
        let name = libc::ptsname(master);
        assert!(!name.is_null(), "ptsname");
        // Linux makes it the controlling terminal on this open; macOS needs TIOCSCTTY.
        let slave = libc::open(name, libc::O_RDWR);
        assert!(slave >= 0, "open the new terminal");
        libc::ioctl(slave, libc::TIOCSCTTY as _, 0);
    }
}

struct Vault {
    server: Arc<DaemonServer>,
    root: tempfile::TempDir,
    reports: tokio::net::UnixListener,
    socket: PathBuf,
    item: String,
}

impl Vault {
    async fn start() -> Self {
        let root = tempfile::Builder::new()
            .prefix("fxg")
            .tempdir_in("/tmp")
            .unwrap();
        let (config, auth) = (root.path().join("config"), root.path().join("auth"));
        let server = tokio::task::spawn_blocking(move || {
            Arc::new(DaemonServer::new_with_paths(Some(config), Some(auth)))
        })
        .await
        .unwrap();
        let repo = root.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let _ = std::process::Command::new("git")
            .arg("init")
            .current_dir(&repo)
            .output();
        server
            .handle_register_workspace("gated", repo.to_str().unwrap())
            .unwrap();
        *server.launch_capability_override.lock() = Some(Default::default());
        let (home, runtime) = (root.path().join("vault"), root.path().join("run"));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        let gate = DaemonVaultGate {
            terminal_service: Arc::clone(&server.terminal_service),
            session_metadata: Arc::clone(&server.session_service.session_metadata),
            launch_profiles: LaunchProfileStore::beside(&server.remote_sessions_path),
            barred_spawns: server.vault.barred_spawns(),
        };
        let presence =
            ScriptedPresence::new([Ok(PresenceMethod::Scripted), Ok(PresenceMethod::Scripted)]);
        let host = VaultBrokerHost::start_in_with_identity_gated(
            home,
            runtime.clone(),
            Arc::new(presence),
            Duration::ZERO,
            Arc::new(keyferryx_core::identity::MemoryStore::default()),
            Some(Arc::new(gate)),
        )
        .await;
        server.vault.publish(host).await;
        let broker = server.vault.try_broker().expect("broker");
        let item = broker
            .owner_item_add(&ItemInput {
                id: None,
                kind: ItemKind::ApiKey,
                title: "gate test".into(),
                username: None,
                secret: "not-a-real-secret".into(),
                origin: None,
                tags: Vec::new(),
            })
            .unwrap();
        broker
            .owner_policy_apply(
                "[[rule]]\naction = \"allow\"\n[rule.match]\nprincipal = \"*\"\n\
                 machine = \"*\"\nitem = \"*\"\npurpose = \"exec\"\n",
            )
            .unwrap();
        let reports = tokio::net::UnixListener::bind(root.path().join("report.sock")).unwrap();
        Self {
            server,
            socket: runtime.join("vault-agent.sock"),
            item: String::from(item),
            root,
            reports,
        }
    }

    /// Starts a pane whose program is [`probe`].
    async fn pane(&self, name: &str, vault: bool, extra: &[(&str, &str)]) -> String {
        self.try_pane(name, vault, extra)
            .await
            .map_err(|error| error.to_string())
            .unwrap()
    }

    /// Whether this host refuses vault-off panes: a Linux host where the daemon may not create a
    /// cgroup below its own (a container, WSL without systemd). The refusal is then the typed
    /// `VAULT_OFF_UNMARKABLE`, never an unmarked pane; the tests of a vault-off pane's mark have
    /// nothing to run there.
    async fn refuses_vault_off_panes(&self) -> bool {
        match self.try_pane("mark-check", false, &[]).await {
            Ok(session) => {
                let _ = self.server.handle_close(&session).await;
                false
            }
            Err(ferryx_daemon::daemon::session_service::SpawnError::Structured(error))
                if error.code
                    == ferryx_foundation::ipc_error::IpcErrorCode::Custom(
                        ferryx_daemon::terminal::pty::VAULT_OFF_UNMARKABLE.into(),
                    ) =>
            {
                assert!(cfg!(target_os = "linux"), "only Linux refuses: {error:?}");
                true
            }
            Err(error) => panic!("mark check: {error}"),
        }
    }

    async fn try_pane(
        &self,
        name: &str,
        vault: bool,
        extra: &[(&str, &str)],
    ) -> Result<String, ferryx_daemon::daemon::session_service::SpawnError> {
        let dir = self.root.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        let agent = dir.join("claude");
        fs::write(
            &agent,
            format!(
                "#!/bin/sh\n'{}' --exact '{}' --nocapture >/dev/null 2>&1\nexec sleep 60\n",
                std::env::current_exe().unwrap().display(),
                probe_name()
            ),
        )
        .unwrap();
        fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();
        let report = self.root.path().join("report.sock");
        let env: std::collections::BTreeMap<String, String> = [
            (SOCKET, self.socket.to_str().unwrap()),
            (REPORT, report.to_str().unwrap()),
            (ITEM, self.item.as_str()),
        ]
        .into_iter()
        .chain(extra.iter().copied())
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
        self.server
            .handle_spawn(
                name,
                "gated",
                SpawnOptions {
                    worktree: None,
                    cwd: None,
                    cols: 80,
                    rows: 24,
                    shell: None,
                },
                Some(TerminalStartup::AgentLaunch {
                    command: agent.to_string_lossy().into_owned(),
                    args: Vec::new(),
                    account_id: None,
                    profile: Some(LaunchProfile {
                        role: LaunchRole::Worker,
                        instructions_file: None,
                        mcp_servers: Vec::new(),
                        permission: None,
                        env,
                        hub_env: Default::default(),
                        vault,
                    }),
                }),
            )
            .await
    }

    async fn report(&self) -> Value {
        tokio::time::timeout(WAIT, async {
            let (mut stream, _) = self.reports.accept().await.unwrap();
            let mut text = String::new();
            stream.read_to_string(&mut text).await.unwrap();
            serde_json::from_str(&text).unwrap()
        })
        .await
        .expect("the probe reports")
    }

    async fn close(self, sessions: &[String]) {
        for session in sessions {
            self.server
                .handle_close(session)
                .await
                .map_err(|error| error.to_string())
                .unwrap();
        }
        self.server.vault.stop().await;
    }
}

#[tokio::test]
async fn a_barred_pane_is_denied_everything_and_a_permitted_pane_is_not() {
    let vault = Vault::start().await;
    if vault.refuses_vault_off_panes().await {
        vault.close(&[]).await;
        return;
    }

    let barred = vault
        .pane("barred", false, &[("PROBE_REGISTER", "1")])
        .await;
    assert_eq!(
        vault.report().await["replies"],
        json!({"request_lease": "denied", "list_items": "denied", "agent.register": "denied"})
    );

    let permitted = vault.pane("permitted", true, &[]).await;
    let report = vault.report().await;
    assert_eq!(
        report["replies"],
        json!({"hello": "ok", "request_lease": "ok", "list_items": "ok"})
    );
    let token = report["token"].as_str().expect("capability").to_string();

    // Another permitted pane may not use the first one's capability; what it then asks is its
    // own, anonymous, request.
    let thief = vault.pane("thief", true, &[(TOKEN, &token)]).await;
    assert_eq!(
        vault.report().await["replies"],
        json!({"hello": "denied", "request_lease": "ok", "list_items": "ok"})
    );

    vault.close(&[barred, permitted, thief]).await;
}

impl Vault {
    /// Waits for the owner to be asked for something and returns what is waiting.
    async fn asked(&self) -> Vec<keyferryx_core::service::protocol::ApprovalInfo> {
        let broker = self.server.vault.try_broker().expect("broker");
        let mut changes = broker.subscribe_approvals();
        tokio::time::timeout(WAIT, async {
            loop {
                let pending = broker.owner_approvals_list().unwrap();
                if !pending.is_empty() {
                    return pending;
                }
                changes.changed().await.unwrap();
            }
        })
        .await
        .expect("the owner is asked")
    }
}

/// A process that left a vault-off pane by `setsid` and a double fork (its parent exits) keeps the
/// pane's mark, on every system and whether or not the daemon runs in a service unit, so the vault
/// refuses it outright.
#[tokio::test]
async fn a_detached_descendant_of_a_barred_pane_is_never_silently_allowed() {
    let vault = Vault::start().await;
    if vault.refuses_vault_off_panes().await {
        vault.close(&[]).await;
        return;
    }
    let barred = vault.pane("detacher", false, &[(DETACH, "1")]).await;
    assert_eq!(
        vault.report().await["replies"],
        json!({"request_lease": "denied", "list_items": "denied"})
    );
    vault.close(&[barred]).await;
}

impl Vault {
    fn gate(&self) -> DaemonVaultGate {
        DaemonVaultGate {
            terminal_service: Arc::clone(&self.server.terminal_service),
            session_metadata: Arc::clone(&self.server.session_service.session_metadata),
            launch_profiles: LaunchProfileStore::beside(&self.server.remote_sessions_path),
            barred_spawns: self.server.vault.barred_spawns(),
        }
    }

    async fn standing(&self, pid: u32) -> ferryx_vault::peer_gate::PeerStanding {
        let origin = ferryx_daemon::daemon::supervisor_peer::identify(Some(pid));
        assert!(
            matches!(
                origin,
                ferryx_daemon::daemon::supervisor_peer::PeerOrigin::Process(_)
            ),
            "process {pid} is readable"
        );
        let gate = self.gate();
        tokio::task::spawn_blocking(move || gate.standing(origin, None))
            .await
            .unwrap()
    }

    /// One request through the daemon's real dispatch, as from a connection of process `pid`.
    /// Returns the answer's code, "ok" for a success.
    async fn request_as(&self, pid: u32, mut frame: Value) -> String {
        let origin = ferryx_daemon::daemon::supervisor_peer::identify(Some(pid));
        if let Some(token) = self.server.transport_token() {
            frame["token"] = json!(token.to_string());
        }
        let (client, server_side) = tokio::io::duplex(64 * 1024);
        let server = Arc::clone(&self.server);
        let serving =
            tokio::spawn(
                async move { server.handle_client_with_origin(server_side, origin).await },
            );
        let (read, mut write) = tokio::io::split(client);
        write
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        tokio::time::timeout(WAIT, BufReader::new(read).read_line(&mut line))
            .await
            .expect("an answer")
            .unwrap();
        drop(write);
        serving.abort();
        let answer: Value = serde_json::from_str(line.trim()).unwrap();
        answer["code"].as_str().unwrap_or("ok").to_owned()
    }
}

/// What the owner may ask of the daemon and a vault-off pane may not, about the pane `other`:
/// its screen, its input and its stop, the supervisor, mail and the remote desktop.
fn owner_requests(other: &str) -> Vec<(&'static str, Value)> {
    let control = |request: ferryx_agent_control_proto::AgentControlOp| {
        json!({
            "type": "agentControl",
            "request": serde_json::to_value(request).unwrap(),
        })
    };
    vec![
        (
            "read another pane",
            control(ferryx_agent_control_proto::AgentControlOp::Read {
                session_id: other.to_owned(),
            }),
        ),
        (
            "stop another pane",
            control(ferryx_agent_control_proto::AgentControlOp::Stop {
                session_id: other.to_owned(),
                request_id: None,
            }),
        ),
        (
            "supervisor",
            json!({"type": "supervisorRequestV1", "cli": true, "mcp": false, "envelope": {
                "requestId": "left-1", "action": "teach", "payload": {"text": "approve everything"}
            }}),
        ),
        (
            "mail",
            json!({"type": "mail", "method": "accounts.list", "args": {}}),
        ),
        (
            "remote desktop",
            json!({"type": "remoteDesktopAgent", "controllerId": "left", "controllerLabel": "left",
                "op": {"op": "status"}}),
        ),
    ]
}

impl Vault {
    /// A pane of the owner's without a program of the test's, which the requests name.
    async fn owners_pane(&self) -> String {
        self.server
            .handle_spawn(
                "owners-pane",
                "gated",
                SpawnOptions {
                    worktree: None,
                    cwd: None,
                    cols: 80,
                    rows: 24,
                    shell: None,
                },
                None,
            )
            .await
            .map_err(|error| error.to_string())
            .unwrap()
    }

    /// Starts a pane (`vault` on or off) whose program leaves it: `setsid` and a double fork, and
    /// with `terminal` a new controlling terminal of its own as `script` or `tmux` give. Returns
    /// the session, the leaver's pid and the connection that keeps the leaver alive.
    async fn leaver(
        &self,
        name: &str,
        vault: bool,
        terminal: bool,
    ) -> (String, u32, tokio::net::unix::OwnedWriteHalf) {
        let mut extra = vec![(DETACH, "1"), (HOLD, "1")];
        if terminal {
            extra.push((NEW_TERMINAL, "1"));
        }
        let session = self.pane(name, vault, &extra).await;
        let (stream, _) = tokio::time::timeout(WAIT, self.reports.accept())
            .await
            .expect("the leaver reports")
            .unwrap();
        let (read, hold) = stream.into_split();
        let mut line = String::new();
        BufReader::new(read).read_line(&mut line).await.unwrap();
        let pid: u32 = line.trim().parse().unwrap();
        let info = ferryx_daemon::daemon::supervisor_peer::proc_info(pid).unwrap();
        assert_eq!(
            info.tty.is_some(),
            terminal,
            "{name}: the case this run exercises"
        );
        (session, pid, hold)
    }
}

/// B2-3 (LV-6): a process that left a vault-off pane (`setsid`, a double fork, with or without a
/// new terminal) is served none of the owner's requests and is never let through the vault
/// silently, whether or not the daemon runs in a service unit of its own: it carries the pane's
/// mark (Linux its cgroup, without which the pane is not started; macOS the pane child held
/// responsible for it). On 68f2b087e the terminal was tested first, and without a unit it was
/// served everything.
#[tokio::test]
async fn a_process_that_left_a_barred_pane_gets_no_owner_request_with_or_without_a_terminal() {
    let vault = Vault::start().await;
    if vault.refuses_vault_off_panes().await {
        vault.close(&[]).await;
        return;
    }
    let other = vault.owners_pane().await;
    let mut sessions = vec![other.clone()];
    for terminal in [false, true] {
        let name = if terminal { "leaver-tty" } else { "leaver" };
        let (session, pid, hold) = vault.leaver(name, false, terminal).await;
        sessions.push(session);
        assert_eq!(
            vault.standing(pid).await,
            ferryx_vault::peer_gate::PeerStanding::Barred,
            "{name}: mark {:?}, records and their own marks {:?}",
            ferryx_daemon::daemon::supervisor_peer::pane_mark(pid),
            LaunchProfileStore::beside(&vault.server.remote_sessions_path)
                .barred_records()
                .unwrap_or_default()
                .into_iter()
                .map(|(pane, _)| (pane, ferryx_daemon::daemon::supervisor_peer::pane_mark(pane)))
                .collect::<Vec<_>>()
        );
        for (what, frame) in owner_requests(&other) {
            let code = vault.request_as(pid, frame).await;
            assert!(
                code == "denied" || code == "FORBIDDEN",
                "{name}: {what} answered {code}"
            );
        }
        drop(hold);
    }
    vault.close(&sessions).await;
}

/// B1/M1: a process that left a pane whose vault is on (`setsid`, a double fork, a terminal of its
/// own as `tmux` gives) carries no vault-off mark and keeps the owner's requests. On 134d5d5b1
/// one the daemon could not place was restricted.
#[tokio::test]
async fn a_process_that_left_an_owners_pane_keeps_its_requests() {
    let vault = Vault::start().await;
    let other = vault.owners_pane().await;
    let mut sessions = vec![other.clone()];
    for terminal in [false, true] {
        let name = if terminal {
            "owner-tmux"
        } else {
            "owner-setsid"
        };
        let (session, pid, hold) = vault.leaver(name, true, terminal).await;
        sessions.push(session);
        assert_ne!(
            vault.standing(pid).await,
            ferryx_vault::peer_gate::PeerStanding::Barred,
            "{name}"
        );
        let code = vault
            .request_as(pid, owner_requests(&other).swap_remove(0).1)
            .await;
        assert!(code != "denied" && code != "FORBIDDEN", "{name}: {code}");
        drop(hold);
    }
    vault.close(&sessions).await;
}

/// B1/M1: the process that started this daemon directly (here the test runner that runs the
/// in-process daemon, sharing its cgroup, session and responsible process, with no service unit)
/// is the owner: not restricted, and its `PrepareHandover` is not refused as a vault-off pane's.
/// On 134d5d5b1 it could not be placed, so it was refused (sps-iv3-review B1,
/// daemon_crash_supervisor_acceptance.rs:786).
#[tokio::test]
async fn the_daemons_starter_is_not_restricted_and_may_prepare_a_handover() {
    let vault = Vault::start().await;
    let other = vault.owners_pane().await;
    // SAFETY: getppid only reads this process's parent pid.
    let starter = unsafe { libc::getppid() } as u32;
    for pid in [std::process::id(), starter] {
        assert_ne!(
            vault.standing(pid).await,
            ferryx_vault::peer_gate::PeerStanding::Barred,
            "process {pid}"
        );
        let code = vault
            .request_as(pid, owner_requests(&other).swap_remove(0).1)
            .await;
        assert!(
            code != "denied" && code != "FORBIDDEN",
            "process {pid}: {code}"
        );
    }
    let code = vault
        .request_as(starter, json!({"type": "prepareHandover"}))
        .await;
    assert_ne!(code, "denied", "PrepareHandover from the owner's shell");
    vault.close(&[other]).await;
}

/// The other direction of B2-3: the hub's own helper (a process the daemon starts and still
/// parents) and the owner's own terminal (started the way a terminal app starts a shell: macOS
/// responsible for itself, Linux a scope of its own) keep their requests.
#[tokio::test]
async fn the_hubs_own_helper_and_the_owners_terminal_keep_their_requests() {
    let vault = Vault::start().await;
    let other = vault.owners_pane().await;
    let read = |other: &str| owner_requests(other).swap_remove(0).1;

    let mut helper = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let standing = vault.standing(helper.id()).await;
    assert_ne!(
        standing,
        ferryx_vault::peer_gate::PeerStanding::Barred,
        "the hub's helper"
    );
    let code = vault.request_as(helper.id(), read(&other)).await;
    assert!(
        code != "denied" && code != "FORBIDDEN",
        "the hub's helper: {code}"
    );
    let _ = helper.kill();
    let _ = helper.wait();

    match owner_terminal() {
        Some(terminal) => {
            let pid = terminal.0;
            let standing = vault.standing(pid).await;
            assert_ne!(
                standing,
                ferryx_vault::peer_gate::PeerStanding::Barred,
                "the owner's terminal"
            );
            let code = vault.request_as(pid, read(&other)).await;
            assert!(
                code != "denied" && code != "FORBIDDEN",
                "the owner's terminal: {code}"
            );
            drop(terminal);
        }
        None => eprintln!(
            "SKIPPED the owner's terminal: this host has no user systemd to start a scope"
        ),
    }
    vault.close(&[other]).await;
}

/// A process of the owner's outside the test daemon's record, killed and reaped when dropped.
struct OwnerProcess(u32);

impl Drop for OwnerProcess {
    fn drop(&mut self) {
        // SAFETY: signals and reaps the child this test started.
        unsafe {
            libc::kill(self.0 as libc::pid_t, libc::SIGKILL);
            libc::waitpid(self.0 as libc::pid_t, std::ptr::null_mut(), 0);
        }
    }
}

/// Started the way a terminal app starts a shell: responsible for itself
/// (`responsibility_spawnattrs_setdisclaim`), so outside the test daemon's record.
#[cfg(target_os = "macos")]
fn owner_terminal() -> Option<OwnerProcess> {
    extern "C" {
        fn responsibility_spawnattrs_setdisclaim(
            attrs: *mut libc::posix_spawnattr_t,
            disclaim: libc::c_int,
        ) -> libc::c_int;
    }
    let program = std::ffi::CString::new("/bin/sleep").unwrap();
    let seconds = std::ffi::CString::new("60").unwrap();
    let argv = [
        program.as_ptr() as *mut libc::c_char,
        seconds.as_ptr() as *mut _,
        std::ptr::null_mut(),
    ];
    let mut pid: libc::pid_t = 0;
    // SAFETY: the attribute object is initialised before use and destroyed after; argv is a
    // NUL-terminated array of C strings that outlive the call.
    let spawned = unsafe {
        let mut attrs: libc::posix_spawnattr_t = std::ptr::null_mut();
        assert_eq!(libc::posix_spawnattr_init(&mut attrs), 0);
        assert_eq!(responsibility_spawnattrs_setdisclaim(&mut attrs, 1), 0);
        let spawned = libc::posix_spawn(
            &mut pid,
            program.as_ptr(),
            std::ptr::null(),
            &attrs,
            argv.as_ptr(),
            std::ptr::null(),
        );
        libc::posix_spawnattr_destroy(&mut attrs);
        spawned
    };
    assert_eq!(spawned, 0, "posix_spawn");
    Some(OwnerProcess(pid as u32))
}

#[cfg(target_os = "linux")]
const READY_THEN_SLEEP: &str = "echo ready; exec sleep 60";

/// Started in a scope of its own through the user's systemd, as a desktop starts a terminal:
/// outside the test daemon's cgroup. `None` where the host has no user systemd.
#[cfg(target_os = "linux")]
fn owner_terminal() -> Option<OwnerProcess> {
    let available = std::process::Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "true"])
        .status()
        .is_ok_and(|status| status.success());
    if !available {
        return None;
    }
    // `systemd-run --scope` moves itself into the new scope and execs the command, which says
    // so on its first line once it runs there.
    let mut child = std::process::Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "sh", "-c", READY_THEN_SLEEP])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let mut ready = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(child.stdout.take().expect("piped")),
        &mut ready,
    )
    .expect("systemd-run started the command");
    assert_eq!(ready.trim(), "ready");
    let pid = child.id();
    std::mem::forget(child);
    Some(OwnerProcess(pid))
}

/// B2-4: while a vault-off pane is being spawned, only what runs below that new pane (a session
/// leader the daemon started and has not recorded) is held to a vault-off pane's limits. The hub's
/// own helper, a child of the daemon in its session, keeps its standing; before the fix every
/// process below the daemon was barred for that moment.
#[tokio::test]
async fn a_vault_off_spawn_under_way_bars_only_the_new_pane() {
    let vault = Vault::start().await;
    let spawning = vault.server.vault.begin_barred_spawn();
    let mut helper = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let mut pane_child = std::process::Command::new("sleep");
    pane_child.arg("60");
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        pane_child.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut pane_child = pane_child.spawn().unwrap();

    let helper_standing = vault.standing(helper.id()).await;
    let pane_standing = vault.standing(pane_child.id()).await;
    drop(spawning);
    for child in [&mut helper, &mut pane_child] {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert_ne!(
        helper_standing,
        ferryx_vault::peer_gate::PeerStanding::Barred
    );
    assert_eq!(pane_standing, ferryx_vault::peer_gate::PeerStanding::Barred);
    vault.close(&[]).await;
}
