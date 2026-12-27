use super::*;
use ferryx_daemon::{daemon::server::DaemonServer, remote::machine_protocol::*, scoped_contracts::Epoch};
use futures_util::FutureExt;
include!("wip_desktop_inventory_tests.rs");

#[test]
fn served_session_cwd_falls_back_when_the_stored_value_is_probe_output() {
    let poisoned = std::path::PathBuf::from("cwd|rtd info error: No such file or directory");
    assert_eq!(
        serveable_local_cwd(&poisoned, Some("/repo".to_string())),
        Some("/repo".to_string())
    );
    assert_eq!(serveable_local_cwd(&poisoned, None), None);
    // A plausible absolute cwd is served verbatim rather than replaced by the worktree path. The
    // path is built from the running platform's own root, because `Path::is_absolute` on Windows
    // requires a prefix: a POSIX-shaped `/repo/sub` is rooted but NOT absolute there, so falling
    // back to the worktree path is correct behavior this assertion would otherwise misread as a
    // defect in `serveable_local_cwd`.
    let worktree = if cfg!(windows) { r"C:\repo" } else { "/repo" };
    let nested = std::path::Path::new(worktree).join("sub");
    assert_eq!(
        serveable_local_cwd(&nested, Some(worktree.to_string())),
        Some(nested.to_string_lossy().into_owned())
    );
}

#[tokio::test]
async fn an_agent_the_daemon_saw_exit_is_no_longer_the_panes_agent() {
    // Given the process table sighted `claude` in a pane, then the pane's agent is `claude`;
    // when the daemon sees that process leave, then the pane has no agent (the retained frame
    // still carries the old name) and the release is reported.
    let root = tempfile::tempdir().unwrap();
    let owner = DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    );
    let service = owner.session_service.clone();
    let hub = service.agent_state_hub();
    let publish = |origin| {
        hub.publish_canonical(ferryx_daemon::daemon::agent_state::AgentState {
            session_id: "pty-agent".into(),
            state: "idle".into(),
            agent: Some("claude".into()),
            provider_session: None,
            detail: None,
            origin,
            outcome: None,
            kind: None,
        });
    };
    publish(ferryx_daemon::daemon::protocol::AgentStateOrigin::ProcessObserved);
    assert_eq!(
        service.session_agent_type("pty-agent").as_deref(),
        Some("claude")
    );
    assert!(!service.session_agent_released("pty-agent"));

    publish(ferryx_daemon::daemon::protocol::AgentStateOrigin::ProcessReleased);
    assert_eq!(service.session_agent_type("pty-agent"), None);
    assert!(service.session_agent_released("pty-agent"));
    drop(service);
    drop(owner);
}

#[cfg(target_os = "macos")]
#[path = "session_service_crash_tests.rs"]
mod crash;

#[cfg(unix)]
#[tokio::test]
async fn provider_resume_child() {
    let Some(root) = std::env::var_os("A09_PRIVATE_AGENT_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let owner = DaemonServer::new_with_paths(Some(root.join("config")), Some(root.join("auth")));
    let service = owner.session_service.clone();
    let workspace = service
        .workspace_service
        .register_machine(root.join("project").to_str().unwrap())
        .unwrap();
    let mut request = request(workspace);
    request.startup = Startup::AgentResume {
        agent_type: "omo".into(),
        provider_session: ferryx_daemon::daemon::protocol::AgentProviderSession {
            launcher: None,
            key: ferryx_daemon::daemon::protocol::AgentProviderSessionKey::SessionId,
            id: "existing-provider-id".into(),
            transcript_path: None,
        },
    };
    let result = std::panic::AssertUnwindSafe(async {
        let id = service.spawn_machine(request.clone(), "device".into(), "digest".into(), target(), Instant::now() + Duration::from_secs(10), Arc::new(|| Ok(()))).await.unwrap();
        let (mut bytes, mut output) = service.terminal_service.attach(&id).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !String::from_utf8_lossy(&bytes).contains("A09_ARGV:--session:existing-provider-id:END") {
                bytes.extend_from_slice(&output.recv().await.unwrap().bytes);
            }
        }).await.unwrap();
        let mut duplicate = request.clone(); duplicate.request_id = uuid::Uuid::new_v4().to_string();
        let duplicate = service.spawn_machine(duplicate, "other-device".into(), "other-digest".into(), target(), Instant::now() + Duration::from_secs(10), Arc::new(|| Ok(()))).await;
        assert_eq!(duplicate.unwrap_err(), "AGENT_SESSION_CONFLICT");
        assert_eq!(service.terminal_service.list_sessions(), vec![id]);
        let mut invalid = request.clone(); invalid.request_id = uuid::Uuid::new_v4().to_string();
        if let Startup::AgentResume { provider_session, .. } = &mut invalid.startup { provider_session.key = ferryx_daemon::daemon::protocol::AgentProviderSessionKey::ConversationId; }
        assert_eq!(service.spawn_machine(invalid, "device".into(), "invalid".into(), target(), Instant::now() + Duration::from_secs(10), Arc::new(|| Ok(()))).await.unwrap_err(), "AGENT_RESUME_INVALID");
        eprintln!("A09 provider: remote executable fixture consumed --session/existing-provider-id; transcript CWD verified; cross-device claim conflict; typed key rejected; no generated provider ID");
    }).catch_unwind().await;
    for id in service.terminal_service.list_sessions() {
        service.terminal_service.close_session(&id).await.unwrap();
        service.wait_machine_lifecycle(&id).await.unwrap();
    }
    drop(service);
    drop(owner);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn provider_resume_uses_only_remote_validated_identity() {
    use std::os::unix::fs::PermissionsExt;
    let root = tokio::task::spawn_blocking(|| {
        let root = tempfile::tempdir().unwrap();
        for path in ["project", "bin", "omo/sessions/project"] { std::fs::create_dir_all(root.path().join(path)).unwrap(); }
        let script = root.path().join("bin/omo");
        std::fs::write(&script, "#!/bin/sh\nprintf 'A09_ARGV:%s:%s:END\\n' \"$1\" \"$2\"\nexec /bin/cat\n").unwrap();
        std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(root.path().join("omo/sessions/project/fixture_existing-provider-id.jsonl"), serde_json::json!({"type":"session","id":"existing-provider-id","cwd":std::fs::canonicalize(root.path().join("project")).unwrap()}).to_string()).unwrap();
        root
    }).await.unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            concat!(module_path!(), "::provider_resume_child"),
            "--nocapture",
        ])
        .env("A09_PRIVATE_AGENT_ROOT", root.path())
        .env("OMO_CODING_AGENT_DIR", root.path().join("omo"))
        .env("HOME", root.path())
        .env("SHELL", "/bin/sh")
        .env(
            "PATH",
            std::env::join_paths([
                root.path().join("bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
            ])
            .unwrap(),
        )
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(30), child.wait()).await;
    if result.is_err() {
        child.kill().await.unwrap();
        child.wait().await.unwrap();
    }
    tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
        .await
        .unwrap();
    assert!(result.unwrap().unwrap().success());
    eprintln!("A09 provider fixture cleanup: private child waited; PTY lifecycle joined; private executable/transcript/root removed");
}

/// The conversation id both store files below name; the pane's own session id is unrelated.
#[cfg(unix)]
const PATH_PROBE_ID: &str = "7c1d2e3f-4a5b-4c6d-8e9f-0a1b2c3d4e5f";
/// A conversation kept in the home directory's omo store, not under an override.
#[cfg(unix)]
const HOME_STORE_ID: &str = "01a221fd-9b70-7170-860b-44b73e550dd3";

/// Clause 12 of the identity plan: on an `mhc`-owned pane a path-bearing report is admitted only
/// after the path is stripped and the id is proven against the pane's own cwd, so the claimed path
/// never decides anything. The decoy is readable and sits inside a real store root, but its header
/// names a different project: an implementation that opened it would answer `AGENT_CWD_MISMATCH`
/// instead of admitting, while the stripped one resolves `fixture_<id>.jsonl` and admits.
#[cfg(unix)]
#[tokio::test]
async fn an_mhc_owned_pane_never_opens_the_path_a_report_claims() {
    let root = tokio::task::spawn_blocking(|| {
        let root = tempfile::tempdir().unwrap();
        for path in ["project", "elsewhere", "omo/sessions/project", "bin"] {
            std::fs::create_dir_all(root.path().join(path)).unwrap();
        }
        let project = std::fs::canonicalize(root.path().join("project")).unwrap();
        let elsewhere = std::fs::canonicalize(root.path().join("elsewhere")).unwrap();
        let store = root.path().join("omo/sessions/project");
        for (name, cwd) in [
            (format!("fixture_{PATH_PROBE_ID}.jsonl"), project),
            (format!("{PATH_PROBE_ID}.jsonl"), elsewhere),
        ] {
            std::fs::write(
                store.join(name),
                serde_json::json!({"type":"session","id":PATH_PROBE_ID,"cwd":cwd}).to_string(),
            )
            .unwrap();
        }
        root
    })
    .await
    .unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            concat!(module_path!(), "::path_bearing_report_child"),
            "--nocapture",
        ])
        .env("MHC_OWNED_PATH_PROBE_ROOT", root.path())
        .env("OMO_CODING_AGENT_DIR", root.path().join("omo"))
        .env("HOME", root.path())
        .env("SHELL", "/bin/sh")
        .env(
            "PATH",
            std::env::join_paths(["/usr/bin", "/bin", "/usr/sbin", "/sbin"]).unwrap(),
        )
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(60), child.wait()).await;
    if result.is_err() {
        child.kill().await.unwrap();
        child.wait().await.unwrap();
    }
    tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
        .await
        .unwrap();
    assert!(result.unwrap().unwrap().success());
}

