use super::*;
use std::sync::atomic::Ordering;
#[path = "predecessor_retire_tests.rs"]
mod predecessor_retire_tests;
#[path = "retained_recovery_tests.rs"]
mod retained_recovery_tests;

async fn settlement_stage(
    stages: &mut tokio::sync::mpsc::UnboundedReceiver<&'static str>,
    expected: &'static str,
) {
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), stages.recv())
            .await
            .unwrap(),
        Some(expected)
    );
}

async fn settlement_barriers_prevent_retirement(cleanup_failure: bool, terminal_failure: bool) {
    let dir = tempfile::tempdir().unwrap();
    let daemon = DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    );
    let descriptor = serde_json::from_value(
        handover_persistence_record("settlement-ssh", "settlement-target")["descriptor"].clone(),
    )
    .unwrap();
    daemon
        .terminal_service
        .remote()
        .live_import(
            crate::terminal::remote::RemoteExportState {
                descriptor,
                generation: 1,
                pending_size: None,
                pid: None,
                bridge_transfer: None,
            },
            None,
        )
        .unwrap();
    daemon
        .persist_remote_sessions_at(daemon.remote_sessions_path.clone())
        .await
        .unwrap();
    let entry = daemon
        .terminal_service
        .remote()
        .entry_for_test("settlement-ssh")
        .unwrap();
    entry.state.lock().details.state = crate::terminal::remote::RemoteConnectionState::Expired;
    entry.notify_for_test();
    let legacy = dir.path().join("legacy.sock");
    let _listener = UnixListener::bind(&legacy).unwrap();
    daemon
        .handover_manager
        .force_prepared_for_test(legacy.clone());
    let (done, mut retired) = tokio::sync::watch::channel(false);
    daemon.handover_manager.set_retirement_action(move || {
        done.send_replace(true);
    });
    let manager = daemon.handover_manager.clone();
    let terminals = daemon.terminal_service.clone();
    tokio::task::spawn_blocking(move || manager.commit_handover_v5(&terminals))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        daemon.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Draining
    );
    assert!(legacy.exists());
    let (reached, mut stages) = tokio::sync::mpsc::unbounded_channel();
    let barrier = Arc::new(crate::daemon::session_service::SettlementTestBarrier {
        reached,
        proceed: tokio::sync::Semaphore::new(0),
    });
    let mut events = daemon.remote_event_tx.subscribe();
    crate::daemon::session_service::SETTLEMENT_TEST_BARRIER
        .scope(barrier.clone(), async {
            daemon
                .session_service
                .watch_remote_session_with_baseline("settlement-ssh", None)
                .unwrap();
        })
        .await;
    settlement_stage(&mut stages, "before_terminal").await;
    daemon
        .handover_manager
        .check_retirement_if_empty(&daemon.terminal_service);
    assert!(!*retired.borrow());
    assert!(events.try_recv().is_err());
    let sidecar = daemon.remote_sessions_path.with_extension("lock");
    if terminal_failure {
        std::fs::remove_file(&sidecar).unwrap();
        std::fs::create_dir(&sidecar).unwrap();
    }
    barrier.proceed.add_permits(1);
    if terminal_failure {
        settlement_stage(&mut stages, "terminal_failed").await;
        daemon
            .handover_manager
            .check_retirement_if_empty(&daemon.terminal_service);
        assert!(!*retired.borrow());
        assert!(events.try_recv().is_err());
        assert!(daemon.terminal_service.remote().contains("settlement-ssh"));
        std::fs::remove_dir(&sidecar).unwrap();
        barrier.proceed.add_permits(1);
    }
    settlement_stage(&mut stages, "terminal_committed").await;
    daemon
        .handover_manager
        .check_retirement_if_empty(&daemon.terminal_service);
    assert!(!*retired.borrow());
    let snapshot = crate::session::load_session_from_path(&daemon.remote_sessions_path)
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.extra["remoteSessions"][0]["terminal"], true);
    barrier.proceed.add_permits(1);
    settlement_stage(&mut stages, "exit_published").await;
    daemon
        .handover_manager
        .check_retirement_if_empty(&daemon.terminal_service);
    assert!(!*retired.borrow());
    let mut exits = 0;
    while let Ok(event) = events.try_recv() {
        if event.event == "terminal_lifecycle" {
            exits += 1;
        }
    }
    assert_eq!(exits, 1);
    if cleanup_failure {
        std::fs::remove_file(&sidecar).unwrap();
        std::fs::create_dir(&sidecar).unwrap();
    }
    barrier.proceed.add_permits(1);
    if cleanup_failure {
        settlement_stage(&mut stages, "cleanup_failed").await;
        daemon
            .handover_manager
            .check_retirement_if_empty(&daemon.terminal_service);
        assert!(!*retired.borrow());
        assert!(legacy.exists());
        let restart = DaemonServer::new_with_paths(
            Some(dir.path().join("config2")),
            Some(dir.path().join("auth2")),
        );
        let mut restart_events = restart.remote_event_tx.subscribe();
        restart
            .restore_remote_sessions_at(daemon.remote_sessions_path.clone())
            .await
            .unwrap();
        assert!(!restart.terminal_service.remote().contains("settlement-ssh"));
        assert!(restart_events.try_recv().is_err());
        assert_eq!(
            crate::session::load_session_from_path(&daemon.remote_sessions_path)
                .unwrap()
                .unwrap()
                .extra["remoteSessions"][0]["terminal"],
            true
        );
        std::fs::remove_dir(&sidecar).unwrap();
        barrier.proceed.add_permits(1);
    }
    tokio::time::timeout(Duration::from_secs(5), retired.wait_for(|done| *done))
        .await
        .unwrap()
        .unwrap();
    assert!(!daemon.terminal_service.remote().contains("settlement-ssh"));
    assert!(persisted_durable_ids(&daemon.remote_sessions_path).is_empty());
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn ssh_settlement_orders_commit_durable_publication_and_retirement() {
    settlement_barriers_prevent_retirement(false, false).await;
}

#[tokio::test]
async fn ssh_settlement_cleanup_failure_retains_terminal_evidence_across_restart() {
    settlement_barriers_prevent_retirement(true, false).await;
}

#[tokio::test]
async fn ssh_settlement_terminal_write_failure_retains_owner_until_retry() {
    settlement_barriers_prevent_retirement(false, true).await;
}

struct RetryHelper {
    inner: LiveFakeHelper,
    reads: tokio::sync::Mutex<
        tokio::sync::mpsc::UnboundedReceiver<
            Result<crate::ssh::bridge::ReadResult, crate::ssh::bridge::BridgeError>,
        >,
    >,
}

impl crate::terminal::remote::Transport for RetryHelper {
    fn describe<'a>(
        &'a self,
        target: &'a crate::scoped_contracts::TargetRef,
    ) -> FakeRpc<'a, crate::ssh::bridge::DescribeResult> {
        self.inner.describe(target)
    }
    fn read<'a>(
        &'a self,
        _: &'a crate::scoped_contracts::TargetRef,
        _: crate::ssh::bridge::RemoteCursor,
        _: crate::ssh::bridge::RemoteCursor,
    ) -> FakeRpc<'a, crate::ssh::bridge::ReadResult> {
        Box::pin(async move { self.reads.lock().await.recv().await.unwrap() })
    }
    fn write<'a>(
        &'a self,
        target: &'a crate::scoped_contracts::TargetRef,
        bytes: &'a [u8],
    ) -> FakeRpc<'a, ()> {
        self.inner.write(target, bytes)
    }
    fn resize<'a>(
        &'a self,
        target: &'a crate::scoped_contracts::TargetRef,
        cols: u16,
        rows: u16,
    ) -> FakeRpc<'a, ()> {
        self.inner.resize(target, cols, rows)
    }
    fn stop<'a>(&'a self, target: &'a crate::scoped_contracts::TargetRef) -> FakeRpc<'a, ()> {
        self.inner.stop(target)
    }
}

struct RetryConnector(Arc<RetryHelper>);

impl crate::terminal::remote::Connector for RetryConnector {
    fn connect<'a>(
        &'a self,
        _: &'a crate::terminal::remote::RemoteSessionDescriptor,
    ) -> FakeRpc<'a, Arc<dyn crate::terminal::remote::Transport>> {
        Box::pin(async move { Ok(self.0.clone() as Arc<dyn crate::terminal::remote::Transport>) })
    }
    fn delay(&self, _: u32) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn ssh_retiring_connected_owner_survives_background_disconnect() {
    use crate::daemon::handover::HandoverStatus;
    use crate::terminal::remote::{RemoteConnectionState as S, Transport};

    // Given an Active daemon with exactly one Connected SSH owner and no local sessions.
    let dir = tempfile::tempdir().unwrap();
    let (reads, receiver) = tokio::sync::mpsc::unbounded_channel();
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
    let daemon = DaemonServer::new_with_terminal_service(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
        Some(terminals.clone()),
    );
    let descriptor = serde_json::from_value(
        handover_persistence_record("retiring-ssh", "retiring-target")["descriptor"].clone(),
    )
    .unwrap();
    terminals
        .remote()
        .live_import(
            crate::terminal::remote::RemoteExportState {
                descriptor,
                generation: 1,
                pending_size: None,
                pid: None,
                bridge_transfer: None,
            },
            Some(helper as Arc<dyn Transport>),
        )
        .unwrap();
    let mut states = terminals.remote().subscribe("retiring-ssh").unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        states.wait_for(|d| d.state == S::Connected),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(daemon.handover_manager.status(), HandoverStatus::Active);
    assert_eq!(
        crate::daemon::handover::live_session_counts(&terminals),
        (0, 1, 0)
    );
    let (done, retired) = tokio::sync::watch::channel(false);
    daemon.handover_manager.set_retirement_action(move || {
        done.send_replace(true);
    });
    let (reached, mut stages) = tokio::sync::mpsc::unbounded_channel();
    let barrier = Arc::new(crate::daemon::session_service::SettlementTestBarrier {
        reached,
        proceed: tokio::sync::Semaphore::new(0),
    });
    crate::daemon::session_service::SETTLEMENT_TEST_BARRIER
        .scope(barrier.clone(), async {
            daemon
                .session_service
                .watch_remote_session_with_baseline("retiring-ssh", None)
                .unwrap();
        })
        .await;
    let request = daemon
        .handover_manager
        .retain_request(terminals.clone())
        .unwrap();
    assert_eq!(
        daemon.handover_manager.control_retire_when_idle(&terminals),
        1
    );
    drop(request); // The response is complete before the background failure.
    assert_eq!(daemon.handover_manager.status(), HandoverStatus::Retiring);
    assert!(!daemon.handover_manager.retiring_signalled());
    let owner = terminals
        .remote()
        .take_recovery_owner_for_test("retiring-ssh")
        .unwrap();

    // When the reader fails in the background, wait until its watcher checked retirement.
    reads
        .send(Err(crate::ssh::bridge::BridgeError::TargetNotFound))
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        states.wait_for(|d| d.state == S::Disconnected),
    )
    .await
    .unwrap()
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), owner)
        .await
        .unwrap()
        .unwrap();
    settlement_stage(&mut stages, "disconnected_checked").await;

    // Then the recoverable controller remains Retiring without an exit signal.
    assert!(
        !daemon.handover_manager.retiring_signalled(),
        "recoverable SSH owner must prevent retirement"
    );
    assert_eq!(daemon.handover_manager.status(), HandoverStatus::Retiring);
    assert!(!*retired.borrow());
    assert!(terminals.remote().contains("retiring-ssh"));
    barrier.proceed.add_permits(1);
    terminals.remote().close("retiring-ssh").await.unwrap();
}

