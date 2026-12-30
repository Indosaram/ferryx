use std::os::unix::fs::PermissionsExt as _;

use ferryx_agent_control_proto::{
    HubPaneEnv, LaunchMcpServer, LaunchProfile, LaunchRole, PaneAccountHome,
};
use ferryx_daemon::daemon::launch_profiles::LaunchProfileStore;
use ferryx_daemon::daemon::server::DaemonServer;
use ferryx_daemon::terminal::launch_startup::{AgentCapabilityEntry, AgentLaunchCapabilityRecord};
use ferryx_vault::VaultBrokerHost;
use keyferryx_core::service::{agent, Envelope, Principal};
use serde_json::json;

use super::*;

const CHILD_ROOT: &str = "FERRYX_LAUNCH_RESUME_ROOT";
const WAIT: Duration = Duration::from_secs(30);

fn capability() -> AgentLaunchCapabilityRecord {
    AgentLaunchCapabilityRecord {
        per_launch_mcp: AgentCapabilityEntry {
            supported: true,
            argv: vec!["--mcp-config".into()],
        },
        ..Default::default()
    }
}

fn profile(out: &Path, vault: bool) -> LaunchProfile {
    LaunchProfile {
        role: LaunchRole::Worker,
        instructions_file: None,
        mcp_servers: vec![LaunchMcpServer {
            name: "core".into(),
            command: "core-mcp".into(),
            args: Vec::new(),
            env: std::collections::BTreeMap::from([("TOKEN".into(), "server-secret".into())]),
        }],
        permission: None,
        env: std::collections::BTreeMap::from([(
            "STANDIN_OUT".into(),
            out.to_string_lossy().into_owned(),
        )]),
        hub_env: Default::default(),
        vault,
    }
}

fn resume(conversation: &str, profile: Option<LaunchProfile>) -> TerminalStartup {
    TerminalStartup::AgentResume {
        agent_type: "claude".into(),
        provider_session: crate::daemon::protocol::AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: conversation.into(),
            transcript_path: None,
        },
        profile,
    }
}

async fn server(root: &Path) -> Arc<DaemonServer> {
    let (config, auth) = (root.join("config"), root.join("auth"));
    let server =
        tokio::task::spawn_blocking(move || DaemonServer::new_with_paths(Some(config), Some(auth)))
            .await
            .unwrap();
    Arc::new(server)
}

fn repository(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let _ = std::process::Command::new("git")
        .arg("init")
        .current_dir(&repo)
        .output();
    repo
}

fn executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

async fn spawn(
    server: &DaemonServer,
    request: &str,
    startup: TerminalStartup,
) -> Result<String, SpawnError> {
    server
        .handle_spawn(
            request,
            "profiled",
            SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
            Some(startup),
        )
        .await
}

/// Waits for the stand-in agent to have written what it received.
async fn started(server: &DaemonServer, session: &str) {
    let (mut seen, mut output) = server.terminal_service.attach(session).unwrap();
    tokio::time::timeout(WAIT, async {
        while !seen.windows(13).any(|window| window == b"STANDIN-READY") {
            seen.extend_from_slice(&output.recv().await.unwrap().bytes);
        }
    })
    .await
    .expect("the stand-in agent starts");
}

struct Received {
    argv: Vec<String>,
    env: std::collections::BTreeMap<String, String>,
    mcp: String,
}

fn received(out: &Path) -> Received {
    let read = |suffix: &str| {
        let path = out.with_extension(suffix);
        let text = fs::read_to_string(&path).unwrap();
        fs::remove_file(path).unwrap();
        text
    };
    let argv: Vec<String> = read("argv").lines().map(str::to_string).collect();
    let env = read("env")
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
    let mcp = fs::read_to_string(&argv[3]).unwrap();
    Received { argv, env, mcp }
}

async fn pane_principal(
    server: &DaemonServer,
    token: &str,
) -> (Arc<keyferryx_core::service::Broker>, Principal) {
    let broker = server.vault.try_broker().expect("broker");
    let mut principal = Principal::Anonymous;
    agent::dispatch(
        &broker,
        &mut principal,
        &Envelope {
            id: "hello".into(),
            method: "hello".into(),
            params: json!({ "capability": token }),
        },
        None,
    )
    .await
    .unwrap();
    (broker, principal)
}

