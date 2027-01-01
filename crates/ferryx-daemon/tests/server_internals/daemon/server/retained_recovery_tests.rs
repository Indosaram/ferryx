use super::*;
use std::os::unix::fs::PermissionsExt;

fn fixture() -> (tempfile::TempDir, Arc<DaemonServer>) {
    let dir = tempfile::Builder::new()
        .prefix("fxrc")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let daemon = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    ));
    (dir, daemon)
}

fn dead_socket(dir: &Path) -> PathBuf {
    let mut process = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let pid = process.id();
    process.wait().unwrap();
    let path = dir.join(format!("legacy-{pid}-1.sock"));
    crate::test_support::stale_unix_socket(&path);
    path
}

async fn request(daemon: &Arc<DaemonServer>, value: DaemonRequest) -> DaemonResponse {
    let (client, server) = tokio::io::duplex(65536);
    let serving = daemon.clone();
    let task = tokio::spawn(async move { serving.handle_client(server).await });
    let (read, mut write) = tokio::io::split(client);
    let mut bytes = serde_json::to_vec(&value).unwrap();
    bytes.push(b'\n');
    write.write_all(&bytes).await.unwrap();
    let mut reader = BufReader::new(read);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    drop(write);
    drop(reader);
    task.await.unwrap();
    serde_json::from_str(&line).unwrap()
}

/// Until the panes of the earlier daemon have been looked at, the list lacks them.
#[tokio::test]
async fn summaries_are_partial_until_the_earlier_panes_are_planned() {
    use crate::remote::machine_protocol::Completeness;
    use ferryx_daemon::daemon::pane_continuity::generation::{
        read_generation, DaemonStart, GenerationStart,
    };
    use ferryx_daemon::daemon::pane_continuity::store::PANE_RECORDS_FILE_NAME;
    let (dir, daemon) = fixture();
    let service = &daemon.session_service;
    let completeness = || async {
        match request(&daemon, DaemonRequest::ListSessionSummaries).await {
            DaemonResponse::ListSessionSummariesOk { completeness, .. } => completeness,
            other => panic!("unexpected response: {other:?}"),
        }
    };
    assert_eq!(completeness().await, Completeness::Complete);

    let start = GenerationStart {
        epoch: service.epoch,
        start: DaemonStart::Cold,
        crash_log: None,
        remote_sessions: dir.path().join("remote_sessions.json"),
        previous_owner: None,
        held: Default::default(),
        predecessor_pids: Vec::new(),
    };
    let pending = Arc::new(read_generation(&service.pane_continuity, start));
    // A file cannot be renamed over a directory.
    let records = dir.path().join(PANE_RECORDS_FILE_NAME);
    if records.exists() {
        std::fs::remove_file(&records).unwrap();
    }
    std::fs::create_dir(&records).unwrap();
    assert!(service
        .open_pane_generation_or_defer(pending)
        .await
        .is_none());
    assert_eq!(completeness().await, Completeness::Partial);
}