async fn disconnected_predecessor_is_retained(
    kind: crate::terminal::remote::RemoteFailureKind,
    fail_before_commit: bool,
) {
    use crate::terminal::remote::{RemoteConnectionState as S, RemoteFailureKind as F, Transport};
    let dir = tempfile::tempdir().unwrap();
    let (reads, receiver) = tokio::sync::mpsc::unbounded_channel();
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
    let daemon = DaemonServer::new_with_terminal_service(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
        Some(terminals.clone()),
    );
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor = serde_json::from_value(
        handover_persistence_record("retryable-ssh", "original-target")["descriptor"].clone(),
    )
    .unwrap();
    let target = descriptor.target.clone();
    terminals
        .remote()
        .live_import(
            crate::terminal::remote::RemoteExportState {
                descriptor,
                generation: 1,
                pending_size: None,
                pid: None,
                bridge_transfer: None,
            },
            Some(helper.clone() as Arc<dyn Transport>),
        )
        .unwrap();
    let mut states = terminals.remote().subscribe("retryable-ssh").unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        states.wait_for(|d| d.state == S::Connected),
    )
    .await
    .unwrap()
    .unwrap();
    let dead: crate::terminal::remote::RemoteSessionDescriptor = serde_json::from_value(
        handover_persistence_record("other-dead-ssh", "other-target")["descriptor"].clone(),
    )
    .unwrap();
    terminals
        .remote()
        .live_import(
            crate::terminal::remote::RemoteExportState {
                descriptor: dead,
                generation: 1,
                pending_size: None,
                pid: None,
                bridge_transfer: None,
            },
            None,
        )
        .unwrap();
    {
        let dead = terminals.remote().entry_for_test("other-dead-ssh").unwrap();
        dead.state.lock().details.state = S::Expired;
        dead.notify_for_test();
    }
    let (_, mut dead_output) = terminals.output_hub().subscribe("other-dead-ssh").unwrap();
    let legacy = dir.path().join("legacy.sock");
    let _listener = UnixListener::bind(&legacy).unwrap();
    daemon
        .handover_manager
        .force_prepared_for_test(legacy.clone());
    let (done, retired) = tokio::sync::watch::channel(false);
    daemon.handover_manager.set_retirement_action(move || {
        done.send_replace(true);
    });
    let commit = || {
        let manager = daemon.handover_manager.clone();
        let terminals = terminals.clone();
        tokio::task::spawn_blocking(move || manager.commit_handover_v5(&terminals))
    };
    if !fail_before_commit {
        commit().await.unwrap().unwrap();
    }
    let owner = terminals
        .remote()
        .take_recovery_owner_for_test("retryable-ssh")
        .unwrap();
    let failure = match kind {
        F::Missing => crate::ssh::bridge::BridgeError::TargetNotFound,
        F::Authentication => crate::ssh::bridge::BridgeError::ProcessExited {
            code: Some(255),
            stderr: "Permission denied (publickey)".into(),
        },
        F::Protocol => crate::ssh::bridge::BridgeError::Protocol("invalid response".into()),
        other => panic!("unexpected test failure kind: {other:?}"),
    };
    reads.send(Err(failure)).unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        states.wait_for(|d| d.state == S::Disconnected),
    )
    .await
    .unwrap()
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), owner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        terminals
            .remote()
            .details("retryable-ssh")
            .unwrap()
            .failure
            .unwrap()
            .kind,
        kind
    );
    if fail_before_commit {
        commit().await.unwrap().unwrap();
    }
    let mut events = daemon.remote_event_tx.subscribe();
    daemon
        .session_service
        .watch_remote_session_with_baseline("retryable-ssh", None)
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.event == "terminal_remote_status" && event.payload["state"] == "disconnected" {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        daemon.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Draining
    );
    assert!(!*retired.borrow());
    assert!(legacy.exists());
    assert!(persisted_durable_ids(&daemon.remote_sessions_path).contains(&"retryable-ssh".into()));
    daemon
        .session_service
        .watch_remote_session_with_baseline("other-dead-ssh", None)
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), dead_output.recv())
            .await
            .unwrap(),
        Err(tokio::sync::broadcast::error::RecvError::Closed)
    ));
    daemon
        .handover_manager
        .check_retirement_if_empty(&terminals);
    assert_eq!(
        daemon.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Draining
    );
    terminals.remote().retry("retryable-ssh").unwrap();
    let recovered = tokio::time::timeout(
        Duration::from_secs(5),
        states.wait_for(|d| d.state == S::Connected && d.generation > 1),
    )
    .await
    .unwrap()
    .unwrap()
    .clone();
    assert_eq!(recovered.descriptor.target, target);
    terminals
        .remote()
        .write("retryable-ssh", recovered.generation, b"recovered".to_vec())
        .unwrap()
        .await
        .unwrap();
    assert_eq!(&*helper.inner.written.borrow(), b"recovered");
    assert!(!*retired.borrow());
    terminals.remote().close("retryable-ssh").await.unwrap();
}

#[tokio::test]
async fn ssh_disconnected_missing_survives_watcher_checkpoint() {
    disconnected_predecessor_is_retained(
        crate::terminal::remote::RemoteFailureKind::Missing,
        false,
    )
    .await;
}
#[tokio::test]
async fn ssh_disconnected_authentication_survives_watcher_checkpoint() {
    disconnected_predecessor_is_retained(
        crate::terminal::remote::RemoteFailureKind::Authentication,
        false,
    )
    .await;
}
#[tokio::test]
async fn ssh_disconnected_protocol_survives_watcher_checkpoint() {
    disconnected_predecessor_is_retained(
        crate::terminal::remote::RemoteFailureKind::Protocol,
        false,
    )
    .await;
}
#[tokio::test]
async fn ssh_disconnected_missing_survives_handover_commit() {
    disconnected_predecessor_is_retained(crate::terminal::remote::RemoteFailureKind::Missing, true)
        .await;
}
#[tokio::test]
async fn ssh_disconnected_authentication_survives_handover_commit() {
    disconnected_predecessor_is_retained(
        crate::terminal::remote::RemoteFailureKind::Authentication,
        true,
    )
    .await;
}
#[tokio::test]
async fn ssh_disconnected_protocol_survives_handover_commit() {
    disconnected_predecessor_is_retained(
        crate::terminal::remote::RemoteFailureKind::Protocol,
        true,
    )
    .await;
}

#[tokio::test]
async fn ssh_expired_session_settles_exited_and_preserves_agent_identity() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    );
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor = serde_json::from_value(
        handover_persistence_record("ended-ssh", "ended-target")["descriptor"].clone(),
    )
    .unwrap();
    let target = descriptor.target.clone();
    let (reads_tx, reads_rx) = tokio::sync::mpsc::unbounded_channel();
    let (written, _) = tokio::sync::watch::channel(Vec::new());
    let helper = Arc::new(LiveFakeHelper {
        reads: tokio::sync::Mutex::new(reads_rx),
        written,
    });
    daemon
        .terminal_service
        .remote()
        .live_import(
            crate::terminal::remote::RemoteExportState {
                descriptor,
                generation: 1,
                pending_size: None,
                pid: None,
                bridge_transfer: None,
            },
            Some(helper),
        )
        .unwrap();
    daemon
        .session_service
        .agent_states
        .publish_canonical(crate::daemon::agent_state::AgentState {
            session_id: "ended-ssh".into(),
            state: "idle".into(),
            agent: Some("claude".into()),
            provider_session: Some(
                serde_json::from_value(
                    serde_json::json!({"key":"session_id","id":"conversation-original"}),
                )
                .unwrap(),
            ),
            detail: None,
            origin: crate::daemon::protocol::AgentStateOrigin::Agent,
            outcome: None,
            kind: None,
        });
    let before = daemon
        .session_service
        .agent_states
        .current("ended-ssh")
        .unwrap();
    let startup = TerminalStartup::AgentResume {
        agent_type: "claude".into(),
        provider_session: before.provider_session.clone().unwrap(),
        profile: None,
    };
    daemon
        .session_service
        .reserve_provider_claim_for_test("ended-request", "ended-ssh", &startup)
        .unwrap();
    daemon
        .persist_remote_sessions_at(daemon.remote_sessions_path.clone())
        .await
        .unwrap();
    let mut events = daemon.remote_event_tx.subscribe();
    let (_, mut output) = daemon
        .terminal_service
        .output_hub()
        .subscribe("ended-ssh")
        .unwrap();
    let legacy = dir.path().join("legacy.sock");
    let _listener = UnixListener::bind(&legacy).unwrap();
    let (retired_tx, mut retired) = tokio::sync::watch::channel(false);
    daemon.handover_manager.set_retirement_action(move || {
        retired_tx.send_replace(true);
    });
    daemon.handover_manager.force_prepared_for_test(legacy);
    let manager = daemon.handover_manager.clone();
    let terminals = daemon.terminal_service.clone();
    tokio::task::spawn_blocking(move || manager.commit_handover_v5(&terminals))
        .await
        .unwrap()
        .unwrap();
    daemon
        .session_service
        .watch_remote_session_with_baseline("ended-ssh", None)
        .unwrap();
    let mut read = ssh_fixture_output(&target, 0, b"");
    read.chunks.clear();
    read.exited = true;
    reads_tx.send(read).unwrap();
    let exit = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.event == "terminal_lifecycle" {
                break event;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(exit.payload["state"], "exited");
    assert!(exit.payload["reason"]
        .as_str()
        .is_some_and(|reason| !reason.is_empty()));
    assert_eq!(
        daemon
            .session_service
            .agent_states
            .current("ended-ssh")
            .unwrap(),
        before
    );
    assert_eq!(daemon.session_service.provider_claim_len_for_test(), 0);
    daemon
        .session_service
        .reserve_provider_claim_for_test("resume-request", "reopened-ssh", &startup)
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), output.recv())
            .await
            .unwrap(),
        Err(tokio::sync::broadcast::error::RecvError::Closed)
    ));
    tokio::time::timeout(Duration::from_secs(5), retired.wait_for(|done| *done))
        .await
        .unwrap()
        .unwrap();
    assert!(!daemon
        .terminal_service
        .list_sessions()
        .contains(&"ended-ssh".into()));
    assert!(persisted_durable_ids(&daemon.remote_sessions_path).is_empty());
    assert_eq!(
        daemon.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Retired
    );
    println!("QA_EXPIRED_SETTLED session=ended-ssh state=exited identity=preserved");
}

#[tokio::test]
async fn ssh_all_dead_predecessor_retires_but_connected_session_stays() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    ));
    let descriptor = serde_json::from_value(
        handover_persistence_record("dead-ssh", "dead-target")["descriptor"].clone(),
    )
    .unwrap();
    daemon
        .terminal_service
        .remote()
        .live_import(
            crate::terminal::remote::RemoteExportState {
                descriptor,
                generation: 1,
                pending_size: None,
                pid: None,
                bridge_transfer: None,
            },
            None,
        )
        .unwrap();
    let (retired_tx, mut retired) = tokio::sync::watch::channel(false);
    daemon.handover_manager.set_retirement_action(move || {
        retired_tx.send_replace(true);
    });
    let legacy = dir.path().join("legacy.sock");
    let _listener = UnixListener::bind(&legacy).unwrap();
    daemon.handover_manager.force_prepared_for_test(legacy);
    let manager = daemon.handover_manager.clone();
    let terminals = daemon.terminal_service.clone();
    tokio::task::spawn_blocking(move || manager.commit_handover_v5(&terminals))
        .await
        .unwrap()
        .unwrap();
    daemon
        .handover_manager
        .check_retirement_if_empty(&daemon.terminal_service);
    assert_eq!(
        daemon.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Draining
    );
    let entry = daemon
        .terminal_service
        .remote()
        .entry_for_test("dead-ssh")
        .unwrap();
    entry.state.lock().details.state = crate::terminal::remote::RemoteConnectionState::Expired;
    daemon
        .handover_manager
        .check_retirement_if_empty(&daemon.terminal_service);
    assert_eq!(
        daemon.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Draining
    );
    entry.notify_for_test();
    daemon
        .session_service
        .watch_remote_session_with_baseline("dead-ssh", None)
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), retired.wait_for(|done| *done))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        daemon.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Retired
    );
    assert!(!daemon.terminal_service.remote().contains("dead-ssh"));
    println!("QA_DEAD_PREDECESSOR_RETIRED connected=retained dead=retired");
}