/// Child half of the probe above, in its own process so `HOME` and the store overrides cannot
/// reach a concurrent test.
#[cfg(unix)]
#[tokio::test]
async fn path_bearing_report_child() {
    let Some(root) = std::env::var_os("MHC_OWNED_PATH_PROBE_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let owner = DaemonServer::new_with_paths(Some(root.join("config")), Some(root.join("auth")));
    let service = owner.session_service.clone();
    let workspace = service
        .workspace_service
        .register_machine(root.join("project").to_str().unwrap())
        .unwrap();
    service.set_test_shell_command(ferryx_daemon::support::mhc_command(&root.join("bin")));
    let target = target();
    let id = service
        .spawn_machine(
            request(workspace),
            "device".into(),
            "digest".into(),
            target.clone(),
            std::time::Instant::now() + Duration::from_secs(30),
            Arc::new(|| Ok(())),
        )
        .await
        .expect("the pane spawns");
    assert_eq!(id, target.session_id);
    ferryx_daemon::support::await_mhc_running(&owner, &id).await;
    let report = ferryx_daemon::daemon::protocol::AgentStateReport {
        session_id: id.clone(),
        state: "idle".into(),
        agent: Some("omo".into()),
        detail: None,
        model: None,
        provider_session: Some(ferryx_daemon::daemon::protocol::AgentProviderSession {
            launcher: Some(ferryx_daemon::daemon::protocol::AgentLauncher::Mhc),
            key: ferryx_daemon::daemon::protocol::AgentProviderSessionKey::SessionId,
            id: PATH_PROBE_ID.into(),
            transcript_path: Some(
                root.join(format!("omo/sessions/project/{PATH_PROBE_ID}.jsonl"))
                    .to_str()
                    .unwrap()
                    .into(),
            ),
        }),
        files: None,
        last_action: None,
        degraded_policy_reason: None,
    };
    let discovered = ferryx_daemon::daemon::protocol::AgentStateReport {
        agent: Some("maho".into()),
        provider_session: Some(ferryx_daemon::daemon::protocol::AgentProviderSession {
            launcher: None,
            key: ferryx_daemon::daemon::protocol::AgentProviderSessionKey::SessionId,
            id: HOME_STORE_ID.into(),
            transcript_path: None,
        }),
        ..report.clone()
    };
    // After a daemon replacement the launch arguments may be all there is: the pane answers with
    // that id and records nothing.
    let hinted = service
        .validate_machine_agent_report(target.clone(), report.clone(), true)
        .await
        .expect("a pane with no known conversation takes the one it was started with");
    assert_eq!(
        hinted.provider_session.map(|provider| provider.id),
        Some(PATH_PROBE_ID.to_string())
    );
    let recorded = |id: &str| {
        let metadata = service.session_metadata.read();
        let session = metadata[id].machine_session.as_ref().unwrap();
        session.provider_session.clone().map(|provider| provider.id)
    };
    assert_eq!(recorded(&id), None);
    let admitted = service
        .validate_machine_agent_report(target.clone(), report.clone(), false)
        .await
        .expect("an mhc-owned pane admits the report");
    assert_eq!(admitted.agent_type.as_deref(), Some("omo"));
    let provider = admitted.provider_session.expect("the provider is kept");
    assert_eq!(provider.id, PATH_PROBE_ID);
    assert_eq!(
        provider.launcher,
        Some(ferryx_daemon::daemon::protocol::AgentLauncher::Mhc)
    );
    assert!(
        provider.transcript_path.is_none(),
        "the reported path must not survive admission on an mhc-owned pane"
    );
    // What the foreground observer reports after a handover: maho, no launcher, and a conversation
    // that lives in the user's own omo store.
    let store = root.join(".omo/sessions/project");
    std::fs::create_dir_all(&store).unwrap();
    let project = std::fs::canonicalize(root.join("project")).unwrap();
    std::fs::write(
        store.join(format!("fixture_{HOME_STORE_ID}.jsonl")),
        serde_json::json!({"type":"session","id":HOME_STORE_ID,"cwd":project}).to_string(),
    )
    .unwrap();
    let admitted = service
        .validate_machine_agent_report(target.clone(), discovered, false)
        .await
        .expect("the pane's mhc owner opens the omo store to a discovered maho conversation");
    assert_eq!(
        admitted.provider_session.map(|provider| provider.id),
        Some(HOME_STORE_ID.to_string())
    );
    // The agent moved on from the conversation it was started with; the arguments still name it.
    let kept = service
        .validate_machine_agent_report(target, report, true)
        .await
        .expect("the launch arguments never cause a refusal");
    assert_eq!(
        kept.provider_session.map(|provider| provider.id),
        Some(HOME_STORE_ID.to_string())
    );
    assert_eq!(recorded(&id).as_deref(), Some(HOME_STORE_ID));
    for id in service.terminal_service.list_sessions() {
        service.terminal_service.close_session(&id).await.unwrap();
        service.wait_machine_lifecycle(&id).await.unwrap();
    }
    drop(service);
    drop(owner);
}

/// Clause 12 companion: only an `mhc` owner justifies a path. The same report on a pane whose
/// process the walk cannot call `mhc` keeps the refusal, so the fix is never a blanket pass-through.
#[cfg(unix)]
#[tokio::test]
async fn path_bearing_report_on_a_non_mhc_owner_is_refused() {
    let (_root, owner, request) = fixture().await;
    let service = owner.session_service.clone();
    // A plain shell as the pane's PTY root, so the owner walk has nothing agent-shaped to find.
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.arg("-c");
    command.arg("sleep 60");
    service.set_test_shell_command(command);
    let target = target();
    let id = service
        .spawn_machine(
            request,
            "device".into(),
            "digest".into(),
            target.clone(),
            std::time::Instant::now() + Duration::from_secs(30),
            Arc::new(|| Ok(())),
        )
        .await
        .expect("the pane spawns");
    assert_eq!(id, target.session_id);
    let pid = service
        .terminal_service
        .get_session(&id)
        .and_then(|session| session.pid())
        .expect("the pane has a process");
    let owner_proof = ferryx_scope::agent_discovery::prove_pane_owner(pid);
    assert!(
        !matches!(owner_proof, ferryx_daemon::agent_detect::OwnerProof::Mhc),
        "this pane must not be owned by mhc for the refusal to be the thing under test"
    );
    let report = ferryx_daemon::daemon::protocol::AgentStateReport {
        session_id: id.clone(),
        state: "idle".into(),
        agent: Some("omo".into()),
        detail: None,
        model: None,
        provider_session: Some(ferryx_daemon::daemon::protocol::AgentProviderSession {
            launcher: Some(ferryx_daemon::daemon::protocol::AgentLauncher::Mhc),
            key: ferryx_daemon::daemon::protocol::AgentProviderSessionKey::SessionId,
            id: PATH_PROBE_ID.into(),
            transcript_path: Some("/home/u/.omo/agent/sessions/p/decoy.jsonl".into()),
        }),
        files: None,
        last_action: None,
        degraded_policy_reason: None,
    };
    assert_eq!(
        service
            .validate_machine_agent_report(target, report, false)
            .await
            .unwrap_err(),
        "AGENT_RESUME_INVALID",
        "a path on a pane no `mhc` owns is refused, never stripped and admitted"
    );
    service.terminal_service.close_session(&id).await.unwrap();
    service.wait_machine_lifecycle(&id).await.unwrap();
}

fn request(workspace: String) -> CreateSessionRequest {
    CreateSessionRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        workspace_id: workspace,
        worktree: None,
        worktree_path: None,
        cols: 80,
        rows: 24,
        inherit_from_session_id: None,
        cwd_relative: None,
        startup: Startup::Shell,
        shell: None,
    }
}

#[test]
fn fork_create_row_omits_source_provider_session_and_resume_keeps_it() {
    let source = ferryx_daemon::daemon::protocol::AgentProviderSession {
        launcher: None,
        key: ferryx_daemon::daemon::protocol::AgentProviderSessionKey::SessionId,
        id: "source-provider".into(),
        transcript_path: None,
    };
    let fork = Startup::AgentContinue {
        agent_type: "claude".into(),
        provider_session: source.clone(),
        mode: ferryx_daemon::daemon::protocol::ContinueMode::Fork,
    };
    let resume = Startup::AgentResume {
        agent_type: "claude".into(),
        provider_session: source.clone(),
    };
    let continue_resume = Startup::AgentContinue {
        agent_type: "codex".into(),
        provider_session: source.clone(),
        mode: ferryx_daemon::daemon::protocol::ContinueMode::Resume,
    };
    // This is the provider_session written onto the machine createSession journal row.
    assert_eq!(
        super::published_create_provider_session_for_startup(&fork),
        None
    );
    assert_eq!(
        super::published_create_provider_session_for_startup(&resume),
        Some(source.clone())
    );
    assert_eq!(
        super::published_create_provider_session_for_startup(&continue_resume),
        Some(source)
    );
}

fn target() -> RemoteTerminalTarget {
    RemoteTerminalTarget {
        machine_id: "private-machine".into(),
        daemon_epoch: Epoch(123),
        session_id: uuid::Uuid::new_v4().to_string(),
    }
}
async fn fixture() -> (tempfile::TempDir, DaemonServer, CreateSessionRequest) {
    tokio::task::spawn_blocking(|| {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("project")).unwrap();
        let owner = DaemonServer::new_with_paths(
            Some(root.path().join("config")),
            Some(root.path().join("auth")),
        );
        let workspace = owner
            .session_service
            .workspace_service
            .register_machine(root.path().join("project").to_str().unwrap())
            .unwrap();
        (root, owner, request(workspace))
    })
    .await
    .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn a_session_the_keeper_recovered_blocks_a_duplicate_requested_id() {
    // A keeper pane recovered on this boot exists in the durable table only: no router entry and no
    // metadata. The ownership guard must still refuse its id, because two panes under one id share
    // one broker principal and revoking either would strip the other's capability.
    let (root, owner, template) = fixture().await;
    let service = owner.session_service.clone();
    let dir = tempfile::tempdir().unwrap();
    let store = ferryx_daemon::daemon::keeper_session::OwnershipStore::in_runtime_dir(dir.path());
    let recovered = uuid::Uuid::new_v4().to_string();
    store
        .record(ferryx_daemon::daemon::keeper_session::OwnershipRecord {
            session_id: recovered.clone(),
            owner: ferryx_daemon::daemon::keeper_session::SessionOwner::Keeper,
            epoch: 7,
            cols: 80,
            rows: 24,
            pid: 4242,
            process_start_time: None,
            generation: Some("1.0.0".into()),
            created_at: 1,
            checkpoint_offset: 0,
            vault_principal: Some("ferryx::recovered".into()),
        })
        .unwrap();
    let ownership = std::sync::Arc::new(ferryx_daemon::daemon::keeper_session::KeeperOwnership::new(
        store,
        ferryx_daemon::daemon::keeper_session::CheckpointCadence::default(),
    ));
    let keeper = std::sync::Arc::new(ferryx_daemon::daemon::keeper_session::KeeperRuntime::new(
        ferryx_daemon::daemon::keeper_session::KeeperSessionHost::new(dir.path()),
        ownership,
    ));
    service.terminal_service.install_keeper(keeper);
    assert!(
        !service.terminal_service.keeper_serves(&recovered),
        "the fixture must reproduce the recovered state: a durable record with no pump yet, \
         which is exactly what the routing predicate cannot see"
    );
    assert!(
        service.terminal_service.keeper_holds(&recovered),
        "but the durable ownership test must see it"
    );

    let mut request = template.clone();
    request.request_id = uuid::Uuid::new_v4().to_string();
    let mut target = target();
    target.session_id = recovered.clone();
    let error = service
        .spawn_machine(
            request,
            "device".into(),
            "digest".into(),
            target,
            Instant::now() + Duration::from_secs(10),
            Arc::new(|| Ok(())),
        )
        .await
        .expect_err("a recovered keeper session's id is already owned");
    assert!(
        error.contains("REQUEST_CONFLICT"),
        "the refusal must be the ownership conflict, not a spawn failure: {error}"
    );
    drop(root);
}

/// After a daemon replacement the launch arguments may be all this daemon learned about a pane.
#[tokio::test]
async fn a_launch_argument_conversation_titles_no_other_row_and_is_not_resumed_twice() {
    use ferryx_daemon::daemon::protocol::{
        AgentProviderSession, AgentProviderSessionKey, AgentStateOrigin, ContinueMode,
        TerminalStartup,
    };
    let (_root, owner, request) = fixture().await;
    let service = owner.session_service.clone();
    let id = service
        .spawn_machine(
            request,
            "device".into(),
            "digest".into(),
            target(),
            Instant::now() + Duration::from_secs(10),
            Arc::new(|| Ok(())),
        )
        .await
        .unwrap();
    let provider = |id: &str| AgentProviderSession {
        launcher: None,
        key: AgentProviderSessionKey::SessionId,
        id: id.into(),
        transcript_path: None,
    };
    let hub = service.agent_state_hub();
    assert!(hub.publish_launch_argv(
        ferryx_daemon::daemon::agent_state::AgentState {
            session_id: id.clone(),
            state: "idle".into(),
            agent: Some("claude".into()),
            provider_session: Some(provider("started")),
            detail: None,
            origin: AgentStateOrigin::ProcessDiscovered,
            outcome: None,
            kind: None,
        },
        None,
    ));

    let mut row = service.session_metadata.read()[&id]
        .machine_session
        .clone()
        .unwrap();
    assert_eq!(
        service.thread_title_provider(&row),
        Some(provider("started"))
    );
    // The journal knows the conversation the agent switched to.
    row.provider_session = Some(provider("switched"));
    assert_eq!(
        service.thread_title_provider(&row),
        Some(provider("switched"))
    );

    let resume = |conversation: &str| {
        service.refuse_unsafe_continue(Some(&TerminalStartup::AgentContinue {
            agent_type: "claude".into(),
            provider_session: provider(conversation),
            mode: ContinueMode::Resume,
        }))
    };
    assert!(matches!(
        resume("started"),
        Err(SpawnError::ContinueConflict { existing_session_id }) if existing_session_id == id
    ));
    assert!(resume("switched").is_ok());
    // The agent left; its shell still runs.
    hub.release_foreground(&id);
    assert!(resume("started").is_ok());

    service.terminal_service.close_session(&id).await.unwrap();
    service.wait_machine_lifecycle(&id).await.unwrap();
}

#[tokio::test]
async fn a_close_names_its_target_by_the_issued_epoch_and_never_by_the_serving_one() {
    // A target keeps the epoch it was issued under, while the daemon serving it after a rolling
    // handover has another. `close_machine` compared the two and refused a live session as
    // SESSION_EXPIRED, so the shell stayed alive and unregisterProject reported PROJECT_BUSY until
    // someone typed `exit` into it. The serving epoch is no longer an input: a close with the
    // issued epoch ends the session, and any other epoch is stale.
    let (root, owner, request) = fixture().await;
    let service = owner.session_service.clone();
    let issued = target();
    let successor = Epoch(issued.daemon_epoch.0 + 1);
    let id = service
        .spawn_machine(
            request,
            "device".into(),
            "digest".into(),
            issued.clone(),
            Instant::now() + Duration::from_secs(10),
            Arc::new(|| Ok(())),
        )
        .await
        .unwrap();
    let pty = service.terminal_service.get_session(&id).unwrap();
    let close = |request: &'static str, expected_epoch: Epoch| {
        ferryx_daemon::daemon::session_service::MachineClose {
            device: "device",
            request,
            digest: request,
            id: &id,
            expected_epoch,
            check: Arc::new(|| Ok(())),
        }
    };

    // A successor generation's epoch is stale for the target, and refused before any intent.
    let stale = service.close_machine(close("close-stale", successor)).await;
    assert_eq!(stale.unwrap_err(), "STALE_EPOCH");
    assert!(service
        .workspace_service
        .journal
        .reconcile("device", "close-stale")
        .unwrap()
        .is_none());
    assert!(matches!(pty.state(), PtySessionState::Running));

    service
        .close_machine(close("close-issued", issued.daemon_epoch))
        .await
        .expect("a close with the issued epoch ends the session");
    assert!(pty.is_reaped(), "the close ended the process");
    assert!(!service.terminal_service.list_sessions().contains(&id));
    let record = service
        .workspace_service
        .journal
        .session(&id)
        .unwrap()
        .unwrap();
    assert!(
        !record.session.running && record.exit.is_some(),
        "the journal records the exit"
    );
    let Operation::Completed { .. } = service
        .workspace_service
        .journal
        .reconcile("device", "close-issued")
        .unwrap()
        .unwrap()
        .operation
    else {
        panic!("the close is journaled as completed, not left pending or unknown");
    };
    drop(service);
    drop(owner);
    tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
        .await
        .unwrap();
}