/// A removal that failed to close the panes or forget the layout, and fails again when the same
/// folder is added, keeps the project out until it is finished.
#[tokio::test]
async fn a_project_is_not_added_again_before_its_removal_is_finished() {
    use ferryx_daemon::daemon::pane_continuity::records::SpawnedPane;
    use ferryx_daemon::daemon::pane_continuity::store::{
        PaneState, PANE_LAYOUTS_FILE_NAME, PANE_RECORDS_FILE_NAME,
    };
    for file in [PANE_RECORDS_FILE_NAME, PANE_LAYOUTS_FILE_NAME] {
        let (dir, daemon) = fixture();
        let service = &daemon.session_service;
        let repo = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let register = |id: &str, folder: &Path| DaemonRequest::RegisterWorkspace {
            workspace_id: id.into(),
            repo_root: folder.to_str().unwrap().into(),
            is_listed: false,
        };
        let added = request(&daemon, register("ws", repo.path())).await;
        assert!(matches!(added, DaemonResponse::RegisterWorkspaceOk));
        let record = SpawnedPane {
            session_id: "a",
            workspace_id: "ws",
            worktree: None,
            cwd: repo.path().to_str().unwrap().into(),
            size: (80, 24),
            client_request_id: "a",
            account_id: None,
            shell: None,
            startup: None,
            pid: None,
            restore: None,
        }
        .into_record();
        let Ok(()) = service
            .pane_continuity
            .update_records_blocking(|file| {
                file.records.insert("a".into(), record);
                Ok::<_, std::convert::Infallible>(())
            })
            .unwrap();
        let tab = crate::remote::machine_protocol::SharedTab {
            content: None,
            id: "tab".into(),
            kind: "terminal".into(),
            label: "tab".into(),
            pinned: false,
            custom_label: None,
            unpinned: false,
            pane_tree: Some(crate::remote::machine_protocol::SharedPane::leaf(
                "leaf", "a",
            )),
        };
        service.put_layout("ws", 0, vec![tab]).await.unwrap();

        // A file cannot be renamed over a directory.
        let path = dir.path().join(file);
        let block = || {
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir(&path).unwrap();
        };
        if file == PANE_RECORDS_FILE_NAME {
            block();
            assert!(service.handle_unregister_workspace("ws").await.is_err());
        } else {
            // This file also holds the record of the removal, so the first failure is a crash.
            service.record_removal("ws").await.unwrap();
            service.workspace_service.unregister("ws").unwrap();
            block();
        }
        assert!(service.pane_continuity.layouts().removals.contains("ws"));

        // The desktop still lists the project, which must not make the removal count as undone.
        let sync = || DaemonRequest::SyncDesktopLocalProjects {
            projects: vec![crate::remote::workspace_catalog::DesktopLocalProject {
                workspace_id: "ws".into(),
                repo_root: repo.path().to_path_buf(),
            }],
        };
        let members = || {
            let catalog = service.workspace_service.catalog().unwrap();
            catalog.desktop_local_projects.unwrap_or_default().len()
        };
        let synced = request(&daemon, sync()).await;
        assert!(matches!(synced, DaemonResponse::RegisterWorkspaceOk));
        assert_eq!(members(), 0, "{file}");
        assert!(service.pane_continuity.layouts().removals.contains("ws"));

        match request(&daemon, register("ws", repo.path())).await {
            DaemonResponse::Error { code, details, .. } => {
                assert_eq!(code.as_deref(), Some("MACHINE_SERVICE_UNAVAILABLE"));
                assert_eq!(details.unwrap()["retryable"], true);
            }
            answer => panic!("{file}: {answer:?}"),
        }
        assert!(!daemon.workspace_registry.contains("ws"), "{file}");
        // Another project is not held up.
        let added = request(&daemon, register("other", other.path())).await;
        assert!(matches!(added, DaemonResponse::RegisterWorkspaceOk));

        // Behind the run the first sync started, so the next sync finds none active.
        assert!(service.finish_recorded_removals().await.contains("ws"));
        let mut events = service.remote_event_tx.subscribe();
        std::fs::remove_dir(&path).unwrap();
        let synced = request(&daemon, sync()).await;
        assert!(matches!(synced, DaemonResponse::RegisterWorkspaceOk));
        // The layouts that went are announced on the same channel.
        let resync = async {
            while events.recv().await.unwrap().event != "desktop_local_projects_resync" {}
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), resync)
            .await
            .expect("the desktop is asked for its list again");
        let synced = request(&daemon, sync()).await;
        assert!(matches!(synced, DaemonResponse::RegisterWorkspaceOk));
        // The list alone does not add the project again; the request below does.
        assert_eq!(members(), 0, "{file}");
        let records = service.pane_continuity.records();
        assert_eq!(records.records["a"].state, PaneState::Closed, "{file}");
        let added = request(&daemon, register("ws", repo.path())).await;
        assert!(matches!(added, DaemonResponse::RegisterWorkspaceOk));
        let synced = request(&daemon, sync()).await;
        assert!(matches!(synced, DaemonResponse::RegisterWorkspaceOk));
        assert_eq!(members(), 1, "{file}");
        assert_eq!(service.layout("ws").revision, 0, "{file}");

        let next = DaemonServer::new_with_paths(
            Some(dir.path().join("config")),
            Some(dir.path().join("auth")),
        );
        let service = &next.session_service;
        service.plan_pane_recovery(false, None).await;
        assert!(service.recovery.take_next().is_none(), "{file}");
        let records = service.pane_continuity.records();
        assert_eq!(records.records["a"].state, PaneState::Closed, "{file}");
    }
}

/// Each window registers the projects it lists whenever another one is opened in it. Only somebody
/// who adds the project brings back one that was removed.
#[tokio::test]
async fn a_window_that_repeats_its_projects_brings_back_no_removed_one() {
    let dir = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let daemon = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    ));
    let register = |is_listed: bool| DaemonRequest::RegisterWorkspace {
        workspace_id: "ws".into(),
        repo_root: repo.path().to_str().unwrap().into(),
        is_listed,
    };
    // One that was never removed is registered, as after the daemon lost its catalog.
    let listed = request(&daemon, register(true)).await;
    assert!(matches!(listed, DaemonResponse::RegisterWorkspaceOk));
    daemon.handle_unregister_workspace("ws").await.unwrap();
    for (is_listed, is_back) in [(true, false), (false, true), (true, true)] {
        let answer = request(&daemon, register(is_listed)).await;
        match answer {
            DaemonResponse::RegisterWorkspaceOk => assert!(is_back),
            DaemonResponse::Error { code, .. } => {
                assert!(!is_back);
                assert_eq!(code.as_deref(), Some("PROJECT_NOT_FOUND"));
            }
            answer => panic!("{answer:?}"),
        }
        assert_eq!(daemon.workspace_registry.contains("ws"), is_back);
    }
}