#[tokio::test]
async fn ssh_handover_prunes_sessions_not_owned_by_reachable_predecessor() {
    let legacy = FakeLegacyDaemon::start(
        serde_json::json!({"type":"listSessionsOk","epoch":1,"sessions":["live-ssh"]}),
    );
    let path = legacy.socket_path.with_file_name("handover_routes.json");
    crate::daemon::manifest::HandoverManifest {
        routes: vec![crate::daemon::manifest::HandoverRoute {
            legacy_socket_path: legacy.socket_path.clone(),
            sessions: vec!["live-ssh".into(), "ghost-ssh".into()],
        }],
    }
    .save_to_path(&path)
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    );
    let router = &daemon.session_router;
    router
        .adopt_routes_from_manifest_at(path.clone())
        .await
        .unwrap();
    assert!(router.find_legacy_peer_for_session("live-ssh").is_some());
    assert!(router.find_legacy_peer_for_session("ghost-ssh").is_none());
    let manifest = crate::daemon::manifest::HandoverManifest::load_from_path(&path);
    assert_eq!(manifest.routes[0].sessions, vec!["live-ssh"]);
    assert!(
        crate::remote::backend::RemoteSessionBackend::describe_session(
            router.as_ref(),
            "ghost-ssh"
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn ssh_daemon_restart_restores_identity_without_local_pty() {
    let dir = tempfile::tempdir().unwrap();
    let server = DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    );
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor = serde_json::from_value(serde_json::json!({
        "backendSessionId":"original-pane-backend", "target":{"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"original-target"},
        "config":{"host":{"id":"host","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:abcd","projectPath":"/project","worktree":null,"agentIdentity":null},
        "clientRequestId":"original-request","remoteCursor":"73","cols":80,"rows":24
    })).unwrap();
    let path = dir.path().join("identities.json");
    server
        .terminal_service
        .remote()
        .restore(descriptor.clone())
        .unwrap();
    server
        .persist_remote_sessions_at(path.clone())
        .await
        .unwrap();
    drop(server);
    let restored = DaemonServer::new_with_paths(
        Some(dir.path().join("config2")),
        Some(dir.path().join("auth2")),
    );
    restored.restore_remote_sessions_at(path).await.unwrap();
    assert!(restored
        .session_router
        .is_local_session("original-pane-backend"));
    assert!(restored
        .terminal_service
        .get_session("original-pane-backend")
        .is_none());
    let mut replay_descriptor = descriptor.clone();
    replay_descriptor.remote_cursor = crate::ssh::bridge::RemoteCursor(0);
    assert_eq!(
        restored
            .terminal_service
            .remote()
            .details("original-pane-backend")
            .unwrap()
            .descriptor,
        replay_descriptor
    );
    restored
        .terminal_service
        .output_hub()
        .publish("original-pane-backend", b"retained replay".to_vec());
    assert!(matches!(
        restored.handle_describe_session("original-pane-backend"),
        DaemonResponse::DescribeSessionOk { .. }
    ));
    let restored = Arc::new(restored);
    let (client, stream) = tokio::io::duplex(32 * 1024);
    let serving = tokio::spawn(restored.clone().handle_client(stream));
    let (read, mut write) = tokio::io::split(client);
    let mut lines = BufReader::new(read).lines();
    write
        .write_all(b"{\"type\":\"remoteSessionDetails\",\"sessionId\":\"original-pane-backend\"}\n")
        .await
        .unwrap();
    let line = tokio::time::timeout(Duration::from_secs(3), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let reply: DaemonResponse = serde_json::from_str(&line).unwrap();
    assert!(matches!(
        reply,
        DaemonResponse::RemoteSessionDetailsOk {
            details: Some(_),
            legacy_direct_ssh: false,
            ..
        }
    ));
    write.write_all(b"{\"type\":\"attach\",\"sessionId\":\"original-pane-backend\",\"afterSequence\":999}\n").await.unwrap();
    let line = tokio::time::timeout(Duration::from_secs(3), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(serde_json::from_str::<DaemonResponse>(&line).unwrap(), DaemonResponse::AttachOk { gap: Some(_), history, .. } if history.as_ref() == b"retained replay")
    );
    let line = tokio::time::timeout(Duration::from_secs(3), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        serde_json::from_str::<DaemonStreamMessage>(&line).unwrap(),
        DaemonStreamMessage::RemoteStatus { .. }
    ));
    serving.abort();
    assert!(serving.await.unwrap_err().is_cancelled());
}

/// An SSH agent pane draws inline and never clears the whole screen, so after one reconnect gap
/// its history only became whole again by retention evicting the gap seam. Agent control must
/// read that pane's screen once the seam is gone, and keep refusing while it is still there.
#[tokio::test]
async fn ssh_agent_screen_is_readable_once_retention_evicts_the_gap_seam() {
    let dir = tempfile::tempdir().unwrap();
    // A lone pane's ceiling is the whole daemon budget, so the budget is pinned here: the output
    // below must really pass this session's retention, not a compiled-in constant.
    let bounded_hub = Arc::new(TerminalOutputHub::for_daemon_with_budget(
        1024 * 1024,
        256 * 1024,
    ));
    let terminals = Arc::new(TerminalService::new(
        Arc::new(PtyManager::new()),
        bounded_hub,
    ));
    let server = DaemonServer::new_with_terminal_service(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
        Some(terminals),
    );
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor = serde_json::from_value(serde_json::json!({
        "backendSessionId":"inline-agent-pane", "target":{"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"inline-agent-target"},
        "config":{"host":{"id":"host","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:abcd","projectPath":"/project","worktree":null,"agentIdentity":null},
        "clientRequestId":"inline-agent-request","remoteCursor":"0","cols":80,"rows":24
    })).unwrap();
    server
        .terminal_service
        .remote()
        .restore(descriptor)
        .unwrap();
    let hub = server.terminal_service.output_hub();
    hub.publish("inline-agent-pane", b"before the gap\r\n".to_vec());
    hub.publish_gap("inline-agent-pane").unwrap();
    hub.publish("inline-agent-pane", b"\x1b[2Kworking\r\n".to_vec());
    let read = || async {
        crate::remote::server::agent_control_service::handle(
            &server.remote_state,
            ferryx_agent_control_proto::AgentControlOp::Read {
                session_id: "inline-agent-pane".into(),
            },
        )
        .await
        .expect("read")
    };

    let gapped = read().await;
    assert_eq!(gapped["session"]["screenReadable"], false, "{gapped}");
    assert_eq!(gapped["session"]["screen"]["gap"], true, "{gapped}");

    // Inline redraws only (erase line, never erase display), well past the retention budget.
    let line = format!("\x1b[2K{}\r\n", "x".repeat(96));
    for _ in 0..(2 * hub.session_ceiling_bytes() / line.len()) {
        hub.publish("inline-agent-pane", line.clone().into_bytes());
    }
    hub.publish("inline-agent-pane", b"\x1b[2Kagent ready>".to_vec());

    let whole = read().await;
    assert_eq!(whole["session"]["screenReadable"], true, "{whole}");
    assert_eq!(whole["session"]["screen"]["gap"], false, "{whole}");
    let text = whole["session"]["screen"]["text"].as_str().unwrap();
    assert!(text.ends_with("agent ready>"), "{text}");
    assert!(!text.contains("[Ferryx: output stream gap"), "{text}");
}

/// A full attach to a remote session is a gap only when its history really lost output: marking
/// every full replay gapped left each reader behind a peer daemon (agent control after a
/// handover) unable to read any SSH pane's screen, so chat input to it was always refused.
#[tokio::test]
async fn ssh_full_attach_reports_a_gap_only_for_lost_history() {
    let dir = tempfile::tempdir().unwrap();
    let server = DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    );
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor = serde_json::from_value(serde_json::json!({
        "backendSessionId":"full-attach-pane", "target":{"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"full-attach-target"},
        "config":{"host":{"id":"host","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:abcd","projectPath":"/project","worktree":null,"agentIdentity":null},
        "clientRequestId":"full-attach-request","remoteCursor":"0","cols":80,"rows":24
    })).unwrap();
    server
        .terminal_service
        .remote()
        .restore(descriptor)
        .unwrap();
    let server = Arc::new(server);
    let hub = server.terminal_service.output_hub();
    hub.publish("full-attach-pane", b"prompt> ".to_vec());

    let attach_gap = |after: &'static str| {
        let server = Arc::clone(&server);
        async move {
            let (client, stream) = tokio::io::duplex(32 * 1024);
            let serving = tokio::spawn(server.handle_client(stream));
            let (read, mut write) = tokio::io::split(client);
            let mut lines = BufReader::new(read).lines();
            let request = format!("{{\"type\":\"attach\",\"sessionId\":\"full-attach-pane\",\"afterSequence\":{after}}}\n");
            write.write_all(request.as_bytes()).await.unwrap();
            let line = tokio::time::timeout(Duration::from_secs(3), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            serving.abort();
            match serde_json::from_str::<DaemonResponse>(&line).unwrap() {
                DaemonResponse::AttachOk { gap, .. } => gap,
                other => panic!("unexpected attach response: {other:?}"),
            }
        }
    };

    assert_eq!(
        attach_gap("null").await,
        None,
        "a whole history replayed in full is not a gap"
    );
    assert!(
        attach_gap("1").await.is_some(),
        "a delta request answered with a full replay is a gap"
    );
    hub.publish_gap("full-attach-pane").unwrap();
    hub.publish("full-attach-pane", b"after the gap".to_vec());
    assert!(
        attach_gap("null").await.is_some(),
        "history that lost output is a gap"
    );
    hub.publish("full-attach-pane", b"\x1b[2J\x1b[Hrepainted".to_vec());
    assert_eq!(
        attach_gap("null").await,
        None,
        "a full-screen repaint makes the history whole again"
    );
}

#[tokio::test]
async fn ssh_reconnect_safety_gap_precedes_recovered_output() {
    let hub = Arc::new(TerminalOutputHub::default());
    let rx = hub.register_session("gap-session");
    let (client, server) = tokio::io::duplex(32 * 1024);
    let pump = tokio::spawn(DaemonServer::pump_sequenced_stream(
        "gap-session".into(),
        rx,
        hub.clone(),
        server,
    ));
    hub.publish("gap-session", b"before".to_vec());
    hub.publish_gap("gap-session");
    hub.publish("gap-session", b"after".to_vec());
    let mut lines = BufReader::new(client).lines();
    let messages = tokio::time::timeout(Duration::from_secs(3), async {
        let mut result = Vec::new();
        for _ in 0..3 {
            result.push(
                serde_json::from_str::<DaemonStreamMessage>(
                    &lines.next_line().await.unwrap().unwrap(),
                )
                .unwrap(),
            );
        }
        result
    })
    .await
    .unwrap();
    assert!(
        matches!(&messages[0], DaemonStreamMessage::Output { data, .. } if data.as_ref() == b"before")
    );
    assert!(matches!(&messages[1], DaemonStreamMessage::Gap { .. }));
    assert!(
        matches!(&messages[2], DaemonStreamMessage::Output { data, .. } if data.as_ref() == b"after")
    );
    pump.abort();
    assert!(pump.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn ssh_reconnect_safety_proxy_preserves_gap_marker() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::Builder::new()
        .prefix("fx")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let (ready, release) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        assert!(lines
            .next_line()
            .await
            .unwrap()
            .unwrap()
            .contains("handshake"));
        write
            .write_all(b"{\"type\":\"handshakeOk\",\"version\":3,\"pid\":1,\"epoch\":1}\n")
            .await
            .unwrap();
        assert!(lines.next_line().await.unwrap().unwrap().contains("attach"));
        write.write_all(b"{\"type\":\"attachOk\",\"epoch\":1,\"sessionId\":\"s\",\"startSequence\":null,\"endSequence\":null,\"gap\":null,\"history\":\"\"}\n").await.unwrap();
        release.await.unwrap();
        write.write_all(b"{\"type\":\"gap\",\"sessionId\":\"s\",\"requestedAfterSequence\":4,\"availableFromSequence\":6}\n{\"type\":\"output\",\"sessionId\":\"s\",\"sequence\":6,\"data\":\"eA==\"}\n").await.unwrap();
    });
    let peer = crate::daemon::proxy::LegacyPeer::new(path, vec!["s".into()]);
    let mut attachment = peer.attach_session("s", None).await.unwrap();
    ready.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        let boundary = attachment.receiver.recv().await.unwrap();
        assert_eq!(boundary.sequence, 5);
        assert_eq!(boundary.replay_gap.unwrap().available_from_sequence, 6);
        let output = attachment.receiver.recv().await.unwrap();
        assert_eq!(output.sequence, 6);
        assert_eq!(output.bytes.as_ref(), b"x");
    })
    .await
    .unwrap();
    server.await.unwrap();
}

/// A predecessor whose reader fell behind answers with one "lagged" message instead of the chunks
/// it dropped: its bytes continue the stream, or replace it and say that output is missing.
#[tokio::test]
async fn a_proxied_session_keeps_or_reports_the_output_its_predecessor_lagged_behind() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::Builder::new()
        .prefix("fx")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let lagged = |after: u64, start: u64, end: u64, history: &'static [u8], delta: bool| {
        let message = DaemonStreamMessage::Lagged {
            session_id: "s".into(),
            requested_after_sequence: after,
            available_from_sequence: start,
            start_sequence: Some(start),
            end_sequence: Some(end),
            history: history.into(),
            segments: Vec::new(),
            replay_is_delta: Some(delta),
        };
        serde_json::to_string(&message).unwrap() + "\n"
    };
    let messages = [
        "{\"type\":\"output\",\"sessionId\":\"s\",\"sequence\":4,\"data\":\"eA==\"}\n".to_string(),
        lagged(4, 5, 7, b"continued", true),
        lagged(7, 20, 30, b"\x1b[Htop\r\nnewest", false),
        "{\"type\":\"output\",\"sessionId\":\"s\",\"sequence\":31,\"data\":\"eA==\"}\n".to_string(),
    ]
    .concat();
    let (ready, release) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        lines.next_line().await.unwrap().unwrap();
        write
            .write_all(b"{\"type\":\"handshakeOk\",\"version\":3,\"pid\":1,\"epoch\":1}\n")
            .await
            .unwrap();
        lines.next_line().await.unwrap().unwrap();
        write.write_all(b"{\"type\":\"attachOk\",\"epoch\":1,\"sessionId\":\"s\",\"startSequence\":null,\"endSequence\":null,\"gap\":null,\"history\":\"\"}\n").await.unwrap();
        release.await.unwrap();
        write.write_all(messages.as_bytes()).await.unwrap();
    });
    let peer = crate::daemon::proxy::LegacyPeer::new(path, vec!["s".into()]);
    let mut attachment = peer.attach_session("s", None).await.unwrap();
    ready.send(()).unwrap();
    let mut chunks: Vec<(u64, String, Option<crate::terminal::output_hub::ReplayGap>)> = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while chunks.last().is_none_or(|(sequence, ..)| *sequence != 31) {
            let chunk = attachment.receiver.recv().await.unwrap();
            let text = String::from_utf8(chunk.bytes.to_vec()).unwrap();
            chunks.push((chunk.sequence, text, chunk.replay_gap));
        }
    })
    .await
    .unwrap();
    server.await.unwrap();

    let sequences: Vec<_> = chunks.iter().map(|(sequence, ..)| *sequence).collect();
    assert_eq!(sequences, [4, 7, 30, 31]);
    assert_eq!((chunks[1].1.as_str(), &chunks[1].2), ("continued", &None));
    let (_, text, gap) = &chunks[2];
    let gap = gap
        .as_ref()
        .expect("the viewer is told that output is missing");
    assert_eq!(
        (gap.requested_after_sequence, gap.available_from_sequence),
        (7, 20)
    );
    assert!(
        text.starts_with("\x1bc") && text.ends_with("newest"),
        "{text:?}"
    );
    // What replaces the screen starts at its top, and is not written over the notice.
    let mut pane = crate::terminal::screen_mirror::ScreenMirror::new(80, 24).unwrap();
    pane.feed(text.as_bytes());
    let shown = pane.visible_rows().unwrap().into_screen().text;
    assert!(shown.trim_end().ends_with("top\nnewest"), "{shown}");
    let notice = crate::terminal::screen_mirror::GAP_SEAM_TEXT;
    let rebuilt = String::from_utf8(pane.repaint().unwrap()).unwrap();
    assert!(rebuilt.contains(notice), "{rebuilt:?}");
}