/// Runs [`resume_child`] in its own process, whose PATH holds only the stand-in agent: the
/// daemon resolves a resumed agent from the login PATH, which is read once per process.
#[tokio::test]
async fn a_resumed_pane_gets_the_same_launch_and_still_no_vault() {
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    executable(
        &bin.join("claude"),
        // A profile's value reaches the pane only as the path of its private file.
        // It also runs `git`, as an agent would, to show which `git` its PATH finds first.
        "#!/bin/sh\nout=$(cat \"$STANDIN_OUT_FILE\")\nprintf '%s\\n' \"$@\" > \"$out.argv\"\n\
         git --version > \"$out.git\" 2>&1; echo \"exit=$?\" >> \"$out.git\"\n\
         env > \"$out.env\"\nprintf 'STANDIN-READY\\n'\nexec sleep 60\n",
    );
    let shell = bin.join("sh");
    executable(
        &shell,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = -lic ]; then printf %s '{path}'; else exec /bin/sh \"$@\"; fi\n"
        ),
    );
    let child = module_path!().split_once("::").expect("test module path").1;
    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{child}::resume_child"), "--nocapture"])
        .env(CHILD_ROOT, root.path())
        .env("PATH", &path)
        .env("SHELL", &shell)
        .env("HOME", root.path())
        .env("FERRYX_RUNTIME_DIR", root.path().join("runtime"))
        .env("FERRYX_DATA_DIR", root.path().join("data"))
        .env("FERRYX_VAULT_CANARY", "inherited")
        .env("KEYFERRYX_CANARY", "inherited")
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(Duration::from_secs(120), output)
        .await
        .expect("the child is bounded")
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn resume_child() {
    let Some(root) = std::env::var_os(CHILD_ROOT).map(PathBuf::from) else {
        return;
    };
    let server = server(&root).await;
    let vault_runtime = root.join("runtime");
    let vault_home = root.join("vault");
    fs::create_dir_all(&vault_runtime).unwrap();
    fs::create_dir_all(&vault_home).unwrap();
    let host = VaultBrokerHost::start_in_with_identity(
        vault_home,
        vault_runtime,
        Arc::new(keyferryx_core::presence::ScriptedPresence::new(Vec::new())),
        Duration::ZERO,
        Arc::new(keyferryx_core::identity::MemoryStore::default()),
    )
    .await;
    server.vault.publish(host).await;
    assert!(server.vault.is_ready());
    server
        .handle_register_workspace("profiled", repository(&root).to_str().unwrap())
        .unwrap();
    *server.launch_capability_override.lock() = Some(capability());
    let out = root.join("standin");

    let requested = resume("conversation-1", Some(profile(&out, false)));
    let first = spawn(&server, "first", requested)
        .await
        .map_err(|error| error.to_string())
        .unwrap();
    started(&server, &first).await;
    let launched = received(&out);
    server
        .handle_close(&first)
        .await
        .map_err(|error| error.to_string())
        .unwrap();

    let second = spawn(&server, "second", resume("conversation-1", None))
        .await
        .map_err(|error| error.to_string())
        .unwrap();
    started(&server, &second).await;
    let resumed = received(&out);

    assert_eq!(resumed.argv.len(), 4, "{:?}", resumed.argv);
    assert_eq!(resumed.argv[..3], launched.argv[..3]);
    assert_eq!(
        resumed.argv[..3],
        ["--resume", "conversation-1", "--mcp-config"]
    );
    assert_eq!(resumed.mcp, launched.mcp);
    for pane in [&launched, &resumed] {
        // The value itself is never in the environment, only its file (which the stand-in read).
        assert_eq!(pane.env.get("STANDIN_OUT"), None);
        assert!(pane.env.contains_key("STANDIN_OUT_FILE"), "{:?}", pane.env);
        let vault_keys: Vec<&String> = pane
            .env
            .keys()
            .filter(|key| key.starts_with("FERRYX_VAULT_") || key.starts_with("KEYFERRYX_"))
            .collect();
        assert!(vault_keys.is_empty(), "{vault_keys:?}");
    }
    assert!(server.vault.minted_principals().is_empty());
    let (broker, mut anonymous) = pane_principal(&server, "").await;
    assert_eq!(anonymous.as_str(), "anonymous");
    let lease = agent::dispatch(
        &broker,
        &mut anonymous,
        &Envelope {
            id: "lease".into(),
            method: "request_lease".into(),
            params: json!({}),
        },
        None,
    )
    .await;
    assert!(lease.is_err());

    // The same daemon does mint for a pane whose profile allows it.
    let allowed_out = root.join("allowed");
    let allowed = spawn(
        &server,
        "allowed",
        resume("conversation-2", Some(profile(&allowed_out, true))),
    )
    .await
    .map_err(|error| error.to_string())
    .unwrap();
    started(&server, &allowed).await;
    let token = received(&allowed_out).env["KEYFERRYX_SESSION_TOKEN"].clone();
    let (_broker, principal) = pane_principal(&server, &token).await;
    assert_eq!(
        server.vault.minted_principals(),
        [principal.as_str().to_string()]
    );

    // The hub's own variables reach the pane as they are, and only when this daemon's hub asks:
    // the guard's folder is first on the final PATH, so the agent's `git` is the guard's.
    let guards = root.join("guards");
    let memory = root.join("memory");
    let account = root.join("claude-account");
    for folder in [&guards, &memory, &account] {
        fs::create_dir_all(folder).unwrap();
    }
    executable(
        &guards.join("git"),
        "#!/bin/sh\necho 'git was not run: the guard refused it' >&2\nexit 3\n",
    );
    let hub_out = root.join("hub");
    let mut hubbed = profile(&hub_out, false);
    hubbed.hub_env = HubPaneEnv {
        path_prefix: Some(guards.to_string_lossy().into_owned()),
        guard_run: Some("pane-launch-test".into()),
        memory_home: Some(memory.to_string_lossy().into_owned()),
        account_home: Some(PaneAccountHome::Claude(
            account.to_string_lossy().into_owned(),
        )),
        ..Default::default()
    };
    let foreign = spawn(
        &server,
        "hub-foreign",
        resume("conversation-3", Some(hubbed.clone())),
    )
    .await;
    assert!(
        foreign.is_err(),
        "only this daemon's hub sets the hub's variables"
    );
    let hub = ferryx_daemon::daemon::role_panes::from_this_daemon(spawn(
        &server,
        "hub",
        resume("conversation-3", Some(hubbed)),
    ))
    .await
    .map_err(|error| error.to_string())
    .unwrap();
    started(&server, &hub).await;
    let git = fs::read_to_string(hub_out.with_extension("git")).unwrap();
    let pane = received(&hub_out);
    let first = pane.env["PATH"].split(':').next().map(PathBuf::from);
    assert_eq!(
        first.as_deref(),
        Some(guards.as_path()),
        "{:?}",
        pane.env["PATH"]
    );
    assert!(
        git.contains("git was not run") && git.contains("exit=3"),
        "the agent's git is the guard's: {git}"
    );
    assert_eq!(pane.env["FERRYX_GUARD_RUN"], "pane-launch-test");
    assert_eq!(pane.env["MAHO_MEMORY_HOME"], memory.to_string_lossy());
    assert_eq!(pane.env["CLAUDE_CONFIG_DIR"], account.to_string_lossy());

    for session in [second, allowed, hub] {
        server
            .handle_close(&session)
            .await
            .map_err(|error| error.to_string())
            .unwrap();
    }
    server.vault.stop().await;
}

