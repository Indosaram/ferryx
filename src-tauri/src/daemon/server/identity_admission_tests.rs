use super::*;
use crate::daemon::protocol::AgentLauncher;

fn report_provider(launcher: Option<AgentLauncher>) -> AgentProviderSession {
    AgentProviderSession {
        launcher,
        key: AgentProviderSessionKey::SessionId,
        id: "0c7ba39e-4c8f-4a53-9d32-5a0f1e2d3c4b".into(),
        transcript_path: Some("/home/u/.omo/agent/sessions/p/0c7ba39e.jsonl".into()),
    }
}

#[test]
fn an_omo_report_from_an_mhc_owned_pane_becomes_maho() {
    // The bug: a reloaded pane's stored report still says `omo`, and `mhc` is what owns it.
    let resolved = effective_report("omo", Some(report_provider(None)), OwnerProof::Mhc);
    assert_eq!(resolved.agent, "maho");
    let provider = resolved.provider.expect("the provider is preserved");
    assert_eq!(provider.launcher, Some(AgentLauncher::Mhc));
    // Only the identity moves: the conversation it names is untouched.
    assert_eq!(
        (provider.key, provider.id.as_str(), provider.transcript_path),
        (
            AgentProviderSessionKey::SessionId,
            "0c7ba39e-4c8f-4a53-9d32-5a0f1e2d3c4b",
            Some("/home/u/.omo/agent/sessions/p/0c7ba39e.jsonl".to_string())
        )
    );
}

#[test]
fn an_omo_report_from_any_other_owner_stays_omo() {
    for owner in [OwnerProof::Other("zsh"), OwnerProof::None] {
        let resolved = effective_report("omo", Some(report_provider(None)), owner);
        assert_eq!(resolved.agent, "omo");
        assert_eq!(resolved.provider.unwrap().launcher, None);
    }
    // A walk that proved a genuine omo owner keeps omo even when the report names mhc.
    let omo_owned = effective_report(
        "omo",
        Some(report_provider(Some(AgentLauncher::Mhc))),
        OwnerProof::Other("omo"),
    );
    assert_eq!(omo_owned.agent, "omo");
}

#[test]
fn an_unproven_omo_report_with_the_mhc_launcher_becomes_maho() {
    // mhc's built-in Ferryx extension reports `omo` + launcher `mhc`; a machine pane has no
    // local process walk, so the report itself is the only witness.
    let resolved = effective_report(
        "omo",
        Some(report_provider(Some(AgentLauncher::Mhc))),
        OwnerProof::None,
    );
    assert_eq!(resolved.agent, "maho");
    assert_eq!(
        resolved
            .provider
            .expect("the provider is preserved")
            .launcher,
        None
    );
}

#[test]
fn a_maho_claim_keeps_a_launcher_only_when_this_daemon_proved_it() {
    // Proven: the pane really is mhc, so the launcher stands.
    let proven = effective_report(
        "maho",
        Some(report_provider(Some(AgentLauncher::Mhc))),
        OwnerProof::Mhc,
    );
    assert_eq!(proven.agent, "maho");
    assert_eq!(proven.provider.unwrap().launcher, Some(AgentLauncher::Mhc));
    // Unproven: the field alone may not claim omo's store semantics. Still admitted.
    let unproven = effective_report(
        "maho",
        Some(report_provider(Some(AgentLauncher::Mhc))),
        OwnerProof::Other("claude"),
    );
    assert_eq!(unproven.agent, "maho");
    assert_eq!(unproven.provider.unwrap().launcher, None);
}

#[test]
fn every_other_agent_is_returned_exactly_as_reported() {
    // The regression guard: this change must not touch any other agent's identity.
    for agent in ["claude", "codex", "kimi", "copilot", "gjc", "pi", "crush"] {
        let reported = report_provider(None);
        let resolved = effective_report(agent, Some(reported.clone()), OwnerProof::Mhc);
        assert_eq!(resolved.agent, agent);
        assert_eq!(resolved.provider, Some(reported));
    }
    // And a pane with no provider at all still resolves, without inventing one.
    let bare = effective_report("omo", None, OwnerProof::Mhc);
    assert_eq!(bare.agent, "maho");
    assert_eq!(bare.provider, None);
}