#[test]
fn ssh_reconnect_safety_retry_is_additive_protocol() {
    let request: DaemonRequest = serde_json::from_value(
        serde_json::json!({"type":"retryRemoteSession","sessionId":"original"}),
    )
    .unwrap();
    assert!(
        matches!(request, DaemonRequest::RetryRemoteSession { session_id } if session_id == "original")
    );
    assert_eq!(DAEMON_PROTOCOL_VERSION, 6);
}

/// In-process stand-in for a draining predecessor daemon: binds a real UDS socket in a
/// 0700 /tmp directory (the socket path validation `LegacyPeer` performs demands it) and
/// answers handshake plus one scripted reply per connection.
struct FakeLegacyDaemon {
    _dir: tempfile::TempDir,
    socket_path: PathBuf,
    task: tokio::task::JoinHandle<()>,
    requests: Arc<parking_lot::Mutex<Vec<DaemonRequest>>>,
}

impl Drop for FakeLegacyDaemon {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeLegacyDaemon {
    fn start(reply: serde_json::Value) -> Self {
        Self::start_with_inventory_hook(reply, Arc::new(|| {}))
    }

    fn start_with_inventory_hook(
        reply: serde_json::Value,
        inventory_hook: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::Builder::new()
            .prefix("fx")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket_path = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let recorded = Arc::clone(&recorded);
                let reply = reply.clone();
                let inventory_hook = inventory_hook.clone();
                tokio::spawn(async move {
                    let (read, mut write) = tokio::io::split(stream);
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let request: DaemonRequest = match serde_json::from_str(&line) {
                            Ok(request) => request,
                            Err(_) => return,
                        };
                        let response = match request {
                            DaemonRequest::Handshake { version, .. } => serde_json::json!({
                                "type": "handshakeOk", "version": version, "pid": 1, "epoch": 1
                            }),
                            other => {
                                if matches!(other, DaemonRequest::ListSessions) {
                                    let hook = inventory_hook.clone();
                                    tokio::task::spawn_blocking(move || hook()).await.unwrap();
                                }
                                recorded.lock().push(other);
                                reply.clone()
                            }
                        };
                        let mut payload = serde_json::to_vec(&response).unwrap();
                        payload.push(b'\n');
                        if write.write_all(&payload).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        Self {
            _dir: dir,
            socket_path,
            task,
            requests,
        }
    }

    fn peer(&self, sessions: Vec<String>) -> Arc<crate::daemon::proxy::LegacyPeer> {
        Arc::new(crate::daemon::proxy::LegacyPeer::new(
            self.socket_path.clone(),
            sessions,
        ))
    }

    fn recorded(&self) -> Vec<DaemonRequest> {
        self.requests.lock().clone()
    }
}

#[tokio::test]
async fn ssh_inventory_write_failure_keeps_peer_route_and_single_controller() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("handover_routes.json");
    let blocked_lock = path.with_extension("lock");
    let injected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = injected.clone();
    let legacy = FakeLegacyDaemon::start_with_inventory_hook(
        serde_json::json!({"type":"listSessionsOk","epoch":1,"sessions":["live-ssh"]}),
        Arc::new(move || {
            std::fs::remove_file(&blocked_lock).unwrap();
            std::fs::create_dir(&blocked_lock).unwrap();
            observed.store(true, Ordering::SeqCst);
        }),
    );
    crate::daemon::manifest::HandoverManifest {
        routes: vec![crate::daemon::manifest::HandoverRoute {
            legacy_socket_path: legacy.socket_path.clone(),
            sessions: vec!["live-ssh".into(), "stale-ssh".into()],
        }],
    }
    .save_to_path(&path)
    .unwrap();
    let durable = dir.path().join("remote_sessions.json");
    let owner = DaemonServer::new_with_paths(
        Some(dir.path().join("owner/config")),
        Some(dir.path().join("owner/auth")),
    );
    let descriptor = serde_json::from_value(
        handover_persistence_record("live-ssh", "live-target")["descriptor"].clone(),
    )
    .unwrap();
    owner
        .terminal_service
        .remote()
        .live_import(
            crate::terminal::remote::RemoteExportState {
                descriptor,
                generation: 1,
                pending_size: None,
                pid: None,
                bridge_transfer: None,
            },
            None,
        )
        .unwrap();
    owner
        .persist_remote_sessions_at(durable.clone())
        .await
        .unwrap();
    let successor = DaemonServer::new_with_paths(
        Some(dir.path().join("successor/config")),
        Some(dir.path().join("successor/auth")),
    );

    successor
        .session_router
        .adopt_routes_from_manifest_at(path.clone())
        .await
        .unwrap();
    successor.restore_remote_sessions_at(durable).await.unwrap();

    assert!(injected.load(Ordering::SeqCst));
    assert!(path.with_extension("lock").is_dir());
    let peer = successor
        .session_router
        .find_legacy_peer_for_session("live-ssh")
        .expect("reachable inventory lost its peer");
    assert_eq!(peer.socket_path(), legacy.socket_path);
    assert!(successor
        .session_router
        .find_legacy_peer_for_session("stale-ssh")
        .is_none());
    let manifest = crate::daemon::manifest::HandoverManifest::load_from_path(&path);
    assert!(manifest
        .routes
        .iter()
        .any(|r| r.legacy_socket_path == legacy.socket_path
            && r.sessions.contains(&"live-ssh".into())));
    assert!(owner.terminal_service.remote().contains("live-ssh"));
    assert!(
        !successor.terminal_service.remote().contains("live-ssh"),
        "successor created a competing controller"
    );
}

#[tokio::test]
async fn ssh_inventory_order_only_change_does_not_persist() {
    let legacy = FakeLegacyDaemon::start(
        serde_json::json!({"type":"listSessionsOk","epoch":1,"sessions":["second","first"]}),
    );
    let path = legacy.socket_path.with_file_name("handover_routes.json");
    crate::daemon::manifest::HandoverManifest {
        routes: vec![crate::daemon::manifest::HandoverRoute {
            legacy_socket_path: legacy.socket_path.clone(),
            sessions: vec!["first".into(), "second".into()],
        }],
    }
    .save_to_path(&path)
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    );
    daemon
        .session_router
        .adopt_routes_from_manifest_at(path.clone())
        .await
        .unwrap();
    let peer = daemon
        .session_router
        .find_legacy_peer_for_session("first")
        .unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.with_extension("lock"))
        .unwrap();
    lock.lock().unwrap();

    let inventory = tokio::time::timeout(Duration::from_secs(5), peer.list_sessions()).await;

    lock.unlock().unwrap();
    assert_eq!(inventory.unwrap().unwrap(), vec!["second", "first"]);
}

fn peer_remote_details_reply(session_id: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "remoteSessionDetailsOk",
        "legacyDirectSsh": false,
        "details": {
            "descriptor": {
                "backendSessionId": session_id,
                "target": {"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"peer-target"},
                "config": {"host":{"id":"host","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:abcd","projectPath":"/project","worktree":null,"agentIdentity":null},
                "clientRequestId": "peer-request",
                "remoteCursor": "7",
                "cols": 80,
                "rows": 24
            },
            "state": "connected",
            "generation": 3,
            "attempts": 0,
            "failure": null,
            "replayGap": null,
            "pid": 4242
        }
    })
}

async fn request_response(
    server: &Arc<DaemonServer>,
    request: serde_json::Value,
) -> DaemonResponse {
    let (client, stream) = tokio::io::duplex(32 * 1024);
    let serving = tokio::spawn(Arc::clone(server).handle_client(stream));
    let (read, mut write) = tokio::io::split(client);
    let mut lines = BufReader::new(read).lines();
    let mut payload = serde_json::to_vec(&request).unwrap();
    payload.push(b'\n');
    write.write_all(&payload).await.unwrap();
    let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serving.abort();
    serde_json::from_str(&line).unwrap()
}