#[tokio::test]
async fn a_profiled_pane_stores_no_secret_in_its_metadata() {
    let root = tempfile::tempdir().unwrap();
    let server = server(root.path()).await;
    server
        .handle_register_workspace("profiled", repository(root.path()).to_str().unwrap())
        .unwrap();
    let agent = root.path().join("claude");
    executable(&agent, "#!/bin/sh\nexec sleep 60\n");
    *server.launch_capability_override.lock() = Some(capability());
    let profile = profile(&root.path().join("out"), false);

    let session = spawn(
        &server,
        "stored",
        TerminalStartup::AgentLaunch {
            command: agent.to_string_lossy().into_owned(),
            args: Vec::new(),
            account_id: None,
            profile: Some(profile.clone()),
        },
    )
    .await
    .map_err(|error| error.to_string())
    .unwrap();

    let meta = server
        .session_metadata
        .read()
        .get(&session)
        .cloned()
        .expect("metadata");
    assert_eq!(
        meta.launch_profile.as_ref().expect("stored").profile,
        profile.redacted()
    );
    let text = serde_json::to_string(&meta).unwrap();
    assert!(!text.contains("server-secret"), "{text}");
    server
        .handle_close(&session)
        .await
        .map_err(|error| error.to_string())
        .unwrap();

    // What an older build wrote has no profile key at all.
    let mut old = meta;
    old.launch_profile = None;
    let old = serde_json::to_value(&old).unwrap();
    let keys = old.as_object().unwrap();
    assert!(!keys.contains_key("launch_profile") && !keys.contains_key("launchProfile"));
    let decoded: StoredSessionMeta = serde_json::from_value(old).unwrap();
    assert!(decoded.launch_profile.is_none());
}