fn persist_ssh(daemon: &DaemonServer, id: &str) {
    let mut saved = crate::session::PersistedWorkspaceSession {
        version: 3,
        ..Default::default()
    };
    saved.extra.insert(
        "remoteSessions".into(),
        serde_json::json!([handover_persistence_record(id, "existing-target")]),
    );
    crate::session::save_session_to_path(&daemon.remote_sessions_path, &saved).unwrap();
}

#[tokio::test]
async fn retained_recovery_retries_dead_predecessor_without_replacing_ssh_target() {
    let (dir, _) = fixture();
    let (_reads, receiver) = tokio::sync::mpsc::unbounded_channel();
    let (_, inner_reads) = tokio::sync::mpsc::unbounded_channel();
    let helper = Arc::new(RetryHelper {
        inner: LiveFakeHelper {
            reads: tokio::sync::Mutex::new(inner_reads),
            written: tokio::sync::watch::channel(Vec::new()).0,
        },
        reads: tokio::sync::Mutex::new(receiver),
    });
    let terminals = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(
        RetryConnector(helper.clone()),
    )));
    let daemon = Arc::new(DaemonServer::new_with_terminal_service(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
        Some(terminals),
    ));
    persist_ssh(&daemon, "retained-ssh");
    let peer = Arc::new(crate::daemon::proxy::LegacyPeer::new(
        dead_socket(dir.path()),
        vec!["retained-ssh".into()],
    ));
    daemon.session_router.add_legacy_peer(peer);

    let (first, second) = tokio::join!(
        request(
            &daemon,
            DaemonRequest::RetryRemoteSession {
                session_id: "retained-ssh".into()
            }
        ),
        request(
            &daemon,
            DaemonRequest::RetryRemoteSession {
                session_id: "retained-ssh".into()
            }
        ),
    );

    assert!(
        matches!(first, DaemonResponse::RetryRemoteSessionOk),
        "{first:?}"
    );
    assert!(
        matches!(second, DaemonResponse::RetryRemoteSessionOk),
        "{second:?}"
    );
    let mut states = daemon
        .terminal_service
        .remote()
        .subscribe("retained-ssh")
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        states.wait_for(|details| {
            details.state == crate::terminal::remote::RemoteConnectionState::Connected
        }),
    )
    .await
    .unwrap()
    .unwrap();
    let details = daemon
        .terminal_service
        .remote()
        .details("retained-ssh")
        .unwrap();
    assert_eq!(
        details.descriptor.target.backend_session_id,
        "existing-target"
    );
    assert_eq!(details.descriptor.target.owner_id, "owner");
    assert_eq!(
        details.descriptor.target.epoch,
        crate::scoped_contracts::Epoch(1)
    );
    assert_eq!(
        daemon.terminal_service.remote().list(),
        vec!["retained-ssh"]
    );
    assert!(daemon
        .session_router
        .find_legacy_peer_for_session("retained-ssh")
        .is_none());
    daemon
        .restore_remote_sessions_at(daemon.remote_sessions_path.clone())
        .await
        .unwrap();
    assert_eq!(
        daemon.terminal_service.remote().list(),
        vec!["retained-ssh"]
    );
    daemon
        .terminal_service
        .remote()
        .close("retained-ssh")
        .await
        .unwrap();
}

#[tokio::test]
async fn retained_recovery_keeps_route_when_predecessor_process_is_alive() {
    let (dir, daemon) = fixture();
    persist_ssh(&daemon, "retained-ssh");
    let path = dir
        .path()
        .join(format!("legacy-{}-1.sock", std::process::id()));
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    daemon
        .session_router
        .add_legacy_peer(Arc::new(crate::daemon::proxy::LegacyPeer::new(
            path,
            vec!["retained-ssh".into()],
        )));

    let result = request(
        &daemon,
        DaemonRequest::RetryRemoteSession {
            session_id: "retained-ssh".into(),
        },
    )
    .await;

    assert!(matches!(result, DaemonResponse::Error { .. }));
    assert!(!daemon.terminal_service.remote().contains("retained-ssh"));
    assert!(daemon
        .session_router
        .find_legacy_peer_for_session("retained-ssh")
        .is_some());
}