/// Rolling handover keeps live remote sessions on the draining predecessor, so the new
/// daemon's local runtime has no entry. Answering `details: null` makes the GUI treat the
/// session as dead and respawn it; the query must be routed to the owning peer instead.
#[tokio::test]
async fn ssh_handover_remote_details_route_to_legacy_peer_instead_of_null() {
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    ));
    let legacy = FakeLegacyDaemon::start(peer_remote_details_reply("peer-owned-session"));
    server
        .session_router
        .add_legacy_peer(legacy.peer(vec!["peer-owned-session".into()]));
    assert!(server
        .terminal_service
        .remote()
        .details("peer-owned-session")
        .is_none());

    let reply = request_response(
        &server,
        serde_json::json!({"type":"remoteSessionDetails","sessionId":"peer-owned-session"}),
    )
    .await;

    let DaemonResponse::RemoteSessionDetailsOk { details, .. } = reply else {
        panic!("expected remoteSessionDetailsOk, got {reply:?}");
    };
    let details = details.expect("peer-routed session must not answer details:null");
    assert_eq!(details.descriptor.backend_session_id, "peer-owned-session");
    assert_eq!(details.pid.map(|pid| pid.0), Some(4242));
    assert!(matches!(
        legacy.recorded().as_slice(),
        [DaemonRequest::RemoteSessionDetails { session_id }] if session_id == "peer-owned-session"
    ));
}

/// A pane on an SSH target's own daemon that a draining predecessor still serves is asked for its
/// proxy outcome: a predecessor that predates `paired` would call it an older direct SSH session.
#[tokio::test]
async fn ssh_handover_paired_details_ask_the_peer_for_the_proxy_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    ));
    let id = "daemon-session:peer-owned";
    let legacy = FakeLegacyDaemon::start(serde_json::json!({
        "type": "pairedRecoveryOutcomeResult",
        "outcome": {
            "backendSessionId": id, "daemonEpoch": "7", "incarnation": "inc",
            "generation": 6, "state": "proxy_attached", "blockedReason": null, "exitCode": null
        }
    }));
    server
        .session_router
        .add_legacy_peer(legacy.peer(vec![id.into()]));

    let reply = request_response(
        &server,
        serde_json::json!({"type":"remoteSessionDetails","sessionId":id}),
    )
    .await;

    let DaemonResponse::RemoteSessionDetailsOk {
        details: None,
        legacy_direct_ssh: false,
        paired: Some(paired),
    } = reply
    else {
        panic!("expected the proxy's status, got {reply:?}");
    };
    assert_eq!(
        (paired.state, paired.generation),
        (crate::terminal::remote::RemoteConnectionState::Connected, 6)
    );
    assert!(matches!(
        legacy.recorded().as_slice(),
        [DaemonRequest::PairedRecoveryOutcome { backend_session_id }] if backend_session_id == id
    ));
}

/// A session neither runtime owns keeps the existing local answer, and a peer transport
/// failure must surface as an error rather than an authoritative "session is gone".
#[tokio::test]
async fn ssh_handover_remote_details_fall_back_when_peer_lacks_session() {
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    ));
    let legacy = FakeLegacyDaemon::start(serde_json::json!({
        "type": "error",
        "message": "Session 'ghost-session' not found",
        "code": "SESSION_NOT_FOUND"
    }));
    server
        .session_router
        .add_legacy_peer(legacy.peer(vec!["ghost-session".into()]));

    let reply = request_response(
        &server,
        serde_json::json!({"type":"remoteSessionDetails","sessionId":"ghost-session"}),
    )
    .await;
    assert!(matches!(
        reply,
        DaemonResponse::RemoteSessionDetailsOk {
            details: None,
            legacy_direct_ssh: false,
            ..
        }
    ));
    assert!(server
        .session_router
        .find_legacy_peer_for_session("ghost-session")
        .is_none());
    let again = request_response(
        &server,
        serde_json::json!({"type":"remoteSessionDetails","sessionId":"ghost-session"}),
    )
    .await;
    assert!(matches!(
        again,
        DaemonResponse::RemoteSessionDetailsOk { details: None, .. }
    ));
    assert_eq!(legacy.recorded().len(), 1);

    // An unreachable peer is not evidence of absence.
    let unreachable = Arc::new(crate::daemon::proxy::LegacyPeer::new(
        dir.path().join("missing.sock"),
        vec!["unreachable-session".into()],
    ));
    server.session_router.add_legacy_peer(unreachable);
    let reply = request_response(
        &server,
        serde_json::json!({"type":"remoteSessionDetails","sessionId":"unreachable-session"}),
    )
    .await;
    assert!(
        matches!(reply, DaemonResponse::Error { .. }),
        "transport failure must not degrade into details:null, got {reply:?}"
    );
}

/// A local PTY this daemon runs is answered locally even when a stale peer entry (whose
/// predecessor is gone) still lists it; otherwise the GUI's pre-write classification fails and
/// every keystroke for that pane is dropped.
#[tokio::test]
async fn local_pty_is_not_routed_to_stale_legacy_peer() {
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    ));
    let (session_id, _output) = server
        .terminal_service
        .pty_manager()
        .spawn(portable_pty::CommandBuilder::new("/bin/cat"), 80, 24)
        .expect("spawn a live pty session");
    server
        .session_router
        .add_legacy_peer(Arc::new(crate::daemon::proxy::LegacyPeer::new(
            dir.path().join("gone.sock"),
            vec![session_id.clone()],
        )));

    assert!(server
        .session_router
        .find_legacy_peer_for_session(&session_id)
        .is_none());
    let reply = request_response(
        &server,
        serde_json::json!({"type":"remoteSessionDetails","sessionId":session_id}),
    )
    .await;
    assert!(
        matches!(
            reply,
            DaemonResponse::RemoteSessionDetailsOk {
                details: None,
                legacy_direct_ssh: false,
                ..
            }
        ),
        "local pty must be classified locally, got {reply:?}"
    );
    server
        .terminal_service
        .close_session(&session_id)
        .await
        .unwrap();
}

/// Retry has to reach the daemon that owns the controller, and must stay local when this
/// runtime owns the session.
#[tokio::test]
async fn ssh_handover_retry_routes_to_owner_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    ));
    let legacy = FakeLegacyDaemon::start(serde_json::json!({"type":"retryRemoteSessionOk"}));
    server.session_router.add_legacy_peer(legacy.peer(vec![
        "peer-retry-session".into(),
        "local-retry-session".into(),
    ]));

    let reply = request_response(
        &server,
        serde_json::json!({"type":"retryRemoteSession","sessionId":"peer-retry-session"}),
    )
    .await;
    assert!(
        matches!(reply, DaemonResponse::RetryRemoteSessionOk),
        "expected peer retry acknowledgement, got {reply:?}"
    );
    assert!(matches!(
        legacy.recorded().as_slice(),
        [DaemonRequest::RetryRemoteSession { session_id }] if session_id == "peer-retry-session"
    ));

    // The same session id now lives in the local runtime: retry must not leave this daemon.
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor = serde_json::from_value(serde_json::json!({
        "backendSessionId":"local-retry-session", "target":{"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"local-target"},
        "config":{"host":{"id":"host","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:abcd","projectPath":"/project","worktree":null,"agentIdentity":null},
        "clientRequestId":"local-request","remoteCursor":"0","cols":80,"rows":24
    })).unwrap();
    server
        .terminal_service
        .remote()
        .restore(descriptor)
        .unwrap();
    let reply = request_response(
        &server,
        serde_json::json!({"type":"retryRemoteSession","sessionId":"local-retry-session"}),
    )
    .await;
    assert!(
        matches!(
            reply,
            DaemonResponse::RetryRemoteSessionOk | DaemonResponse::RemoteSessionError { .. }
        ),
        "locally owned retry must be answered locally, got {reply:?}"
    );
    assert_eq!(
        legacy.recorded().len(),
        1,
        "locally owned session must not be forwarded to the legacy peer"
    );
}

/// An unrelated peer error whose message merely mentions "not found" must be
/// forwarded verbatim; only the structured SESSION_NOT_FOUND discriminator may
/// classify a peer response as "the session does not exist there either".
#[tokio::test]
async fn ssh_handover_remote_details_forward_unrelated_errors_verbatim() {
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    ));
    let legacy = FakeLegacyDaemon::start(serde_json::json!({
        "type": "error",
        "message": "remote gateway channel not found while dialing",
        "code": "REMOTE_GATEWAY_DIAL_FAILED"
    }));
    server
        .session_router
        .add_legacy_peer(legacy.peer(vec!["dial-failure-session".into()]));

    let reply = request_response(
        &server,
        serde_json::json!({"type":"remoteSessionDetails","sessionId":"dial-failure-session"}),
    )
    .await;
    assert!(
        matches!(
            &reply,
            DaemonResponse::Error { code, .. }
                if code.as_deref() == Some("REMOTE_GATEWAY_DIAL_FAILED")
        ),
        "unrelated peer errors must be forwarded verbatim, got {reply:?}"
    );
    assert!(matches!(
        legacy.recorded().as_slice(),
        [DaemonRequest::RemoteSessionDetails { .. }]
    ));
}

fn handover_persistence_record(id: &str, target: &str) -> serde_json::Value {
    serde_json::json!({
        "descriptor": {
            "backendSessionId": id,
            "target": {"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":target},
            "config": {"host":{"id":"host","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:abcd","projectPath":"/project","worktree":null,"agentIdentity":null},
            "clientRequestId": format!("{id}-request"),
            "remoteCursor": "0",
            "cols": 80,
            "rows": 24
        },
        "metadata": null
    })
}

fn persisted_durable_ids(path: &std::path::Path) -> Vec<String> {
    let raw = std::fs::read_to_string(path).expect("durable snapshot must exist");
    let value: serde_json::Value = serde_json::from_str(&raw).expect("durable snapshot must parse");
    value["remoteSessions"]
        .as_array()
        .expect("remoteSessions array")
        .iter()
        .map(|record| {
            record["descriptor"]["backendSessionId"]
                .as_str()
                .expect("backendSessionId")
                .to_string()
        })
        .collect()
}

/// A successor checkpoint must keep descriptors for sessions the draining
/// predecessor still owns; records no runtime owns are dropped as closed.
#[tokio::test]
async fn ssh_handover_persistence_keeps_predecessor_owned_records() {
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    ));
    let legacy = FakeLegacyDaemon::start(serde_json::json!({"type":"pingOk"}));
    server
        .session_router
        .add_legacy_peer(legacy.peer(vec!["predecessor-session".into()]));
    let durable_dir = dir.path().join("durable");
    std::fs::create_dir_all(&durable_dir).unwrap();
    let durable = durable_dir.join("remote_sessions.json");
    let mut persisted = crate::session::PersistedWorkspaceSession {
        version: 3,
        ..Default::default()
    };
    persisted.extra.insert(
        "remoteSessions".into(),
        serde_json::json!([
            handover_persistence_record("predecessor-session", "peer-target"),
            handover_persistence_record("closed-session", "closed-target"),
        ]),
    );
    crate::session::save_session_to_path(&durable, &persisted).unwrap();
    let local: crate::terminal::remote::RemoteSessionDescriptor = serde_json::from_value(
        handover_persistence_record("local-session", "local-target")["descriptor"].clone(),
    )
    .unwrap();
    server.terminal_service.remote().restore(local).unwrap();

    server
        .persist_remote_sessions_at(durable.clone())
        .await
        .unwrap();

    let ids = persisted_durable_ids(&durable);
    assert!(
        ids.contains(&"predecessor-session".to_string()),
        "predecessor-owned records must survive successor checkpoints, got {ids:?}"
    );
    assert!(ids.contains(&"local-session".to_string()));
    // Additive checkpoints cannot infer closure: a record no runtime owns is
    // preserved until the targeted teardown removes it with positive evidence.
    assert!(
        ids.contains(&"closed-session".to_string()),
        "additive checkpoints must not drop unknown records, got {ids:?}"
    );
    crate::daemon::session_service::DaemonSessionService::remove_persisted_remote_record(
        durable.clone(),
        server.remote_persistence_lock.clone(),
        "closed-session".to_string(),
    )
    .await
    .unwrap();
    let ids = persisted_durable_ids(&durable);
    assert!(
        !ids.contains(&"closed-session".to_string()),
        "targeted teardown must remove exactly its own record, got {ids:?}"
    );
    assert!(ids.contains(&"predecessor-session".to_string()));
    assert!(ids.contains(&"local-session".to_string()));
}