#[tokio::test]
async fn an_unreadable_conversation_record_refuses_the_resume() {
    let root = tempfile::tempdir().unwrap();
    let server = server(root.path()).await;
    server
        .handle_register_workspace("profiled", repository(root.path()).to_str().unwrap())
        .unwrap();
    *server.launch_capability_override.lock() = Some(capability());
    let store = LaunchProfileStore::beside(&server.remote_sessions_path);
    let launch = store
        .prepare(
            "claude",
            profile(&root.path().join("out"), false),
            Some(&capability()),
        )
        .unwrap();
    let stored = launch.commit(None).unwrap();
    store
        .bind(&stored.record, "claude", "conversation-1")
        .unwrap();
    let conversations = server
        .remote_sessions_path
        .with_file_name("launch-profiles")
        .join("conversations");
    for entry in fs::read_dir(conversations).unwrap() {
        fs::write(entry.unwrap().path(), b"{").unwrap();
    }

    let refused = spawn(&server, "unreadable", resume("conversation-1", None)).await;

    assert!(
        matches!(
            &refused,
            Err(SpawnError::Structured(error)) if error.message.contains("LAUNCH_PROFILE_PARSE")
        ),
        "{:?}",
        refused.map_err(|error| error.to_string())
    );
    assert!(server.terminal_service.list_sessions().is_empty());
}

/// The owner's app, a phone or a layout restored after a daemon restart resumes a stored
/// supervisor or channel conversation without a profile: no pane starts, so none runs without
/// the hub's guard or with the owner's normal memory.
#[tokio::test]
async fn a_role_conversation_resumed_without_the_hub_starts_no_pane() {
    let root = tempfile::tempdir().unwrap();
    let server = server(root.path()).await;
    server
        .handle_register_workspace("profiled", repository(root.path()).to_str().unwrap())
        .unwrap();
    *server.launch_capability_override.lock() = Some(capability());
    let store = LaunchProfileStore::beside(&server.remote_sessions_path);
    for (index, role) in [LaunchRole::Supervisor, LaunchRole::Channel]
        .into_iter()
        .enumerate()
    {
        let conversation = format!("role-conversation-{index}");
        let started = LaunchProfile {
            role,
            ..profile(&root.path().join("out"), false)
        };
        let stored = store
            .prepare("claude", started.clone(), Some(&capability()))
            .unwrap()
            .commit(None)
            .unwrap();
        store.bind(&stored.record, "claude", &conversation).unwrap();
        store.end(&stored.record, None);

        for (attempt, requested) in [None, Some(started)].into_iter().enumerate() {
            let request = format!("owner-resume-{index}-{attempt}");
            let refused = spawn(&server, &request, resume(&conversation, requested)).await;
            assert!(
                matches!(
                    &refused,
                    Err(SpawnError::Structured(error)) if error.code
                        == ferryx_foundation::ipc_error::IpcErrorCode::Custom(
                            ferryx_daemon::terminal::launch_startup::LAUNCH_PROFILE_HUB_ONLY
                                .into()
                        )
                ),
                "{role:?}: {:?}",
                refused.map_err(|error| error.to_string())
            );
        }
    }
    assert!(server.terminal_service.list_sessions().is_empty());
}

#[tokio::test]
async fn an_ssh_project_refuses_a_launch_profile() {
    let root = tempfile::tempdir().unwrap();
    let server = server(root.path()).await;

    let requested = profile(&root.path().join("out"), false);
    let refused = spawn_on(&server, "ssh:abcd", requested).await;

    assert!(
        matches!(
            &refused,
            Err(SpawnError::Structured(error)) if error.message.contains("SSH project")
        ),
        "{:?}",
        refused.map_err(|error| error.to_string())
    );
}

/// D31: an SSH target cannot hold a vault-off bar, so a vault-off pane opens nothing there, and
/// no profile is ever stored for an SSH conversation's resume to miss.
#[tokio::test]
async fn an_ssh_project_refuses_a_vault_off_callers_spawn() {
    let root = tempfile::tempdir().unwrap();
    let server = server(root.path()).await;

    let refused =
        ferryx_daemon::daemon::session_service::as_vault_barred_caller(server.handle_spawn(
            "remote-barred",
            "ssh:abcd",
            SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
            Some(resume("conversation-1", None)),
        ))
        .await;

    assert!(
        matches!(
            &refused,
            Err(SpawnError::Structured(error)) if error.message.contains("vault is off")
        ),
        "{:?}",
        refused.map_err(|error| error.to_string())
    );
}

