//! The daemon alone resumes a lost pane: clients that ask meanwhile get the restored session.
use super::resume::{conversation, isolated, uuid, Daemon};
use ferryx_daemon::daemon::protocol::{
    DaemonResponse, PaneContinuityState, TerminalStartup,
};
use ferryx_daemon::daemon::session_service::{SpawnError, SpawnOptions};
use ferryx_daemon::remote::machine_protocol::{
    CreateSessionRequest, RemoteTerminalTarget, SharedPane, SharedTab, Startup,
};
use ferryx_foundation::scoped_contracts::Epoch;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const BOUND: Duration = Duration::from_secs(60);

fn resume(id: &str) -> Option<TerminalStartup> {
    Some(TerminalStartup::AgentResume {
        agent_type: "claude".into(),
        provider_session: conversation(id),
    })
}

fn options(daemon: &Daemon) -> SpawnOptions {
    SpawnOptions {
        worktree: None,
        cwd: Some(daemon.repo.to_string_lossy().into_owned()),
        cols: 80,
        rows: 24,
        shell: None,
    }
}

fn local_resume(
    daemon: &Daemon,
    client: String,
    id: &str,
) -> tokio::task::JoinHandle<Result<String, SpawnError>> {
    let service = Arc::clone(&daemon.service);
    let (options, startup) = (options(daemon), resume(id));
    tokio::spawn(async move { service.handle_spawn(&client, "ws", options, startup).await })
}

#[test]
fn clients_waiting_on_a_restore_get_its_session() {
    isolated("single_resumer::clients_waiting_on_a_restore_get_its_session", |daemon| async move {
        let id = uuid();
        daemon.store(&id, &daemon.repo);
        daemon.seed(vec![daemon.agent("lost", &id)]).await;
        daemon.plan().await;

        let clients: Vec<_> = (0..7)
            .map(|n| local_resume(&daemon, format!("client-{n}"), &id))
            .collect();
        let request: CreateSessionRequest = serde_json::from_value(serde_json::json!({
            "requestId": uuid(), "workspaceId": "ws", "worktree": null, "cols": 80, "rows": 24,
            "inheritFromSessionId": null, "cwdRelative": null,
            "startup": serde_json::to_value(Startup::AgentResume {
                agent_type: "claude".into(),
                provider_session: conversation(&id),
            }).unwrap(),
        }))
        .unwrap();
        let machine = {
            let service = Arc::clone(&daemon.service);
            let target = RemoteTerminalTarget {
                machine_id: "machine".into(),
                daemon_epoch: Epoch(1),
                session_id: uuid(),
            };
            tokio::spawn(async move {
                service
                    .spawn_machine(
                        request,
                        "device".into(),
                        "digest".into(),
                        target,
                        Instant::now() + BOUND,
                        Arc::new(|| Ok(())),
                    )
                    .await
            })
        };
        // All eight are parked on the planner's claim before the recovery spawn begins.
        while daemon.service.spawn_claims.waiters() < 8 {
            tokio::task::yield_now().await;
        }
        daemon.restore().await;

        let restored = daemon.current("lost").session_id;
        for client in clients {
            match client.await.unwrap() {
                Err(SpawnError::AgentSessionConflict {
                    existing_session_id,
                    ..
                }) => assert_eq!(existing_session_id, restored),
                other => panic!("unexpected answer: {other:?}"),
            }
        }
        assert_eq!(machine.await.unwrap().unwrap_err(), "AGENT_SESSION_CONFLICT");
        daemon.ready(&restored).await;
        assert_eq!(daemon.launches().len(), 1);
        daemon
            .service
            .handle_spawn("later", "ws", options(&daemon), None)
            .await
            .unwrap();
        daemon.close_all().await;
    });
}

#[test]
fn a_client_can_resume_by_hand_after_a_failed_restore() {
    isolated("single_resumer::a_client_can_resume_by_hand_after_a_failed_restore", |daemon| async move {
        let id = uuid();
        daemon.seed(vec![daemon.agent("lost", &id)]).await;
        daemon.plan().await;
        // No store record yet, so the restore is refused.
        daemon.restore().await;
        assert_eq!(
            daemon.current("lost").continuity.state,
            PaneContinuityState::Interrupted
        );
        daemon.store(&id, &daemon.repo);

        let session = local_resume(&daemon, "client".into(), &id)
            .await
            .unwrap()
            .unwrap();

        daemon.ready(&session).await;
        assert_eq!(daemon.launches().len(), 1);
        daemon.close_all().await;
    });
}

#[test]
fn a_replaced_id_names_its_replacement_and_processless_panes_stay_listed() {
    isolated(
        "single_resumer::a_replaced_id_names_its_replacement_and_processless_panes_stay_listed",
        |daemon| async move {
            let id = uuid();
            daemon.seed(vec![daemon.agent("lost", &id)]).await;
            daemon.plan().await;
            daemon.restore().await;
            let current = daemon.current("lost").session_id;

            match daemon.server.describe_session_identity("lost").await {
                DaemonResponse::Error { code, details, .. } => {
                    assert_eq!(code.as_deref(), Some("SESSION_NOT_FOUND"));
                    assert_eq!(details.unwrap()["replacementSessionId"], current.as_str());
                }
                other => panic!("unexpected answer: {other:?}"),
            }
            assert_eq!(
                daemon
                    .service
                    .machine_detail_routed("lost", Epoch(1))
                    .await
                    .unwrap_err(),
                "SESSION_NOT_FOUND"
            );
            let rows = daemon
                .service
                .machine_sessions_routed(Epoch(1))
                .await
                .unwrap()
                .sessions;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].target.session_id, current);
            assert!(!rows[0].running);
            let continuity = rows[0].continuity.as_ref().unwrap();
            assert_eq!(continuity.state, PaneContinuityState::Interrupted);
            assert_eq!(continuity.recovered_from.as_deref(), Some("lost"));
        },
    );
}

#[test]
fn a_layout_leaf_without_a_record_is_listed_as_interrupted() {
    isolated(
        "single_resumer::a_layout_leaf_without_a_record_is_listed_as_interrupted",
        |daemon| async move {
            // The layout of a pane whose record never reached the disk.
            let tab = SharedTab {
                id: "tab".into(),
                kind: "terminal".into(),
                label: "tab".into(),
                pinned: false,
                pane_tree: Some(SharedPane::leaf("leaf", "orphan")),
            };
            daemon.service.put_layout("ws", 0, vec![tab]).await.unwrap();
            daemon.plan().await;

            let rows = daemon
                .service
                .machine_sessions_routed(Epoch(1))
                .await
                .unwrap()
                .sessions;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].target.session_id, "orphan");
            assert_eq!(
                rows[0].continuity.as_ref().map(|c| c.state),
                Some(PaneContinuityState::Interrupted)
            );
            assert!(matches!(
                daemon.server.describe_session_identity("orphan").await,
                DaemonResponse::DescribeSessionOk { session, .. } if !session.running
            ));
        },
    );
}