/// The SSH machine's shell setting reaches the target's daemon in `shell`, and the pane runs that
/// program instead of the host's default shell.
#[cfg(unix)]
#[tokio::test]
async fn a_machine_create_with_a_shell_runs_that_program() {
    use std::os::unix::fs::PermissionsExt;
    let (root, owner, mut request) = fixture().await;
    let service = owner.session_service.clone();
    let program = root.path().join("chosen shell");
    std::fs::write(
        &program,
        "#!/bin/sh\nprintf 'CHOSEN-%s\\n' SHELL\nexec cat\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    request.shell = Some(program.to_string_lossy().into_owned());
    let id = service
        .spawn_machine(
            request,
            "device".into(),
            "digest".into(),
            target(),
            Instant::now() + Duration::from_secs(10),
            Arc::new(|| Ok(())),
        )
        .await
        .expect("the pane spawns with the chosen shell");
    let (mut output, mut events) = service.terminal_service.attach(&id).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !String::from_utf8_lossy(&output).contains("CHOSEN-SHELL") {
            match events.recv().await {
                Ok(chunk) => output.extend_from_slice(&chunk.bytes),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(error) => panic!("pane output ended: {error}"),
            }
        }
    })
    .await
    .expect("the pane runs the shell the request named");
    service.terminal_service.close_session(&id).await.unwrap();
    service.wait_machine_lifecycle(&id).await.unwrap();
    drop(service);
    drop(owner);
    tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
        .await
        .unwrap();
}

/// Serves a real keeper from a private runtime directory and installs it on `service`, with the
/// durable flag still naming the keeper as the owner of new sessions, as an older build left it.
#[cfg(unix)]
fn install_real_keeper(
    service: &DaemonSessionService,
    name: &str,
) -> (
    tempfile::TempDir,
    Arc<ferryx_daemon::daemon::keeper_session::KeeperRuntime>,
) {
    let dir = tempfile::tempdir().unwrap();
    let uid = unsafe { libc::getuid() };
    let endpoint = ferryx_ptykeeper::endpoint::Endpoint::new(dir.path(), uid).expect("endpoint");
    let listener = endpoint.bind().expect("bind the keeper socket");
    let server = Arc::new(ferryx_ptykeeper::keeper::Keeper::with_default_budget(name));
    let state = Arc::new(ferryx_ptykeeper::server::ServerState::new(server, uid));
    std::thread::spawn(move || ferryx_ptykeeper::server::serve(listener, state, endpoint));
    let store = ferryx_daemon::daemon::keeper_session::OwnershipStore::in_runtime_dir(dir.path());
    store
        .set_keeper_enabled(true)
        .expect("route new sessions to the keeper");
    let keeper = Arc::new(ferryx_daemon::daemon::keeper_session::KeeperRuntime::new(
        ferryx_daemon::daemon::keeper_session::KeeperSessionHost::new(dir.path()),
        Arc::new(ferryx_daemon::daemon::keeper_session::KeeperOwnership::new(
            store,
            ferryx_daemon::daemon::keeper_session::CheckpointCadence::default(),
        )),
    ));
    service.terminal_service.install_keeper(Arc::clone(&keeper));
    (dir, keeper)
}

/// Gives `service` a peer's session as an earlier build's keeper spawn left it: the keeper holds
/// the shell, this daemon pumps its output, and the journal and the session metadata carry the
/// peer's record. A daemon no longer spawns on the keeper, so a session an earlier build spawned
/// there is the only keeper session a peer can hold.
#[cfg(unix)]
async fn recover_keeper_session(
    service: &DaemonSessionService,
    keeper: &Arc<ferryx_daemon::daemon::keeper_session::KeeperRuntime>,
    request: &CreateSessionRequest,
    issued: &RemoteTerminalTarget,
) -> String {
    let id = issued.session_id.clone();
    let spec = ferryx_daemon::daemon::keeper_session::KeeperSpawnSpec {
        session_id: id.clone(),
        argv: vec!["/bin/sh".into(), "-c".into(), "exec cat".into()],
        env: Vec::new(),
        cwd: None,
        cols: 80,
        rows: 24,
        request_id: format!("{id}-spawn"),
    };
    let spawner = Arc::clone(keeper);
    let (_record, output) = tokio::task::spawn_blocking(move || spawner.spawn(&spec))
        .await
        .unwrap()
        .expect("the keeper spawns the shell");
    service
        .terminal_service
        .pump_keeper_output(&id, output, false);
    let session = ferryx_daemon::remote::machine_protocol::Session {
        title: None,
        agent_type: None,
        target: issued.clone(),
        workspace_id: request.workspace_id.clone(),
        worktree: None,
        cwd: "/".into(),
        cols: 80,
        rows: 24,
        running: true,
        provider_session: None,
        start_sequence: Epoch(0),
        end_sequence: Epoch(0),
        pid: None,
        thread_title: None,
        foreground: None,
        launch_provider_session: None,
    };
    service
        .workspace_service
        .journal
        .save_session(ferryx_daemon::remote::machine_operation_journal::MachineSession {
            creator_device: "device".into(),
            session: session.clone(),
            exit: None,
            agent_stamps: None,
        })
        .expect("journal the peer's session");
    service.session_metadata.write().insert(
        id.clone(),
        ferryx_daemon::daemon::session_service::StoredSessionMeta {
            lineage: None,
            spawned_agent: None,
            client_request_id: request.request_id.clone(),
            machine_session: Some(session),
            workspace_id: request.workspace_id.clone(),
            worktree: None,
            cwd: std::path::PathBuf::from("/"),
            provider_claim: None,
            spawn_fingerprint: ferryx_daemon::daemon::session_service::SpawnRequestFingerprint {
                requested_session_id: Some(id.clone()),
                workspace_id: request.workspace_id.clone(),
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
                provider_claim: None,
                startup: None,
            },
        },
    );
    assert!(
        service.terminal_service.keeper_serves(&id),
        "the keeper must serve the session for this case to mean anything"
    );
    assert!(
        service.terminal_service.get_session(&id).is_none(),
        "no direct PtySession backs it"
    );
    id
}