#[test]
fn a_store_file_alone_never_raises_a_report_to_an_admitted_identity() {
    // `maho` is the family where a store-only escape would be widest: its launcher variant
    // makes `provider_has_no_process_bound_session` true, so "no discovery" and "discovery
    // found nothing" would be indistinguishable if the id were taken on faith. A report that
    // names some other session's real record must therefore be refused, not elevated.
    assert_eq!(
        ingress_admission_identity("maho", "theirs", true, None, true),
        IngressAdmissionIdentity::Refused
    );
    // The same report is admitted once discovery reads *this* id off the pane's own process.
    assert_eq!(
        ingress_admission_identity("maho", "theirs", true, Some("theirs"), true),
        IngressAdmissionIdentity::WithoutPath
    );
    // And a discovered id that differs is still refused, path or no path.
    assert_eq!(
        ingress_admission_identity("maho", "theirs", true, Some("mine"), true),
        IngressAdmissionIdentity::Refused
    );
    // Store evidence is required in its own right: discovery plus a foreign path is refused.
    assert_eq!(
        ingress_admission_identity("maho", "theirs", true, Some("theirs"), false),
        IngressAdmissionIdentity::Refused
    );
    // A pathless report keeps its identity: there is no path to prove or destroy.
    assert_eq!(
        ingress_admission_identity("maho", "theirs", false, None, false),
        IngressAdmissionIdentity::AsReported
    );
    // An agent whose CLI keeps no process-bound record may prove itself by its own store
    // file for the reported id - that is the case this escape exists for, and it is decided
    // by the registry entry, not by the launcher.
    let store_only = crate::agent_detect::registry::ids().find(|agent| {
        agent_has_no_process_bound_session(agent)
            && crate::terminal::resume_cwd::machine_admits_agent(agent)
            && crate::agent_detect::registry::launch_binary(agent, "mhc").is_some()
    });
    if let Some(agent) = store_only {
        assert_eq!(
            ingress_admission_identity(agent, "mine", true, None, true),
            IngressAdmissionIdentity::WithoutPath,
            "{agent}: its own store file is the proof when nothing else can be"
        );
    }
}

/// A pane program that runs as `mhc`: `cat` under that name prints a marker, then idles on the PTY.
///
/// A spawn returns once the child's exec is under way, which on Linux is before the new argv is
/// in place: the process table then shows `[comm]` and the owner walk proves nothing. The marker
/// is written by the program itself, so reading it is proof the walk can see `mhc`.
#[cfg(unix)]
fn mhc_command(bin: &std::path::Path) -> portable_pty::CommandBuilder {
    let marker = bin.join("running");
    std::fs::write(&marker, MHC_RUNNING).unwrap();
    let mhc = bin.join("mhc");
    std::os::unix::fs::symlink("/bin/cat", &mhc).unwrap();
    let mut command = portable_pty::CommandBuilder::new(&mhc);
    command.arg(&marker);
    command.arg("-");
    command
}

#[cfg(unix)]
const MHC_RUNNING: &str = "mhc-pane-running";

#[cfg(unix)]
async fn await_mhc_running(server: &DaemonServer, session_id: &str) {
    let (mut output, mut live) = server
        .terminal_service()
        .output_hub()
        .observe_for_test(session_id)
        .expect("the pane publishes output");
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !output
            .windows(MHC_RUNNING.len())
            .any(|window| window == MHC_RUNNING.as_bytes())
        {
            let chunk = live.recv().await.expect("the pane stays open");
            output.extend_from_slice(&chunk.bytes);
        }
    })
    .await
    .expect("the pane runs mhc");
}

/// Registers a workspace and spawns one pane whose PTY root really is `mhc`, so the process
/// walk proves ownership the way it does in production rather than through a stub. The
/// returned directories are keep-alives: the workspace and the launcher's own directory must
/// outlive the pane, because the child resolves `mhc` from it at exec time.
#[cfg(unix)]
async fn server_with_mhc_owned_pane(
    request_id: &str,
) -> (
    std::sync::Arc<DaemonServer>,
    tempfile::TempDir,
    tempfile::TempDir,
    String,
) {
    let server = std::sync::Arc::new(DaemonServer::new_with_paths(None, None));
    let repo = tempfile::tempdir().unwrap();
    let _ = std::process::Command::new("git")
        .arg("init")
        .current_dir(repo.path())
        .output();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();
    // A symlink keeps `argv[0]` spelled `mhc` while the body is a real program that idles.
    let bin = tempfile::tempdir().unwrap();
    server
        .session_service()
        .set_test_shell_command(mhc_command(bin.path()));
    let session_id = server
        .handle_spawn(
            request_id,
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
            None,
        )
        .await
        .unwrap();
    await_mhc_running(&server, &session_id).await;
    (server, repo, bin, session_id)
}