/// A reboot kills the remote target while the pane keeps its remote backend id. The pane asks
/// that id for its final state before it can resume; `details: null` is indistinguishable from
/// "this daemon never heard of it" and strands the pane in `missing` forever. The retained
/// terminal record must answer `expired` with exit evidence instead.
#[tokio::test]
async fn restored_terminal_remote_record_answers_expired_for_the_pane() {
    let dir = tempfile::tempdir().unwrap();
    let durable_dir = dir.path().join("durable");
    std::fs::create_dir_all(&durable_dir).unwrap();
    let durable = durable_dir.join("remote_sessions.json");
    let mut persisted = crate::session::PersistedWorkspaceSession {
        version: 3,
        ..Default::default()
    };
    let mut record = handover_persistence_record("rebooted-ssh", "rebooted-target");
    record["terminal"] = serde_json::json!(true);
    persisted
        .extra
        .insert("remoteSessions".into(), serde_json::json!([record]));
    crate::session::save_session_to_path(&durable, &persisted).unwrap();

    let server = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    ));
    server
        .restore_remote_sessions_at(durable.clone())
        .await
        .unwrap();
    assert!(
        server.terminal_service.remote().list().is_empty(),
        "terminal evidence must never be restored as a live remote controller"
    );

    let reply = request_response(
        &server,
        serde_json::json!({"type":"remoteSessionDetails","sessionId":"rebooted-ssh"}),
    )
    .await;
    let DaemonResponse::RemoteSessionDetailsOk {
        details,
        legacy_direct_ssh,
        ..
    } = reply
    else {
        panic!("expected remoteSessionDetailsOk, got {reply:?}");
    };
    assert!(
        !legacy_direct_ssh,
        "a settled remote session must not degrade into legacy direct SSH"
    );
    let details = details.expect("the pane's retained id must stay answerable after restart");
    assert_eq!(details.descriptor.backend_session_id, "rebooted-ssh");
    assert_eq!(
        details.state,
        crate::terminal::remote::RemoteConnectionState::Expired
    );
    assert_eq!(
        details
            .failure
            .expect("expired must carry the exit evidence")
            .kind,
        crate::terminal::remote::RemoteFailureKind::Expired
    );
    assert!(
        !persisted_durable_ids(&durable).contains(&"rebooted-ssh".to_string()),
        "the answered obligation must not restore or redial"
    );
}

type FakeRpc<'a, T> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<T, crate::ssh::bridge::BridgeError>> + Send + 'a>,
>;

/// A live fake remote helper: reads are fed by the test, writes are recorded.
struct LiveFakeHelper {
    reads: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<crate::ssh::bridge::ReadResult>>,
    written: tokio::sync::watch::Sender<Vec<u8>>,
}

impl crate::terminal::remote::Transport for LiveFakeHelper {
    fn describe<'a>(
        &'a self,
        target: &'a crate::scoped_contracts::TargetRef,
    ) -> FakeRpc<'a, crate::ssh::bridge::DescribeResult> {
        Box::pin(async move {
            Ok(crate::ssh::bridge::DescribeResult {
                target: target.clone(),
                pid: crate::ssh::bridge::RemotePid(SSH_FIXTURE_REMOTE_PID),
                cwd: "/project".into(),
                cols: 80,
                rows: 24,
                cursor: crate::ssh::bridge::RemoteCursor(0),
                exited: false,
            })
        })
    }
    fn read<'a>(
        &'a self,
        _: &'a crate::scoped_contracts::TargetRef,
        _: crate::ssh::bridge::RemoteCursor,
        _: crate::ssh::bridge::RemoteCursor,
    ) -> FakeRpc<'a, crate::ssh::bridge::ReadResult> {
        Box::pin(async move {
            match self.reads.lock().await.recv().await {
                Some(read) => Ok(read),
                None => std::future::pending().await,
            }
        })
    }
    fn write<'a>(
        &'a self,
        _: &'a crate::scoped_contracts::TargetRef,
        bytes: &'a [u8],
    ) -> FakeRpc<'a, ()> {
        Box::pin(async move {
            self.written.send_modify(|all| all.extend_from_slice(bytes));
            Ok(())
        })
    }
    fn resize<'a>(
        &'a self,
        _: &'a crate::scoped_contracts::TargetRef,
        _: u16,
        _: u16,
    ) -> FakeRpc<'a, ()> {
        Box::pin(async move { Ok(()) })
    }
    fn stop<'a>(&'a self, _: &'a crate::scoped_contracts::TargetRef) -> FakeRpc<'a, ()> {
        Box::pin(async move { Ok(()) })
    }
}

const SSH_FIXTURE_REMOTE_PID: u32 = 4343;

fn ssh_fixture_output(
    target: &crate::scoped_contracts::TargetRef,
    cursor: u64,
    bytes: &[u8],
) -> crate::ssh::bridge::ReadResult {
    crate::ssh::bridge::ReadResult {
        target: target.clone(),
        pid: crate::ssh::bridge::RemotePid(SSH_FIXTURE_REMOTE_PID),
        cwd: "/project".into(),
        cursor: crate::ssh::bridge::RemoteCursor(cursor),
        after_sequence: cursor,
        gap: false,
        exited: false,
        chunks: vec![crate::ssh::bridge::ReadChunk {
            cursor: crate::ssh::bridge::RemoteCursor(cursor),
            sequence: cursor,
            data_base64: String::new(),
            bytes: bytes.to_vec(),
        }],
        agent_state: None,
    }
}

/// todo 8 (GAP-10), SSH fixture beside the paired one: a predecessor that owns a live SSH
/// session (fake remote helper) commits through the real v5 commit and keeps it (Draining).
/// The successor adopts the written route, then runs its real restore path over the persisted
/// remote snapshot and creates no controller for the retained session. Requests through the
/// successor reach the predecessor (same backend_session_id and remote_pid, input accepted),
/// output continues on the predecessor, and the predecessor retires only after the session
/// closes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ssh_session_stays_with_the_committed_predecessor_and_the_successor_restores_no_controller()
{
    let dir = tempfile::tempdir().unwrap();
    // dir stands in for the daemon runtime directory that holds the legacy handover sockets;
    // LegacyPeer only connects to a socket in a 0700 directory (validate_runtime_socket_path).
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let predecessor = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("pred/config")),
        Some(dir.path().join("pred/auth")),
    ));
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor = serde_json::from_value(
        handover_persistence_record("retained-ssh", "retained-target")["descriptor"].clone(),
    )
    .unwrap();
    let target = descriptor.target.clone();
    let (reads_tx, reads_rx) = tokio::sync::mpsc::unbounded_channel();
    let (written_tx, mut written) = tokio::sync::watch::channel(Vec::new());
    let helper = Arc::new(LiveFakeHelper {
        reads: tokio::sync::Mutex::new(reads_rx),
        written: written_tx,
    });
    predecessor
        .terminal_service
        .remote()
        .live_import(
            crate::terminal::remote::RemoteExportState {
                descriptor,
                generation: 1,
                pending_size: None,
                pid: Some(crate::ssh::bridge::RemotePid(SSH_FIXTURE_REMOTE_PID)),
                bridge_transfer: None,
            },
            Some(helper as Arc<dyn crate::terminal::remote::Transport>),
        )
        .unwrap();
    let (_, mut output) = predecessor
        .terminal_service
        .output_hub()
        .subscribe("retained-ssh")
        .expect("the SSH fixture session has an output hub entry");
    let durable = dir.path().join("remote_sessions.json");
    // TransferSessions persists the remote snapshot before anything moves.
    predecessor
        .persist_remote_sessions_at(durable.clone())
        .await
        .unwrap();

    let legacy = dir.path().join("legacy-ssh.sock");
    Arc::clone(&predecessor)
        .serve_legacy_handover_socket(tokio::net::UnixListener::bind(&legacy).unwrap());
    predecessor
        .handover_manager
        .force_prepared_for_test(legacy.clone());
    let (retired_tx, mut retired) = tokio::sync::watch::channel(false);
    predecessor.handover_manager.set_retirement_action(move || {
        retired_tx.send_replace(true);
    });
    let manager = Arc::clone(&predecessor.handover_manager);
    let service = Arc::clone(&predecessor.terminal_service);
    tokio::task::spawn_blocking(move || manager.commit_handover_v5(&service))
        .await
        .unwrap()
        .expect("commit with a retained SSH session");
    assert_eq!(
        predecessor.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Draining
    );
    let routes = dir.path().join("handover_routes.json");
    let manifest = crate::daemon::manifest::HandoverManifest::load_from_path(&routes);
    assert!(manifest.routes.iter().any(
        |r| r.legacy_socket_path == legacy && r.sessions.contains(&"retained-ssh".to_string())
    ));

    let successor = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("succ/config")),
        Some(dir.path().join("succ/auth")),
    ));
    successor
        .session_router
        .adopt_routes_from_manifest_at(routes)
        .await
        .unwrap();
    successor
        .restore_remote_sessions_at(durable.clone())
        .await
        .unwrap();
    assert!(
        successor.terminal_service.remote().list().is_empty(),
        "the successor created an SSH controller for a retained session"
    );
    assert!(successor.terminal_service.paired().list().is_empty());
    assert!(persisted_durable_ids(&durable).contains(&"retained-ssh".to_string()));

    let reply = request_response(
        &successor,
        serde_json::json!({"type":"remoteSessionDetails","sessionId":"retained-ssh"}),
    )
    .await;
    let DaemonResponse::RemoteSessionDetailsOk { details, .. } = reply else {
        panic!("expected remoteSessionDetailsOk, got {reply:?}");
    };
    let details = details.expect("the predecessor still owns the retained SSH session");
    assert_eq!(details.descriptor.backend_session_id, "retained-ssh");
    assert_eq!(
        details.pid.map(|pid| pid.0),
        Some(SSH_FIXTURE_REMOTE_PID),
        "remote_pid changed"
    );
    assert!(predecessor
        .terminal_service
        .remote()
        .contains("retained-ssh"));

    // Input through the successor's request path is accepted by the predecessor's helper.
    let reply = request_response(
        &successor,
        serde_json::to_value(DaemonRequest::RemoteWrite {
            session_id: "retained-ssh".into(),
            generation: details.generation,
            data: b"todo8-ssh-input\n".to_vec(),
        })
        .unwrap(),
    )
    .await;
    assert!(
        matches!(reply, DaemonResponse::WriteOk),
        "routed SSH write: {reply:?}"
    );
    tokio::time::timeout(
        Duration::from_secs(10),
        written.wait_for(|all| all.ends_with(b"todo8-ssh-input\n")),
    )
    .await
    .expect("input never reached the SSH helper")
    .unwrap();

    // Output continues on the predecessor after the commit.
    reads_tx
        .send(ssh_fixture_output(&target, 1, b"todo8-ssh-output"))
        .unwrap();
    let chunk = tokio::time::timeout(Duration::from_secs(10), output.recv())
        .await
        .expect("output never continued after the commit")
        .unwrap();
    assert_eq!(&chunk.bytes[..], b"todo8-ssh-output");

    // Chained upgrade B -> C while A's SSH session is open: B owns nothing, commits, retires;
    // its route is never written and A's route is untouched, so C routes to A directly.
    let legacy_b = dir.path().join("legacy-b.sock");
    successor
        .handover_manager
        .force_prepared_for_test(legacy_b.clone());
    let (b_retired_tx, mut b_retired) = tokio::sync::watch::channel(false);
    successor.handover_manager.set_retirement_action(move || {
        b_retired_tx.send_replace(true);
    });
    {
        let manager = Arc::clone(&successor.handover_manager);
        let service = Arc::clone(&successor.terminal_service);
        tokio::task::spawn_blocking(move || manager.commit_handover_v5(&service))
            .await
            .unwrap()
            .expect("B commits holding nothing of its own");
    }
    tokio::time::timeout(Duration::from_secs(10), b_retired.wait_for(|done| *done))
        .await
        .expect("B exits after its commit although A still serves a session")
        .unwrap();
    let routes_path = dir.path().join("handover_routes.json");
    let manifest = crate::daemon::manifest::HandoverManifest::load_from_path(&routes_path);
    assert!(
        manifest
            .routes
            .iter()
            .all(|r| r.legacy_socket_path != legacy_b),
        "B wrote a route"
    );
    assert!(
        manifest
            .routes
            .iter()
            .any(|r| r.legacy_socket_path == legacy),
        "A's route was disturbed"
    );
    let c = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("c/config")),
        Some(dir.path().join("c/auth")),
    ));
    c.session_router
        .adopt_routes_from_manifest_at(routes_path.clone())
        .await
        .unwrap();
    c.restore_remote_sessions_at(durable.clone()).await.unwrap();
    assert!(
        c.terminal_service.remote().list().is_empty(),
        "C created an SSH controller"
    );
    let peer = c
        .session_router
        .find_legacy_peer_for_session("retained-ssh")
        .expect("C routes A's SSH session");
    assert_eq!(
        peer.socket_path(),
        legacy.as_path(),
        "C must talk to A directly"
    );
    let reply = request_response(
        &c,
        serde_json::to_value(DaemonRequest::RemoteWrite {
            session_id: "retained-ssh".into(),
            generation: details.generation,
            data: b"todo8-chained\n".to_vec(),
        })
        .unwrap(),
    )
    .await;
    assert!(
        matches!(reply, DaemonResponse::WriteOk),
        "chained SSH write: {reply:?}"
    );
    tokio::time::timeout(
        Duration::from_secs(10),
        written.wait_for(|all| all.ends_with(b"todo8-chained\n")),
    )
    .await
    .expect("chained input never reached the SSH helper")
    .unwrap();

    // The predecessor stays until its retained session closes, then retires.
    assert!(
        !*retired.borrow(),
        "the predecessor retired while its SSH session was open"
    );
    predecessor
        .terminal_service
        .remote()
        .close("retained-ssh")
        .await
        .unwrap();
    predecessor
        .handover_manager
        .check_retirement_if_empty(&predecessor.terminal_service);
    tokio::time::timeout(Duration::from_secs(10), retired.wait_for(|done| *done))
        .await
        .expect("the predecessor never retired after its last session closed")
        .unwrap();
    let manifest = crate::daemon::manifest::HandoverManifest::load_from_path(&routes_path);
    assert!(
        manifest
            .routes
            .iter()
            .all(|r| r.legacy_socket_path != legacy),
        "A's route outlived A"
    );
}