/// A session whose generation exited and that has no record in a readable table ended with that
/// generation: its route is dropped (so later requests answer SESSION_NOT_FOUND instead of dialling
/// a socket that is gone), the dead generation stops being routed once it routes nothing, and
/// nothing is spawned in its place.
#[tokio::test]
async fn retained_recovery_drops_an_unrestorable_route_to_a_dead_predecessor_without_spawning() {
    let (dir, daemon) = fixture();
    persist_ssh(&daemon, "unrelated-ssh");
    daemon
        .session_router
        .add_legacy_peer(Arc::new(crate::daemon::proxy::LegacyPeer::new(
            dead_socket(dir.path()),
            vec!["missing".into()],
        )));

    let result = request(
        &daemon,
        DaemonRequest::RetryRemoteSession {
            session_id: "missing".into(),
        },
    )
    .await;

    assert!(matches!(result, DaemonResponse::Error { .. }));
    assert!(daemon.terminal_service.list_sessions().is_empty());
    assert!(daemon
        .session_router
        .find_legacy_peer_for_session("missing")
        .is_none());
    assert!(daemon.session_router.legacy_peers().is_empty());
}

/// A corrupt record table is quarantined and reads as "no session", which says nothing about this
/// one: the route to the dead generation stays so a repaired table can still restore it.
#[tokio::test]
async fn retained_recovery_keeps_the_route_when_the_record_table_is_corrupt() {
    let (dir, daemon) = fixture();
    let table = daemon.remote_sessions_path.clone();
    std::fs::create_dir_all(table.parent().unwrap()).unwrap();
    std::fs::write(&table, b"{ not a session table").unwrap();
    daemon
        .session_router
        .add_legacy_peer(Arc::new(crate::daemon::proxy::LegacyPeer::new(
            dead_socket(dir.path()),
            vec!["retained-ssh".into()],
        )));

    let result = request(
        &daemon,
        DaemonRequest::RetryRemoteSession {
            session_id: "retained-ssh".into(),
        },
    )
    .await;

    assert!(matches!(result, DaemonResponse::Error { .. }));
    assert!(daemon.terminal_service.list_sessions().is_empty());
    assert!(daemon
        .session_router
        .find_legacy_peer_for_session("retained-ssh")
        .is_some());
    assert_eq!(daemon.session_router.legacy_peers().len(), 1);
}

/// A session directory that exists but holds no record table yet is an empty table: nothing can
/// restore the session, so the route to the dead generation is dropped.
#[tokio::test]
async fn retained_recovery_drops_the_route_when_the_record_table_was_never_written() {
    let (dir, daemon) = fixture();
    let table = daemon.remote_sessions_path.clone();
    std::fs::create_dir_all(table.parent().unwrap()).unwrap();
    assert!(!table.exists());
    daemon
        .session_router
        .add_legacy_peer(Arc::new(crate::daemon::proxy::LegacyPeer::new(
            dead_socket(dir.path()),
            vec!["retained-ssh".into()],
        )));

    let result = request(
        &daemon,
        DaemonRequest::RetryRemoteSession {
            session_id: "retained-ssh".into(),
        },
    )
    .await;

    assert!(matches!(result, DaemonResponse::Error { .. }));
    assert!(daemon.terminal_service.list_sessions().is_empty());
    assert!(daemon
        .session_router
        .find_legacy_peer_for_session("retained-ssh")
        .is_none());
    assert!(daemon.session_router.legacy_peers().is_empty());
}

/// The same id routed by two dead generations: dropping the first route hands the id to the next
/// one instead of failing, and the last drop reports the session as gone.
#[tokio::test]
async fn retained_recovery_hands_an_unrestorable_id_to_the_next_generation_in_a_chain() {
    let (dir, daemon) = fixture();
    persist_ssh(&daemon, "unrelated-ssh");
    let first = Arc::new(crate::daemon::proxy::LegacyPeer::new(
        dead_socket(dir.path()),
        vec!["chained".into()],
    ));
    let second = Arc::new(crate::daemon::proxy::LegacyPeer::new(
        dead_socket(dir.path()),
        vec!["chained".into()],
    ));
    daemon.session_router.add_legacy_peer(Arc::clone(&first));
    daemon.session_router.add_legacy_peer(Arc::clone(&second));

    daemon
        .session_service
        .recover_retained_session("chained", &daemon.paired_hosts)
        .await
        .expect("the next generation still routes the id");
    let routed = daemon
        .session_router
        .find_legacy_peer_for_session("chained")
        .expect("still routed");
    assert!(Arc::ptr_eq(&routed, &second));
    assert_eq!(daemon.session_router.legacy_peers().len(), 1);

    let last = daemon
        .session_service
        .recover_retained_session("chained", &daemon.paired_hosts)
        .await;
    assert!(last.is_err(), "no generation is left to answer for the id");
    assert!(daemon.session_router.legacy_peers().is_empty());
    assert!(daemon.terminal_service.list_sessions().is_empty());
}