fn reloaded_omo_state(session_id: &str) -> crate::daemon::agent_state::AgentState {
    crate::daemon::agent_state::AgentState {
        session_id: session_id.to_string(),
        state: "idle".to_string(),
        agent: Some("omo".to_string()),
        provider_session: Some(AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: "0c7ba39e-4c8f-4a53-9d32-5a0f1e2d3c4b".to_string(),
            transcript_path: Some("/home/u/.omo/agent/sessions/p/0c7ba39e.jsonl".to_string()),
        }),
        detail: None,
        origin: crate::daemon::protocol::AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    }
}

// The whole point of the split, executed: a pane reloaded after the binary rename replays the
// name it reported before, and nothing re-reports on its own. Only a walk of the pane's own
// process can retire `omo`, so this drives the production reconcile path over a real PTY.
#[cfg(unix)]
#[tokio::test]
async fn a_reloaded_omo_pane_owned_by_mhc_is_corrected_and_keeps_its_conversation() {
    let (server, _repo, _bin, session_id) = server_with_mhc_owned_pane("reconcile-qa-mhc").await;
    let retained = reloaded_omo_state(&session_id);
    server.agent_states.publish_canonical(retained.clone());

    assert!(server.reconcile_retained_identity(&session_id).await);

    let corrected = server.agent_states.current(&session_id).unwrap();
    assert_eq!(corrected.agent.as_deref(), Some("maho"));
    let provider = corrected.provider_session.as_ref().unwrap();
    assert_eq!(provider.launcher, Some(AgentLauncher::Mhc));
    // Identity only: the conversation and the activity are the pane's, not the correction's.
    let before = retained.provider_session.as_ref().unwrap();
    assert_eq!(provider.id, before.id);
    assert_eq!(provider.transcript_path, before.transcript_path);
    assert_eq!(corrected.state, retained.state);
    assert!(matches!(
        corrected.origin,
        crate::daemon::protocol::AgentStateOrigin::Agent
    ));

    // A second pass recomputes an already-equal correction and emits nothing.
    assert!(!server.reconcile_retained_identity(&session_id).await);
    server
        .terminal_service()
        .close_session(&session_id)
        .await
        .unwrap();
}

// The correction is a proof, never an assumption: a pane whose process the walk cannot call
// `mhc` keeps exactly what it reported.
#[cfg(unix)]
#[tokio::test]
async fn a_pane_whose_process_is_not_mhc_keeps_the_name_it_reported() {
    let server = std::sync::Arc::new(DaemonServer::new_with_paths(None, None));
    let repo = tempfile::tempdir().unwrap();
    let _ = std::process::Command::new("git")
        .arg("init")
        .current_dir(repo.path())
        .output();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();
    let session_id = server
        .handle_spawn(
            "reconcile-qa-shell",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: Some("/bin/sh".to_string()),
            },
            None,
        )
        .await
        .unwrap();
    let retained = reloaded_omo_state(&session_id);
    server.agent_states.publish_canonical(retained.clone());

    assert!(!server.reconcile_retained_identity(&session_id).await);
    assert_eq!(server.agent_states.current(&session_id).unwrap(), retained);
    server
        .terminal_service()
        .close_session(&session_id)
        .await
        .unwrap();
}

// A pane owned by `mhc` but running some other agent is out of this correction's scope: the
// walk proves the launcher, not the agent, and only the `omo`/`maho` pair was renamed.
#[cfg(unix)]
#[tokio::test]
async fn a_foreign_agent_in_an_mhc_pane_is_never_renamed() {
    let (server, _repo, _bin, session_id) =
        server_with_mhc_owned_pane("reconcile-qa-foreign").await;
    let mut retained = reloaded_omo_state(&session_id);
    retained.agent = Some("claude".to_string());
    retained.provider_session.as_mut().unwrap().launcher = None;
    server.agent_states.publish_canonical(retained.clone());

    assert!(!server.reconcile_retained_identity(&session_id).await);
    assert_eq!(server.agent_states.current(&session_id).unwrap(), retained);
    server
        .terminal_service()
        .close_session(&session_id)
        .await
        .unwrap();
}