fn retained_agent_state(value: &str) -> crate::daemon::agent_state::AgentState {
    crate::daemon::agent_state::AgentState {
        session_id: "retained-ssh".into(),
        state: value.into(),
        agent: Some("claude".into()),
        provider_session: None,
        detail: None,
        origin: crate::daemon::protocol::AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    }
}

/// Reads attach-stream lines until an agentState frame arrives, within a bounded wait.
async fn next_agent_state_frame<R: tokio::io::AsyncBufRead + Unpin>(
    lines: &mut tokio::io::Lines<R>,
) -> serde_json::Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let line = lines
                .next_line()
                .await
                .unwrap()
                .expect("attach stream closed");
            let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
            if frame["type"] == "agentState" {
                return frame;
            }
        }
    })
    .await
    .expect("no agentState frame reached the attached client")
}

/// Regression for agent status freezing after every app upgrade: a committed predecessor keeps
/// its SSH session (GAP-10), and that session's agent reports only ever reach the predecessor.
/// A client attached through the successor must keep receiving every later state change as a
/// live edge, not only the state the predecessor held when the successor first attached.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_ssh_agent_state_changes_reach_clients_attached_through_the_successor() {
    let dir = tempfile::tempdir().unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let predecessor = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("pred/config")),
        Some(dir.path().join("pred/auth")),
    ));
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor = serde_json::from_value(
        handover_persistence_record("retained-ssh", "retained-target")["descriptor"].clone(),
    )
    .unwrap();
    let (_reads_tx, reads_rx) = tokio::sync::mpsc::unbounded_channel();
    let helper = Arc::new(LiveFakeHelper {
        reads: tokio::sync::Mutex::new(reads_rx),
        written: tokio::sync::watch::channel(Vec::new()).0,
    });
    predecessor
        .terminal_service
        .remote()
        .live_import(
            crate::terminal::remote::RemoteExportState {
                descriptor,
                generation: 1,
                pending_size: None,
                pid: Some(crate::ssh::bridge::RemotePid(SSH_FIXTURE_REMOTE_PID)),
                bridge_transfer: None,
            },
            Some(helper as Arc<dyn crate::terminal::remote::Transport>),
        )
        .unwrap();
    let legacy = dir.path().join("legacy-agent.sock");
    Arc::clone(&predecessor)
        .serve_legacy_handover_socket(tokio::net::UnixListener::bind(&legacy).unwrap());
    predecessor
        .handover_manager
        .force_prepared_for_test(legacy.clone());
    predecessor.handover_manager.set_retirement_action(|| {});
    let manager = Arc::clone(&predecessor.handover_manager);
    let service = Arc::clone(&predecessor.terminal_service);
    tokio::task::spawn_blocking(move || manager.commit_handover_v5(&service))
        .await
        .unwrap()
        .expect("commit with a retained SSH session");

    let successor = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("succ/config")),
        Some(dir.path().join("succ/auth")),
    ));
    successor
        .session_router
        .adopt_routes_from_manifest_at(dir.path().join("handover_routes.json"))
        .await
        .unwrap();
    assert!(successor
        .session_router
        .find_legacy_peer_for_session("retained-ssh")
        .is_some());

    // The agent was idle when the GUI attached through the new daemon.
    predecessor
        .agent_states
        .publish_canonical(retained_agent_state("idle"));
    let (client, stream) = tokio::io::duplex(64 * 1024);
    let serving = tokio::spawn(Arc::clone(&successor).handle_client(stream));
    let (read, mut write) = tokio::io::split(client);
    let mut lines = BufReader::new(read).lines();
    let mut attach = serde_json::to_vec(&DaemonRequest::Attach {
        session_id: "retained-ssh".into(),
        after_sequence: None,
        control_only: false,
        binary_output: false,
        handles_vt_queries: false,
        history_as_segments: false,
    })
    .unwrap();
    attach.push(b'\n');
    write.write_all(&attach).await.unwrap();
    let baseline = next_agent_state_frame(&mut lines).await;
    assert_eq!(baseline["state"], "idle");
    assert_eq!(
        baseline["isSnapshot"], true,
        "the predecessor's state on attach is a quiet baseline"
    );

    // Every later turn of the remote agent is reported to the predecessor only.
    for value in ["working", "blocked", "idle"] {
        predecessor
            .agent_states
            .publish_canonical(retained_agent_state(value));
        let frame = next_agent_state_frame(&mut lines).await;
        assert_eq!(
            frame["state"], value,
            "the attached client missed a live state change"
        );
        assert_ne!(
            frame["isSnapshot"], true,
            "a live change must not be delivered as a quiet snapshot"
        );
        assert_eq!(
            successor
                .agent_states
                .current("retained-ssh")
                .map(|state| state.state),
            Some(value.to_string()),
        );
    }

    drop(write);
    serving.abort();
    predecessor
        .terminal_service
        .remote()
        .close("retained-ssh")
        .await
        .unwrap();
}

/// A failed durable-snapshot read must abort the checkpoint without overwriting
/// the prior bytes: preservation failure is an error, never a destructive write.
#[tokio::test]
async fn ssh_handover_persistence_read_failure_preserves_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let server = DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    );
    let durable = dir.path().join("remote_sessions.json");
    let poisoned = r#"{"version":3,"timestamp":0,"activeWorkspaceId":"","workspaces":{},"remoteSessions":{"descriptor":1}}"#;
    std::fs::write(&durable, poisoned).unwrap();
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor = serde_json::from_value(
        handover_persistence_record("local-session", "local-target")["descriptor"].clone(),
    )
    .unwrap();
    server
        .terminal_service
        .remote()
        .restore(descriptor)
        .unwrap();

    let result = server.persist_remote_sessions_at(durable.clone()).await;

    assert!(
        result.is_err(),
        "a decode failure must abort the checkpoint, got {result:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&durable).unwrap(),
        poisoned,
        "the prior snapshot must survive a failed checkpoint"
    );
}

/// A retiring predecessor must keep successor-owned records when its last session
/// closes: record deletion is targeted (the closing session only), and a cold
/// restore still finds the successor's descriptors.
#[tokio::test]
async fn ssh_handover_predecessor_retire_keeps_successor_records() {
    let dir = tempfile::tempdir().unwrap();
    let server = DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    );
    let durable = dir.path().join("remote_sessions.json");
    let mut persisted = crate::session::PersistedWorkspaceSession {
        version: 3,
        ..Default::default()
    };
    persisted.extra.insert(
        "remoteSessions".into(),
        serde_json::json!([
            handover_persistence_record("predecessor-owned", "peer-target"),
            handover_persistence_record("successor-owned", "successor-target"),
        ]),
    );
    crate::session::save_session_to_path(&durable, &persisted).unwrap();
    let local: crate::terminal::remote::RemoteSessionDescriptor = serde_json::from_value(
        handover_persistence_record("predecessor-owned", "peer-target")["descriptor"].clone(),
    )
    .unwrap();
    server.terminal_service.remote().restore(local).unwrap();

    // Successor checkpoint overlap: the predecessor persists while the successor's
    // record is only in the durable file (no route for it exists here).
    server
        .persist_remote_sessions_at(durable.clone())
        .await
        .unwrap();
    assert!(persisted_durable_ids(&durable).contains(&"successor-owned".to_string()));

    // The predecessor's last session closes: only its own record may be removed.
    crate::daemon::session_service::DaemonSessionService::remove_persisted_remote_record(
        durable.clone(),
        server.remote_persistence_lock.clone(),
        "predecessor-owned".to_string(),
    )
    .await
    .unwrap();
    let ids = persisted_durable_ids(&durable);
    assert_eq!(ids, vec!["successor-owned".to_string()]);

    // Cold restore after the predecessor retired: the successor session returns.
    drop(server);
    let fresh = DaemonServer::new_with_paths(
        Some(dir.path().join("config2")),
        Some(dir.path().join("auth2")),
    );
    fresh.restore_remote_sessions_at(durable).await.unwrap();
    let details = fresh
        .terminal_service
        .remote()
        .details("successor-owned")
        .expect("successor session must survive predecessor retirement");
    assert_eq!(
        details.state,
        crate::terminal::remote::RemoteConnectionState::Reconnecting
    );
}