async fn spawn_on(
    server: &DaemonServer,
    workspace: &str,
    profile: LaunchProfile,
) -> Result<String, SpawnError> {
    server
        .handle_spawn(
            "remote",
            workspace,
            SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
            Some(resume("conversation-1", Some(profile))),
        )
        .await
}

#[tokio::test]
async fn an_adopted_pane_that_exits_loses_its_secret_files() {
    let root = tempfile::tempdir().unwrap();
    let predecessor = server(&root.path().join("old")).await;
    let successor = server(&root.path().join("new")).await;
    let id = "adopted-profiled".to_string();
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.args(["-c", "read line"]);
    let manager = predecessor.terminal_service.pty_manager();
    let _predecessor_output = manager.spawn_with_id(id.clone(), command, 80, 24).unwrap();
    let export = manager.export_session_off_runtime(&id).await.unwrap();
    let (master, snapshot) = export.into_parts();
    let adopter = successor.terminal_service.pty_manager();
    adopter.expect_transferred_owner(snapshot.clone()).unwrap();
    let output = adopter.adopt_transferred_session(master, snapshot).unwrap();

    let store = LaunchProfileStore::beside(&successor.remote_sessions_path);
    let launch = store
        .prepare(
            "claude",
            profile(&root.path().join("out"), false),
            Some(&capability()),
        )
        .unwrap();
    let secrets = PathBuf::from(&launch.args[1]);
    let stored = launch
        .commit(adopter.get_session(&id).unwrap().pid())
        .unwrap();
    successor.session_metadata.write().insert(
        id.clone(),
        StoredSessionMeta {
            created_at_unix_ms: None,
            launch_profile: Some(stored),
            pane_name: None,
            lineage: None,
            spawned_agent: None,
            client_request_id: "adopted".into(),
            machine_session: None,
            workspace_id: "profiled".into(),
            worktree: None,
            cwd: root.path().to_path_buf(),
            provider_claim: None,
            spawn_fingerprint: SpawnRequestFingerprint {
                workspace_id: "profiled".into(),
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
                provider_claim: None,
                startup: None,
                requested_session_id: None,
            },
            continuity_not_saved: false,
        },
    );
    let ended = successor
        .terminal_service
        .pump_adopted_output(id.clone(), output);
    let cleanup = successor
        .session_service
        .watch_adopted_launch_profile(id.clone(), ended)
        .expect("an adopted profiled pane is watched");
    assert!(secrets.exists());

    adopter.write_input(&id, b"\n").unwrap();

    tokio::time::timeout(WAIT, cleanup)
        .await
        .expect("the exit is observed")
        .unwrap();
    assert!(!secrets.exists());
}

fn spawned_meta(
    profile: Option<LaunchProfile>,
    parent: Option<&str>,
    agent: Option<&str>,
    name: Option<&str>,
) -> StoredSessionMeta {
    StoredSessionMeta {
        created_at_unix_ms: None,
        launch_profile: profile.map(|profile| {
            ferryx_daemon::daemon::launch_profiles::StoredLaunchProfile {
                record: "record".into(),
                profile,
            }
        }),
        pane_name: name.map(str::to_owned),
        lineage: parent.map(|parent| ferryx_agent_control_proto::Lineage {
            parent: parent.into(),
            depth: 1,
            name: name.map(str::to_owned),
        }),
        spawned_agent: agent.map(str::to_owned),
        client_request_id: "spawn".into(),
        machine_session: None,
        workspace_id: "ws".into(),
        worktree: None,
        cwd: PathBuf::from("/repo"),
        provider_claim: None,
        spawn_fingerprint: SpawnRequestFingerprint {
            workspace_id: "ws".into(),
            worktree: None,
            cwd: None,
            cols: 80,
            rows: 24,
            shell: None,
            provider_claim: None,
            startup: None,
            requested_session_id: None,
        },
        continuity_not_saved: false,
    }
}

fn role_profile(role: LaunchRole) -> LaunchProfile {
    let mut profile = ferryx_daemon::daemon::launch_profiles::vault_off();
    profile.role = role;
    profile
}