#[tokio::test]
async fn retained_recovery_does_not_rearm_a_retired_daemon() {
    let (dir, daemon) = fixture();
    persist_ssh(&daemon, "retained-ssh");
    daemon
        .session_router
        .add_legacy_peer(Arc::new(crate::daemon::proxy::LegacyPeer::new(
            dead_socket(dir.path()),
            vec!["retained-ssh".into()],
        )));
    daemon.handover_manager.set_retirement_action(|| {});
    daemon.handover_manager.retire();

    let result = request(
        &daemon,
        DaemonRequest::RetryRemoteSession {
            session_id: "retained-ssh".into(),
        },
    )
    .await;

    assert!(matches!(result, DaemonResponse::Error { .. }));
    assert!(!daemon.terminal_service.remote().contains("retained-ssh"));
}

#[tokio::test]
async fn retained_recovery_rearms_paired_actor_with_unchanged_remote_identity() {
    let (dir, daemon) = fixture();
    let descriptor: crate::terminal::paired_daemon::Descriptor =
        serde_json::from_value(serde_json::json!({
            "hostId":"https://relay.example.test/host/retained", "generation":"1",
            "target":{"machineId":"retained","daemonEpoch":"7","sessionId":"existing-paired"},
            "afterSequence":"3"
        }))
        .unwrap();
    let id =
        crate::remote::machine_protocol::proxy_backend_id(&descriptor.host_id, &descriptor.target)
            .unwrap();
    let path = dir.path().join("paired_descriptors.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({id.clone():descriptor})).unwrap(),
    )
    .unwrap();
    daemon.terminal_service.paired().set_store_path(path);
    daemon
        .session_router
        .add_legacy_peer(Arc::new(crate::daemon::proxy::LegacyPeer::new(
            dead_socket(dir.path()),
            vec![id.clone()],
        )));

    let (first, second) = tokio::join!(
        request(
            &daemon,
            DaemonRequest::PairedRecoveryOutcome {
                backend_session_id: id.clone()
            }
        ),
        request(
            &daemon,
            DaemonRequest::PairedRecoveryOutcome {
                backend_session_id: id.clone()
            }
        ),
    );

    let outcome = |response| match response {
        DaemonResponse::PairedRecoveryOutcomeResult {
            outcome: Some(value),
        } => value,
        other => panic!("recovery did not install an actor: {other:?}"),
    };
    let first = outcome(first);
    let second = outcome(second);
    assert_eq!(first.incarnation, second.incarnation);
    assert_eq!(first.daemon_epoch, "7");
    assert_eq!(
        daemon
            .terminal_service
            .paired()
            .descriptor(&id)
            .unwrap()
            .target,
        descriptor.target
    );
    assert_eq!(daemon.terminal_service.paired().list(), vec![id.clone()]);
    daemon.terminal_service.paired().detach(&id).await.unwrap();
}

/// A pane opened on an SSH target's own daemon has no SSH helper session. It must answer with its
/// proxy's status, not as a session an older version started, and a retry must bring a proxy back.
#[tokio::test]
async fn ssh_pane_on_the_targets_daemon_reports_and_retries_its_proxy() {
    let (dir, daemon) = fixture();
    let descriptor: crate::terminal::paired_daemon::Descriptor =
        serde_json::from_value(serde_json::json!({
            "hostId":"https://relay.example.test/host/ssh-target", "generation":"1",
            "target":{"machineId":"ssh-target","daemonEpoch":"7","sessionId":"pane"},
            "afterSequence":"3"
        }))
        .unwrap();
    let id =
        crate::remote::machine_protocol::proxy_backend_id(&descriptor.host_id, &descriptor.target)
            .unwrap();
    let path = dir.path().join("paired_descriptors.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({id.clone():descriptor})).unwrap(),
    )
    .unwrap();
    daemon.terminal_service.paired().set_store_path(path);
    daemon
        .session_service
        .record_ssh_paired_pane_for_test(&id, "ssh:project");
    let details = || {
        request(
            &daemon,
            DaemonRequest::RemoteSessionDetails {
                session_id: id.clone(),
            },
        )
    };

    let DaemonResponse::RemoteSessionDetailsOk {
        details: None,
        legacy_direct_ssh: false,
        paired: Some(paired),
    } = details().await
    else {
        panic!("an SSH pane on the target's daemon must report its proxy");
    };
    assert_eq!(
        paired,
        crate::terminal::paired_runtime::PairedSessionStatus::owner_unavailable()
    );

    // A restarted daemon keeps the descriptor but not the pane's in-memory records.
    daemon
        .session_service
        .forget_in_memory_ownership_for_test(&id);
    let retried = request(
        &daemon,
        DaemonRequest::RetryRemoteSession {
            session_id: id.clone(),
        },
    )
    .await;
    assert!(
        matches!(retried, DaemonResponse::RetryRemoteSessionOk),
        "{retried:?}"
    );
    assert_eq!(daemon.terminal_service.paired().list(), vec![id.clone()]);
    assert!(matches!(
        details().await,
        DaemonResponse::RemoteSessionDetailsOk {
            legacy_direct_ssh: false,
            paired: Some(_),
            ..
        }
    ));
    daemon.terminal_service.paired().detach(&id).await.unwrap();
}