#[tokio::test]
async fn ssh_reconnect_safety_atomic_attach_remote_generation_consistency() {
    let dir = tempfile::tempdir().unwrap();
    let server = DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    );
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor = serde_json::from_value(serde_json::json!({
        "backendSessionId":"atomic-gen-backend", "target":{"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"target"},
        "config":{"host":{"id":"host","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:abcd","projectPath":"/project","worktree":null,"agentIdentity":null},
        "clientRequestId":"req","remoteCursor":"1","cols":80,"rows":24
    })).unwrap();
    server
        .terminal_service
        .remote()
        .restore(descriptor)
        .unwrap();
    server
        .terminal_service
        .output_hub()
        .publish("atomic-gen-backend", b"initial query\x1b[6n".to_vec());

    // Call attach_remote_with_sequence directly to verify that the generation is atomically bound to the snapshot
    let (attachment, gen) = server
        .terminal_service
        .attach_remote_with_sequence("atomic-gen-backend", None)
        .unwrap();
    assert_eq!(gen, Some(1));
    // Cursor-position queries must reach the terminal emulator, including during startup.
    assert_eq!(attachment.snapshot.history, b"initial query\x1b[6n");

    // Advance generation via disconnect + retry
    let entry = server
        .terminal_service
        .remote()
        .entry_for_test("atomic-gen-backend")
        .unwrap();
    entry.state.lock().details.state = crate::terminal::remote::RemoteConnectionState::Disconnected;
    server
        .terminal_service
        .remote()
        .retry("atomic-gen-backend")
        .unwrap();

    // The next atomic attachment snapshot immediately reflects the updated generation
    let (attachment2, gen2) = server
        .terminal_service
        .attach_remote_with_sequence("atomic-gen-backend", None)
        .unwrap();
    assert_eq!(gen2, Some(2));
    assert_eq!(attachment2.snapshot.history, b"initial query\x1b[6n");
}

#[cfg(unix)]
#[tokio::test]
async fn test_transfer_sessions_excludes_remote_sessions_from_handover() {
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    ));

    let remote_id = "test-remote-handover-session";
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor = serde_json::from_value(serde_json::json!({
        "backendSessionId": remote_id,
        "target": {"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"handover-target"},
        "config": {"host":{"id":"host","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:abcd","projectPath":"/project","worktree":null,"agentIdentity":null},
        "clientRequestId": "handover-request",
        "remoteCursor": "0",
        "cols": 80,
        "rows": 24
    })).unwrap();

    server
        .terminal_service
        .remote()
        .restore(descriptor)
        .expect("remote session restore must succeed");

    assert!(server.terminal_service.remote().contains(remote_id));
    assert!(server
        .terminal_service
        .list_sessions()
        .contains(&remote_id.to_string()));
    assert!(!server
        .terminal_service
        .pty_manager()
        .list_sessions()
        .contains(&remote_id.to_string()));

    // TransferSessions is only served while a handover is prepared.
    server
        .handover_manager
        .force_prepared_for_test(dir.path().join("legacy.sock"));
    let handover_path = dir.path().join("test_handover.sock");
    let listener = crate::daemon::handover_socket::HandoverSocketListener::bind(&handover_path)
        .expect("handover socket bind must succeed");

    let accept_handle = tokio::task::spawn_blocking(move || {
        let (stream, _creds) = listener.accept().map_err(|e| (e, 0usize))?;
        let mut exports = Vec::new();
        loop {
            match crate::daemon::handover_socket::recv_session(&stream) {
                Ok(Some(export)) => exports.push(export),
                Ok(None) => break,
                Err(error) => return Err((error, exports.len())),
            }
        }
        Ok::<_, (crate::daemon::handover_socket::HandoverSocketError, usize)>(exports)
    });

    let resp = request_response(
        &server,
        serde_json::json!({
            "type": "transferSessions",
            "handoverSocketPath": handover_path.to_string_lossy()
        }),
    )
    .await;

    match resp {
        DaemonResponse::TransferSessionsOk {
            transferred_count,
            requested_count,
        } => {
            assert_eq!(
                requested_count, 0,
                "requested_count must exclude remote sessions"
            );
            assert_eq!(
                transferred_count, 0,
                "transferred_count must be 0 for remote sessions"
            );
        }
        other => panic!("expected TransferSessionsOk, got: {other:?}"),
    }

    let exports = tokio::time::timeout(Duration::from_secs(5), accept_handle)
        .await
        .expect("accept task must not timeout")
        .expect("accept task must join")
        .expect("handover session drain must succeed");

    assert_eq!(
        exports.len(),
        0,
        "0 exports should arrive over handover socket"
    );
    assert!(server.terminal_service.remote().contains(remote_id));

    let ids = persisted_durable_ids(&server.remote_sessions_path);
    assert!(
        ids.contains(&remote_id.to_string()),
        "durable remote snapshot must contain remote session id"
    );
}

/// Relays `frames` from a fake predecessor through `LegacyPeer::attach_and_stream` and returns
/// every line the client received after `attachOk`, once the relay ended.
async fn legacy_status_dedup_relay(frames: Vec<String>) -> Vec<serde_json::Value> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::Builder::new()
        .prefix("fx")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let legacy = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        assert!(lines
            .next_line()
            .await
            .unwrap()
            .unwrap()
            .contains("handshake"));
        write
            .write_all(b"{\"type\":\"handshakeOk\",\"version\":3,\"pid\":1,\"epoch\":1}\n")
            .await
            .unwrap();
        assert!(lines.next_line().await.unwrap().unwrap().contains("attach"));
        write.write_all(b"{\"type\":\"attachOk\",\"epoch\":1,\"sessionId\":\"s\",\"startSequence\":null,\"endSequence\":null,\"gap\":null,\"history\":\"\"}\n").await.unwrap();
        for frame in frames {
            write.write_all(frame.as_bytes()).await.unwrap();
            write.write_all(b"\n").await.unwrap();
        }
        write.flush().await.unwrap();
        // Hold the connection until the relay is done with it.
        let _ = lines.next_line().await;
    });
    let peer = crate::daemon::proxy::LegacyPeer::new(path, vec!["s".into()]);
    let agent_hub = Arc::new(AgentStateHub::default());
    let agent_states = agent_hub.subscribe("s");
    let (client_side, mut relay_writer) = tokio::io::duplex(64 * 1024);
    // Kept open for the whole relay: closing it would read as a client disconnect.
    let (_client_input, mut relay_reader) = tokio::io::duplex(64);
    let relay = tokio::spawn(async move {
        peer.attach_and_stream(
            "s",
            None,
            &mut relay_writer,
            &mut relay_reader,
            agent_states,
            agent_hub,
        )
        .await
    });
    let mut received = Vec::new();
    let mut lines = BufReader::new(client_side).lines();
    tokio::time::timeout(Duration::from_secs(10), async {
        assert!(lines
            .next_line()
            .await
            .unwrap()
            .unwrap()
            .contains("attachOk"));
        while let Some(line) = lines.next_line().await.unwrap() {
            received.push(serde_json::from_str::<serde_json::Value>(&line).unwrap());
        }
    })
    .await
    .expect("the relay must end after the predecessor's exit frame");
    tokio::time::timeout(Duration::from_secs(5), relay)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    legacy.abort();
    received
}

fn legacy_status_frame(
    state: &str,
    generation: u64,
    failure: serde_json::Value,
    replay_gap: serde_json::Value,
    host: &str,
    cursor: u64,
) -> String {
    serde_json::json!({
        "type": "remoteStatus", "sessionId": "s", "state": state, "generation": generation,
        "failure": failure, "replayGap": replay_gap,
        "descriptor": {"backendSessionId": "s", "hostId": host, "remoteCursor": cursor.to_string()},
    })
    .to_string()
}

fn legacy_output_frame(sequence: u64) -> String {
    serde_json::json!({"type":"output","sessionId":"s","sequence":sequence,"data":"eA=="})
        .to_string()
}

const LEGACY_EXIT_FRAME: &str = "{\"type\":\"exit\",\"sessionId\":\"s\",\"exitCode\":0}";

#[tokio::test]
async fn legacy_status_dedup_forwards_one_of_a_thousand_identical_statuses_and_every_output() {
    let mut frames = Vec::new();
    for sequence in 1..=1000 {
        frames.push(legacy_status_frame(
            "connected",
            1,
            serde_json::Value::Null,
            serde_json::Value::Null,
            "host",
            0,
        ));
        frames.push(legacy_output_frame(sequence));
    }
    frames.push(LEGACY_EXIT_FRAME.to_string());
    let received = legacy_status_dedup_relay(frames).await;
    let statuses: Vec<_> = received
        .iter()
        .filter(|frame| frame["type"] == "remoteStatus")
        .collect();
    assert_eq!(
        statuses.len(),
        1,
        "identical statuses must collapse to the first"
    );
    assert_eq!(
        received[0]["type"], "remoteStatus",
        "the first status is forwarded before any later frame"
    );
    let sequences: Vec<u64> = received
        .iter()
        .filter(|frame| frame["type"] == "output")
        .map(|frame| frame["sequence"].as_u64().unwrap())
        .collect();
    assert_eq!(
        sequences,
        (1..=1000).collect::<Vec<_>>(),
        "every output arrives, in order"
    );
    assert_eq!(
        received.last().unwrap()["type"],
        "exit",
        "exit is forwarded last"
    );
    assert_eq!(received.len(), 1002);
}

#[tokio::test]
async fn legacy_status_dedup_forwards_each_real_change_once_and_ignores_the_cursor() {
    use serde_json::{json, Value::Null};
    let failure = json!({"kind":"transport","message":"reset"});
    let gap = json!({"requestedAfterCursor":"1","availableFromCursor":"9"});
    let statuses = [
        // (frame, forwarded)
        (
            legacy_status_frame("connected", 1, Null, Null, "host", 0),
            true,
        ),
        (
            legacy_status_frame("connected", 1, Null, Null, "host", 0),
            false,
        ),
        (
            legacy_status_frame("connected", 1, Null, Null, "host", 4096),
            false,
        ),
        (
            legacy_status_frame("reconnecting", 1, Null, Null, "host", 4096),
            true,
        ),
        (
            legacy_status_frame("reconnecting", 2, Null, Null, "host", 4096),
            true,
        ),
        (
            legacy_status_frame("reconnecting", 2, failure.clone(), Null, "host", 4096),
            true,
        ),
        (
            legacy_status_frame(
                "reconnecting",
                2,
                failure.clone(),
                gap.clone(),
                "host",
                4096,
            ),
            true,
        ),
        (
            legacy_status_frame(
                "reconnecting",
                2,
                failure.clone(),
                gap.clone(),
                "other-host",
                4096,
            ),
            true,
        ),
        (
            legacy_status_frame(
                "reconnecting",
                2,
                failure.clone(),
                gap.clone(),
                "other-host",
                8192,
            ),
            false,
        ),
        (
            legacy_status_frame("reconnecting", 2, failure, gap, "other-host", 8192),
            false,
        ),
    ];
    let mut frames = Vec::new();
    let mut expected = Vec::new();
    for (index, (frame, forwarded)) in statuses.iter().enumerate() {
        frames.push(frame.clone());
        frames.push(legacy_output_frame(index as u64 + 1));
        if *forwarded {
            expected.push(serde_json::from_str::<serde_json::Value>(frame).unwrap());
        }
        expected.push(serde_json::from_str(&legacy_output_frame(index as u64 + 1)).unwrap());
    }
    frames.push(LEGACY_EXIT_FRAME.to_string());
    // A status after the exit must not be read: exit still ends the stream.
    frames.push(legacy_status_frame("expired", 3, Null, Null, "host", 0));
    expected.push(serde_json::from_str(LEGACY_EXIT_FRAME).unwrap());
    assert_eq!(legacy_status_dedup_relay(frames).await, expected);
}

#[tokio::test]
async fn legacy_status_dedup_watch_loop_sends_no_event_for_cursor_only_updates() {
    use crate::terminal::remote::RemoteConnectionState as S;
    let dir = tempfile::tempdir().unwrap();
    let daemon = DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    );
    let descriptor = serde_json::from_value(
        handover_persistence_record("cursor-ssh", "cursor-target")["descriptor"].clone(),
    )
    .unwrap();
    daemon
        .terminal_service
        .remote()
        .live_import(
            crate::terminal::remote::RemoteExportState {
                descriptor,
                generation: 1,
                pending_size: None,
                pid: None,
                bridge_transfer: None,
            },
            None,
        )
        .unwrap();
    let entry = daemon
        .terminal_service
        .remote()
        .entry_for_test("cursor-ssh")
        .unwrap();
    // A disconnected session passes the "disconnected_checked" barrier once per loop iteration,
    // which tells the test exactly when each update has been handled.
    entry.state.lock().details.state = S::Disconnected;
    entry.notify_for_test();
    let (reached, mut stages) = tokio::sync::mpsc::unbounded_channel();
    let barrier = Arc::new(crate::daemon::session_service::SettlementTestBarrier {
        reached,
        proceed: tokio::sync::Semaphore::new(0),
    });
    let mut events = daemon.remote_event_tx.subscribe();
    crate::daemon::session_service::SETTLEMENT_TEST_BARRIER
        .scope(barrier.clone(), async {
            daemon
                .session_service
                .watch_remote_session_with_baseline("cursor-ssh", None)
                .unwrap();
        })
        .await;
    settlement_stage(&mut stages, "disconnected_checked").await;
    let first = events.try_recv().expect("the first status is always sent");
    assert_eq!(first.event, "terminal_remote_status");
    assert_eq!(first.payload["state"], "disconnected");
    assert!(events.try_recv().is_err());
    for cursor in 1..=100u64 {
        entry.state.lock().details.descriptor.remote_cursor =
            crate::ssh::bridge::RemoteCursor(cursor);
        entry.notify_for_test();
        barrier.proceed.add_permits(1);
        settlement_stage(&mut stages, "disconnected_checked").await;
        assert!(
            events.try_recv().is_err(),
            "cursor-only update {cursor} must not send an event"
        );
    }
    entry.state.lock().details.generation = 2;
    entry.notify_for_test();
    barrier.proceed.add_permits(1);
    settlement_stage(&mut stages, "disconnected_checked").await;
    let changed = events.try_recv().expect("a generation change is sent");
    assert_eq!(changed.payload["generation"], 2);
    assert!(events.try_recv().is_err());
}