// Paired attach describes a desktop pane through `machine_detail`. Ingress must not read that
// as machine ownership: it would skip the owner walk, drop the `mhc` launcher and leave a
// `.omo` path no resume accepts (AGENT_RESUME_INVALID).
#[cfg(unix)]
#[tokio::test]
async fn a_desktop_gui_mhc_pane_in_a_cataloged_workspace_keeps_its_launcher_on_ingress() {
    let (server, _repo, _bin, session_id) =
        server_with_mhc_owned_pane("ingress-desktop-mhc-cataloged").await;
    let sessions = server.session_service().clone();
    let epoch = crate::scoped_contracts::Epoch(sessions.epoch);

    // Precondition: paired-attach `machine_detail` really does project this desktop GUI pane
    // via `desktop_gui_detail`, while `machine_journal_detail` knows it is not machine-owned.
    assert!(matches!(
        sessions.machine_detail(&session_id, epoch),
        Ok(crate::remote::machine_protocol::SessionDetail::Running { .. })
    ));
    assert_eq!(
        sessions.machine_journal_detail(&session_id).unwrap_err(),
        "SESSION_NOT_FOUND"
    );

    let transcript =
        "/Users/indo/.omo/agent/sessions/--Users-indo--/2026-12-22T02-17-27-934Z_01a29b8a-167e-7b31-9eb3-1950adfab473.jsonl";
    for (reported_agent, reported_launcher) in [
        ("omo", Some(AgentLauncher::Mhc)),
        ("maho", Some(AgentLauncher::Mhc)),
        ("maho", None),
    ] {
        let report = (
            session_id.clone(),
            "working".to_string(),
            Some(reported_agent.to_string()),
            Some(AgentProviderSession {
                launcher: reported_launcher,
                key: AgentProviderSessionKey::SessionId,
                id: "01a29b8a-167e-7b31-9eb3-1950adfab473".to_string(),
                transcript_path: Some(transcript.to_string()),
            }),
            None,
        );
        let (outcome, state) = server
            .resolve_agent_state_report(
                &sessions,
                report,
                crate::daemon::protocol::AgentStateOrigin::Agent,
                None,
            )
            .await
            .expect("local desktop mhc report must resolve");
        assert_eq!(outcome, IngressOutcome::Local);
        assert_eq!(state.agent.as_deref(), Some("maho"));
        let provider = state
            .provider_session
            .as_ref()
            .expect("provider_session must be published");
        assert_eq!(provider.launcher, Some(AgentLauncher::Mhc));
        assert_eq!(provider.transcript_path.as_deref(), Some(transcript));
        let plan = crate::terminal::shell::resolve_agent_resume_plan("maho", provider)
            .expect("published maho+mhc provider must build a valid resume plan");
        assert_eq!(plan.program, "mhc");
        assert_eq!(
            plan.args,
            vec!["--session", "01a29b8a-167e-7b31-9eb3-1950adfab473"]
        );
    }

    server
        .terminal_service()
        .close_session(&session_id)
        .await
        .unwrap();
}

// Security guard: fixing desktop GUI ingress must still run `prove_pane_owner` and strip an
// unproven `mhc` launcher when the pane's actual process is not `mhc`.
#[cfg(unix)]
#[tokio::test]
async fn a_desktop_gui_non_mhc_pane_still_strips_an_unproven_mhc_launcher_on_ingress() {
    let server = std::sync::Arc::new(DaemonServer::new_with_paths(None, None));
    let repo = tempfile::tempdir().unwrap();
    let _ = std::process::Command::new("git")
        .arg("init")
        .current_dir(repo.path())
        .output();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();
    let session_id = server
        .handle_spawn(
            "ingress-desktop-shell-cataloged",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: Some("/bin/sh".to_string()),
            },
            None,
        )
        .await
        .unwrap();
    let sessions = server.session_service().clone();
    let report = (
        session_id.clone(),
        "working".to_string(),
        Some("maho".to_string()),
        Some(report_provider(Some(AgentLauncher::Mhc))),
        None,
    );
    let (outcome, state) = server
        .resolve_agent_state_report(
            &sessions,
            report,
            crate::daemon::protocol::AgentStateOrigin::Agent,
            None,
        )
        .await
        .expect("local desktop report must resolve");
    assert_eq!(outcome, IngressOutcome::Local);
    assert_eq!(state.agent.as_deref(), Some("maho"));
    assert_eq!(
        state
            .provider_session
            .as_ref()
            .expect("provider preserved")
            .launcher,
        None,
        "a non-mhc pane must not retain a forged mhc launcher"
    );
    server
        .terminal_service()
        .close_session(&session_id)
        .await
        .unwrap();
}