#[test]
fn paired_outcomes_map_to_ssh_connection_states() {
    use crate::terminal::paired_runtime::{PairedRecoveryOutcome, PairedSessionStatus};
    use crate::terminal::remote::{RemoteConnectionState as State, RemoteFailureKind as Kind};
    for (state, generation, reason, expected, kind) in [
        ("proxy_attached", Some(6), None, State::Connected, None),
        ("proxy_attached", None, None, State::Reconnecting, None),
        ("owner_unavailable", None, None, State::Reconnecting, None),
        ("affirmative_exit", None, None, State::Expired, None),
        (
            "blocked",
            None,
            Some("CONTROL_CONFLICT"),
            State::Disconnected,
            Some(Kind::Disconnected),
        ),
        (
            "blocked",
            None,
            Some("SESSION_EXPIRED"),
            State::Expired,
            Some(Kind::Expired),
        ),
    ] {
        let conflict = reason == Some("CONTROL_CONFLICT");
        let status = PairedSessionStatus::from(&PairedRecoveryOutcome {
            backend_session_id: "daemon-session:pane".into(),
            daemon_epoch: "7".into(),
            incarnation: "inc".into(),
            generation,
            state: state.into(),
            blocked_reason: reason.map(str::to_owned),
            holder: conflict.then(|| "Studio".to_owned()),
            takeover: conflict,
            taken_generation: conflict.then_some(4),
            exit_code: None,
        });
        // The pane builds its "Use here" button from the holder and the offer, and carries out an
        // unanswered press only if nobody took the pane since.
        let failure = status.failure.clone();
        let taken = failure
            .as_ref()
            .and_then(|failure| failure.taken_generation);
        assert_eq!(taken, conflict.then_some(4));
        let wire = serde_json::to_value(&failure).unwrap();
        assert_eq!(
            wire["takenGeneration"].as_u64(),
            conflict.then_some(4),
            "the desktop reads this name"
        );
        assert_eq!(failure.is_some_and(|failure| failure.takeover), conflict);
        let holder = status.failure.clone().and_then(|failure| failure.holder);
        assert_eq!(holder.as_deref(), conflict.then_some("Studio"));
        assert_eq!(status.state, expected, "{state} {reason:?}");
        assert_eq!(status.generation, generation.unwrap_or(0), "{state}");
        assert_eq!(
            status.failure.map(|failure| failure.kind),
            kind,
            "{state} {reason:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn cooperative_drain_releases_ssh_session_from_draining_predecessor_and_restores_on_successor(
) {
    let (dir, _) = fixture();
    let (_pred_reads, pred_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_, pred_inner_rx) = tokio::sync::mpsc::unbounded_channel();
    let pred_helper = Arc::new(RetryHelper {
        inner: LiveFakeHelper {
            reads: tokio::sync::Mutex::new(pred_inner_rx),
            written: tokio::sync::watch::channel(Vec::new()).0,
        },
        reads: tokio::sync::Mutex::new(pred_rx),
    });
    let pred_terminals = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(
        RetryConnector(pred_helper),
    )));
    let shared_config = dir.path().join("shared-config");
    let shared_auth = dir.path().join("shared-auth");
    let predecessor = Arc::new(DaemonServer::new_with_terminal_service(
        Some(shared_config.clone()),
        Some(shared_auth.clone()),
        Some(pred_terminals),
    ));
    persist_ssh(&predecessor, "drain-ssh");
    let record = handover_persistence_record("drain-ssh", "existing-target");
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor =
        serde_json::from_value(record["descriptor"].clone()).unwrap();
    predecessor
        .terminal_service
        .remote()
        .restore(descriptor)
        .unwrap();
    predecessor
        .session_service
        .record_desktop_geometry("drain-ssh", 120, 40);
    predecessor
        .session_service
        .watch_remote_session_with_baseline("drain-ssh", None)
        .unwrap();
    assert!(predecessor.terminal_service.remote().contains("drain-ssh"));

    // Mark predecessor as draining (after handover commit) with a no-op retirement action.
    let retired_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let retired_flag_clone = Arc::clone(&retired_flag);
    predecessor.handover_manager.set_retirement_action(move || {
        retired_flag_clone.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let legacy_sock = dir
        .path()
        .join(format!("legacy-{}-1.sock", std::process::id()));
    let listener = tokio::net::UnixListener::bind(&legacy_sock).unwrap();
    let pred_serving = Arc::clone(&predecessor);
    let pred_task = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            pred_serving.handle_client(stream).await;
        }
    });

    // Put predecessor into draining state.
    predecessor
        .handover_manager
        .force_prepared_for_test(legacy_sock.clone());
    predecessor
        .handover_manager
        .commit_handover(&predecessor.terminal_service)
        .unwrap();
    assert!(predecessor.handover_manager.is_draining());

    // Build successor sharing the same config/auth directories (and therefore the same
    // `remote_sessions.json` file on disk) just like real generation handover.
    let (_succ_reads, succ_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_, succ_inner_rx) = tokio::sync::mpsc::unbounded_channel();
    let succ_helper = Arc::new(RetryHelper {
        inner: LiveFakeHelper {
            reads: tokio::sync::Mutex::new(succ_inner_rx),
            written: tokio::sync::watch::channel(Vec::new()).0,
        },
        reads: tokio::sync::Mutex::new(succ_rx),
    });
    let succ_terminals = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(
        RetryConnector(succ_helper),
    )));
    let successor = Arc::new(DaemonServer::new_with_terminal_service(
        Some(shared_config),
        Some(shared_auth),
        Some(succ_terminals),
    ));
    assert_eq!(
        predecessor.remote_sessions_path, successor.remote_sessions_path,
        "predecessor and successor must share remote_sessions.json"
    );
    let peer = Arc::new(crate::daemon::proxy::LegacyPeer::new(
        legacy_sock,
        vec!["drain-ssh".into()],
    ));
    successor.session_router.add_legacy_peer(peer);

    let drained = successor
        .session_service
        .drain_retained_sessions(&successor.paired_hosts)
        .await;
    let _ = tokio::time::timeout(Duration::from_secs(5), pred_task).await;
    // Give predecessor's background `watch_remote_session` task time to observe `release_local`
    // and run its teardown branch so any accidental `remove_persisted_remote_record` would fire.
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(
        drained, 1,
        "expected 1 retained SSH session to be cooperatively drained"
    );
    assert!(
        !predecessor.terminal_service.remote().contains("drain-ssh"),
        "predecessor must release local ownership of drained SSH session"
    );
    assert_eq!(
        predecessor.session_service.desktop_geometry("drain-ssh"),
        None,
        "predecessor must release local desktop geometry metadata on cooperative drain"
    );
    assert!(
        retired_flag.load(std::sync::atomic::Ordering::SeqCst),
        "predecessor must trigger retirement once its last retained session drains"
    );
    assert!(
        successor.terminal_service.remote().contains("drain-ssh"),
        "successor must restore the drained SSH session locally"
    );
    assert!(
        successor
            .session_router
            .find_legacy_peer_for_session("drain-ssh")
            .is_none(),
        "legacy route must be pruned after cooperative drain"
    );
    let persisted = crate::session::load_session_from_path(&successor.remote_sessions_path)
        .expect("shared remote_sessions.json must still load")
        .expect("shared remote_sessions.json must remain present");
    let records = persisted
        .extra
        .get("remoteSessions")
        .and_then(|value| value.as_array())
        .expect("remoteSessions array must survive predecessor watcher exit");
    assert!(
        records.iter().any(|entry| {
            entry
                .get("descriptor")
                .and_then(|d| d.get("backendSessionId"))
                .and_then(|v| v.as_str())
                == Some("drain-ssh")
        }),
        "predecessor watcher must NOT delete shared remote_sessions.json entry on cooperative release"
    );
    successor
        .terminal_service
        .remote()
        .close("drain-ssh")
        .await
        .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn cooperative_drain_refuses_when_predecessor_is_not_draining() {
    let (dir, predecessor) = fixture();
    let legacy_sock = dir
        .path()
        .join(format!("legacy-{}-2.sock", std::process::id()));
    let listener = tokio::net::UnixListener::bind(&legacy_sock).unwrap();
    let pred_serving = Arc::clone(&predecessor);
    let pred_task = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            pred_serving.handle_client(stream).await;
        }
    });

    let (_dir2, successor) = fixture();
    persist_ssh(&successor, "active-ssh");
    successor
        .session_router
        .add_legacy_peer(Arc::new(crate::daemon::proxy::LegacyPeer::new(
            legacy_sock,
            vec!["active-ssh".into()],
        )));

    let drained = successor
        .session_service
        .drain_retained_sessions(&successor.paired_hosts)
        .await;
    let _ = tokio::time::timeout(Duration::from_secs(5), pred_task).await;

    assert_eq!(drained, 0);
    assert!(!successor.terminal_service.remote().contains("active-ssh"));
    assert!(successor
        .session_router
        .find_legacy_peer_for_session("active-ssh")
        .is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn concurrent_remote_session_details_never_returns_null_during_cooperative_drain() {
    let (dir, _) = fixture();
    let (_pred_reads, pred_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_, pred_inner_rx) = tokio::sync::mpsc::unbounded_channel();
    let pred_helper = Arc::new(RetryHelper {
        inner: LiveFakeHelper {
            reads: tokio::sync::Mutex::new(pred_inner_rx),
            written: tokio::sync::watch::channel(Vec::new()).0,
        },
        reads: tokio::sync::Mutex::new(pred_rx),
    });
    let pred_terminals = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(
        RetryConnector(pred_helper),
    )));
    let shared_config = dir.path().join("race-config");
    let shared_auth = dir.path().join("race-auth");
    let predecessor = Arc::new(DaemonServer::new_with_terminal_service(
        Some(shared_config.clone()),
        Some(shared_auth.clone()),
        Some(pred_terminals),
    ));
    persist_ssh(&predecessor, "race-ssh");
    let record = handover_persistence_record("race-ssh", "existing-target");
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor =
        serde_json::from_value(record["descriptor"].clone()).unwrap();
    predecessor
        .terminal_service
        .remote()
        .restore(descriptor)
        .unwrap();
    predecessor.handover_manager.set_retirement_action(|| {});

    let legacy_sock = dir
        .path()
        .join(format!("legacy-{}-3.sock", std::process::id()));
    let listener = tokio::net::UnixListener::bind(&legacy_sock).unwrap();
    predecessor
        .handover_manager
        .force_prepared_for_test(legacy_sock.clone());
    predecessor
        .handover_manager
        .commit_handover(&predecessor.terminal_service)
        .unwrap();

    // Predecessor proxy that adds a 40ms pause right after executing `ReleaseRetainedSession`
    // before returning `ReleaseRetainedSessionOk`, widening the handover window to make any
    // unlocked `RemoteSessionDetails` probe deterministic.
    let pred_serving = Arc::clone(&predecessor);
    let pred_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let pred_conn = Arc::clone(&pred_serving);
            tokio::spawn(async move {
                let (client_r, mut client_w) = stream.into_split();
                let (proxy_a, proxy_b) = tokio::io::duplex(65536);
                let pred_worker = tokio::spawn(async move {
                    pred_conn.handle_client(proxy_b).await;
                });
                let (proxy_r, mut proxy_w) = tokio::io::split(proxy_a);
                let forward_req = async move {
                    let mut lines = BufReader::new(client_r).lines();
                    while let Ok(Some(mut line)) = lines.next_line().await {
                        line.push('\n');
                        if proxy_w.write_all(line.as_bytes()).await.is_err() {
                            break;
                        }
                        let _ = proxy_w.flush().await;
                    }
                };
                let forward_resp = async move {
                    let mut lines = BufReader::new(proxy_r).lines();
                    while let Ok(Some(mut line)) = lines.next_line().await {
                        if line.contains("releaseRetainedSessionOk") {
                            tokio::time::sleep(Duration::from_millis(40)).await;
                        }
                        line.push('\n');
                        if client_w.write_all(line.as_bytes()).await.is_err() {
                            break;
                        }
                        let _ = client_w.flush().await;
                    }
                };
                tokio::join!(forward_req, forward_resp);
                let _ = pred_worker.await;
            });
        }
    });

    let (_succ_reads, succ_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_, succ_inner_rx) = tokio::sync::mpsc::unbounded_channel();
    let succ_helper = Arc::new(RetryHelper {
        inner: LiveFakeHelper {
            reads: tokio::sync::Mutex::new(succ_inner_rx),
            written: tokio::sync::watch::channel(Vec::new()).0,
        },
        reads: tokio::sync::Mutex::new(succ_rx),
    });
    let succ_terminals = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(
        RetryConnector(succ_helper),
    )));
    let successor = Arc::new(DaemonServer::new_with_terminal_service(
        Some(shared_config),
        Some(shared_auth),
        Some(succ_terminals),
    ));
    successor
        .session_router
        .add_legacy_peer(Arc::new(crate::daemon::proxy::LegacyPeer::new(
            legacy_sock,
            vec!["race-ssh".into()],
        )));

    let succ_drain = Arc::clone(&successor);
    let drain_fut = async move {
        succ_drain
            .session_service
            .drain_retained_sessions(&succ_drain.paired_hosts)
            .await
    };
    let succ_probe = Arc::clone(&successor);
    let probe_fut = async move {
        for _ in 0..8 {
            tokio::time::sleep(Duration::from_millis(8)).await;
            let resp = request(
                &succ_probe,
                DaemonRequest::RemoteSessionDetails {
                    session_id: "race-ssh".into(),
                },
            )
            .await;
            match resp {
                DaemonResponse::RemoteSessionDetailsOk {
                    details: Some(details),
                    ..
                } => {
                    assert_eq!(details.descriptor.backend_session_id, "race-ssh");
                }
                other => panic!(
                    "RemoteSessionDetails must never return details:null or error during drain: {other:?}"
                ),
            }
        }
    };

    let (drained, ()) = tokio::join!(drain_fut, probe_fut);
    assert_eq!(drained, 1);
    pred_task.abort();
    successor
        .terminal_service
        .remote()
        .close("race-ssh")
        .await
        .unwrap();
}
