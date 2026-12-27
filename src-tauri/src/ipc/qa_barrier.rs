//! Thin `src-tauri` QA barrier facade: re-exports from [`ferryx_foundation::qa_barrier`] and
//! [`ferryx_native_terminal_host::qa_barrier`], 3 Tauri commands, and the `DaemonServer`
//! integration test.

use std::sync::Arc;

use serde_json::{json, Value};

pub use ferryx_foundation::qa_barrier::*;
pub use ferryx_native_terminal_host::qa_barrier::{
    append_native_binding_persisted, collect_gui_fixture_sessions, create_gui_fixture_sessions,
    daemon_liveness_from_details, emit_gui_fixture_setup, hold_backend_write_barrier,
    install_daemon_client, observe_daemon_liveness, qa_daemon_client,
    run_diagnostic_classifier_headless, settle_backend_write_barrier, SurfaceHostObservations,
    ACTIVATE_TAB_EVENT, FIXTURE_WORKSPACE_DIR,
};

#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
pub fn start_gui_boot_channel<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    daemon_client: Arc<crate::daemon::DaemonClient>,
) {
    crate::daemon::client::ensure_server_lifecycle_registered();
    ferryx_native_terminal_host::qa_barrier::start_gui_boot_channel(app, daemon_client);
}

#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
#[tauri::command]
pub async fn cmd_qa_native_recovery_snapshot<R: tauri::Runtime>(
    window: tauri::WebviewWindow<R>,
    mut snapshot: Value,
) -> Result<(), crate::ipc::IpcError> {
    let channel = active_channel().ok_or_else(|| {
        crate::ipc::IpcError::new(crate::ipc::IpcErrorCode::IoError, "QA channel is inactive")
    })?;
    if let Ok(pos) = window.inner_position() {
        let origin = json!({ "x": pos.x as f64, "y": pos.y as f64 });
        if let Some(bounds) = snapshot
            .get_mut("paneBounds")
            .and_then(Value::as_object_mut)
        {
            bounds
                .entry("windowOrigin")
                .or_insert_with(|| origin.clone());
        }
        if let Some(bounds) = snapshot
            .get_mut("snapshot")
            .and_then(|s| s.get_mut("paneBounds"))
            .and_then(Value::as_object_mut)
        {
            bounds.entry("windowOrigin").or_insert(origin);
        }
    }
    crate::ipc::run_blocking(move || {
        match snapshot.get("qaSnapshotAction").and_then(Value::as_str) {
            Some("ready") | Some("unready") => channel.snapshot_listener_ready(&snapshot),
            Some("response") => channel.write_requested_snapshot_response(snapshot),
            _ => channel.write_native_recovery_snapshot(snapshot),
        }
    })
    .await
}

#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
#[tauri::command]
pub async fn cmd_qa_native_recovery_event(event: Value) -> Result<Value, crate::ipc::IpcError> {
    let channel = active_channel().ok_or_else(|| {
        crate::ipc::IpcError::new(crate::ipc::IpcErrorCode::IoError, "QA channel is inactive")
    })?;
    crate::ipc::run_blocking(move || channel.append_native_recovery_event(event)).await
}

#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
#[tauri::command]
pub async fn cmd_qa_native_binding_persisted(
    attach_tuple: crate::daemon::protocol::PaneAttachTuple,
) -> Result<(), crate::ipc::IpcError> {
    let channel = active_channel().ok_or_else(|| {
        crate::ipc::IpcError::new(crate::ipc::IpcErrorCode::IoError, "QA channel is inactive")
    })?;
    crate::ipc::run_blocking(move || append_native_binding_persisted(&channel, &attach_tuple)).await
}

#[cfg(all(test, unix))]
mod daemon_qa_tests {
    use super::*;
    use crate::native_terminal::surface_host::NativeTerminalSurfaceHostState;

    // The creation path against a REAL daemon on a private socket: `source`/`idle`
    // come from the plain spawn, `created` from the local-split create path, and
    // the settlement claims each kind from the daemon's own reply about the
    // session this boot really created.
    #[tokio::test]
    async fn fixture_creation_uses_the_real_daemon_paths() {
        use crate::daemon::DaemonServer;

        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("qa-fixture.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let server = Arc::new(DaemonServer::new());
        let server_task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let server = Arc::clone(&server);
                        tokio::spawn(async move {
                            server.handle_client(stream).await;
                        });
                    }
                    Err(_) => break,
                }
            }
        });
        let client = crate::daemon::DaemonClient::new_with_socket(socket_path);

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        let kinds = vec![
            QaFixtureKind::Source,
            QaFixtureKind::Idle,
            QaFixtureKind::Created,
        ];
        let creation = create_gui_fixture_sessions(
            &client,
            &kinds,
            dir.path().join(FIXTURE_WORKSPACE_DIR),
            deadline,
        )
        .await;
        assert!(
            creation.failures.is_empty(),
            "creation failed: {:?}",
            creation.failures
        );
        assert!(creation.unsupported.is_empty());
        assert_eq!(creation.assignments.len(), 3);

        let session_for = |kind: QaFixtureKind| {
            creation
                .assignments
                .iter()
                .find(|(_, assigned)| *assigned == kind)
                .map(|(session_id, _)| session_id.clone())
                .unwrap_or_else(|| panic!("no session was created for {}", kind.as_str()))
        };
        let source_id = session_for(QaFixtureKind::Source);
        let idle_id = session_for(QaFixtureKind::Idle);
        let created_id = session_for(QaFixtureKind::Created);
        assert_ne!(source_id, idle_id);
        assert_ne!(source_id, created_id);
        assert_ne!(idle_id, created_id);

        let inventory = collect_gui_fixture_sessions(
            &client,
            &NativeTerminalSurfaceHostState::default(),
            &creation,
        )
        .await;
        assert!(
            inventory.refused.is_empty(),
            "refused: {:?}",
            inventory.refused
        );
        assert!(inventory.not_running.is_empty());
        assert_eq!(inventory.sessions.len(), 3);

        let session = |session_id: &str| {
            inventory
                .sessions
                .iter()
                .find(|session| session.backend_session_id == session_id)
                .unwrap_or_else(|| panic!("session {session_id} is missing from the inventory"))
        };
        assert_eq!(session(&source_id).kind, "source");
        assert_eq!(session(&idle_id).kind, "idle");
        assert_eq!(session(&created_id).kind, "created");

        // The evidence each claim rests on, and the real receipt fields: every
        // fixture carries its backend session id, the daemon's epoch and the
        // basis its kind was claimed from.
        let basis = |session_id: &str| {
            session(session_id).ownership_receipt["fixtureKindBasis"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        };
        assert_eq!(basis(&source_id), "daemon-reports-running");
        assert_eq!(basis(&idle_id), "daemon-idle-facts");
        assert_eq!(basis(&created_id), "qa-local-split-create");
        for fixture in &inventory.sessions {
            assert_eq!(
                fixture.ownership_receipt["backendSessionId"],
                json!(fixture.backend_session_id)
            );
            assert!(fixture.ownership_receipt["daemonEpoch"].is_string());
            assert_eq!(fixture.ownership_receipt["qaCreated"], json!(true));
            assert!(fixture.stop_probe_state.is_none());
        }

        server_task.abort();
    }
}
