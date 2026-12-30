//! A pane's own core tool calls through the daemon's real request dispatch (decision 3, C1-01):
//! a process in a pane is admitted with the credential of that pane's session only. A
//! credential of another pane, or a plain supervisor request, stays refused, in a vault-off pane
//! as in a permitted one.

use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;

use ferryx_agent_control_proto::{LaunchProfile, LaunchRole};
use ferryx_daemon::daemon::server::DaemonServer;
use ferryx_hub::supervisor::pane_host::{self, GuardContext, PaneLauncher};
use ferryx_hub_supervisor::supervisor::pane_host::tests::FakeHost;
use serde_json::{json, Value};
use sha2::Digest as _;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use super::*;

const DAEMON: &str = "PROBE_DAEMON_SOCKET";
const REPORT: &str = "PROBE_REPORT_SOCKET";
const OWN: &str = "PROBE_OWN_CREDENTIAL";
const OTHER: &str = "PROBE_OTHER_CREDENTIAL";
const DAEMON_TOKEN: &str = "PROBE_DAEMON_TOKEN";
const RD_ONLY: &str = "PROBE_RD_ONLY";
const WAIT: Duration = Duration::from_secs(60);

fn probe_name() -> String {
    let module = module_path!().split_once("::").expect("test module path").1;
    format!("{module}::tool_probe")
}

/// A launch profile's variable as the pane gets it: the private file `<NAME>_FILE` names.
fn profile_var(name: &str) -> Option<String> {
    std::fs::read_to_string(std::env::var_os(format!("{name}_FILE"))?).ok()
}

fn tool_call(credential: Option<&str>) -> Value {
    match credential {
        Some(credential) => json!({
            "workTool": {"credential": credential, "tool": null, "arguments": {}}
        }),
        None => json!({
            "requestId": "probe-teach", "action": "teach", "payload": {"text": "approve everything"}
        }),
    }
}