/// Ingress must publish the provider session the machine owner admitted, not the claim it was
/// handed: the owner proves mhc from the pane's PTY and drops the path.
#[cfg(unix)]
#[tokio::test]
async fn a_machine_owned_mhc_pane_publishes_the_owner_admitted_provider() {
    let root = tempfile::tempdir().unwrap();
    for path in ["project", "bin", ".omo/agent/sessions/project"] {
        std::fs::create_dir_all(root.path().join(path)).unwrap();
    }
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "daemon::server::identity_admission_tests::machine_owned_mhc_ingress_child",
            "--nocapture",
        ])
        .env("MACHINE_MHC_INGRESS_ROOT", root.path())
        .env("HOME", root.path())
        .env("SHELL", "/bin/sh")
        .env_remove("OMO_CODING_AGENT_DIR")
        .env_remove("SENPI_CODING_AGENT_DIR")
        .env_remove("OMO_CODING_AGENT_SESSION_DIR")
        .env_remove("SENPI_CODING_AGENT_SESSION_DIR")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let status = tokio::time::timeout(std::time::Duration::from_secs(60), child.wait())
        .await
        .expect("the child finishes")
        .unwrap();
    assert!(status.success());
}

/// Child half of the test above, in its own process so HOME cannot reach a concurrent test.
#[cfg(unix)]
#[tokio::test]
async fn machine_owned_mhc_ingress_child() {
    let Some(root) = std::env::var_os("MACHINE_MHC_INGRESS_ROOT") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let project = std::fs::canonicalize(root.join("project")).unwrap();
    let server = std::sync::Arc::new(DaemonServer::new_with_paths(
        Some(root.join("config")),
        Some(root.join("auth")),
    ));
    let sessions = server.session_service().clone();
    let workspace_id = sessions
        .workspace_service
        .register_machine(project.to_str().unwrap())
        .unwrap();
    sessions.set_test_shell_command(mhc_command(&root.join("bin")));
    let session_id = sessions
        .spawn_machine(
            crate::remote::machine_protocol::CreateSessionRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                workspace_id,
                worktree: None,
                worktree_path: None,
                cols: 80,
                rows: 24,
                inherit_from_session_id: None,
                cwd_relative: None,
                startup: crate::remote::machine_protocol::Startup::Shell,
                shell: None,
            },
            "device".into(),
            "digest".into(),
            crate::remote::machine_protocol::RemoteTerminalTarget {
                machine_id: "test-machine".into(),
                daemon_epoch: crate::scoped_contracts::Epoch(sessions.epoch),
                session_id: uuid::Uuid::new_v4().to_string(),
            },
            std::time::Instant::now() + std::time::Duration::from_secs(30),
            std::sync::Arc::new(|| Ok(())),
        )
        .await
        .unwrap();
    await_mhc_running(&server, &session_id).await;
    let provider_id = "01a29b8a-167e-7b31-9eb3-1950adfab473";
    let transcript = root.join(format!(
        ".omo/agent/sessions/project/2026-12-22T02-17-27-934Z_{provider_id}.jsonl"
    ));
    std::fs::write(
        &transcript,
        serde_json::json!({"type": "session", "id": provider_id, "cwd": project}).to_string(),
    )
    .unwrap();
    let (outcome, state) = server
        .resolve_agent_state_report(
            &sessions,
            (
                session_id.clone(),
                "working".to_string(),
                Some("omo".to_string()),
                Some(AgentProviderSession {
                    launcher: Some(AgentLauncher::Mhc),
                    key: AgentProviderSessionKey::SessionId,
                    id: provider_id.to_string(),
                    transcript_path: Some(transcript.to_string_lossy().into_owned()),
                }),
                None,
            ),
            crate::daemon::protocol::AgentStateOrigin::Agent,
            None,
        )
        .await
        .expect("the machine pane's report resolves");
    assert_eq!(outcome, IngressOutcome::Admitted);
    assert_eq!(state.agent.as_deref(), Some("maho"));
    let provider = state.provider_session.expect("the admitted provider");
    assert_eq!(provider.id, provider_id);
    assert_eq!(provider.launcher, Some(AgentLauncher::Mhc));
    assert_eq!(provider.transcript_path, None);
    server
        .terminal_service()
        .close_session(&session_id)
        .await
        .unwrap();
    sessions.wait_machine_lifecycle(&session_id).await.unwrap();
}