#[cfg(unix)]
#[tokio::test]
async fn a_spawn_beside_a_routing_keeper_is_daemon_owned_and_survives_a_handover() {
    // The durable flag still names the keeper and a live keeper answers on this runtime's socket,
    // exactly what an older build leaves behind. The spawn must still open its master in this
    // daemon, because only a daemon-held master moves to the successor in a rolling handover.
    let (root, owner, request) = fixture().await;
    let service = owner.session_service.clone();
    let (_keeper_dir, keeper) = install_real_keeper(&service, "daemon-owned-spawn-test");
    let issued = target();
    let id = service
        .spawn_machine(
            request,
            "device".into(),
            "digest".into(),
            issued.clone(),
            Instant::now() + Duration::from_secs(10),
            Arc::new(|| Ok(())),
        )
        .await
        .expect("the daemon spawns the shell");
    assert!(
        !service.terminal_service.keeper_serves(&id),
        "no spawn goes to the keeper"
    );
    assert!(keeper.status(&id).is_none(), "the keeper never saw it");
    let pid = service
        .terminal_service
        .get_session(&id)
        .expect("the daemon holds the master")
        .pid()
        .expect("shell pid");

    let (config, auth) = (root.path().join("config"), root.path().join("auth"));
    let successor =
        tokio::task::spawn_blocking(move || DaemonServer::new_with_paths(Some(config), Some(auth)))
            .await
            .unwrap();
    let export = service
        .terminal_service
        .pty_manager()
        .export_session_off_runtime(&id)
        .await
        .expect("export the live PTY");
    let (master, snapshot) = export.into_parts();
    let adopter = successor.session_service.terminal_service.pty_manager();
    adopter
        .expect_transferred_owner(snapshot.clone())
        .expect("predecessor identity");
    let mut output = adopter
        .adopt_transferred_session(master, snapshot)
        .expect("the successor adopts the PTY");

    let adopted = adopter.get_session(&id).expect("the successor holds it");
    assert_eq!(adopted.pid(), Some(pid), "the same shell, not a new one");
    assert_eq!(
        unsafe { libc::kill(pid as libc::pid_t, 0) },
        0,
        "the shell (pid {pid}) survived the handover"
    );
    // The echo of the typed line cannot contain the marker; only the shell's own output can.
    adopter
        .write_input(&id, b"echo moved-$((40+2))\n")
        .expect("the successor writes to the adopted master");
    let mut seen = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(chunk) = output.recv().await {
            seen.extend_from_slice(&chunk);
            if seen.windows(8).any(|window| window == b"moved-42") {
                return;
            }
        }
        panic!(
            "the adopted output ended before the marker: {}",
            String::from_utf8_lossy(&seen)
        );
    })
    .await
    .expect("the adopted shell answers through the successor");

    tokio::time::timeout(Duration::from_secs(30), adopter.close_session(&id))
        .await
        .expect("close is bounded")
        .expect("the successor closes the adopted session");
    drop(successor);
    drop(service);
    drop(owner);
    tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
        .await
        .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_paired_close_of_a_keeper_session_completes_and_ends_its_shell() {
    // A recovered keeper session has no `PtySession`, and `close_machine` answered
    // OPERATION_OUTCOME_UNKNOWN for it, so every relay run leaked its shell. Driven end to end with
    // a real keeper: the close must settle as completed, inside the 10 s lifecycle bound, and only
    // once the keeper has killed and reaped the shell.
    let (root, owner, request) = fixture().await;
    let service = owner.session_service.clone();
    let (_keeper_dir, keeper) = install_real_keeper(&service, "paired-close-test");

    let issued = target();
    let id = recover_keeper_session(&service, &keeper, &request, &issued).await;
    let pid = keeper
        .status(&id)
        .expect("the keeper reports the session")
        .pid;

    tokio::time::timeout(
        Duration::from_secs(30),
        service.close_machine(ferryx_daemon::daemon::session_service::MachineClose {
            device: "device",
            request: "close-keeper",
            digest: "close-keeper",
            id: &id,
            expected_epoch: issued.daemon_epoch,
            check: Arc::new(|| Ok(())),
        }),
    )
    .await
    .expect("close_machine settles")
    .expect("a paired close of a keeper session succeeds");

    assert!(
        !service.terminal_service.keeper_serves(&id),
        "the keeper no longer serves it"
    );
    assert!(keeper.status(&id).is_none());
    let probe = unsafe { libc::kill(pid as libc::pid_t, 0) };
    assert_eq!(
        (probe, std::io::Error::last_os_error().raw_os_error()),
        (-1, Some(libc::ESRCH)),
        "the shell (pid {pid}) is gone"
    );
    let record = service
        .workspace_service
        .journal
        .session(&id)
        .unwrap()
        .unwrap();
    assert!(
        !record.session.running && record.exit.is_some(),
        "the journal records the exit"
    );
    let Operation::Completed { .. } = service
        .workspace_service
        .journal
        .reconcile("device", "close-keeper")
        .unwrap()
        .unwrap()
        .operation
    else {
        panic!("the close is journaled as completed, not left pending or unknown");
    };
    drop(service);
    drop(owner);
    tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
        .await
        .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_keeper_held_session_details_as_running_and_admits_attach() {
    // `machine_detail` asked only the direct PTY map, so every recovered keeper pane detailed as
    // Expired while `close_machine` treated it as live: a peer could end a session it could not
    // read. Detail, attach admission and close now share one liveness predicate.
    let (root, owner, request) = fixture().await;
    let service = owner.session_service.clone();
    let (_keeper_dir, keeper) = install_real_keeper(&service, "keeper-detail-test");
    let issued = target();
    let id = recover_keeper_session(&service, &keeper, &request, &issued).await;

    match service.machine_detail(&id, issued.daemon_epoch).unwrap() {
        SessionDetail::Running { session } => {
            assert_eq!(session.target, issued);
            assert!(session.running);
            assert_eq!(
                (session.cols, session.rows),
                (80, 24),
                "geometry from the keeper's record"
            );
        }
        other => panic!("a keeper-held session must detail as running, got {other:?}"),
    }
    let admitted = service
        .validate_machine_target(&issued)
        .await
        .expect("attach admits the session detail reports as running");
    assert_eq!(admitted.target, issued);

    tokio::time::timeout(
        Duration::from_secs(30),
        service.close_machine(ferryx_daemon::daemon::session_service::MachineClose {
            device: "device",
            request: "close-keeper-detail",
            digest: "close-keeper-detail",
            id: &id,
            expected_epoch: issued.daemon_epoch,
            check: Arc::new(|| Ok(())),
        }),
    )
    .await
    .expect("close_machine settles")
    .expect("the session detail reported as running is closable");
    assert!(keeper.status(&id).is_none());
    assert!(
        matches!(
            service.machine_detail(&id, issued.daemon_epoch).unwrap(),
            SessionDetail::Exited { .. }
        ),
        "a closed keeper session details as exited"
    );
    drop(service);
    drop(owner);
    tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
        .await
        .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_session_adopted_across_a_rolling_handover_details_as_running() {
    // A rolling handover moves the PTY to a successor serving under a later epoch, while the
    // target keeps the epoch it was issued under. `machine_detail` compared the two and answered
    // Expired for a session the successor runs and `close_machine` lets it end.
    let (root, owner, request) = fixture().await;
    let issued = target();
    let id = owner
        .session_service
        .spawn_machine(
            request,
            "device".into(),
            "digest".into(),
            issued.clone(),
            Instant::now() + Duration::from_secs(10),
            Arc::new(|| Ok(())),
        )
        .await
        .unwrap();
    let (config, auth) = (root.path().join("config"), root.path().join("auth"));
    let successor =
        tokio::task::spawn_blocking(move || DaemonServer::new_with_paths(Some(config), Some(auth)))
            .await
            .unwrap();
    let serving = Epoch(issued.daemon_epoch.0 + 1);
    assert!(
        matches!(
            successor
                .session_service
                .machine_detail(&id, serving)
                .unwrap(),
            SessionDetail::Expired { .. }
        ),
        "before the PTY moves, the successor runs nothing for it"
    );

    let export = owner
        .session_service
        .terminal_service
        .pty_manager()
        .export_session_off_runtime(&id)
        .await
        .expect("export the live PTY");
    let (master, snapshot) = export.into_parts();
    let adopter = successor.session_service.terminal_service.pty_manager();
    adopter
        .expect_transferred_owner(snapshot.clone())
        .expect("predecessor identity");
    // Held to the end: a dropped receiver ends the adopted reader and with it the session.
    let _output = adopter
        .adopt_transferred_session(master, snapshot)
        .expect("the successor adopts the PTY");

    match successor
        .session_service
        .machine_detail(&id, serving)
        .unwrap()
    {
        SessionDetail::Running { session } => {
            assert_eq!(
                session.target, issued,
                "the target keeps the epoch it was issued under"
            );
            assert_eq!((session.cols, session.rows), (80, 24));
        }
        other => panic!("an adopted live session must detail as running, got {other:?}"),
    }

    // The predecessor lets its copy go. That ends its watch over the session, not the session.
    let mut ended = owner
        .session_service
        .machine_lifecycles
        .lock()
        .get(&id)
        .cloned()
        .expect("the predecessor watches the session it spawned");
    owner
        .session_service
        .terminal_service
        .pty_manager()
        .relinquish_transferred_session(&id)
        .await
        .expect("the predecessor lets the transferred session go");
    tokio::time::timeout(Duration::from_secs(10), ended.wait_for(|done| *done))
        .await
        .expect("the predecessor's watch ends")
        .expect("the watch reports its end");
    let mut record = owner
        .session_service
        .workspace_service
        .journal
        .session(&id)
        .unwrap()
        .unwrap();
    assert!(record.exit.is_none(), "a handover recorded an exit");
    assert!(record.session.running);

    // What an earlier build recorded at that point is undone, for detail and in the journal.
    record.session.running = false;
    record.exit = Some(ExitMetadata {
        code: None,
        signal: None,
    });
    let journal = &successor.session_service.workspace_service.journal;
    journal.save_session(record).unwrap();
    let detail = successor
        .session_service
        .machine_detail(&id, serving)
        .unwrap();
    assert!(
        matches!(&detail, SessionDetail::Running { session } if session.running),
        "{detail:?}"
    );
    assert!(journal.session(&id).unwrap().unwrap().exit.is_none());
    drop(successor);
    drop(owner);
    tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn queued_revocation_rechecks_before_journal_or_pty() {
    let (root, owner, request) = fixture().await;
    let service = owner.session_service.clone();
    let held = service.spawn_lock.clone().lock_owned().await;
    let (queued, observed) = tokio::sync::oneshot::channel();
    let queued = Mutex::new(Some(queued));
    *service.workspace_service.transaction_probe.write() = Some(Arc::new(move |phase| {
        if phase == "sessionBeforeSpawnGate" {
            if let Some(tx) = queued.lock().take() {
                tx.send(()).unwrap();
            }
        }
    }));
    let (grant, revoked) = tokio::sync::watch::channel(false);
    let check = Arc::new(move || {
        if *revoked.borrow() {
            Err("UNAUTHORIZED".into())
        } else {
            Ok(())
        }
    });
    let worker_service = service.clone();
    let request_id = request.request_id.clone();
    let worker = tokio::spawn(async move {
        worker_service
            .spawn_machine(
                request,
                "device".into(),
                "digest".into(),
                target(),
                Instant::now() + Duration::from_secs(10),
                check,
            )
            .await
    });
    let observed = tokio::time::timeout(Duration::from_secs(5), observed).await;
    grant.send(true).unwrap();
    drop(held);
    let result = tokio::time::timeout(Duration::from_secs(10), worker)
        .await
        .unwrap()
        .unwrap();
    *service.workspace_service.transaction_probe.write() = None;
    let journal = service
        .workspace_service
        .journal
        .reconcile("device", &request_id)
        .unwrap();
    let sessions = service.terminal_service.list_sessions();
    drop(service);
    drop(owner);
    tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
        .await
        .unwrap();
    observed.unwrap().unwrap();
    assert_eq!(result.unwrap_err(), "UNAUTHORIZED");
    assert!(journal.is_none());
    assert!(sessions.is_empty());
    eprintln!("A09 queued revocation: subscribed admission, no intent, no PTY, root removed");
}

#[tokio::test]
async fn dropped_http_reply_replays_original_process_and_controller_fences_close() {
    use tokio::io::AsyncWriteExt;
    let (root, owner, request) = fixture().await;
    let state = owner.remote_state().clone();
    let service = owner.session_service.clone();
    let pin = state
        .auth_manager
        .issue_test_grant(
            ferryx_daemon::remote::DevicePermission::Control,
            ferryx_daemon::remote::DeviceAccessScope::Machine,
        )
        .unwrap();
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "lost-reply")
        .unwrap();
    let (committed, observed) = tokio::sync::oneshot::channel();
    let committed = Mutex::new(Some(committed));
    let (release, released) = std::sync::mpsc::channel();
    let released = Mutex::new(released);
    let mut release = Some(release);
    *service.workspace_service.transaction_probe.write() = Some(Arc::new(move |phase| {
        if phase == "sessionBeforeResponse" {
            if let Some(committed) = committed.lock().take() {
                committed.send(()).unwrap();
                released
                    .lock()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let router = ferryx_daemon::remote::server::create_remote_router(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let result = std::panic::AssertUnwindSafe(async {
        let body = serde_json::to_string(&request).unwrap();
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        socket.write_all(format!("POST /api/v1/sessions HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), observed).await.unwrap().unwrap();
        let record = service.workspace_service.journal.reconcile(&device.id, &request.request_id).unwrap().unwrap();
        let Operation::Completed { outcome, .. } = record.operation else { panic!("not committed"); };
        let OperationOutcome::Session { session } = *outcome else { panic!("not a session"); };
        let pty = service.terminal_service.get_session(&session.target.session_id).unwrap();
        let original_pid = pty.pid();
        // The server is held before response serialization; no response bytes are consumed.
        drop(socket);
        release.take().unwrap().send(()).unwrap();
        let replay = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(10)).build().unwrap()
            .post(format!("http://{address}/api/v1/sessions")).bearer_auth(&token).body(body).send().await.unwrap();
        assert_eq!(replay.status().as_u16(), 201);
        let replay: Session = serde_json::from_str(&replay.text().await.unwrap()).unwrap();
        assert_eq!(replay, session);
        assert_eq!(service.terminal_service.list_sessions(), vec![session.target.session_id.clone()]);
        assert_eq!(service.terminal_service.get_session(&session.target.session_id).unwrap().pid(), original_pid);
        service.machine_controllers.lock().await.insert(session.target.session_id.clone(), "another-controller".into());
        let close_id = uuid::Uuid::new_v4().to_string();
        assert_eq!(service.close_machine(ferryx_daemon::daemon::session_service::MachineClose { device: &device.id, request: &close_id, digest: "close", id: &session.target.session_id, expected_epoch: session.target.daemon_epoch, check: Arc::new(|| Ok(())) }).await.unwrap_err(), "CONTROL_CONFLICT");
        assert!(service.workspace_service.journal.reconcile(&device.id, &close_id).unwrap().is_none());
        service.machine_controllers.lock().await.clear();
        eprintln!("A09 dropped actual HTTP reply: target={} original_pid={original_pid:?} same-PID-replay=true controller-conflict-before-intent=true", session.target.session_id);
    }).catch_unwind().await;
    if let Some(release) = release {
        let _ = release.send(());
    }
    *service.workspace_service.transaction_probe.write() = None;
    for id in service.terminal_service.list_sessions() {
        let pty = service.terminal_service.get_session(&id);
        service.terminal_service.close_session(&id).await.unwrap();
        // The lifecycle signal is sent only after the PTY exit, the metadata task and the exit
        // record. The bounded wait still fails the test, but it now reports which of those the
        // session shows, so the next run names the stalled stage instead of only its timeout.
        if let Err(error) = service.wait_machine_lifecycle(&id).await {
            let reaped = pty.as_ref().is_some_and(|session| session.is_reaped());
            let exit_recorded = service
                .workspace_service
                .journal
                .session(&id)
                .ok()
                .flatten()
                .is_some_and(|record| record.exit.is_some());
            // Two flags with opposite directions, reported side by side so neither is read as the
            // other: `reader_finished` is read on the PTY session and says the reader thread has
            // not finished - a prediction, never a location, since a false flag cannot say where
            // the thread waits. `hub_holds_session` is read on the output hub and says the pump
            // has not drained the entry. Nothing here reports the metadata task, which has no
            // accessor, so a stall cannot be placed before or after it from these fields alone.
            let reader_finished = pty
                .as_ref()
                .is_some_and(|session| session.is_reader_finished());
            let hub_holds_session = service.terminal_service.output_hub().has_session(&id);
            // The reader's own phase is the locator the boolean cannot be: a parked thread reports
            // the phase it was entering when it stopped (before-read / before-send), which names the
            // blocking call instead of only proving the thread had not finished.
            let reader_phase = pty
                .as_ref()
                .map_or("no-session", |session| session.reader_phase());
            panic!(
                "wait_machine_lifecycle failed for {id}: {error}; pty_reaped={reaped}; exit_recorded={exit_recorded}; reader_finished={reader_finished}; reader_phase={reader_phase}; hub_holds_session={hub_holds_session}"
            );
        }
    }
    stop.send(()).unwrap();
    server.await.unwrap();
    drop(state);
    drop(service);
    drop(owner);
    tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
        .await
        .unwrap();
    eprintln!("A09 lost-reply cleanup: listener joined; private PTY reaped; lifecycle writer joined; root removed");
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn interrupted_spawn_never_repeats_preallocated_intent() {
    for phase in ["sessionIntent", "sessionSpawned"] {
        let (root, owner, request) = fixture().await;
        let service = owner.session_service.clone();
        let target = target();
        *service.workspace_service.transaction_probe.write() = Some(Arc::new(move |event| {
            if event == phase {
                panic!("A09 controlled interruption at {phase}");
            }
        }));
        let result = std::panic::AssertUnwindSafe(async {
            let result = service.spawn_machine(request.clone(), "device".into(), "digest".into(), target.clone(), Instant::now() + Duration::from_secs(10), Arc::new(|| Ok(()))).await;
            assert!(result.is_err());
            *service.workspace_service.transaction_probe.write() = None;
            let record = service.workspace_service.journal.reconcile("device", &request.request_id).unwrap().unwrap();
            assert_eq!(serde_json::from_str::<RemoteTerminalTarget>(&record.resource).unwrap(), target);
            assert!(matches!(record.operation, Operation::OutcomeUnknown { .. }));
            let pty = service.terminal_service.get_session(&target.session_id);
            assert_eq!(pty.is_some(), phase == "sessionSpawned");
            let pid = pty.as_ref().and_then(|p| p.pid());
            let retried = service.spawn_machine(request.clone(), "device".into(), "digest".into(), super::machine_tests::target(), Instant::now() + Duration::from_secs(10), Arc::new(|| Ok(()))).await;
            assert_eq!(retried.unwrap_err(), "OPERATION_OUTCOME_UNKNOWN");
            assert_eq!(service.terminal_service.list_sessions().len(), usize::from(pty.is_some()));
            assert_eq!(service.terminal_service.get_session(&target.session_id).and_then(|p| p.pid()), pid);
            assert!(service.machine_only(&target.session_id));
            eprintln!("A09 interruption={phase} target={} original_pid={pid:?} replay=outcomeUnknown no-repeat=true", target.session_id);
        }).catch_unwind().await;
        *service.workspace_service.transaction_probe.write() = None;
        for id in service.terminal_service.list_sessions() {
            let pty = service.terminal_service.get_session(&id).unwrap();
            service.terminal_service.close_session(&id).await.unwrap();
            assert!(pty.is_reaped());
        }
        drop(service);
        drop(owner);
        tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
            .await
            .unwrap();
        eprintln!("A09 interrupted owner cleanup: every owned PTY reaped and private root removed");
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
}

#[tokio::test]
async fn machine_mutation_slots_are_shared_and_bounded() {
    let (root, owner, _) = fixture().await;
    let state = owner.remote_state().clone();
    let pin = state
        .auth_manager
        .issue_test_grant(
            ferryx_daemon::remote::DevicePermission::Control,
            ferryx_daemon::remote::DeviceAccessScope::Machine,
        )
        .unwrap();
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&pin, "slots")
        .unwrap();
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
    let mut slots = Vec::new();
    for _ in 0..8 {
        slots.push(
            owner
                .session_service
                .workspace_service
                .project_mutations
                .clone()
                .try_acquire_owned()
                .unwrap(),
        );
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let router = ferryx_daemon::remote::server::create_remote_router(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let ninth = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
        .post(format!("http://{address}/api/v1/sessions"))
        .headers(headers)
        .body("{}")
        .send()
        .await;
    stop.send(()).unwrap();
    server.await.unwrap();
    assert_eq!(ninth.unwrap().status().as_u16(), 429);
    drop(slots);
    drop(state);
    drop(owner);
    tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn sixty_four_live_machine_sessions_are_the_admission_limit() {
    use futures_util::StreamExt;
    let (root, owner, template) = fixture().await;
    let service = owner.session_service.clone();
    let result = std::panic::AssertUnwindSafe(async {
        for _ in 0..64 {
            let mut request = template.clone();
            request.request_id = uuid::Uuid::new_v4().to_string();
            service
                .spawn_machine(
                    request,
                    "device".into(),
                    "digest".into(),
                    target(),
                    Instant::now() + Duration::from_secs(30),
                    Arc::new(|| Ok(())),
                )
                .await
                .unwrap();
        }
        assert_eq!(service.terminal_service.list_sessions().len(), 64);
        let result = service
            .spawn_machine(
                template.clone(),
                "device".into(),
                "digest".into(),
                target(),
                Instant::now() + Duration::from_secs(30),
                Arc::new(|| Ok(())),
            )
            .await;
        assert_eq!(result.unwrap_err(), "CAPACITY_EXCEEDED");
        assert!(service
            .workspace_service
            .journal
            .reconcile("device", &template.request_id)
            .unwrap()
            .is_none());
        eprintln!("A09 capacity: 64 real PTYs live, 65th refused before intent");
    })
    .catch_unwind()
    .await;
    let sessions = service.terminal_service.list_sessions();
    let results: Vec<_> = futures_util::stream::iter(sessions.into_iter().map(|id| {
        let service = service.clone();
        async move {
            let pty = service.terminal_service.get_session(&id).unwrap();
            let result = service.terminal_service.close_session(&id).await;
            let lifecycle = service.wait_machine_lifecycle(&id).await;
            (result, lifecycle, pty.is_reaped())
        }
    }))
    .buffer_unordered(4)
    .collect()
    .await;
    drop(service);
    drop(owner);
    tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
        .await
        .unwrap();
    for (result, lifecycle, reaped) in results {
        result.unwrap();
        lifecycle.unwrap();
        assert!(reaped);
    }
    eprintln!(
        "A09 capacity cleanup: all 64 PTYs reaped; all lifecycle writers completed; root removed"
    );
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// Closing a session must end its reader thread, and the reader's own phase must reach `finished`.
///
/// This is the close-completion regression for the Windows stall: the wait is the existing
/// `wait_machine_lifecycle` bound (an event, never a sleep) and the failure message carries the
/// reader's phase, so a reader that parks names the blocking call instead of only timing out.
/// It is expected to fail on a host whose reader cannot be stopped - that failure is the evidence,
/// not a reason to omit the coverage.
#[tokio::test]
async fn closing_a_machine_session_ends_its_reader() {
    let (root, owner, template) = fixture().await;
    let service = owner.session_service.clone();
    let mut request = template.clone();
    request.request_id = uuid::Uuid::new_v4().to_string();
    let machine_target = target();
    let session_id = machine_target.session_id.clone();
    let spawned = service
        .spawn_machine(
            request,
            "device".into(),
            "digest".into(),
            machine_target,
            Instant::now() + Duration::from_secs(30),
            Arc::new(|| Ok(())),
        )
        .await
        .unwrap();
    assert_eq!(spawned, session_id);
    let pty = service
        .terminal_service
        .get_session(&session_id)
        .expect("the session this test spawned is live");

    service
        .terminal_service
        .close_session(&session_id)
        .await
        .unwrap();
    let lifecycle = service.wait_machine_lifecycle(&session_id).await;

    assert!(
        lifecycle.is_ok(),
        "closing {session_id} never completed its lifecycle; the reader is in phase {} and \
         pty_reaped={} - a parked reader holds the output sender, so the pump keeps the lifecycle \
         sender and the exit record is never written",
        pty.reader_phase(),
        pty.is_reaped()
    );
    assert_eq!(
        pty.reader_phase(),
        "finished",
        "the reader must have finished once the session was closed"
    );
    eprintln!(
        "A09 close completion: session={session_id} reader_phase={} reaped={}",
        pty.reader_phase(),
        pty.is_reaped()
    );
    drop(pty);
    drop(service);
    drop(owner);
    // The temp root is removed off the runtime, as every other fixture teardown in this file does.
    tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
        .await
        .unwrap();
}

/// Todo 26: a session's titles and agent readings come from its one daemon screen mirror. After a
/// session is registered, its metadata owner and agent observer started, and a full attach, a grid
/// frame and a screen read served, exactly one libghostty terminal exists for it. Current-thread
/// runtime: every engine this scenario could build is built on the test thread, where the
/// test-only counter counts.
#[tokio::test]
async fn a_session_has_exactly_one_daemon_engine_after_attach() {
    let (root, owner, _template) = fixture().await;
    let service = owner.session_service.clone();
    let terminals = Arc::clone(&service.terminal_service);
    let session_id = uuid::Uuid::new_v4().to_string();
    let bus = Arc::new(ferryx_daemon::agent_control::events::AgentEventBus::new(32));
    let observers = ferryx_daemon::daemon::agent_observer::AgentObserverHub::with_timing(
        terminals.inner_arc(),
        Arc::clone(&bus),
        ferryx_daemon::daemon::agent_observer::ObserverTiming {
            debounce: Duration::from_millis(20),
            quiet: Duration::from_millis(60),
            heartbeat: Duration::from_secs(25),
        },
    );
    let mut readings = bus.subscribe();

    let before = ferryx_native_vt::instances_created_on_this_thread();
    let hub = terminals.output_hub();
    hub.register_session(&session_id);
    hub.record_initial_size(&session_id, 120, 40);
    hub.publish(
        &session_id,
        "\x1b]2;⠋ Claude Code\x07working\r\n".as_bytes().to_vec(),
    );
    let metadata_task = super::session_metadata_events::MetadataOwner {
        workspaces: service.workspace_service.clone(),
        terminals: Arc::clone(&terminals),
        metadata: Arc::clone(&service.session_metadata),
    }
    .subscribe(RemoteTerminalTarget {
        machine_id: "private-machine".into(),
        daemon_epoch: Epoch(123),
        session_id: session_id.clone(),
    })
    .unwrap();
    assert!(observers.watch(&session_id));
    // The observer classified the mirror's screen, so its task has run.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match readings.recv().await {
                Ok(reading) if reading.session_id == session_id => return,
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => panic!("bus closed"),
            }
        }
    })
    .await
    .expect("the observer published a reading");
    // The owner has no metadata row for this bare session, so its first refresh ends it.
    tokio::time::timeout(Duration::from_secs(10), metadata_task)
        .await
        .expect("the metadata owner ran")
        .unwrap();
    let (attachment, _, _) = hub
        .subscribe_with_screen_mirror_for_owner(&session_id, None, false)
        .unwrap();
    drop(attachment);
    let mut subscriber = ferryx_daemon::remote::mirror::GridSubscriber::new(120, 40);
    hub.grid_frame(&session_id, &mut subscriber).unwrap();
    let screen = hub.visible_screen_text(&session_id).unwrap();
    assert_eq!(screen.title, "⠋ Claude Code");
    let created = ferryx_native_vt::instances_created_on_this_thread() - before;
    eprintln!("L26_ENGINES_PER_SESSION={created} (mirror + metadata owner + observer + attach + grid + screen read)");
    assert_eq!(created, 1, "one daemon-side libghostty engine per session");

    observers.unwatch(&session_id);
    drop(service);
    drop(owner);
    tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
        .await
        .unwrap();
}

/// Todo 26 QA: a title a program sets reaches the session's metadata event within 100 ms of the
/// title bytes being published, on a real machine session whose metadata owner reads the title
/// from the daemon mirror.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_osc_title_reaches_the_metadata_event_within_100ms() {
    let (root, owner, template) = fixture().await;
    let service = owner.session_service.clone();
    let mut request = template.clone();
    request.request_id = uuid::Uuid::new_v4().to_string();
    let machine_target = target();
    let session_id = machine_target.session_id.clone();
    let mut events = service.workspace_service.machine_events.subscribe();
    service
        .spawn_machine(
            request,
            "device".into(),
            "digest".into(),
            machine_target,
            Instant::now() + Duration::from_secs(30),
            Arc::new(|| Ok(())),
        )
        .await
        .unwrap();
    let (_history, mut output) = service
        .terminal_service
        .output_hub()
        .subscribe(&session_id)
        .unwrap();
    let mut wait_output = async |needle: &'static [u8]| {
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut seen = Vec::new();
            loop {
                match output.recv().await {
                    Ok(chunk) => {
                        seen.extend_from_slice(&chunk.bytes);
                        if seen.windows(needle.len()).any(|window| window == needle) {
                            return Instant::now();
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        panic!("session closed")
                    }
                }
            }
        })
        .await
        .expect("the session printed the marker")
    };
    // The shell is ready once it ran a command; the typed echo does not contain the result.
    service
        .terminal_service
        .write_input(&session_id, b"echo L26READY$((20+6))\n")
        .unwrap();
    wait_output(b"L26READY26").await;
    // Five titles 300 ms apart; the trailing sleep keeps the shell's next prompt, and any title it
    // sets, out of the measurement. Each title is timed from the output chunk that carried it to
    // the sessionMetadataChanged event that reports it.
    const TITLES: usize = 5;
    let written = Instant::now();
    service
        .terminal_service
        .write_input(
            &session_id,
            b"for i in 1 2 3 4 5; do printf '\\033]2;hello%s\\007' $i; sleep 0.3; done; sleep 2\n",
        )
        .unwrap();
    let mut published: Vec<Option<Instant>> = vec![None; TITLES];
    let mut reported: Vec<Option<Instant>> = vec![None; TITLES];
    let mut seen = Vec::new();
    let mut payload_keys = None;
    tokio::time::timeout(Duration::from_secs(20), async {
        while reported.iter().any(Option::is_none) {
            tokio::select! {
                chunk = output.recv() => match chunk {
                    Ok(chunk) => {
                        let now = Instant::now();
                        seen.extend_from_slice(&chunk.bytes);
                        for (index, at) in published.iter_mut().enumerate() {
                            let needle = format!("\x1b]2;hello{}\x07", index + 1).into_bytes();
                            if at.is_none() && seen.windows(needle.len()).any(|window| window == needle.as_slice()) {
                                *at = Some(now);
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => panic!("session closed"),
                },
                event = events.recv() => match event {
                    Ok(event)
                        if event["type"] == "sessionMetadataChanged"
                            && event["sessionId"] == session_id.as_str() =>
                    {
                        let now = Instant::now();
                        let title = event["payload"]["title"].as_str().unwrap_or_default().to_string();
                        if let Some(index) = title.strip_prefix("hello").and_then(|n| n.parse::<usize>().ok()) {
                            reported[index - 1].get_or_insert(now);
                            payload_keys = event["payload"]
                                .as_object()
                                .map(|object| object.keys().cloned().collect::<Vec<_>>());
                        }
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => panic!("events closed"),
                },
            }
        }
    })
    .await
    .expect("every title reached a sessionMetadataChanged event");
    let mut latencies: Vec<Duration> = published
        .iter()
        .zip(&reported)
        .map(|(published, reported)| {
            reported
                .unwrap()
                .saturating_duration_since(published.expect("the title bytes were published"))
        })
        .collect();
    eprintln!(
        "L26_TITLE_EVENT published_to_event_ms={:?} first_input_to_event_ms={:.3} payload_keys={payload_keys:?}",
        latencies.iter().map(|latency| format!("{:.3}", latency.as_secs_f64() * 1000.0)).collect::<Vec<_>>(),
        reported[0].unwrap().duration_since(written).as_secs_f64() * 1000.0,
    );
    // The median, so one slow journal write under a loaded test host does not decide it.
    latencies.sort();
    let median = latencies[TITLES / 2];
    assert!(
        median < Duration::from_millis(100),
        "median title event latency {median:?}"
    );

    service
        .terminal_service
        .close_session(&session_id)
        .await
        .unwrap();
    service.wait_machine_lifecycle(&session_id).await.unwrap();
    drop(service);
    drop(owner);
    tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn machine_session_capacity_limit_is_configurable() {
    let (_root, owner, _template) = fixture().await;
    let service = owner.session_service.clone();

    // Default in test mode is 64
    std::env::remove_var("FERRYX_MAX_MACHINE_SESSIONS");
    assert_eq!(service.max_machine_sessions(), 64);

    // Configurable via environment variable
    std::env::set_var("FERRYX_MAX_MACHINE_SESSIONS", "128");
    assert_eq!(service.max_machine_sessions(), 128);

    std::env::set_var("FERRYX_MAX_MACHINE_SESSIONS", "256");
    assert_eq!(service.max_machine_sessions(), 256);

    std::env::remove_var("FERRYX_MAX_MACHINE_SESSIONS");
    assert_eq!(service.max_machine_sessions(), 64);
}

// ---------------------------------------------------------------------------------------------
// F1: desktop GUI session projection (project_desktop_gui_session).
//
// The projector must use the gateway's identity even when the ambient default names a different
// directory. These cases run in a child whose explicit auth path and environment both point
// inside a private fixture - the same shape as
// provider_resume_uses_only_remote_validated_identity - so the parent process never reads or
// creates the real machine identity, and no process-global env is mutated. Every assertion runs
// against the real projector, the real workspace registry/catalog and a real PTY; nothing is
// mocked away and production semantics are unchanged.
//
// Known gap: the remote/SSH branch of the projector (served from RemoteRuntime::details) is not
// covered here. TerminalService builds its RemoteRuntime with the real SshConnector and exposes
// no seam to seed a session entry, so an authentic no-network SSH fixture does not exist under
// A bound that expires signals the recorded pid only after its kernel image is proved to be
// the launched binary, and a drain a descendant keeps open is cut short with the captured
// stage text preserved; neither outcome is reported as a success it did not observe.

const PROJECTOR_CHILD_ROOT: &str = "FERRYX_PROJECTOR_CHILD_ROOT";

/// Spawns this test binary again for one scenario. The path is passed in rather than
/// re-derived, so the path a teardown verifies is provably the one that was launched.
fn projector_child(
    name: &str,
    root: &std::path::Path,
    launched: &std::path::Path,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(launched);
    command
        .args(["--exact", name, "--nocapture"])
        .env(PROJECTOR_CHILD_ROOT, root)
        .env("FERRYX_DATA_DIR", root.join("data"))
        .env("FERRYX_RUNTIME_DIR", root.join("runtime"))
        .env("HOME", root)
        .env("USERPROFILE", root)
        .kill_on_drop(true);
    #[cfg(unix)]
    command.env("SHELL", "/bin/sh");
    command
}

/// Bound for one child scenario. A blocked child must fail this parent naming the stage it
/// reported, not hang the suite; a bound is a bound, never a sleep or a poll.
const PROJECTOR_CHILD_BOUND: Duration = Duration::from_secs(90);

/// Bounds for the two waits a blocked child forces. Neither may be unbounded, and neither failure
/// may be reported as a success.
const PROJECTOR_CLEANUP_BOUND: Duration = Duration::from_secs(10);
const PROJECTOR_DRAIN_BOUND: Duration = Duration::from_secs(10);
/// Bound for waiting on the PTY reader tasks a close must end before the child may exit.
const PROJECTOR_READER_BOUND: Duration = Duration::from_secs(10);

/// Stage markers the child prints and flushes, so a blocked child names the phase it did not
/// complete instead of leaving the next reader to guess at ConPTY or a lock. The markers are
/// printed by the shared helpers (fixture, spawn, teardown), so the last one printed is the
/// phase that did not return: a projection blocked after spawn reports the spawn marker.
fn projector_child_stage(stage: &str) {
    use std::io::Write;
    println!("PROJECTOR-STAGE {stage}");
    let _ = std::io::stdout().flush();
}

fn projector_child_last_stage(combined: &str) -> String {
    combined
        .lines()
        .filter_map(|line| {
            line.split_once("PROJECTOR-STAGE ")
                .map(|(_, stage)| stage.trim().to_owned())
        })
        .next_back()
        .unwrap_or_else(|| "none".to_owned())
}

/// The kernel's image path for a live pid: the identity a teardown compares before it signals.
///
/// Linux reads the `/proc` link the crate already uses for process paths; macOS uses
/// `proc_pidpath`, the kernel-resolved image `manual_ssh` reads; Windows uses
/// `QueryFullProcessImageNameW` through the crate's own kernel32 declarations. A target with no
/// image lookup returns nothing, so its teardown refuses to signal rather than guessing.
#[cfg(target_os = "linux")]
fn process_image_path(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(target_os = "macos")]
fn process_image_path(pid: u32) -> Option<PathBuf> {
    // PROC_PIDPATHINFO_MAXSIZE (4 * MAXPATHLEN).
    let mut buffer = vec![0u8; 4 * 1024];
    let len = unsafe {
        libc::proc_pidpath(
            pid as libc::pid_t,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
        )
    };
    if len <= 0 {
        return None;
    }
    buffer.truncate(len as usize);
    String::from_utf8(buffer).ok().map(PathBuf::from)
}

// The same raw kernel32 declarations `ipc::windows_process_cwd` and the PTY suspend path use:
// `windows-sys` is pulled with a narrow feature list, so a process API is reached through this
// crate's established extern block instead of widening the manifest.
#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
    fn QueryFullProcessImageNameW(
        process: *mut std::ffi::c_void,
        flags: u32,
        name: *mut u16,
        size: *mut u32,
    ) -> i32;
    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
}

/// Owns the process handle so every early return closes it exactly once.
#[cfg(windows)]
struct ProjectorProcessHandle(*mut std::ffi::c_void);

#[cfg(windows)]
impl Drop for ProjectorProcessHandle {
    fn drop(&mut self) {
        // SAFETY: owned non-null handle from OpenProcess; closed exactly once.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// The image path of a live Windows process, as the kernel reports it.
#[cfg(windows)]
fn process_image_path(pid: u32) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    // PROCESS_QUERY_LIMITED_INFORMATION is the documented minimum for the image name.
    // SAFETY: scalar inputs, no borrowed buffers; the returned handle is owned.
    let raw = unsafe { OpenProcess(0x1000, 0, pid) };
    if raw.is_null() {
        return None;
    }
    let handle = ProjectorProcessHandle(raw);
    let mut buffer = vec![0u16; 4 * 1024];
    let mut size = u32::try_from(buffer.len()).ok()?;
    // FORMAT_WIN32 (0) yields the drive-letter path `current_exe` also reports, so the two are
    // comparable without a device-path translation step.
    // SAFETY: the buffer is initialized and writable and holds exactly `size` WCHARs; the API
    // updates `size` in place with the number of WCHARs written.
    let ok = unsafe { QueryFullProcessImageNameW(handle.0, 0, buffer.as_mut_ptr(), &mut size) };
    if ok == 0 {
        return None;
    }
    buffer.truncate(usize::try_from(size).ok()?);
    Some(PathBuf::from(std::ffi::OsString::from_wide(&buffer)))
}

/// Targets with no image lookup here (BSD and others) refuse to signal rather than guess.
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn process_image_path(_pid: u32) -> Option<PathBuf> {
    None
}

fn same_executable(image: &std::path::Path, launched: &std::path::Path) -> bool {
    let image = std::fs::canonicalize(image).unwrap_or_else(|_| image.to_path_buf());
    let launched = std::fs::canonicalize(launched).unwrap_or_else(|_| launched.to_path_buf());
    image == launched
}

/// Signalled teardown for a child that exceeded its bound, returning a receipt of what it did.
///
/// The pid is the one `spawn` returned and the process is still unreaped, so the kernel cannot
/// have handed it to anyone else; on top of that the pid's kernel image must equal the binary
/// this parent launched before any signal is sent. Matching a process by name, command line or
/// any other pattern is not done here, and when the image cannot be read nothing is signalled and
/// the refusal is reported for a human to resolve.
fn terminate_projector_child(
    child: &mut tokio::process::Child,
    launched: &std::path::Path,
    pid: Option<u32>,
) -> String {
    let Some(pid) = pid else {
        return "no pid was recorded at spawn: nothing signalled".to_owned();
    };
    match process_image_path(pid) {
        Some(image) if same_executable(&image, launched) => match child.start_kill() {
            Ok(()) => format!(
                "signalled pid {pid} after verifying its image {}",
                image.display()
            ),
            Err(error) => format!("signalling the verified pid {pid} failed: {error}"),
        },
        Some(image) => format!(
            "refused to signal pid {pid}: its image {} is not the launched {}",
            image.display(),
            launched.display()
        ),
        None => format!("refused to signal pid {pid}: its image could not be read"),
    }
}

/// Reads a child pipe to EOF into a shared buffer.
///
/// The buffer is shared instead of returned, so a parent that stops waiting for the drain still
/// keeps every byte that arrived - including the stage marker that names a blocked phase.
fn drain_projector_pipe(
    mut pipe: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    buffer: Arc<std::sync::Mutex<Vec<u8>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    if let Ok(mut buffer) = buffer.lock() {
                        buffer.extend_from_slice(&chunk[..read]);
                    }
                }
            }
        }
    })
}

/// Runs one projector case in a private child process and proves the case actually ran.
///
/// The child is awaited under a bound while both of its pipes are drained concurrently, so a
/// child that blocks cannot deadlock against a parent that reads only after exit and cannot hang
/// the suite. A child that exceeds the bound is signalled only after its pid is proved to be the
/// binary this parent launched, and no teardown outcome is reported as a success it did not
/// observe.
async fn projector_child_case(name: &str) {
    let launched = std::env::current_exe().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut child = projector_child(name, root.path(), &launched)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    // Drain both pipes into shared buffers while the child runs: a child that fills a pipe buffer
    // cannot deadlock against a parent that reads only after it exits, and a descendant that
    // inherited a pipe can leave the drain unfinished without taking the captured text with it.
    let stdout_buffer = Arc::new(std::sync::Mutex::new(Vec::new()));
    let stderr_buffer = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut stdout_task = drain_projector_pipe(stdout, Arc::clone(&stdout_buffer));
    let mut stderr_task = drain_projector_pipe(stderr, Arc::clone(&stderr_buffer));
    let waited = tokio::time::timeout(PROJECTOR_CHILD_BOUND, child.wait()).await;
    let timed_out = waited.is_err();
    let teardown = if timed_out {
        terminate_projector_child(&mut child, &launched, pid)
    } else {
        "not needed: the child exited inside the bound".to_owned()
    };
    // The wait after a signal is bounded too, and a child still unreaped after it is reported as
    // unreaped rather than reaped: this parent only claims a cleanup it actually observed. Both
    // arms keep the wait's own result, so a wait that failed is reported as that failure instead
    // of being flattened into a timeout that never happened.
    let reaped = match waited {
        Ok(status) => Some(status),
        Err(_) => tokio::time::timeout(PROJECTOR_CLEANUP_BOUND, child.wait())
            .await
            .ok(),
    };
    let drained = tokio::time::timeout(PROJECTOR_DRAIN_BOUND, async {
        let _ = (&mut stdout_task).await;
        let _ = (&mut stderr_task).await;
    })
    .await
    .is_ok();
    if !drained {
        stdout_task.abort();
        stderr_task.abort();
    }
    // Read after the drain attempt, so a drain cut short still keeps the bytes that arrived.
    let stdout = String::from_utf8_lossy(&stdout_buffer.lock().unwrap()).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_buffer.lock().unwrap()).into_owned();
    let combined = format!("{stdout}{stderr}");
    let stage = projector_child_last_stage(&combined);
    let receipt = root.path().to_owned();
    ferryx_daemon::support::remove_root(root).unwrap();
    let cleanup = match &reaped {
        None => "CLEANUP FAILED: still unreaped after the bounded wait".to_owned(),
        Some(Err(error)) => format!("CLEANUP FAILED: the bounded wait failed: {error}"),
        Some(Ok(_)) if !drained => {
            "drain cut short: a descendant still held the pipes, captured text preserved".to_owned()
        }
        Some(Ok(_)) => "reaped and drained".to_owned(),
    };
    // Distinguish a scenario stall from a shutdown stall: the child prints its scenario sentinel
    // only after its assertions, so a sentinel plus a timeout means the body finished and the
    // process did not exit - the stage the earlier revision could not name.
    let body = if combined.contains("F1-PROJECTOR") && !combined.contains("F1-PROJECTOR-SKIPPED") {
        "body completed, the process did not exit"
    } else {
        "body did not complete"
    };
    assert!(
        !timed_out,
        "{name} (pid {pid:?}) exceeded {PROJECTOR_CHILD_BOUND:?}; last stage={stage}; body={body}; teardown={teardown}; cleanup={cleanup}; stdout={stdout:?} stderr={stderr:?}"
    );
    // The exit must be observed, not assumed: a wait that failed and a wait that never returned
    // are each reported as themselves, so neither can be read as a pass.
    let status = match reaped {
        Some(Ok(status)) => status,
        Some(Err(error)) => {
            panic!("{name}: waiting for the child (pid {pid:?}) failed: {error}")
        }
        None => panic!(
            "{name}: the child (pid {pid:?}) was not observed to exit inside the bounded wait"
        ),
    };
    assert!(
        status.success(),
        "{name} failed: stdout={stdout:?} stderr={stderr:?}"
    );

    // Exact filter, count and status: the name must select exactly this one child and it must
    // pass, so a mistyped name - which reports "0 passed" and still exits 0 - cannot pass here.
    assert!(
        combined.contains("test result: ok. 1 passed; 0 failed"),
        "{name} did not run as exactly one passing test: stdout={stdout:?} stderr={stderr:?}"
    );
    // The child must have reached its own projector assertion instead of taking the standalone
    // no-op return, so a body that never ran can never satisfy this parent.
    assert!(
        combined.contains("F1-PROJECTOR"),
        "{name} never reached the projector assertion: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        !combined.contains("F1-PROJECTOR-SKIPPED"),
        "{name} skipped its scenario body: stdout={stdout:?} stderr={stderr:?}"
    );
    eprintln!(
        "F1-PROJECTOR parent {name}: one test passed, last stage={stage}, cleanup={cleanup}, private root={} removed={}",
        receipt.display(),
        !receipt.exists()
    );
}

/// Child-mode sentinel: a child body runs only when the parent armed this root, so selecting the
/// child directly or running the full suite is a no-op instead of a failure - the standalone
/// handling `provider_resume_child` already uses. An unarmed child never reaches the fixture, so
/// it never reads or creates the real machine identity.
fn projector_child_root_if_armed() -> Option<PathBuf> {
    std::env::var_os(PROJECTOR_CHILD_ROOT).map(PathBuf::from)
}

fn projector_child_standalone_return() {
    eprintln!("F1-PROJECTOR-SKIPPED {PROJECTOR_CHILD_ROOT} unset");
}

/// Private fixture: a registered plain workspace plus a daemon whose durable identity, catalog and
/// session metadata all live inside the child's own root.
async fn projector_child_fixture(
) -> Option<(PathBuf, DaemonServer, Arc<DaemonSessionService>, PathBuf)> {
    let root = projector_child_root_if_armed()?;
    projector_child_stage("fixture");
    // Armed means the parent aimed the whole identity surface at a private fixture, so refuse a
    // root that could let the projector read or create the real machine identity.
    assert!(
        root.is_absolute(),
        "projector child root must be absolute: {root:?}"
    );
    assert!(
        std::env::var_os("FERRYX_DATA_DIR")
            .is_some_and(|data| PathBuf::from(data).starts_with(&root)),
        "projector child must run with FERRYX_DATA_DIR inside its private root: {root:?}"
    );
    let project = root.join("project");
    std::fs::create_dir_all(project.join("sub")).unwrap();
    let owner =
        DaemonServer::new_with_paths(Some(root.join("data/config")), Some(root.join("data/auth")));
    let service = owner.session_service.clone();
    service
        .workspace_service
        .register("projector-ws", project.to_str().unwrap())
        .unwrap();

    Some((root, owner, service, project))
}

async fn projector_child_spawn(
    service: &Arc<DaemonSessionService>,
    request_id: &str,
    cwd: Option<String>,
    cols: u16,
    rows: u16,
) -> String {
    projector_child_stage("spawn");
    service
        .handle_spawn(
            request_id,
            "projector-ws",
            ferryx_daemon::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd,
                cols,
                rows,
                shell: None,
            },
            None,
        )
        .await
        .unwrap()
}

/// The reader phase of a child's session at the moment the body finished, for the sentinel.
///
/// Diagnostic only: a body that returns while its reader is still in `before-read` names the
/// blocking call the process is stuck on, instead of only proving the thread had not finished.
fn projector_child_reader_phase(service: &Arc<DaemonSessionService>, id: &str) -> &'static str {
    service
        .terminal_service
        .get_session(id)
        .map_or("no-session", |session| session.reader_phase())
}

async fn projector_child_cleanup(service: &Arc<DaemonSessionService>) {
    projector_child_stage("teardown");
    // Hold each session so its reader state can still be read once the close removes it.
    let readers: Vec<_> = service
        .terminal_service
        .list_sessions()
        .into_iter()
        .filter_map(|id| service.terminal_service.get_session(&id))
        .collect();
    for id in service.terminal_service.list_sessions() {
        service.terminal_service.close_session(&id).await.unwrap();
    }
    // A PTY reader is a blocking task, and blocking tasks cannot be aborted - `PtySession::drop`
    // calls `abort()` on one that is already running, which does nothing. A reader still parked
    // in its blocking read therefore survives the close, keeps the runtime's blocking pool busy,
    // and is invisible until the runtime shuts down after the test body. Wait for the readers
    // under a bound and name which happened, so a post-body stall reports its own cause.
    let deadline = Instant::now() + PROJECTOR_READER_BOUND;
    loop {
        if readers.iter().all(|session| session.is_reader_finished()) {
            projector_child_stage("reader-finished");
            break;
        }
        if Instant::now() >= deadline {
            projector_child_stage("reader-pending");
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn projector_desktop_gui_child_canonical_local_target() {
    let Some((root, owner, service, project)) = projector_child_fixture().await else {
        projector_child_standalone_return();
        return;
    };
    let epoch = Epoch(4_242);
    let id = projector_child_spawn(
        &service,
        "projector-request-sub",
        Some(project.join("sub").to_string_lossy().into_owned()),
        100,
        30,
    )
    .await;
    let catalog = service.workspace_service.catalog().unwrap();
    let projected = service
        .project_desktop_gui_session(&id, epoch, &catalog)
        .unwrap();
    assert_eq!(projected.target.session_id, id);
    assert_eq!(projected.target.daemon_epoch, epoch);
    assert_eq!(projected.workspace_id, "projector-ws");
    assert_eq!(projected.cwd, "sub");
    assert_eq!(projected.worktree, None);
    assert_eq!((projected.cols, projected.rows), (100, 30));
    assert!(projected.running);
    assert!(projected.end_sequence.0 >= projected.start_sequence.0);
    // The single-session detail a paired desktop reads before attaching describes the same
    // GUI-opened session the inventory lists, instead of answering SESSION_NOT_FOUND.
    match service.machine_detail(&id, epoch).unwrap() {
        ferryx_daemon::remote::machine_protocol::SessionDetail::Running { session } => {
            assert_eq!(session.target, projected.target);
            assert_eq!(session.workspace_id, projected.workspace_id);
        }
        other => panic!("desktop GUI session detail was not running: {other:?}"),
    }
    assert_eq!(
        service
            .machine_detail("no-such-session", epoch)
            .unwrap_err(),
        "SESSION_NOT_FOUND"
    );
    assert!(uuid::Uuid::parse_str(&projected.target.machine_id).is_ok());
    assert_ne!(projected.target.machine_id, id);
    // The served identity is this machine's durable one, persisted inside the fixture, not
    // derived from the session id or a journal record.
    let identity_dir = owner.remote_state().identity_dir.as_deref().unwrap();
    assert_ne!(
        identity_dir,
        ferryx_daemon::remote::auth::canonical_identity_dir().unwrap()
    );
    let identity_path = identity_dir.join("identity.json");
    assert!(
        identity_path.starts_with(&root),
        "{identity_path:?} escaped the fixture"
    );
    let identity: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&identity_path).unwrap()).unwrap();
    assert_eq!(
        identity["machineId"].as_str().unwrap(),
        projected.target.machine_id
    );
    // A session sitting at the workspace root projects as ".", not an absolute host path.
    let at_root = projector_child_spawn(&service, "projector-request-root", None, 80, 24).await;
    let projected_root = service
        .project_desktop_gui_session(&at_root, epoch, &catalog)
        .unwrap();
    assert_eq!(projected_root.cwd, ".");
    assert_eq!((projected_root.cols, projected_root.rows), (80, 24));
    projector_child_cleanup(&service).await;
    // Captured before teardown: the phase is a `&'static str`, so reading it here holds no extra
    // handle on the session and cannot change the lifecycle this body is proving.
    let reader_phase = projector_child_reader_phase(&service, &id);
    drop(service);
    drop(owner);
    // Printed last, so a timeout that still shows this stage proves the body returned and the
    // process failed to exit after it - a shutdown stall, not a scenario stall.
    projector_child_stage("body-complete");
    eprintln!(
        "F1-PROJECTOR canonical: session={id} machine_id={} cwd=sub root_cwd={} fixture_root={} reader_phase={}",
        projected.target.machine_id,
        projected_root.cwd,
        root.display(),
        reader_phase
    );
}

#[tokio::test]
async fn projector_desktop_gui_child_foreign_workspace() {
    let Some((_root, owner, service, _project)) = projector_child_fixture().await else {
        projector_child_standalone_return();
        return;
    };
    let epoch = Epoch(4_243);
    let id = projector_child_spawn(&service, "projector-request-owner", None, 80, 24).await;
    let catalog = service.workspace_service.catalog().unwrap();
    assert!(service
        .project_desktop_gui_session(&id, epoch, &catalog)
        .is_ok());
    // A worktree identity naming another workspace is an ownership change, not a path to serve.
    let mut meta = service.session_metadata.read().get(&id).cloned().unwrap();
    meta.worktree = Some(ferryx_daemon::worktree::WorktreeIdentity {
        ws_id: "another-ws".into(),
        slug: "detached".into(),
    });
    service.session_metadata.write().insert(id.clone(), meta);
    assert_eq!(
        service
            .project_desktop_gui_session(&id, epoch, &catalog)
            .unwrap_err(),
        "SESSION_OWNERSHIP_CHANGED"
    );
    // A session naming a workspace the catalog does not hold is refused, not served from a guess.
    let mut meta = service.session_metadata.read().get(&id).cloned().unwrap();
    meta.worktree = None;
    meta.workspace_id = "unregistered-ws".into();
    service.session_metadata.write().insert(id.clone(), meta);
    assert_eq!(
        service
            .project_desktop_gui_session(&id, epoch, &catalog)
            .unwrap_err(),
        "SESSION_NOT_FOUND"
    );
    projector_child_cleanup(&service).await;
    // Captured before teardown: the phase is a `&'static str`, so reading it here holds no extra
    // handle on the session and cannot change the lifecycle this body is proving.
    let reader_phase = projector_child_reader_phase(&service, &id);
    drop(service);
    drop(owner);
    // Printed last, so a timeout that still shows this stage proves the body returned and the
    // process failed to exit after it - a shutdown stall, not a scenario stall.
    projector_child_stage("body-complete");
    eprintln!(
        "F1-PROJECTOR foreign workspace: session={id} worktree-mismatch=refused unregistered=refused reader_phase={}",
        reader_phase
    );
}

#[tokio::test]
async fn projector_desktop_gui_child_root_escape() {
    let Some((root, owner, service, project)) = projector_child_fixture().await else {
        projector_child_standalone_return();
        return;
    };
    let epoch = Epoch(4_244);
    let id = projector_child_spawn(
        &service,
        "projector-request-escape",
        Some(project.join("sub").to_string_lossy().into_owned()),
        80,
        24,
    )
    .await;
    let catalog = service.workspace_service.catalog().unwrap();
    // The resolved workspace root is the fence: a cwd above it is refused.
    let mut meta = service.session_metadata.read().get(&id).cloned().unwrap();
    meta.cwd = root.clone();
    service.session_metadata.write().insert(id.clone(), meta);
    assert_eq!(
        service
            .project_desktop_gui_session(&id, epoch, &catalog)
            .unwrap_err(),
        "SESSION_OWNERSHIP_CHANGED"
    );
    // A cwd that cannot be resolved is refused rather than served raw.
    let mut meta = service.session_metadata.read().get(&id).cloned().unwrap();
    meta.cwd = project.join("does-not-exist");
    service.session_metadata.write().insert(id.clone(), meta);
    assert_eq!(
        service
            .project_desktop_gui_session(&id, epoch, &catalog)
            .unwrap_err(),
        "INVALID_PATH"
    );
    projector_child_cleanup(&service).await;
    // Captured before teardown: the phase is a `&'static str`, so reading it here holds no extra
    // handle on the session and cannot change the lifecycle this body is proving.
    let reader_phase = projector_child_reader_phase(&service, &id);
    drop(service);
    drop(owner);
    // Printed last, so a timeout that still shows this stage proves the body returned and the
    // process failed to exit after it - a shutdown stall, not a scenario stall.
    projector_child_stage("body-complete");
    eprintln!(
        "F1-PROJECTOR root escape: session={id} outside-root=refused missing-cwd=refused reader_phase={}",
        reader_phase
    );
}

#[tokio::test]
async fn projector_desktop_gui_child_non_ready_workspace() {
    let Some((_root, owner, service, _project)) = projector_child_fixture().await else {
        projector_child_standalone_return();
        return;
    };
    let epoch = Epoch(4_245);
    let id = projector_child_spawn(&service, "projector-request-nonready", None, 80, 24).await;
    let ready = service.workspace_service.catalog().unwrap();
    assert!(service
        .project_desktop_gui_session(&id, epoch, &ready)
        .is_ok());
    let set_availability = |availability: Availability| {
        service
            .workspace_service
            .catalog
            .lock()
            .as_mut()
            .unwrap()
            .workspaces
            .get_mut("projector-ws")
            .unwrap()
            .availability = availability;
    };
    set_availability(Availability::Missing);
    let non_ready = service.workspace_service.catalog().unwrap();
    assert_eq!(
        service
            .project_desktop_gui_session(&id, epoch, &non_ready)
            .unwrap_err(),
        "SESSION_NOT_FOUND"
    );
    set_availability(Availability::Ready);
    let restored = service.workspace_service.catalog().unwrap();
    assert!(service
        .project_desktop_gui_session(&id, epoch, &restored)
        .is_ok());
    projector_child_cleanup(&service).await;
    // Captured before teardown: the phase is a `&'static str`, so reading it here holds no extra
    // handle on the session and cannot change the lifecycle this body is proving.
    let reader_phase = projector_child_reader_phase(&service, &id);
    drop(service);
    drop(owner);
    // Printed last, so a timeout that still shows this stage proves the body returned and the
    // process failed to exit after it - a shutdown stall, not a scenario stall.
    projector_child_stage("body-complete");
    eprintln!(
        "F1-PROJECTOR non-ready: session={id} availability=missing-refused ready-projectable reader_phase={}",
        reader_phase
    );
}

#[tokio::test]
async fn projector_projects_canonical_local_target_identity_and_cwd() {
    projector_child_case(
        "daemon::session_service::machine_tests::projector_desktop_gui_child_canonical_local_target",
    )
    .await;
}

#[tokio::test]
async fn projector_refuses_foreign_workspace_ownership() {
    projector_child_case(
        "daemon::session_service::machine_tests::projector_desktop_gui_child_foreign_workspace",
    )
    .await;
}

#[tokio::test]
async fn projector_refuses_cwd_outside_workspace_root() {
    projector_child_case(
        "daemon::session_service::machine_tests::projector_desktop_gui_child_root_escape",
    )
    .await;
}

#[tokio::test]
async fn projector_refuses_non_ready_workspace() {
    projector_child_case(
        "daemon::session_service::machine_tests::projector_desktop_gui_child_non_ready_workspace",
    )
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn spawn_machine_supports_verified_external_git_worktree_and_refuses_unregistered_path() {
    let (root, owner, template) = fixture().await;
    let service = owner.session_service.clone();
    let repo_root = root.path().join("project");
    let ext_wt = root.path().join("external-wt/lane-a");
    let rogue_dir = root.path().join("rogue-dir");
    std::fs::create_dir_all(ext_wt.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&rogue_dir).unwrap();

    ferryx_daemon::worktree::run_git(&repo_root, &["init"]).unwrap();
    ferryx_daemon::worktree::run_git(&repo_root, &["config", "user.email", "test@ferryx.dev"]).unwrap();
    ferryx_daemon::worktree::run_git(&repo_root, &["config", "user.name", "Ferryx Test"]).unwrap();
    std::fs::write(repo_root.join("README.md"), "hello\n").unwrap();
    ferryx_daemon::worktree::run_git(&repo_root, &["add", "README.md"]).unwrap();
    ferryx_daemon::worktree::run_git(&repo_root, &["commit", "-m", "init"]).unwrap();
    ferryx_daemon::worktree::run_git(
        &repo_root,
        &["worktree", "add", "-b", "lane/a", ext_wt.to_str().unwrap()],
    )
    .unwrap();

    let mut shell = portable_pty::CommandBuilder::new("/bin/sh");
    shell.args(["-s"]);
    shell.env_remove("ENV");
    shell.env_remove("BASH_ENV");
    service.set_test_shell_command(shell);

    let mut ok_req = template.clone();
    ok_req.request_id = uuid::Uuid::new_v4().to_string();
    ok_req.worktree_path = Some(ext_wt.to_string_lossy().into_owned());
    let session_id = service
        .spawn_machine(
            ok_req.clone(),
            "device".into(),
            "digest-ext-ok".into(),
            target(),
            Instant::now() + Duration::from_secs(10),
            Arc::new(|| Ok(())),
        )
        .await
        .expect("registered external git worktree must spawn");
    let expected_cwd = std::fs::canonicalize(&ext_wt).unwrap();
    let record = service
        .workspace_service
        .journal
        .session(&session_id)
        .unwrap()
        .expect("journaled session");
    assert_eq!(record.session.cwd, expected_cwd.to_string_lossy());

    let mut bad_req = template.clone();
    bad_req.request_id = uuid::Uuid::new_v4().to_string();
    bad_req.worktree_path = Some(rogue_dir.to_string_lossy().into_owned());
    let err = service
        .spawn_machine(
            bad_req,
            "device".into(),
            "digest-ext-bad".into(),
            target(),
            Instant::now() + Duration::from_secs(10),
            Arc::new(|| Ok(())),
        )
        .await
        .expect_err("unregistered directory must be refused");
    assert_eq!(err, "WORKTREE_NOT_FOUND");

    let _ = service.handle_close(&session_id).await;
    drop(root);
}

#[test]
fn agent_launch_create_row_omits_provider_session() {
    let launch = Startup::AgentLaunch {
        agent_type: "claude".into(),
        model: Some("opus".into()),
        effort: Some("high".into()),
        permission_mode: Some("auto-accept-edits".into()),
    };
    assert_eq!(
        super::published_create_provider_session_for_startup(&launch),
        None
    );
}

#[cfg(unix)]
#[tokio::test]
async fn agent_launch_child() {
    let Some(root) = std::env::var_os("AGENT_LAUNCH_TEST_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let owner = DaemonServer::new_with_paths(Some(root.join("config")), Some(root.join("auth")));
    let service = owner.session_service.clone();
    let repo_root = root.join("project");
    let ext_wt = root.join("external-wt/lane-launch");
    let workspace = service
        .workspace_service
        .register_machine(repo_root.to_str().unwrap())
        .unwrap();

    let result = std::panic::AssertUnwindSafe(async {
        let mut root_req = request(workspace.clone());
        root_req.startup = Startup::AgentLaunch {
            agent_type: "claude".into(),
            model: Some("opus".into()),
            effort: Some("high".into()),
            permission_mode: Some("auto-accept-edits".into()),
        };
        let root_id = service
            .spawn_machine(
                root_req.clone(),
                "device".into(),
                "digest-launch-root".into(),
                target(),
                Instant::now() + Duration::from_secs(15),
                Arc::new(|| Ok(())),
            )
            .await
            .expect("root checkout agent launch succeeds");

        let expected_argv =
            "LAUNCH_ARGV:--model:opus:--effort:high:--permission-mode:acceptEdits:END";
        let (mut bytes, mut output) = service.terminal_service.attach(&root_id).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !String::from_utf8_lossy(&bytes).contains(expected_argv) {
                bytes.extend_from_slice(&output.recv().await.unwrap().bytes);
            }
        })
        .await
        .expect("launched agent receives host-built argv");

        let expected_root = std::fs::canonicalize(&repo_root).unwrap();
        let root_record = service
            .workspace_service
            .journal
            .session(&root_id)
            .unwrap()
            .expect("root launch journal record");
        assert_eq!(root_record.session.cwd, expected_root.to_string_lossy());
        assert_eq!(root_record.session.agent_type.as_deref(), Some("claude"));
        let spawned_agent = service
            .session_metadata
            .read()
            .get(&root_id)
            .and_then(|meta| meta.spawned_agent.clone());
        assert_eq!(spawned_agent.as_deref(), Some("claude"));

        let replayed_id = service
            .spawn_machine(
                root_req.clone(),
                "device".into(),
                "digest-launch-root".into(),
                target(),
                Instant::now() + Duration::from_secs(15),
                Arc::new(|| Ok(())),
            )
            .await
            .expect("request-id replay returns same pane");
        assert_eq!(replayed_id, root_id);
        assert_eq!(service.terminal_service.list_sessions().len(), 1);

        let manager = service
            .workspace_service
            .worktree_manager(&workspace, false)
            .unwrap();
        let managed_path = manager.worktree_path_for(&workspace, "launch-wt").unwrap();
        manager
            .create_worktree(ferryx_daemon::worktree::CreateWorktreeOptions::new(
                &workspace,
                "launch-wt",
                &managed_path,
            ))
            .unwrap();
        let mut managed_req = request(workspace.clone());
        managed_req.worktree = Some(ferryx_daemon::remote::machine_protocol::WorktreeIdentity {
            ws_id: workspace.clone(),
            slug: "launch-wt".into(),
        });
        managed_req.startup = Startup::AgentLaunch {
            agent_type: "claude".into(),
            model: None,
            effort: None,
            permission_mode: Some("supervised".into()),
        };
        let managed_id = service
            .spawn_machine(
                managed_req,
                "device".into(),
                "digest-launch-managed".into(),
                target(),
                Instant::now() + Duration::from_secs(15),
                Arc::new(|| Ok(())),
            )
            .await
            .expect("managed worktree agent launch succeeds");
        let expected_managed = std::fs::canonicalize(&managed_path).unwrap();
        let managed_record = service
            .workspace_service
            .journal
            .session(&managed_id)
            .unwrap()
            .expect("managed launch journal record");
        assert_eq!(
            managed_record.session.cwd,
            expected_managed.to_string_lossy()
        );
        assert_eq!(managed_record.session.agent_type.as_deref(), Some("claude"));

        let mut ext_req = request(workspace.clone());
        ext_req.worktree_path = Some(ext_wt.to_string_lossy().into_owned());
        ext_req.startup = Startup::AgentLaunch {
            agent_type: "claude".into(),
            model: Some("sonnet".into()),
            effort: None,
            permission_mode: Some("full-access".into()),
        };
        let ext_id = service
            .spawn_machine(
                ext_req,
                "device".into(),
                "digest-launch-ext".into(),
                target(),
                Instant::now() + Duration::from_secs(15),
                Arc::new(|| Ok(())),
            )
            .await
            .expect("external git worktree agent launch succeeds");
        let expected_ext = std::fs::canonicalize(&ext_wt).unwrap();
        let ext_record = service
            .workspace_service
            .journal
            .session(&ext_id)
            .unwrap()
            .expect("external launch journal record");
        assert_eq!(ext_record.session.cwd, expected_ext.to_string_lossy());
        assert_eq!(ext_record.session.agent_type.as_deref(), Some("claude"));

        let pane_count = service.terminal_service.list_sessions().len();
        assert_eq!(pane_count, 3);

        let mut unknown_req = request(workspace.clone());
        unknown_req.startup = Startup::AgentLaunch {
            agent_type: "not-a-real-agent".into(),
            model: None,
            effort: None,
            permission_mode: None,
        };
        assert_eq!(
            service
                .spawn_machine(
                    unknown_req,
                    "device".into(),
                    "digest-launch-unknown".into(),
                    target(),
                    Instant::now() + Duration::from_secs(10),
                    Arc::new(|| Ok(())),
                )
                .await
                .unwrap_err(),
            ferryx_daemon::terminal::launch_startup::AGENT_LAUNCH_UNSUPPORTED
        );

        let mut bad_flag_req = request(workspace.clone());
        bad_flag_req.startup = Startup::AgentLaunch {
            agent_type: "codex".into(),
            model: None,
            effort: None,
            permission_mode: Some("auto".into()),
        };
        assert_eq!(
            service
                .spawn_machine(
                    bad_flag_req,
                    "device".into(),
                    "digest-launch-bad-flag".into(),
                    target(),
                    Instant::now() + Duration::from_secs(10),
                    Arc::new(|| Ok(())),
                )
                .await
                .unwrap_err(),
            ferryx_daemon::terminal::launch_startup::AGENT_LAUNCH_UNSUPPORTED
        );

        let mut uninstalled_req = request(workspace.clone());
        uninstalled_req.startup = Startup::AgentLaunch {
            agent_type: "kimi".into(),
            model: None,
            effort: None,
            permission_mode: None,
        };
        let uninstalled_target = target();
        assert_eq!(
            service
                .spawn_machine(
                    uninstalled_req.clone(),
                    "device".into(),
                    "digest-launch-uninstalled".into(),
                    uninstalled_target.clone(),
                    Instant::now() + Duration::from_secs(10),
                    Arc::new(|| Ok(())),
                )
                .await
                .unwrap_err(),
            ferryx_daemon::terminal::launch_startup::AGENT_NOT_INSTALLED
        );
        assert_eq!(service.terminal_service.list_sessions().len(), pane_count);
        assert!(service
            .workspace_service
            .journal
            .session(&uninstalled_target.session_id)
            .unwrap()
            .is_none());
    })
    .catch_unwind()
    .await;

    for id in service.terminal_service.list_sessions() {
        let _ = service.terminal_service.close_session(&id).await;
        let _ = service.wait_machine_lifecycle(&id).await;
    }
    drop(service);
    drop(owner);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn spawn_machine_agent_launch_covers_checkouts_replay_and_refusals() {
    use std::os::unix::fs::PermissionsExt;
    let root = tokio::task::spawn_blocking(|| {
        let root = tempfile::tempdir().unwrap();
        let repo_root = root.path().join("project");
        let ext_wt = root.path().join("external-wt/lane-launch");
        std::fs::create_dir_all(&repo_root).unwrap();
        std::fs::create_dir_all(ext_wt.parent().unwrap()).unwrap();
        std::fs::create_dir_all(root.path().join("bin")).unwrap();

        ferryx_daemon::worktree::run_git(&repo_root, &["init"]).unwrap();
        ferryx_daemon::worktree::run_git(&repo_root, &["config", "user.email", "test@ferryx.dev"]).unwrap();
        ferryx_daemon::worktree::run_git(&repo_root, &["config", "user.name", "Ferryx Test"]).unwrap();
        std::fs::write(repo_root.join("README.md"), "hello\n").unwrap();
        ferryx_daemon::worktree::run_git(&repo_root, &["add", "README.md"]).unwrap();
        ferryx_daemon::worktree::run_git(&repo_root, &["commit", "-m", "init"]).unwrap();
        ferryx_daemon::worktree::run_git(
            &repo_root,
            &[
                "worktree",
                "add",
                "-b",
                "lane/launch",
                ext_wt.to_str().unwrap(),
            ],
        )
        .unwrap();

        let script = root.path().join("bin/claude");
        std::fs::write(
            &script,
            concat!(
                "#!/bin/sh\n",
                "printf 'LAUNCH_ARGV:%s:%s:%s:%s:%s:%s:END\\n' ",
                "\"$1\" \"$2\" \"$3\" \"$4\" \"$5\" \"$6\"\n",
                "exec /bin/cat\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        root
    })
    .await
    .unwrap();

    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            concat!(module_path!(), "::agent_launch_child"),
            "--nocapture",
        ])
        .env("AGENT_LAUNCH_TEST_ROOT", root.path())
        .env("HOME", root.path())
        // Empty SHELL disables login_shell_path() so macOS path_helper cannot append
        // /usr/local/bin or /opt/homebrew/bin into the isolated PATH.
        .env("SHELL", "")
        .env(
            "PATH",
            std::env::join_paths([
                root.path().join("bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
            ])
            .unwrap(),
        )
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(60), child.wait()).await;
    if result.is_err() {
        child.kill().await.unwrap();
        child.wait().await.unwrap();
    }
    tokio::task::spawn_blocking(move || ferryx_daemon::support::remove_root(root).unwrap())
        .await
        .unwrap();
    assert!(result.unwrap().unwrap().success());
}