#[test]
fn a_parentless_profiled_agent_spawn_is_a_role_pane_with_its_name() {
    let role = ferryx_daemon::daemon::session_service::role_pane_of;
    let channel = spawned_meta(
        Some(role_profile(LaunchRole::Channel)),
        None,
        Some("claude"),
        Some("#ops"),
    );
    assert_eq!(
        role(&channel),
        Some(ferryx_agent_control_proto::RolePane {
            role: LaunchRole::Channel,
            name: Some("#ops".into()),
        })
    );
    let supervisor = spawned_meta(
        Some(role_profile(LaunchRole::Supervisor)),
        None,
        Some("claude"),
        None,
    );
    assert_eq!(
        role(&supervisor).map(|pane| pane.role),
        Some(LaunchRole::Supervisor)
    );
}

#[test]
fn a_pane_after_a_closed_supervisor_in_one_folder_never_guesses_its_chat() {
    let floor = ferryx_daemon::daemon::session_service::transcript_floor_of;
    let channel = spawned_meta(
        Some(role_profile(LaunchRole::Channel)),
        None,
        Some("claude"),
        Some("#ops"),
    );
    assert_eq!(floor(Some(&channel)), None);
    let mut shell = spawned_meta(None, None, None, None);
    shell.created_at_unix_ms = Some(5_000);
    assert_eq!(
        floor(Some(&shell)),
        Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(5))
    );
}

#[test]
fn a_child_a_shell_or_an_unprofiled_spawn_is_no_role_pane() {
    let role = ferryx_daemon::daemon::session_service::role_pane_of;
    // A child of a vault-off pane carries the vault-off profile, and still is no role pane.
    let child = spawned_meta(
        Some(ferryx_daemon::daemon::launch_profiles::vault_off()),
        Some("parent"),
        Some("claude"),
        Some("helper"),
    );
    assert_eq!(role(&child), None);
    let shell = spawned_meta(Some(role_profile(LaunchRole::Worker)), None, None, None);
    assert_eq!(role(&shell), None);
    let plain = spawned_meta(None, None, Some("claude"), None);
    assert_eq!(role(&plain), None);
}

/// D-A: no listing a person reads shows a pane the hub launched, whatever its role, nor a pane
/// such a pane started; a pane a person opened, a continued History chat (no role) and that
/// pane's own children stay listed.
#[test]
fn people_listings_leave_out_every_hub_pane_and_only_those() {
    use ferryx_daemon::daemon::session_service::shown_to_people;
    let mut records = std::collections::HashMap::new();
    for role in [
        LaunchRole::Supervisor,
        LaunchRole::Channel,
        LaunchRole::Worker,
        LaunchRole::Job,
    ] {
        let id = format!("{role:?}");
        records.insert(
            id.clone(),
            spawned_meta(Some(role_profile(role)), None, Some("claude"), Some("task")),
        );
        assert!(!shown_to_people(&records, &id), "a {role:?} pane is hidden");
    }
    records.insert(
        "helper".into(),
        spawned_meta(
            Some(ferryx_daemon::daemon::launch_profiles::vault_off()),
            Some("Worker"),
            Some("claude"),
            Some("helper"),
        ),
    );
    assert!(
        !shown_to_people(&records, "helper"),
        "a worker's helper is hidden with it"
    );
    records.insert(
        "opened".into(),
        spawned_meta(None, None, Some("claude"), None),
    );
    assert!(shown_to_people(&records, "opened"));
    records.insert(
        "opened-child".into(),
        spawned_meta(
            Some(ferryx_daemon::daemon::launch_profiles::vault_off()),
            Some("opened"),
            Some("claude"),
            Some("child"),
        ),
    );
    assert!(shown_to_people(&records, "opened-child"));
    assert!(
        shown_to_people(&records, "unknown"),
        "a pane without a record is an ordinary one"
    );
}

#[test]
fn stored_metadata_without_a_pane_name_still_decodes() {
    let mut value = serde_json::to_value(spawned_meta(
        Some(role_profile(LaunchRole::Job)),
        None,
        Some("codex"),
        Some("nightly"),
    ))
    .unwrap();
    assert_eq!(value["pane_name"], json!("nightly"));
    value.as_object_mut().unwrap().remove("pane_name");
    let decoded: StoredSessionMeta = serde_json::from_value(value).unwrap();
    assert_eq!(decoded.pane_name, None);
}