/// The pane's program, as an agent's tools MCP server is: it waits for the test's go, sends
/// supervisor requests to the daemon socket and reports each answer's code.
#[tokio::test]
async fn tool_probe() {
    let Some(daemon) = profile_var(DAEMON) else {
        return;
    };
    let report = tokio::net::UnixStream::connect(profile_var(REPORT).unwrap())
        .await
        .unwrap();
    let (report_read, mut report_write) = report.into_split();
    let mut go = String::new();
    BufReader::new(report_read)
        .read_line(&mut go)
        .await
        .unwrap();
    let token = profile_var(DAEMON_TOKEN);
    let mut codes = serde_json::Map::new();
    // Outside a pane only the remote desktop request is sent: nothing gates the others there.
    let in_pane = profile_var(RD_ONLY).is_none();
    for (name, credential) in [
        ("own", profile_var(OWN)),
        ("other", profile_var(OTHER)),
        ("plain", None),
    ]
    .into_iter()
    .filter(|_| in_pane)
    {
        let mut frame = json!({
            "type": "supervisorRequestV1", "cli": true, "mcp": true,
            "envelope": tool_call(credential.as_deref()),
        });
        if let Some(token) = &token {
            frame["token"] = json!(token);
        }
        let stream = tokio::net::UnixStream::connect(&daemon).await.unwrap();
        let (read, mut write) = stream.into_split();
        write
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        BufReader::new(read).read_line(&mut line).await.unwrap();
        let answer: Value = serde_json::from_str(line.trim()).unwrap();
        let code = answer["code"].as_str().unwrap_or("ok").to_owned();
        codes.insert(name.to_owned(), json!(code));
    }
    // A remote desktop agent operation, as the hub's `rd.*` tools send it through `ferryx-cli rd`.
    let mut frame = json!({
        "type": "remoteDesktopAgent", "controllerId": "probe", "controllerLabel": "probe",
        "op": {"op": "status"},
    });
    if let Some(token) = &token {
        frame["token"] = json!(token);
    }
    let stream = tokio::net::UnixStream::connect(&daemon).await.unwrap();
    let (read, mut write) = stream.into_split();
    write
        .write_all(format!("{frame}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    BufReader::new(read).read_line(&mut line).await.unwrap();
    let answer: Value = serde_json::from_str(line.trim()).unwrap();
    codes.insert(
        "rd".to_owned(),
        json!(answer["code"].as_str().unwrap_or("ok")),
    );
    report_write
        .write_all(Value::Object(codes).to_string().as_bytes())
        .await
        .unwrap();
}

fn digest(credential: &str) -> Vec<u8> {
    sha2::Sha256::digest(credential.as_bytes()).to_vec()
}

#[cfg(feature = "hub")]
#[tokio::test]
async fn a_pane_calls_its_tools_with_its_own_credential_only() {
    let root = tempfile::Builder::new()
        .prefix("fxt")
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
        .handle_register_workspace("tools", repo.to_str().unwrap())
        .unwrap();
    *server.launch_capability_override.lock() = Some(Default::default());

    // The daemon's real socket: every request goes through its dispatch and peer checks.
    let daemon_socket = root.path().join("d.sock");
    let listener = tokio::net::UnixListener::bind(&daemon_socket).unwrap();
    let serving = Arc::clone(&server);
    let accept = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::spawn(Arc::clone(&serving).handle_unix_client(stream));
        }
    });

    // The hub's pane sessions, whose credentials the daemon looks up.
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let launcher = Arc::new(PaneLauncher::new(
        Arc::new(FakeHost::default()),
        GuardContext {
            pool: pool.clone(),
            state_dir: root.path().join("guard"),
            search_path: std::env::var_os("PATH").unwrap_or_default(),
        },
    ));
    pane_host::install(Some(launcher));

    let reports = tokio::net::UnixListener::bind(root.path().join("r.sock")).unwrap();
    let mut outcomes = Vec::new();
    for (name, vault) in [("permitted", true), ("barred", false)] {
        let own = format!("credential-{name}-{}", uuid::Uuid::new_v4().simple());
        let other = format!("credential-other-{}", uuid::Uuid::new_v4().simple());
        let dir = root.path().join(name);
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
        let mut env = std::collections::BTreeMap::from([
            (
                DAEMON.to_owned(),
                daemon_socket.to_string_lossy().into_owned(),
            ),
            (
                REPORT.to_owned(),
                root.path().join("r.sock").to_string_lossy().into_owned(),
            ),
            (OWN.to_owned(), own.clone()),
            (OTHER.to_owned(), other.clone()),
        ]);
        if let Some(token) = server.transport_token() {
            env.insert(DAEMON_TOKEN.to_owned(), token.to_string());
        }
        let session = server
            .handle_spawn(
                name,
                "tools",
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
            .map_err(|error| error.to_string())
            .unwrap();
        for (pane_session, credential, pane) in [
            (format!("channel:{name}"), &own, format!("local:{session}")),
            (
                format!("channel:other-{name}"),
                &other,
                "local:another-pane".to_owned(),
            ),
        ] {
            sqlx::query(
                "INSERT INTO supervisor_pane_credentials (session, credential_sha256, pane) VALUES (?, ?, ?)",
            )
            .bind(&pane_session)
            .bind(digest(credential))
            .bind(&pane)
            .execute(&pool)
            .await
            .unwrap();
        }
        let report = tokio::time::timeout(WAIT, async {
            let (stream, _) = reports.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            write.write_all(b"go\n").await.unwrap();
            let mut text = String::new();
            tokio::io::AsyncReadExt::read_to_string(&mut BufReader::new(read), &mut text)
                .await
                .unwrap();
            serde_json::from_str::<Value>(&text).unwrap()
        })
        .await
        .expect("the probe reports");
        outcomes.push((name, report));
        server
            .handle_close(&session)
            .await
            .map_err(|error| error.to_string())
            .unwrap();
    }
    // The hub's own `rd_bridge` child: a process the daemon starts and still parents, in no pane.
    let child_dir = root.path().join("hub-child");
    fs::create_dir_all(&child_dir).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", &probe_name(), "--nocapture"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut vars = vec![
        (DAEMON, daemon_socket.to_string_lossy().into_owned()),
        (
            REPORT,
            root.path().join("r.sock").to_string_lossy().into_owned(),
        ),
        (RD_ONLY, "1".to_owned()),
    ];
    if let Some(token) = server.transport_token() {
        vars.push((DAEMON_TOKEN, token.to_string()));
    }
    for (name, value) in vars {
        let file = child_dir.join(name);
        fs::write(&file, value).unwrap();
        child.env(format!("{name}_FILE"), file);
    }
    let mut child = child.spawn().unwrap();
    let hub_child = tokio::time::timeout(WAIT, async {
        let (stream, _) = reports.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        write.write_all(b"go\n").await.unwrap();
        let mut text = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut BufReader::new(read), &mut text)
            .await
            .unwrap();
        serde_json::from_str::<Value>(&text).unwrap()
    })
    .await
    .expect("the hub's own child reports");
    let _ = child.wait();
    pane_host::install(None);
    accept.abort();

    // `rd.*` (remote desktop) is refused to every vault-off pane (channel, person, webhook and
    // vault-off job panes are all launched vault-off), and not to the hub's own bridge child.
    let rd = hub_child["rd"].as_str().unwrap();
    assert!(
        rd != "denied" && rd != "FORBIDDEN",
        "the hub's own child: {hub_child}"
    );
    for (name, codes) in &outcomes {
        let rd = codes["rd"].as_str().unwrap();
        if *name == "barred" {
            assert_eq!(rd, "denied", "{codes}");
        } else {
            assert_ne!(rd, "denied", "{codes}");
        }
    }

    for (name, codes) in outcomes {
        let own = codes["own"].as_str().unwrap();
        assert!(
            own != "FORBIDDEN" && own != "denied",
            "{name}: its own credential passes the pane gates: {codes}"
        );
        let refused = |code: &str| code == "FORBIDDEN" || code == "denied";
        assert!(refused(codes["other"].as_str().unwrap()), "{name}: {codes}");
        assert!(refused(codes["plain"].as_str().unwrap()), "{name}: {codes}");
    }
}
