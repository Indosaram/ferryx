//! Tauri commands, GUI boot orchestration, and daemon/surface-host QA barrier glue.
//!
//! Pure barrier protocol, file I/O, arm/release/receipt helpers, write-ack hold, and
//! listener-stall gate live in [`ferryx_foundation::qa_barrier`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use serde_json::{json, Value};

use crate::ipc::debug::{classify_pane_liveness, PaneLivenessSnapshot, PaneLivenessVerdict};
use crate::native_terminal::surface_host::NativeTerminalSurfaceHostState;
use tauri::Manager;

pub use ferryx_foundation::qa_barrier::*;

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


#[cfg(test)]
mod native_persist_receipt_tests {
    use super::*;
    fn tuple() -> crate::daemon::protocol::PaneAttachTuple {
        crate::daemon::protocol::PaneAttachTuple {
            backend_session_id: "backend".into(),
            incarnation: Some("incarnation".into()),
            daemon_epoch: "epoch".into(),
            frontend_session_id: "frontend".into(),
            pane_identity: "pane".into(),
            binding_key: "binding".into(),
            attempt_generation: 2,
        }
    }
    fn channel(root: &std::path::Path) -> QaBarrierChannel {
        std::fs::create_dir(root.join("barriers")).unwrap();
        let mut channel = QaBarrierChannel::new(root.join("barriers"), "run".into());
        channel.set_operation_nonce_for_test(Some("operation".into()));
        channel
    }
    #[test]
    fn committed_append_is_readable_with_fixed_correlation() {
        let root = tempfile::tempdir().unwrap();
        let channel = channel(root.path());
        std::fs::create_dir(root.path().join("receipts")).unwrap();
        append_native_binding_persisted(&channel, &tuple()).unwrap();
        let bytes =
            std::fs::read_to_string(root.path().join("receipts/native-events.jsonl")).unwrap();
        let receipt: Value = serde_json::from_str(bytes.trim()).unwrap();
        assert_eq!(receipt["runId"], "run");
        assert_eq!(receipt["operationId"], "operation");
        assert_eq!(receipt["producerPid"], std::process::id());
        assert_eq!(receipt["kind"], "binding-persisted");
        assert_eq!(
            receipt["attachTuple"],
            serde_json::to_value(tuple()).unwrap()
        );
    }
    #[test]
    fn current_snapshot_is_atomic_and_contains_measured_fields_and_full_tuple() {
        let root = tempfile::tempdir().unwrap();
        let channel = channel(root.path());
        std::fs::create_dir(root.path().join("receipts")).unwrap();
        let tuple = serde_json::to_value(tuple()).unwrap();
        let snapshot = json!({ "attachTuple": tuple, "producerComponent": "native-frontend-snapshot", "target": { "inputPoint": { "x": 40.0, "y": 50.0 } },
            "focus": { "focused": true, "inputPoint": { "x": 40.0, "y": 50.0 } },
            "paneBounds": { "x": 0.0, "y": 0.0, "width": 80.0, "height": 24.0, "scaleFactor": 2.0,
                "inputPoint": { "x": 40.0, "y": 50.0 }, "focusedInputPoint": { "x": 38.0, "y": 48.0 } } });
        channel.write_native_recovery_snapshot(snapshot).unwrap();
        let receipt: Value = serde_json::from_slice(
            &std::fs::read(root.path().join("receipts/native-current.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(receipt["runId"], "run");
        assert_eq!(receipt["operationId"], "operation");
        assert_eq!(receipt["attachTuple"]["backendSessionId"], "backend");
        assert_eq!(receipt["target"]["inputPoint"]["x"], 40.0);
        assert_eq!(receipt["paneBounds"]["scaleFactor"], 2.0);
    }
    #[test]
    fn snapshot_without_measured_input_point_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let channel = channel(root.path());
        std::fs::create_dir(root.path().join("receipts")).unwrap();
        let snapshot = json!({ "attachTuple": serde_json::to_value(tuple()).unwrap(), "producerComponent": "native-frontend-snapshot",
            "target": {}, "focus": { "focused": false },
            "paneBounds": { "x": 0.0, "y": 0.0, "width": 80.0, "height": 24.0, "scaleFactor": 2.0,
                "inputPoint": { "x": 40.0, "y": 50.0 }, "focusedInputPoint": { "x": 38.0, "y": 48.0 } } });
        assert!(channel.write_native_recovery_snapshot(snapshot).is_err());
        assert!(!root.path().join("receipts/native-current.json").exists());
    }
    #[test]
    fn native_event_preserves_kind_tuple_and_producer_payload() {
        let root = tempfile::tempdir().unwrap();
        let channel = channel(root.path());
        std::fs::create_dir(root.path().join("receipts")).unwrap();
        let event = json!({ "kind": "attach-complete", "attachTuple": serde_json::to_value(tuple()).unwrap(),
            "producerComponent": "native-frontend-attach", "payload": { "sessionId": "backend" } });
        channel.append_native_recovery_event(event).unwrap();
        let line =
            std::fs::read_to_string(root.path().join("receipts/native-events.jsonl")).unwrap();
        let receipt: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(receipt["kind"], "attach-complete");
        assert_eq!(receipt["attachTuple"]["attemptGeneration"], 2);
        assert_eq!(receipt["payload"]["sessionId"], "backend");
    }
    #[test]
    fn append_acknowledges_physical_jsonl_line_index_and_path() {
        let root = tempfile::tempdir().unwrap();
        let channel = channel(root.path());
        std::fs::create_dir(root.path().join("receipts")).unwrap();
        let first = channel
            .append_native_recovery_event(
                json!({ "kind": "focus", "attachTuple": serde_json::to_value(tuple()).unwrap(),
            "producerComponent": "native-frontend-focus" }),
            )
            .unwrap();
        let second = channel.append_native_recovery_event(json!({ "kind": "output-published", "attachTuple": serde_json::to_value(tuple()).unwrap(),
            "producerComponent": "native-frontend-terminal-output" })).unwrap();
        assert_eq!(
            first["path"],
            root.path()
                .join("receipts/native-events.jsonl")
                .to_string_lossy()
                .as_ref()
        );
        assert_eq!(first["lineIndex"], 0);
        assert_eq!(second["lineIndex"], 1);
        assert_eq!(second["event"]["kind"], "output-published");
        assert_eq!(
            std::fs::read_to_string(root.path().join("receipts/native-events.jsonl"))
                .unwrap()
                .lines()
                .count(),
            2
        );
    }
    #[test]
    fn snapshot_missing_separate_active_or_focused_point_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let channel = channel(root.path());
        std::fs::create_dir(root.path().join("receipts")).unwrap();
        let base = json!({ "attachTuple": serde_json::to_value(tuple()).unwrap(), "producerComponent": "native-frontend-snapshot",
            "target": { "inputPoint": { "x": 3.0, "y": 4.0 } }, "focus": { "focused": false },
            "paneBounds": { "x": 0.0, "y": 0.0, "width": 80.0, "height": 24.0, "scaleFactor": 2.0,
                "inputPoint": { "x": 3.0, "y": 4.0 } } });
        assert!(channel.write_native_recovery_snapshot(base).is_err());
    }
    #[test]
    fn missing_directory_and_incomplete_tuple_return_errors() {
        let root = tempfile::tempdir().unwrap();
        let channel = channel(root.path());
        assert!(append_native_binding_persisted(&channel, &tuple()).is_err());
        std::fs::create_dir(root.path().join("receipts")).unwrap();
        let mut incomplete = tuple();
        incomplete.incarnation = None;
        assert!(channel
            .append_native_binding_persisted(&incomplete)
            .is_err());
        assert!(!root.path().join("receipts/native-events.jsonl").exists());
    }
    #[test]
    fn absent_operation_is_not_acknowledged() {
        let root = tempfile::tempdir().unwrap();
        let mut channel = channel(root.path());
        channel.set_operation_nonce_for_test(None);
        assert!(append_native_binding_persisted(&channel, &tuple()).is_err());
    }
    fn snapshot_request(channel: &QaBarrierChannel, id: &str, pane: &str) -> Value {
        let mut target = serde_json::to_value(tuple()).unwrap();
        target["paneIdentity"] = json!(pane);
        let request = json!({ "runId": "run", "operationId": "operation", "requestId": id,
            "attachTuple": target, "timeoutMs": 5000 });
        write_json_atomic(
            channel.dir(),
            &format!("native-snapshot-{id}.request.json"),
            &request,
        )
        .unwrap();
        request
    }
    #[test]
    fn requested_snapshots_keep_exact_target_responses_independent() {
        let root = tempfile::tempdir().unwrap();
        let channel = channel(root.path());
        for (id, pane) in [
            ("00000000-0000-4000-8000-000000000001", "first"),
            ("00000000-0000-4000-8000-000000000002", "second"),
        ] {
            let mut response = snapshot_request(&channel, id, pane);
            response["status"] = json!("ok");
            response["snapshot"] = json!({ "attachTuple": response["attachTuple"], "producerComponent": "native-frontend-snapshot",
                "target": { "inputPoint": { "x": 20, "y": 30 } },
                "focus": { "focused": false, "paneIdentity": "actual", "inputPoint": { "x": 40, "y": 50 } },
                "paneBounds": { "x": 0, "y": 0, "width": 80, "height": 60, "scaleFactor": 1,
                    "inputPoint": { "x": 20, "y": 30 }, "focusedInputPoint": { "x": 40, "y": 50 } } });
            channel
                .write_requested_snapshot_response(response.clone())
                .unwrap();
            assert!(channel.write_requested_snapshot_response(response).is_err());
        }
        for (id, pane) in [
            ("00000000-0000-4000-8000-000000000001", "first"),
            ("00000000-0000-4000-8000-000000000002", "second"),
        ] {
            let packet: Value = serde_json::from_slice(
                &std::fs::read(
                    channel
                        .dir()
                        .join(format!("native-snapshot-{id}.response.json")),
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(packet["attachTuple"]["paneIdentity"], pane);
            assert_eq!(packet["snapshot"]["focus"]["paneIdentity"], "actual");
            assert_eq!(packet["requestId"], id);
        }
        assert!(!root.path().join("receipts/native-current.json").exists());
    }
    #[test]
    fn requested_snapshot_rejects_foreign_correlation_and_settles_typed_timeout() {
        let root = tempfile::tempdir().unwrap();
        let channel = channel(root.path());
        let id = "00000000-0000-4000-8000-000000000003";
        let mut response = snapshot_request(&channel, id, "target");
        response["status"] = json!("refused");
        response["code"] = json!("SNAPSHOT_TIMEOUT");
        for field in ["runId", "operationId", "attachTuple"] {
            let mut foreign = response.clone();
            foreign[field] = json!("foreign");
            assert!(channel.write_requested_snapshot_response(foreign).is_err());
        }
        channel.write_requested_snapshot_response(response).unwrap();
        let packet: Value = serde_json::from_slice(
            &std::fs::read(
                channel
                    .dir()
                    .join(format!("native-snapshot-{id}.response.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(packet["status"], "refused");
        assert_eq!(packet["code"], "SNAPSHOT_TIMEOUT");
    }
    #[test]
    fn old_listener_cleanup_cannot_remove_new_ready_listener() {
        let root = tempfile::tempdir().unwrap();
        let channel = channel(root.path());
        channel
            .snapshot_listener_ready(&json!({ "qaSnapshotAction": "ready", "listenerId": "new" }))
            .unwrap();
        channel
            .snapshot_listener_ready(&json!({ "qaSnapshotAction": "unready", "listenerId": "old" }))
            .unwrap();
        assert!(channel
            .correlated_control("native-snapshot", "listener-ready.json")
            .is_some());
        channel
            .snapshot_listener_ready(&json!({ "qaSnapshotAction": "unready", "listenerId": "new" }))
            .unwrap();
        assert!(channel
            .correlated_control("native-snapshot", "listener-ready.json")
            .is_none());
    }
    #[test]
    fn concurrent_appends_are_complete_lines() {
        let root = tempfile::tempdir().unwrap();
        let channel = Arc::new(channel(root.path()));
        std::fs::create_dir(root.path().join("receipts")).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let channel = Arc::clone(&channel);
                scope.spawn(move || append_native_binding_persisted(&channel, &tuple()).unwrap());
            }
        });
        let bytes =
            std::fs::read_to_string(root.path().join("receipts/native-events.jsonl")).unwrap();
        assert_eq!(bytes.lines().count(), 4);
        for line in bytes.lines() {
            let receipt: Value = serde_json::from_str(line).unwrap();
            assert_eq!(
                receipt["attachTuple"],
                serde_json::to_value(tuple()).unwrap()
            );
        }
    }

    #[test]
    fn snapshot_validation_accepts_window_origin() {
        let root = tempfile::tempdir().unwrap();
        let channel = channel(root.path());
        let snapshot = json!({
            "attachTuple": tuple(),
            "producerComponent": "test-snapshot",
            "target": { "inputPoint": { "x": 10.0, "y": 20.0 } },
            "focus": { "focused": true, "inputPoint": { "x": 10.0, "y": 20.0 } },
            "paneBounds": {
                "x": 0.0,
                "y": 0.0,
                "width": 800.0,
                "height": 600.0,
                "scaleFactor": 2.0,
                "inputPoint": { "x": 10.0, "y": 20.0 },
                "focusedInputPoint": { "x": 10.0, "y": 20.0 },
                "windowOrigin": { "x": 100.0, "y": 150.0 }
            }
        });
        assert!(channel.validate_recovery_snapshot(&snapshot).is_ok());
    }

    #[test]
    fn append_native_recovery_event_preserves_runner_top_level_fields() {
        let root = tempfile::tempdir().unwrap();
        let channel = channel(root.path());
        std::fs::create_dir(root.path().join("receipts")).unwrap();
        let event = json!({
            "kind": "status",
            "attachTuple": serde_json::to_value(tuple()).unwrap(),
            "producerComponent": "native-recovery-controller",
            "outcome": "retryable",
            "attempt": 3,
            "active": true,
            "bytes": "MARKER_123",
            "payload": { "outcome": "retryable" }
        });
        let ack = channel.append_native_recovery_event(event).unwrap();
        assert_eq!(ack["event"]["outcome"], "retryable");
        assert_eq!(ack["event"]["attempt"], 3);
        assert_eq!(ack["event"]["active"], true);
        assert_eq!(ack["event"]["bytes"], "MARKER_123");
        assert_eq!(ack["event"]["target"], "backend");
    }
}


#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
fn append_native_binding_persisted(
    channel: &QaBarrierChannel,
    tuple: &crate::daemon::protocol::PaneAttachTuple,
) -> Result<(), crate::ipc::IpcError> {
    let value = serde_json::to_value(tuple).map_err(|error| {
        crate::ipc::IpcError::new(crate::ipc::IpcErrorCode::IoError, error.to_string())
    })?;
    channel.append_native_binding_persisted_value(&value)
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

/// The slice of the runner's `fixture-setup` budget this boot spends building
/// fixtures.
///
/// The runner awaits receipt line 0 with `BUDGETS.stagePrepareCreateStatusMs`
/// (9 s, `scripts/lib/qa-scenarios/common-harness.mjs`) measured from the launch
/// it performs, and this boot starts seconds into that window - the pass-2 probe
/// measured a settlement at T+10 s against the same 9 s budget. Creation is
/// therefore bounded by a deadline on the daemon's own replies (never a fixed
/// sleep): a fixture that cannot be built inside it is reported unbuilt with the
/// daemon's own error, and the settlement still lands inside the runner's budget.
const FIXTURE_CREATE_BUDGET_MS: u64 = 3_500;

/// The private fixture workspace, created inside the runner's own barrier dir so
/// the runner's isolation-root cleanup removes it with the rest of the run.
const FIXTURE_WORKSPACE_DIR: &str = "fixture-workspace";

/// The workspace id the fixture sessions are registered under in the daemon: the
/// daemon refuses a spawn in a workspace it does not know, exactly as it does for
/// the GUI's own spawn.
const FIXTURE_WORKSPACE_ID: &str = "qa-fixture";

/// Fixture geometry: the daemon's default shell at a warm size.
const FIXTURE_COLS: u16 = 80;
const FIXTURE_ROWS: u16 = 24;


/// The GUI lane's own daemon client, installed by the QA boot path.
///
/// The native render path holds no daemon client of its own, yet a positive
/// recovery verdict needs the daemon's OWN reader/kernel facts. This handle is
/// that client: the settlements observe the session through it instead of
/// inventing values. `None` in every normal launch and in the headless lane,
/// which runs without a daemon.
static QA_DAEMON_CLIENT: RwLock<Option<Arc<crate::daemon::DaemonClient>>> = RwLock::new(None);

pub fn install_daemon_client(client: Arc<crate::daemon::DaemonClient>) {
    if let Ok(mut guard) = QA_DAEMON_CLIENT.write() {
        *guard = Some(Arc::clone(&client));
    }
    ferryx_foundation::qa_barrier::install_daemon_liveness_observer(Arc::new(
        move |session_id: String| {
            let client = Arc::clone(&client);
            Box::pin(async move { observe_daemon_liveness(&client, &session_id).await })
        },
    ));
}

pub fn qa_daemon_client() -> Option<Arc<crate::daemon::DaemonClient>> {
    QA_DAEMON_CLIENT.read().ok().and_then(|guard| guard.clone())
}


/// Pure mapping of one real describe reply. `DaemonSessionDetails::suspended` is
/// a plain `bool` the daemon always answers, so it is a real observation;
/// `reader_paused`/`kernel_stopped` stay `None` on a daemon that does not report
/// them (they are `Option` on the wire for exactly that reason), which keeps the
/// verdict honest on older daemons instead of turning a missing observation into
/// a positive recovery.
pub fn daemon_liveness_from_details(
    details: &crate::daemon::protocol::DaemonSessionDetails,
    daemon_epoch: Option<u64>,
) -> QaDaemonLiveness {
    QaDaemonLiveness {
        observed: true,
        reader_paused: details.reader_paused,
        kernel_stopped: details.kernel_stopped,
        suspended: Some(details.suspended),
        daemon_epoch: daemon_epoch.map(|epoch| epoch.to_string()),
        failure: None,
    }
}

/// Asks the daemon that really owns the session. A refused or failed request
/// yields `observed: false` with the reason and every fact `None` - never a
/// defaulted value.
pub async fn observe_daemon_liveness(
    client: &crate::daemon::DaemonClient,
    session_id: &str,
) -> QaDaemonLiveness {
    match client.describe_session(session_id).await {
        Ok(details) => daemon_liveness_from_details(&details, client.epoch()),
        Err(error) => QaDaemonLiveness {
            observed: false,
            failure: Some(format!("{error:?}")),
            ..Default::default()
        },
    }
}

/// The surface host's own per-session observation, read through a handle a
/// spawned future may safely hold.
///
/// `NativeTerminalSurfaceHostState` owns the WGPU worker, so a future that holds
/// Tauri's `State<'_, NativeTerminalSurfaceHostState>` - or a plain
/// `&NativeTerminalSurfaceHostState` - across an `await` forces the compiler to
/// prove that managed state's `Sync` through the whole WGPU object graph
/// (`NumericDimension` -> `InterfaceVar` -> ... -> `ResourceState`). That
/// derivation is deep enough to overflow the default recursion limit, which fails
/// `cargo build --features local-split-qa` with `E0275` while `cargo check` passes.
///
/// Every implementation resolves the state inside one synchronous call and returns
/// only the owned snapshot, so no future's `Send` proof ever mentions the managed
/// state itself.
pub trait SurfaceHostObservations {
    /// The host's own observation for the session, or `None` when this process
    /// holds none - the honest "not observed" the classifier requires instead of a
    /// defaulted `false`.
    fn observe_session(&self, session_id: &str) -> Option<PaneLivenessSnapshot>;
}

/// The GUI boot lane holds no host reference: it resolves the managed state on
/// demand, inside a call that contains no `await`.
impl<R: tauri::Runtime> SurfaceHostObservations for tauri::AppHandle<R> {
    fn observe_session(&self, session_id: &str) -> Option<PaneLivenessSnapshot> {
        // One statement, no `await`: the `State` borrow ends with it.
        self.state::<NativeTerminalSurfaceHostState>()
            .session_liveness_observation(session_id)
    }
}

/// Lanes that already hold the host read it directly (tests, in-process
/// fixtures). Nothing in those lanes is spawned, so no auto-trait proof is
/// involved; the impl is test-only so no spawned lane can reach for it.
#[cfg(test)]
impl SurfaceHostObservations for &NativeTerminalSurfaceHostState {
    fn observe_session(&self, session_id: &str) -> Option<PaneLivenessSnapshot> {
        self.session_liveness_observation(session_id)
    }
}

/// GUI-lane `fixture-setup` inventory.
///
/// The runner awaits `fixture-setup` line 0 immediately after launch, before any
/// trigger, so the GUI boot path reports the private fixture sessions that really
/// exist in the isolated profile. Every claim is made from the daemon's own reply
/// about that session (plus the surface host's observation when this process has
/// one), never from the request: `externally-stopped` when the kernel reports the
/// process stopped and the daemon's own lifecycle registry does not own that stop,
/// `idle` when the daemon reports the session running with its reader unpaused,
/// its process not kernel-stopped and not suspended, `source` otherwise. The kind
/// this boot really created through the local-split create path is claimed as
/// `created`. A kind the daemon's reply does not support is refused and reported,
/// and a session the daemon does not report running is listed but never claimed.
///
/// The host is read through [`SurfaceHostObservations`] rather than as a
/// `&NativeTerminalSurfaceHostState`: the GUI boot lane awaits this collector
/// inside a spawned future, and holding the managed-state borrow across those
/// awaits would demand the `Sync` proof described on that trait.
pub async fn collect_gui_fixture_sessions<H: SurfaceHostObservations>(
    daemon_client: &crate::daemon::DaemonClient,
    surface_host: H,
    creation: &GuiFixtureCreation,
) -> GuiFixtureInventory {
    let mut inventory = GuiFixtureInventory::default();
    let Ok(session_ids) = daemon_client.list_sessions().await else {
        return inventory;
    };
    let daemon_epoch = daemon_client.epoch();
    for session_id in session_ids {
        let Ok(details) = daemon_client.describe_session(&session_id).await else {
            continue;
        };
        // A fixture has to be a session that really runs: a listed but exited
        // session is observed and reported, never claimed as a usable fixture.
        if !details.running {
            inventory.not_running.push(session_id);
            continue;
        }
        let observed = surface_host.observe_session(&session_id);
        let intended = creation.assigned_kind(&session_id);
        let classification = classify_fixture_session(&details, observed.as_ref(), intended);
        if let Some(refusal) = classification.refusal {
            inventory.refused.push(format!(
                "{session_id}: intended {} refused: {refusal}",
                intended
                    .map(QaFixtureKind::as_str)
                    .unwrap_or("observed-kind")
            ));
        }
        inventory.sessions.push(QaFixtureSession {
            backend_session_id: session_id.clone(),
            kind: classification.kind.to_string(),
            stop_probe_state: classification.stop_probe_state.map(str::to_string),
            ownership_receipt: json!({
                "backendSessionId": session_id,
                "incarnation": details.incarnation,
                "daemonEpoch": daemon_epoch.map(|epoch| epoch.to_string()),
                "running": details.running,
                "workspaceId": details.workspace_id,
                "cwd": details.cwd,
                // The real probes the classification was made from.
                "readerPaused": details.reader_paused,
                "kernelStopped": details.kernel_stopped,
                "suspended": details.suspended,
                "registrySuspended": details.registry_suspended,
                "suspensionSource": details.suspension_source,
                // The exact evidence the kind claim rests on, so the claim is
                // auditable instead of asserted.
                "fixtureKindBasis": classification.basis.as_str(),
                "qaCreated": intended.is_some(),
            }),
        });
    }
    inventory
}


/// outranks it, and an intention the daemon's reply does not support is refused
/// and reported instead of being downgraded silently.
fn classify_fixture_session(
    details: &crate::daemon::protocol::DaemonSessionDetails,
    observed: Option<&PaneLivenessSnapshot>,
    intended: Option<QaFixtureKind>,
) -> FixtureClassification {
    let observation = observation_classification(details, observed);
    let Some(intended) = intended else {
        return observation;
    };
    // A real external stop is an observation: it is reported whatever kind was
    // asked for, and it carries the stop probe the runner's validator requires.
    if observation.kind == "externally-stopped" {
        return observation;
    }
    match intended {
        QaFixtureKind::Created => FixtureClassification {
            kind: "created",
            basis: FixtureKindBasis::QaLocalSplitCreate,
            stop_probe_state: None,
            refusal: None,
        },
        QaFixtureKind::Source => FixtureClassification {
            kind: "source",
            basis: FixtureKindBasis::DaemonRunning,
            stop_probe_state: None,
            refusal: None,
        },
        QaFixtureKind::Idle => match idle_basis(details, observed) {
            Ok(basis) => FixtureClassification {
                kind: "idle",
                basis,
                stop_probe_state: None,
                refusal: None,
            },
            Err(refusal) => FixtureClassification {
                refusal: Some(refusal),
                ..observation
            },
        },
        // `adopted` needs a real retained handover (a second daemon adopting this
        // one's sessions over `daemon/handover.rs`), which is not a session this
        // lane can build, so the claim is refused with that reason instead of being
        // downgraded. `externally-stopped` is deliberately absent from this arm: it
        // is constructible now, and a real external stop is already returned as an
        // observation above.
        QaFixtureKind::Adopted => FixtureClassification {
            refusal: Some("kind-not-constructible-in-this-lane"),
            ..observation
        },
        // Constructible, but it can only be CLAIMED from the observation above: a
        // session whose kernel stop the daemon does not attribute to itself is the
        // kind, and the classification for one that is still running is whatever the
        // daemon's own reply describes it as. Reaching here means the fixture's stop
        // was not observed, so the honest answer is the observation - never a claim
        // that the session is stopped when the daemon reports otherwise.
        QaFixtureKind::ExternallyStopped => observation,
        // Never a session kind; a session claimed as it is reported as observed.
        QaFixtureKind::DaemonListenerStall => observation,
    }
}

/// The kind an unclaimed session is honestly observed as.
fn observation_classification(
    details: &crate::daemon::protocol::DaemonSessionDetails,
    observed: Option<&PaneLivenessSnapshot>,
) -> FixtureClassification {
    if external_stop_basis(details).is_some() {
        return FixtureClassification {
            kind: "externally-stopped",
            basis: FixtureKindBasis::KernelStopUnowned,
            stop_probe_state: Some("stopped"),
            refusal: None,
        };
    }
    match idle_basis(details, observed) {
        Ok(basis) => FixtureClassification {
            kind: "idle",
            basis,
            stop_probe_state: None,
            refusal: None,
        },
        Err(_) => FixtureClassification {
            kind: "source",
            basis: FixtureKindBasis::DaemonRunning,
            stop_probe_state: None,
            refusal: None,
        },
    }
}

/// `externally-stopped` is an OBSERVATION, never a guess: the kernel must report
/// the process stopped (`kernelStopped`) AND the daemon must report that its own
/// lifecycle registry does not own the stop (`registrySuspended == Some(false)`,
/// or the explicit `external-kernel` attribution). A stopped session whose
/// ownership the daemon does not report at all stays `source`: this lane cannot
/// tell an external stop from a Ferryx-owned one, and claiming the kind would be a
/// fabricated fixture.
fn external_stop_basis(
    details: &crate::daemon::protocol::DaemonSessionDetails,
) -> Option<FixtureKindBasis> {
    let stopped = details.kernel_stopped == Some(true);
    let unowned = details.registry_suspended == Some(false)
        || details.suspension_source.as_deref() == Some("external-kernel");
    (stopped && unowned).then_some(FixtureKindBasis::KernelStopUnowned)
}

/// The evidence an `idle` claim may rest on, or the reason it may not be made.
///
/// The daemon's own reader/kernel/suspension facts are required in full: an
/// unobserved field is never read as "not blocked", because the classifier reads
/// a defaulted `false` as a verified fact. When this process also holds the
/// surface host's observation for the session, that observation vetoes the claim
/// if it contradicts it.
fn idle_basis(
    details: &crate::daemon::protocol::DaemonSessionDetails,
    observed: Option<&PaneLivenessSnapshot>,
) -> Result<FixtureKindBasis, &'static str> {
    if details.reader_paused.is_none() || details.kernel_stopped.is_none() {
        return Err("daemon-did-not-report-reader-and-kernel-facts");
    }
    if details.reader_paused == Some(true) {
        return Err("daemon-reports-reader-paused");
    }
    if details.kernel_stopped == Some(true) {
        return Err("daemon-reports-process-kernel-stopped");
    }
    if details.suspended {
        return Err("daemon-reports-session-suspended");
    }
    match observed {
        None => Ok(FixtureKindBasis::DaemonIdleFacts),
        Some(snapshot) => {
            if snapshot.stage.is_some() {
                return Err("surface-host-observes-an-active-stage");
            }
            if snapshot.has_unpresented_frames != Some(false) {
                return Err("surface-host-observes-unpresented-frames");
            }
            Ok(FixtureKindBasis::DaemonIdleFactsAndSurfaceHost)
        }
    }
}


/// GUI-boot entry point. Installs the channel when the runner handed the
/// process one, then settles `fixture-setup` from the real isolated-profile
/// session inventory off the main thread. Returns immediately; a launch without
/// the runner env does nothing at all.
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
pub fn start_gui_boot_channel<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    daemon_client: Arc<crate::daemon::DaemonClient>,
) {
    let Some(boot) = install_for_gui_boot() else {
        return;
    };
    if !boot.rejected.is_empty() {
        eprintln!(
            "FERRYX_QA_ARM_REJECTED: rejected prelaunch arms: {:?}",
            boot.rejected
        );
    }
    // The GUI lane's own daemon client, kept for the settlements that must report
    // the daemon's reader/kernel facts instead of inventing them.
    install_daemon_client(Arc::clone(&daemon_client));
    let snapshot_channel = Arc::clone(&boot.channel);
    let snapshot_app = app.clone();
    // QA-only file controls already use a bounded private watch. Keep all disk
    // access on this dedicated thread, never on the GUI/Tokio runtime threads.
    if let Err(error) = std::thread::Builder::new()
        .name("ferryx-qa-snapshot".into())
        .spawn(move || {
            use tauri::Emitter;
            let mut seen = std::collections::HashSet::new();
            let mut pending = HashMap::new();
            while active_channel().is_some_and(|c| Arc::ptr_eq(&c, &snapshot_channel))
                && snapshot_channel.dir().exists()
            {
                if let Ok(entries) = std::fs::read_dir(snapshot_channel.dir()) {
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        let Some(name) = name
                            .to_str()
                            .and_then(|name| name.strip_suffix(".request.json"))
                        else {
                            continue;
                        };
                        if !name.starts_with("native-snapshot-") || seen.contains(name) {
                            continue;
                        }
                        let Some(request) =
                            snapshot_channel.correlated_control(name, "request.json")
                        else {
                            continue;
                        };
                        let Some(path) = snapshot_channel.snapshot_response_path(&request) else {
                            continue;
                        };
                        if name
                            != format!(
                                "native-snapshot-{}",
                                request["requestId"].as_str().unwrap_or_default()
                            )
                        {
                            continue;
                        }
                        seen.insert(name.to_string());
                        if !path.exists() {
                            let budget = request["timeoutMs"]
                                .as_u64()
                                .filter(|ms| (1..=5_000).contains(ms));
                            let valid = budget.is_some()
                                && snapshot_channel
                                    .validate_native_tuple(&request["attachTuple"])
                                    .is_ok();
                            pending.insert(
                                name.to_string(),
                                (
                                    request,
                                    path,
                                    std::time::Instant::now()
                                        + std::time::Duration::from_millis(budget.unwrap_or(1)),
                                    valid,
                                    false,
                                ),
                            );
                        }
                    }
                }
                let ready = snapshot_channel
                    .correlated_control("native-snapshot", "listener-ready.json")
                    .is_some_and(|value| {
                        value["producerPid"].as_u64() == Some(snapshot_channel.producer_pid() as u64)
                    });
                pending.retain(|_, (request, path, deadline, valid, dispatched)| {
                    if path.exists() {
                        return false;
                    }
                    if !*valid || std::time::Instant::now() >= *deadline {
                        let mut response = request.clone();
                        response["qaSnapshotAction"] = json!("response");
                        response["status"] = json!("refused");
                        response["code"] = json!(if *valid {
                            "SNAPSHOT_TIMEOUT"
                        } else {
                            "SNAPSHOT_REQUEST_INVALID"
                        });
                        if let Err(error) =
                            snapshot_channel.write_requested_snapshot_response(response)
                        {
                            eprintln!("FERRYX_QA_SNAPSHOT_SETTLEMENT_FAILED: {error}");
                        }
                        return false;
                    }
                    if ready && !*dispatched {
                        match snapshot_app.emit("native_qa_snapshot_request", request.clone()) {
                            Ok(()) => *dispatched = true,
                            Err(error) => eprintln!("FERRYX_QA_SNAPSHOT_DISPATCH_FAILED: {error}"),
                        }
                    }
                    true
                });
                std::thread::sleep(std::time::Duration::from_millis(RELEASE_POLL_MS));
            }
            for (_, (request, path, _, valid, _)) in pending {
                if !path.exists() {
                    let mut response = request;
                    response["qaSnapshotAction"] = json!("response");
                    response["status"] = json!("refused");
                    response["code"] = json!(if valid {
                        "SNAPSHOT_TIMEOUT"
                    } else {
                        "SNAPSHOT_REQUEST_INVALID"
                    });
                    let _ = snapshot_channel.write_requested_snapshot_response(response);
                }
            }
        })
    {
        eprintln!("FERRYX_QA_SNAPSHOT_WATCH_UNSTARTED: {error}");
    }
    // The runner's fixture request travels in the same private env as the channel
    // itself. A name this lane does not know constructs nothing and is reported: a
    // runner typo must fail loudly rather than build a half fixture that then
    // reads as a product defect.
    let fixture_kinds = match parse_fixture_kinds(std::env::var(FIXTURE_KINDS_ENV).ok().as_deref())
    {
        Ok(kinds) => kinds,
        Err(error) => {
            eprintln!("FERRYX_QA_FIXTURE_KINDS_REJECTED: {error}");
            Vec::new()
        }
    };
    spawn_activate_tab_watcher(Arc::clone(&boot.channel), app.clone());
    let channel = Arc::clone(&boot.channel);
    {
        let fixture_channel = Arc::clone(&channel);
        let fixture_client = Arc::clone(&daemon_client);
        let fixture_app = app.clone();
        tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
            // The settlement reads the surface host through this owned handle
            // (see `SurfaceHostObservations`), so the spawned future holds no
            // `State` borrow across an await and its `Send` proof never reaches
            // the WGPU object graph.
            let outcome = emit_gui_fixture_setup(
                &fixture_channel,
                &fixture_client,
                fixture_app,
                &fixture_kinds,
            )
            .await;
            if !outcome.emitted {
                eprintln!(
                    "FERRYX_QA_FIXTURE_SETUP_UNSETTLED: {} real session(s) observed but no operation nonce was supplied",
                    outcome.sessions.len()
                );
            }
        }));
    }
    // The stale-binding watch calls an async method ON the managed surface host,
    // so its future holds `State<'_, NativeTerminalSurfaceHostState>` across its
    // awaits - a borrow no restructure in this file can drop, and one whose `Sync`
    // proof through the WGPU object graph overflows the default recursion limit
    // (`E0275` on `cargo build --features local-split-qa`). A dedicated thread
    // imposes no `Send` obligation on that future, and the closure captures only
    // owned `Send` data.
    let watch = std::thread::Builder::new()
        .name("ferryx-qa-stale-binding".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("FERRYX_QA_STALE_BINDING_WATCH_UNSTARTED: runtime: {error}");
                    return;
                }
            };
            runtime.block_on(run_stale_binding_watcher(channel, daemon_client, app));
        });
    if let Err(error) = watch {
        eprintln!("FERRYX_QA_STALE_BINDING_WATCH_UNSTARTED: thread: {error}");
    }
}

/// Runner->product control that activates one workspace tab
/// (`activate-tab.request.json {runId, operationId, tabId, backendSessionId}`). The product asks
/// the UI to activate the tab, then appends `activate-tab.receipt.jsonl` once that tab's pane
/// owns a native surface for `backendSessionId` (its attach settled) or the deadline passed.
/// Each operationId is serviced once.
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
const ACTIVATE_TAB_COMMAND: &str = "activate-tab";
pub const ACTIVATE_TAB_EVENT: &str = "native_qa_activate_tab_request";
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
const ACTIVATE_TAB_ATTACH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);

#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
fn spawn_activate_tab_watcher<R: tauri::Runtime>(
    channel: Arc<QaBarrierChannel>,
    app: tauri::AppHandle<R>,
) {
    use tauri::{Emitter, Manager};
    let spawned = std::thread::Builder::new().name("ferryx-qa-activate-tab".to_string()).spawn(move || {
        let mut serviced: Option<String> = None;
        let request_path = channel.dir().join(format!("{ACTIVATE_TAB_COMMAND}.request.json"));
        let receipt_path = channel.dir().join(format!("{ACTIVATE_TAB_COMMAND}.receipt.jsonl"));
        while channel.dir().exists() {
            std::thread::sleep(std::time::Duration::from_millis(50));
            let Some(request) = std::fs::read(&request_path).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()) else { continue };
            let operation = request["operationId"].as_str().unwrap_or_default().to_string();
            if request["runId"].as_str() != Some(channel.run_id()) || operation.is_empty() || serviced.as_deref() == Some(operation.as_str()) {
                continue;
            }
            serviced = Some(operation.clone());
            let tab_id = request["tabId"].as_str().unwrap_or_default().to_string();
            let backend = request["backendSessionId"].as_str().unwrap_or_default().to_string();
            let state = app.state::<crate::native_terminal::surface_host::NativeTerminalSurfaceHostState>();
            // Optional `memory: true`: every native session's terminal memory as it stands before
            // this tab is shown, so a runner can see what each hidden pane still holds.
            let memory: Option<Vec<Value>> = request["memory"].as_bool().unwrap_or(false).then(|| {
                use crate::native_terminal::TerminalEngine as _;
                state.registered_session_ids().into_iter().map(|session| {
                    let usage = state.with_session_history(&session, |term| term.memory_usage());
                    match usage {
                        Ok(usage) => serde_json::json!({ "session": session, "usage":
                            crate::ipc::native_terminal::NativeTerminalMemoryReceipt::from(usage) }),
                        Err(error) => serde_json::json!({ "session": session, "error": error.to_string() }),
                    }
                }).collect()
            });
            let emitted = app.emit(ACTIVATE_TAB_EVENT, serde_json::json!({ "tabId": tab_id, "operationId": operation })).is_ok();
            let started = std::time::Instant::now();
            let attached = loop {
                if state.has_session_host(&backend) { break true; }
                if !emitted || started.elapsed() >= ACTIVATE_TAB_ATTACH_DEADLINE { break false; }
                std::thread::sleep(std::time::Duration::from_millis(25));
            };
            // Optional `search: [query]`: what the pane's search overlay finds once the tab is
            // shown again, so a runner can prove a pane hidden past the release window kept its
            // whole scrollback.
            let search: Vec<Value> = request["search"].as_array().into_iter().flatten()
                .filter_map(Value::as_str)
                .map(|query| match crate::ipc::search_attached_native_terminal(&state, &backend, query, true) {
                    Ok(found) => serde_json::json!({ "query": query, "totalMatches": found.total_matches,
                        "rows": found.matches.iter().take(4).map(|hit| hit.row).collect::<Vec<_>>() }),
                    Err(error) => serde_json::json!({ "query": query, "error": error.to_string() }),
                })
                .collect();
            let line = serde_json::json!({
                "memory": memory,
                "search": search,
                "runId": channel.run_id(), "operationId": operation, "tabId": tab_id,
                "backendSessionId": backend, "emitted": emitted, "attached": attached,
                "elapsedMs": started.elapsed().as_millis() as u64,
                // Why a tab did not attach: the pane never reached the backend (not resident), it
                // attached but no frame created its host, or the adapter cannot present.
                "sessionResident": state.session_snapshot_slot(&backend).is_some(),
                "sessionAttachTuple": state.session_attach_tuple(&backend).is_some(),
                "sessionBounds": state.session_logical_bounds(&backend).is_some(),
                "sessionHostCount": state.session_host_count(),
                "surfacePresentationError": crate::native_terminal::renderer::gpu_context::GpuContext::check_surface_presentation()
                    .err().map(|error| error.to_string()),
                "adapterError": (!attached).then(|| crate::native_terminal::renderer::gpu_context::GpuContext::new().err().map(|error| error.to_string())).flatten(),
            });
            let appended = std::fs::OpenOptions::new().create(true).append(true).open(&receipt_path)
                .and_then(|mut file| std::io::Write::write_all(&mut file, format!("{line}\n").as_bytes()));
            if let Err(error) = appended {
                eprintln!("FERRYX_QA_ACTIVATE_TAB_RECEIPT_FAILED: {error}");
            }
        }
    });
    if let Err(error) = spawned {
        eprintln!("FERRYX_QA_ACTIVATE_TAB_WATCH_UNSTARTED: thread: {error}");
    }
}

/// Runner->product control that asks the product to offer a stale attempt against
/// the live binding (`barrierHub.command('trigger-stale-binding', ...)`).
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
const STALE_BINDING_COMMAND: &str = "trigger-stale-binding";
/// Bound on the private control watch. The runner triggers this right after
/// `fixture-setup`, so the window only stops a stray watcher from living forever.
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
const STALE_BINDING_WATCH_MS: u64 = 60_000;
/// Matches `RELEASE_POLL_MS`: the private channel's own control-watch cadence.
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
const STALE_BINDING_TICK_MS: u64 = 25;

/// Bounded watch for the runner's `trigger-stale-binding` control.
///
/// Driven by a dedicated thread (see `start_gui_boot_channel`) rather than spawned,
/// because the future below holds the managed surface host across its awaits.
///
/// The scenario pre-arms no barrier, so this command file is the only channel
/// between the runner and the product. The watch reads through the channel's own
/// nonce check, services each command at most once, and leaves a command it
/// cannot service yet pending for the next tick instead of answering it with an
/// invented outcome. Nothing here writes a receipt: the rejection and reattach
/// receipts come from the product's real fences, which the driver below drives.
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
async fn run_stale_binding_watcher<R: tauri::Runtime>(
    channel: Arc<QaBarrierChannel>,
    daemon_client: Arc<crate::daemon::DaemonClient>,
    app: tauri::AppHandle<R>,
) {
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(STALE_BINDING_WATCH_MS);
    let mut handled: Option<String> = None;
    let mut unserviced_reported = false;
    loop {
        if let Some(command) = channel.take_command(STALE_BINDING_COMMAND) {
            let issued_at = command
                .get("issuedAt")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if handled.as_deref() != Some(issued_at.as_str()) {
                let state = app.state::<NativeTerminalSurfaceHostState>();
                if state
                    .drive_stale_binding_command(
                        &channel,
                        Some(&{
                            crate::daemon::client::ensure_server_lifecycle_registered();
                            Arc::new(
                                daemon_client.with_lifecycle::<
                                    ferryx_daemon_client::daemon::client::RegisteredLifecycle,
                                >(),
                            )
                        }),
                    )
                    .await
                {
                    handled = Some(issued_at);
                } else if !unserviced_reported {
                    unserviced_reported = true;
                    eprintln!(
                        "FERRYX_QA_STALE_BINDING_UNSERVICED: no daemon session with a live seven-field binding yet; the command stays pending"
                    );
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(STALE_BINDING_TICK_MS)).await;
    }
}

/// GUI-lane `fixture-setup`: construct the requested fixtures through the real
/// product paths, then settle line 0 from the real inventory.
///
/// The app handle is taken by value so the caller's spawned future holds an owned
/// `Send` handle instead of a `&AppHandle<R>`: the collector reads the surface host
/// through it, never through a managed-state borrow held across an await.
///
/// Creation and settlement share one deadline derived from the runner's own
/// `fixture-setup` budget, so a daemon that is slow to answer cannot push the
/// settlement past it: the truth of the attempt is always emitted, and a fixture
/// that could not be built is reported unbuilt with the daemon's own error.
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
pub async fn emit_gui_fixture_setup<R: tauri::Runtime>(
    channel: &Arc<QaBarrierChannel>,
    daemon_client: &crate::daemon::DaemonClient,
    app: tauri::AppHandle<R>,
    kinds: &[QaFixtureKind],
) -> GuiFixtureSetupOutcome {
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(FIXTURE_CREATE_BUDGET_MS);
    let creation = create_gui_fixture_sessions(
        daemon_client,
        kinds,
        channel.dir().join(FIXTURE_WORKSPACE_DIR),
        deadline,
    )
    .await;
    for (kind, hook) in &creation.unsupported {
        eprintln!(
            "FERRYX_QA_FIXTURE_KIND_UNSUPPORTED: kind={} hook={hook}",
            kind.as_str()
        );
    }
    for failure in &creation.failures {
        eprintln!("FERRYX_QA_FIXTURE_CREATE_FAILED: {failure}");
    }
    let inventory = collect_gui_fixture_sessions(daemon_client, app, &creation).await;
    for refusal in &inventory.refused {
        eprintln!("FERRYX_QA_FIXTURE_CLAIM_REFUSED: {refusal}");
    }
    let emitted =
        emit_fixture_setup_from_sessions_off_runtime(channel, &inventory, &creation).await;
    GuiFixtureSetupOutcome {
        emitted,
        sessions: inventory.sessions,
        creation,
    }
}

/// Constructs the fixture sessions the runner asked for, with the real product
/// paths and inside one deadline.
///
/// Every session here is a REAL daemon session created through the same request
/// the GUI issues: `source`/`idle` through `DaemonRequest::Spawn`
/// (`DaemonClient::spawn_terminal_with_startup`, the call `cmd_terminal_spawn`
/// makes for a local workspace), `created` through the local-split create path
/// (`prepare_local_split_until` -> `create_local_split_until`, the path
/// `cmd_terminal_spawn`'s create-only branch uses). Kinds this lane cannot
/// construct are reported with the exact hook they need; nothing is invented and
/// no session is created without the runner's private env.
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
async fn create_gui_fixture_sessions(
    client: &crate::daemon::DaemonClient,
    kinds: &[QaFixtureKind],
    fixture_root: PathBuf,
    deadline: tokio::time::Instant,
) -> GuiFixtureCreation {
    let started = tokio::time::Instant::now();
    let mut creation = GuiFixtureCreation {
        requested: kinds.to_vec(),
        ..Default::default()
    };
    for kind in kinds {
        if let FixtureCreation::Unsupported(hook) = kind.creation() {
            creation.unsupported.push((*kind, hook));
        }
    }
    let constructible: Vec<QaFixtureKind> = kinds
        .iter()
        .copied()
        .filter(|kind| !matches!(kind.creation(), FixtureCreation::Unsupported(_)))
        .collect();
    if !constructible.is_empty() {
        match register_fixture_workspace(client, fixture_root, deadline).await {
            Err(error) => {
                for kind in &constructible {
                    creation
                        .failures
                        .push(format!("{}: {error}", kind.as_str()));
                }
            }
            Ok(cwd) => {
                for kind in &constructible {
                    let created = match kind.creation() {
                        FixtureCreation::PlainSpawn => {
                            create_plain_fixture_session(client, &cwd, deadline).await
                        }
                        FixtureCreation::LocalSplit => {
                            create_split_fixture_session(client, &cwd, deadline).await
                        }
                        FixtureCreation::StoppedPlainSpawn => {
                            create_stopped_fixture_session(client, &cwd, deadline).await
                        }
                        // Filtered out above; reported rather than panicking if it
                        // ever is not.
                        FixtureCreation::Unsupported(hook) => Err(hook.to_string()),
                    };
                    match created {
                        Ok(session_id) => creation.assignments.push((session_id, *kind)),
                        Err(error) => creation
                            .failures
                            .push(format!("{}: {error}", kind.as_str())),
                    }
                }
            }
        }
    }
    creation.elapsed_ms = started.elapsed().as_millis() as u64;
    creation
}

/// Creates and registers the private fixture workspace.
///
/// The daemon refuses a spawn in a workspace it does not know, exactly as it does
/// for the GUI's own spawn, so the fixture workspace is registered through the
/// same `RegisterWorkspace` request the GUI's split preparation issues.
async fn register_fixture_workspace(
    client: &crate::daemon::DaemonClient,
    fixture_root: PathBuf,
    deadline: tokio::time::Instant,
) -> Result<String, String> {
    // Directory creation is blocking disk I/O: it runs off the async reactor like
    // every other filesystem step in this crate.
    let cwd = tokio::time::timeout_at(
        deadline,
        crate::ipc::run_blocking(move || {
            std::fs::create_dir_all(&fixture_root).map_err(crate::ipc::IpcError::internal)?;
            Ok(fixture_root.to_string_lossy().into_owned())
        }),
    )
    .await
    .map_err(|_| "fixture workspace directory timed out".to_string())?
    .map_err(|error| format!("fixture workspace directory failed: {error}"))?;
    tokio::time::timeout_at(
        deadline,
        client.register_workspace(FIXTURE_WORKSPACE_ID, &cwd),
    )
    .await
    .map_err(|_| "fixture workspace registration timed out".to_string())?
    .map_err(|error| format!("fixture workspace registration failed: {error:?}"))?;
    Ok(cwd)
}

/// One fixture session through the daemon's plain spawn: the same
/// `DaemonRequest::Spawn` the GUI issues when it opens a terminal.
async fn create_plain_fixture_session(
    client: &crate::daemon::DaemonClient,
    cwd: &str,
    deadline: tokio::time::Instant,
) -> Result<String, String> {
    let spawned = tokio::time::timeout_at(
        deadline,
        client.spawn_terminal_with_startup(
            uuid::Uuid::new_v4().to_string(),
            FIXTURE_WORKSPACE_ID.to_string(),
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: Some(cwd.to_string()),
                cols: FIXTURE_COLS,
                rows: FIXTURE_ROWS,
                shell: None,
            },
            None,
            None,
        ),
    )
    .await
    .map_err(|_| "daemon spawn timed out".to_string())?
    .map_err(|error| format!("daemon spawn failed: {error:?}"))?;
    Ok(spawned.session_id)
}

/// One fixture session for the `externally-stopped` kind: the plain spawn, then a
/// real stop of its process through the PTY signal path.
///
/// The stop is verified before this returns. `fixture-setup` settles from the
/// daemon's own describe answer, so returning while the kernel has not yet applied
/// the stop would report a session that is about to be stopped as a running one -
/// the kind's whole claim is that it was observed stopped, so the observation is
/// what this waits for. The bounded wait keeps a stop that never lands a reported
/// failure instead of a fixture that silently is not what it says it is.
async fn create_stopped_fixture_session(
    client: &crate::daemon::DaemonClient,
    cwd: &str,
    deadline: tokio::time::Instant,
) -> Result<String, String> {
    let session_id = create_plain_fixture_session(client, cwd, deadline).await?;
    client
        .signal_terminal(&session_id, crate::terminal::TerminalSignal::Stop)
        .await
        .map_err(|error| format!("fixture external stop failed: {error:?}"))?;
    loop {
        match client.describe_session(&session_id).await {
            Ok(details) if details.kernel_stopped == Some(true) => return Ok(session_id),
            Ok(_) => {}
            Err(error) => return Err(format!("fixture stop verification failed: {error:?}")),
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(
                "fixture external stop was not observed by the daemon's own describe before the deadline"
                    .to_string(),
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// One fixture session through the local-split create path: the same two calls
/// `cmd_terminal_spawn`'s create-only branch makes, with this boot's own request
/// identity.
///
/// No `split-create` receipt is written for it: that receipt belongs to the
/// scenario's own trigger (the QA split producers in `ipc/terminal.rs`), and a
/// fixture settlement must never be mistaken for the scenario's split.
async fn create_split_fixture_session(
    client: &crate::daemon::DaemonClient,
    cwd: &str,
    deadline: tokio::time::Instant,
) -> Result<String, String> {
    let request_id = uuid::Uuid::new_v4().to_string();
    let identity = client
        .prepare_local_split_until(&request_id, deadline)
        .await
        .map_err(|error| format!("local split prepare failed: {error:?}"))?;
    let prepared = crate::daemon::protocol::PreparedLocalSplit {
        identity,
        workspace_id: FIXTURE_WORKSPACE_ID.to_string(),
        worktree: None,
        cwd: cwd.to_string(),
        shell: None,
        cols: FIXTURE_COLS,
        rows: FIXTURE_ROWS,
    };
    let created = client
        .create_local_split_until(&prepared, deadline)
        .await
        .map_err(|error| format!("local split create failed: {error:?}"))?;
    Ok(created.session_id)
}

/// Real collector snapshot for a session attached to surface host state. The
/// write-stage evidence (stage + pending age + success) is measured on the
/// REAL producer future, never invented.
fn write_stage_snapshot(
    state: &NativeTerminalSurfaceHostState,
    session_id: &str,
    operation_id: &str,
    stage: Option<&str>,
    write_pending_ms: Option<u64>,
    write_success: Option<bool>,
) -> PaneLivenessSnapshot {
    let mut snapshot = state
        .session_liveness_observation(session_id)
        .unwrap_or_default();
    snapshot.telemetry_available = true;
    snapshot.session_id = Some(session_id.to_string());
    snapshot.vt_session_id = Some(session_id.to_string());
    snapshot.operation_id = Some(operation_id.to_string());
    snapshot.stage = stage.map(str::to_string);
    snapshot.write_pending_ms = write_pending_ms;
    snapshot.write_success = write_success;
    snapshot
}

/// The operation identity this write belongs to, or `None` when the barrier does
/// not own it.
///
/// Two identities are honoured, and which one applies is the runner's choice:
///
/// * a barrier the runner BOUND to a concrete session (`bindBackendSession` ->
///   `<name>.bind.json`) owns that session's write. This is the only identity a
///   real keystroke can satisfy: the operation nonce lives in the product's
///   inherited env and in the arm file, while a keystroke's request id is minted
///   by the frontend input queue (`req-<queueRunId>-<sessionId>-<itemId>`,
///   `ui/src/lib/nativeTerminalInputQueue.ts`), so the two can never be equal on
///   the GUI lane. The `presentation` barrier has always been addressed by the
///   session the runner bound; the write stage now is too.
/// * an UNBOUND barrier keeps the operation-nonce path unchanged, which is how
///   the headless lane drives this stage.
fn write_barrier_operation<'a>(
    spec: &'a ArmSpec,
    session_id: &str,
    operation_id: Option<&'a str>,
) -> Option<&'a str> {
    match spec.target_backend_session_id.as_deref() {
        Some(target) if !target.is_empty() => {
            (target == session_id).then_some(spec.operation_id.as_str())
        }
        _ => match operation_id {
            Some(id) if id == spec.operation_id => Some(id),
            _ => None,
        },
    }
}

/// Hold the REAL backend-write stage: called from
/// `send_native_terminal_input_with_stage_logging` after the
/// `backend_write_start` stage event and before the write future is awaited.
/// Returns `Some(outcome)` only when this exact operation drove the barrier.
pub(crate) async fn hold_backend_write_barrier(
    channel: &Arc<QaBarrierChannel>,
    state: &NativeTerminalSurfaceHostState,
    session_id: &str,
    operation_id: Option<&str>,
) -> Option<ReleaseOutcome> {
    let mut spec = channel.spec(WRITE_BARRIER)?;
    // The runner addresses a barrier by binding it to the session it created
    // (`bindBackendSession` -> `<name>.bind.json`). The presentation stage adopts
    // that bind on its render path; this stage has no render path of its own, so
    // the bind is adopted here, once, the first time a write reaches an
    // armed-but-unbound barrier. An adoption that cannot be correlated reports
    // itself and leaves the barrier on its operation-nonce path unchanged.
    if spec
        .target_backend_session_id
        .as_deref()
        .map_or(true, str::is_empty)
    {
        if adopt_runner_bind_off_runtime(channel, WRITE_BARRIER)
            .await
            .is_ok()
        {
            if let Some(adopted) = channel.spec(WRITE_BARRIER) {
                spec = adopted;
            }
        }
    }
    let operation_id = write_barrier_operation(&spec, session_id, operation_id)?;
    let start = tokio::time::Instant::now();
    // The real pending age must pass the classifier's slow-execution threshold
    // so the held verdict is measured evidence of a genuinely parked write.
    let threshold = start + std::time::Duration::from_millis(WRITE_PENDING_THRESHOLD_GRACE_MS);
    if tokio::time::Instant::now() < threshold {
        tokio::time::sleep_until(threshold).await;
    }
    let pending_ms = start.elapsed().as_millis() as u64;
    let held_snapshot = write_stage_snapshot(
        state,
        session_id,
        operation_id,
        Some("backend_write_start"),
        Some(pending_ms),
        None,
    );
    let held_verdict = classify_pane_liveness(&held_snapshot);
    write_held_off_runtime(
        channel,
        &spec,
        session_id,
        "backend_write_start",
        json!({
            "writePendingMs": pending_ms,
            "classifierVerdict": verdict_str(held_verdict),
        }),
    )
    .await;
    append_receipt_off_runtime(
        channel,
        WRITE_BARRIER,
        operation_id,
        json!({
            "sessionId": session_id,
            "stage": "backend_write_start",
            "classifierVerdict": verdict_str(held_verdict),
            "writePendingMs": pending_ms,
            "snapshot": QaBarrierChannel::snapshot_json(&held_snapshot),
        }),
    )
    .await;
    Some(channel.wait_for_release(&spec).await)
}

/// Settle the backend-write barrier after the real write future completed.
/// The receipt carries the fresh collector snapshot plus actual stage-progress
/// evidence; the verdict is whatever the real classifier returns from that
/// snapshot. `Idle` is never forced - an `Unknown` verdict is reported with
/// `evidenceMissing: true` and the exact missing-field list.
///
/// The classifier's positive verdict also needs the daemon's own reader/kernel
/// facts, which this layer does not own. When a QA daemon client is installed
/// (the GUI lane) they are observed for real before the receipt is written;
/// without one (the headless lane) the settlement is written exactly as before
/// and `daemonFacts` is `null`. The settlement's receipt append is synchronous
/// file I/O, so this entry point is `async` and awaits the off-runtime wrapper.
pub(crate) async fn settle_backend_write_barrier(
    channel: &Arc<QaBarrierChannel>,
    state: &NativeTerminalSurfaceHostState,
    session_id: &str,
    operation_id: Option<&str>,
    outcome: Option<ReleaseOutcome>,
    success: bool,
    duration_ms: f64,
) {
    let Some(spec) = channel.spec(WRITE_BARRIER) else {
        return;
    };
    let Some(operation_id) = write_barrier_operation(&spec, session_id, operation_id) else {
        return;
    };
    let mut fresh_snapshot =
        write_stage_snapshot(state, session_id, operation_id, None, None, Some(success));
    if let Some(client) = qa_daemon_client() {
        let session_id = session_id.to_string();
        let operation_id = operation_id.to_string();
        let channel = Arc::clone(channel);
        tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
            let facts = observe_daemon_liveness(&client, &session_id).await;
            facts.apply(&mut fresh_snapshot);
            append_backend_write_settlement(
                &channel,
                &operation_id,
                &session_id,
                fresh_snapshot,
                success,
                duration_ms,
                outcome,
                Some(facts),
            )
            .await;
        }));
        return;
    }
    append_backend_write_settlement(
        channel,
        operation_id,
        session_id,
        fresh_snapshot,
        success,
        duration_ms,
        outcome,
        None,
    )
    .await;
}

/// One `backend-write` settlement line: the fresh collector snapshot, the real
/// classifier verdict over it, and the daemon facts that were really observed
/// (`null` when this process holds no daemon client, e.g. the headless lane).
/// The receipt append itself is synchronous file I/O, so it is awaited through
/// the off-runtime wrapper rather than executed on a runtime worker.
async fn append_backend_write_settlement(
    channel: &Arc<QaBarrierChannel>,
    operation_id: &str,
    session_id: &str,
    fresh_snapshot: PaneLivenessSnapshot,
    success: bool,
    duration_ms: f64,
    outcome: Option<ReleaseOutcome>,
    daemon_facts: Option<QaDaemonLiveness>,
) {
    let verdict = classify_pane_liveness(&fresh_snapshot);
    let missing = QaBarrierChannel::evidence_missing_fields(&fresh_snapshot);
    append_receipt_off_runtime(
        channel,
        WRITE_BARRIER,
        operation_id,
        json!({
            "sessionId": session_id,
            "stage": "backend_write_settled",
            "classifierVerdict": verdict_str(verdict),
            "evidenceMissing": verdict == PaneLivenessVerdict::Unknown,
            "evidenceMissingFields": missing,
            "stageProgress": {
                "backendWriteCompleted": true,
                "success": success,
                "durationMs": duration_ms,
                "releaseOutcome": outcome.map(ReleaseOutcome::as_str),
            },
            "daemonFacts": daemon_facts
                .map(|facts| serde_json::to_value(facts).unwrap_or(Value::Null)),
            "snapshot": QaBarrierChannel::snapshot_json(&fresh_snapshot),
        }),
    )
    .await;
}

/// Headless dispatch entry: `ferryx diagnostic-classifier --headless`.
///
/// Must run BEFORE any GUI/daemon routing (see `main.rs`). Exercises the real
/// Task 2 write-stage and presentation coordinator producer paths in process
/// without windows. Actual native presentation proof is explicitly deferred
/// to task 10: the emitted summary records `nativeEvidence:
/// "deferred-to-task-10"` and `presentationEvidence: "coordinator-consumed"`.
pub fn run_diagnostic_classifier_headless() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    let headless_argv =
        args.len() == 3 && args[1] == "diagnostic-classifier" && args[2] == "--headless";
    if !headless_argv {
        eprintln!(
            "FERRYX_QA_INVALID_INVOCATION: expected exactly `diagnostic-classifier --headless`"
        );
        return 2;
    }
    let channel = match QaBarrierChannel::from_env() {
        Ok(channel) => channel,
        Err(error) => {
            eprintln!("FERRYX_QA_CHANNEL_UNAVAILABLE: {error}");
            return 2;
        }
    };
    install(channel);
    let Some(channel) = active_channel() else {
        eprintln!("FERRYX_QA_CHANNEL_UNAVAILABLE: channel installation failed");
        return 2;
    };
    let (acked, rejected) = channel.scan_and_ack_arms();
    if !rejected.is_empty() {
        eprintln!("FERRYX_QA_ARM_REJECTED: rejected prelaunch arms: {rejected:?}");
        deactivate();
        return 2;
    }
    for required in [WRITE_BARRIER, PRESENTATION_BARRIER] {
        if !acked.iter().any(|name| name == required) {
            eprintln!(
                "FERRYX_QA_BARRIER_NOT_ARMED: barrier {required} was not armed by the runner (acked={acked:?} rejected={rejected:?})"
            );
            deactivate();
            return 2;
        }
    }
    let write_session = "qa-headless-write";
    let presentation_session = "qa-headless-presentation";
    channel.emit_fixture_setup(&[write_session, presentation_session]);

    match run_headless_stages(&channel, write_session, presentation_session) {
        Ok(summary) => {
            deactivate();
            println!(
                "{}",
                serde_json::to_string_pretty(&summary).unwrap_or_default()
            );
            0
        }
        Err(error) => {
            deactivate();
            eprintln!("FERRYX_QA_HEADLESS_FAILURE: {error}");
            1
        }
    }
}

fn run_headless_stages(
    channel: &Arc<QaBarrierChannel>,
    write_session: &str,
    presentation_session: &str,
) -> Result<Value, String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?;
    runtime.block_on(async move {
        // Real write-stage producer through the production pipeline, exactly
        // like the frozen R9 test
        // `pane_liveness_diagnostics_prearmed_producer_write_barrier` but
        // driven by the private barrier channel instead of oneshots.
        let app = tauri::test::mock_builder()
            .manage(NativeTerminalSurfaceHostState::default())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .map_err(|e| format!("mock app: {e}"))?;
        let state = app.state::<NativeTerminalSurfaceHostState>();
        let (output_tx, messages) = tokio::sync::mpsc::channel(1);
        // Keep the sender alive like the frozen R9 fixture so the pump sees
        // an open stream for the whole headless run.
        let _keep_output_tx = output_tx;
        let stream_task = ferryx_foundation::task::spawn(std::future::pending());
        state
            .attach_daemon_attachment_with_bounds::<tauri::AppHandle<tauri::test::MockRuntime>>(
                write_session,
                crate::daemon::DaemonAttachment {
                    session_id: write_session.to_string(),
                    epoch: 1,
                    start_sequence: Some(1),
                    end_sequence: Some(1),
                    gap: None,
                    history: bytes::Bytes::new(),
                    history_segments: Vec::new(),
                    pty_cols: Some(80),
                    pty_rows: Some(24),
                    remote_generation: None,
                    vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                    messages,
                    stream_task,
                },
                Some(app.handle().clone()),
                None,
            )
            .map_err(|e| format!("attach write session: {e}"))?;

        let operation_id = channel
            .operation_id()
            .ok_or_else(|| "no armed barrier operation nonce".to_string())?;
        let input = crate::native_terminal::NativeTerminalInput::Text {
            // Private fixture only; bytes are never logged into diagnostics.
            text: "ferryx-qa-headless-write-probe".to_string(),
        };
        crate::ipc::native_terminal::send_native_terminal_input_with_stage_logging(
            &app.handle(),
            &state,
            write_session,
            &input,
            Some(1),
            Some(operation_id),
            |_bytes| async { Ok(()) },
        )
        .await
        .map_err(|e| format!("write stage: {e}"))?;

        // Real presentation-coordinator producer: a scheduled frame held
        // pending, classified through the real collector, then consumed.
        let coordinator = state
            .attach_test_session_for_liveness(presentation_session, 1, Some(42))
            .map_err(|e| format!("attach presentation session: {e}"))?;
        let presentation_outcome = state
            .hold_presentation_barrier_qa(&coordinator, presentation_session, channel)
            .await;

        state.teardown();
        Ok(json!({
            "runId": channel.run_id(),
            "scenario": "diagnostic-classifier",
            "mode": "headless",
            "verdict": "DEFERRED-NATIVE",
            "nativeEvidence": "deferred-to-task-10",
            "presentationEvidence": "coordinator-consumed",
            "writeStage": {
                "sessionId": write_session,
                "producer": "ipc-native-terminal",
            },
            "presentationStage": {
                "sessionId": presentation_session,
                "producer": NativeTerminalSurfaceHostState::PRESENTATION_PRODUCER_ID,
                "releaseOutcome": presentation_outcome.map(ReleaseOutcome::as_str),
            },
        }))
    })
}

/// One remote write that reached the remote PTY while its acknowledgement is held.


#[cfg(test)]
mod daemon_qa_tests {
    use super::*;

    const TEST_RUN_ID: &str = "run-qa-t3-01";
    const TEST_OPERATION_ID: &str = "op-qa-t3-01";

    fn arm(dir: &std::path::Path, name: &str, run_id: &str, operation_id: &str) {
        std::fs::write(
            dir.join(format!("{name}.arm.json")),
            serde_json::to_string_pretty(&json!({
                "name": name,
                "runId": run_id,
                "operationId": operation_id,
                "deadlineMs": 5_000,
                "plan": null,
                "armedAt": "2026-10-03T00:00:00.000Z",
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn read_lines(dir: &std::path::Path, name: &str) -> Vec<Value> {
        let text = std::fs::read_to_string(dir.join(format!("{name}.receipt.jsonl")))
            .unwrap_or_default();
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).expect("valid receipt json"))
            .collect()
    }

    // reads `false` as "verified not blocked"), and only a real observation may
    // turn the verdict positive.
    #[test]
    fn daemon_facts_are_only_reported_when_observed() {
        let older_daemon = crate::daemon::protocol::DaemonSessionDetails::new(
            crate::daemon::protocol::DaemonSessionDetailsParams {
                session_id: "backend-1".into(),
                workspace_id: None,
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                running: true,
                start_sequence: None,
                end_sequence: None,
                last_output_age_ms: None,
                suspended: false,
            },
        );
        let unobserved = daemon_liveness_from_details(&older_daemon, None);
        assert!(unobserved.observed);
        assert_eq!(unobserved.reader_paused, None);
        assert_eq!(unobserved.kernel_stopped, None);
        assert_eq!(unobserved.suspended, Some(false));

        let mut snapshot = PaneLivenessSnapshot {
            telemetry_available: true,
            session_id: Some("backend-1".into()),
            vt_session_id: Some("backend-1".into()),
            has_unpresented_frames: Some(false),
            ..Default::default()
        };
        unobserved.apply(&mut snapshot);
        assert_eq!(snapshot.reader_paused, None);
        assert_eq!(snapshot.kernel_stopped, None);
        // A daemon that does not report the reader/kernel facts cannot produce a
        // positive verdict, and the missing fields are named.
        assert_eq!(
            classify_pane_liveness(&snapshot),
            PaneLivenessVerdict::Unknown
        );
        let missing = QaBarrierChannel::evidence_missing_fields(&snapshot);
        assert!(missing.contains(&"readerPaused"));
        assert!(missing.contains(&"kernelStopped"));

        // The same snapshot carrying the daemon's real answer is idle.
        let mut answered_daemon = older_daemon.clone();
        answered_daemon.reader_paused = Some(false);
        answered_daemon.kernel_stopped = Some(false);
        daemon_liveness_from_details(&answered_daemon, Some(7)).apply(&mut snapshot);
        assert_eq!(snapshot.daemon_epoch.as_deref(), Some("7"));
        assert_eq!(classify_pane_liveness(&snapshot), PaneLivenessVerdict::Idle);
    }

    // The runner's fixture request: an unknown kind is refused instead of being
    // silently dropped, duplicates collapse to the one session per kind the
    // runner's validator asks for, and the kinds this lane cannot construct stay

    // (never downgraded silently), and the kinds this lane cannot construct are
    // never invented.
    #[test]
    fn fixture_kind_claims_follow_the_daemons_own_reply() {
        let base = || {
            crate::daemon::protocol::DaemonSessionDetails::new(
                crate::daemon::protocol::DaemonSessionDetailsParams {
                    session_id: "backend-1".into(),
                    workspace_id: None,
                    worktree: None,
                    cwd: None,
                    cols: 80,
                    rows: 24,
                    running: true,
                    start_sequence: None,
                    end_sequence: None,
                    last_output_age_ms: None,
                    suspended: false,
                },
            )
        };
        let idle_facts = || crate::daemon::protocol::DaemonSessionDetails {
            reader_paused: Some(false),
            kernel_stopped: Some(false),
            ..base()
        };

        // 1. A real external stop is an observation: it is reported whatever kind
        //    was asked for, with the stop probe the runner's validator requires.
        let stopped_and_unowned = crate::daemon::protocol::DaemonSessionDetails {
            kernel_stopped: Some(true),
            registry_suspended: Some(false),
            ..base()
        };
        let external =
            classify_fixture_session(&stopped_and_unowned, None, Some(QaFixtureKind::Created));
        assert_eq!(external.kind, "externally-stopped");
        assert_eq!(external.stop_probe_state, Some("stopped"));
        assert_eq!(external.basis, FixtureKindBasis::KernelStopUnowned);

        // 2. A stop the daemon's registry owns, or one it cannot attribute, is
        //    never claimed as external.
        let stopped_and_owned = crate::daemon::protocol::DaemonSessionDetails {
            kernel_stopped: Some(true),
            registry_suspended: Some(true),
            ..base()
        };
        assert_eq!(
            classify_fixture_session(&stopped_and_owned, None, None).kind,
            "source"
        );
        let stopped_unattributed = crate::daemon::protocol::DaemonSessionDetails {
            kernel_stopped: Some(true),
            ..base()
        };
        let unattributed = classify_fixture_session(&stopped_unattributed, None, None);
        assert_eq!(unattributed.kind, "source");
        assert_eq!(unattributed.stop_probe_state, None);
        let explicitly_external = crate::daemon::protocol::DaemonSessionDetails {
            kernel_stopped: Some(true),
            suspension_source: Some("external-kernel".into()),
            ..base()
        };
        assert_eq!(
            classify_fixture_session(&explicitly_external, None, None).kind,
            "externally-stopped"
        );

        // 3. `idle` only from the daemon's real facts - plus the surface host's own
        //    observation when this process has one, which vetoes the claim - and
        //    never from a defaulted field.
        let idle = classify_fixture_session(&idle_facts(), None, Some(QaFixtureKind::Idle));
        assert_eq!(idle.kind, "idle");
        assert_eq!(idle.basis, FixtureKindBasis::DaemonIdleFacts);
        let unobserved = classify_fixture_session(&base(), None, Some(QaFixtureKind::Idle));
        assert_eq!(unobserved.kind, "source");
        assert_eq!(
            unobserved.refusal,
            Some("daemon-did-not-report-reader-and-kernel-facts")
        );
        let frames_pending = PaneLivenessSnapshot {
            has_unpresented_frames: Some(true),
            ..Default::default()
        };
        let vetoed = classify_fixture_session(
            &idle_facts(),
            Some(&frames_pending),
            Some(QaFixtureKind::Idle),
        );
        assert_eq!(vetoed.kind, "source");
        assert_eq!(
            vetoed.refusal,
            Some("surface-host-observes-unpresented-frames")
        );
        let frames_clear = PaneLivenessSnapshot {
            has_unpresented_frames: Some(false),
            ..Default::default()
        };
        let with_host = classify_fixture_session(
            &idle_facts(),
            Some(&frames_clear),
            Some(QaFixtureKind::Idle),
        );
        assert_eq!(with_host.kind, "idle");
        assert_eq!(
            with_host.basis,
            FixtureKindBasis::DaemonIdleFactsAndSurfaceHost
        );

        // 4. `created` is claimed only from this boot's own split-create
        //    provenance. With no intention at all the session is reported as the
        //    daemon's own reply describes it - an observation is never erased by
        //    the absence of an intention, so full idle facts stay `idle` instead of
        //    collapsing to the `source` fallback.
        let created = classify_fixture_session(&idle_facts(), None, Some(QaFixtureKind::Created));
        assert_eq!(created.kind, "created");
        assert_eq!(created.basis, FixtureKindBasis::QaLocalSplitCreate);
        let unclaimed = classify_fixture_session(&idle_facts(), None, None);
        assert_eq!(unclaimed.kind, "idle");
        assert_eq!(unclaimed.basis, FixtureKindBasis::DaemonIdleFacts);
        assert_eq!(unclaimed.stop_probe_state, None);
        assert_eq!(unclaimed.refusal, None);

        // 5. The kind this lane cannot construct is refused with a reason.
        let refused = classify_fixture_session(&base(), None, Some(QaFixtureKind::Adopted));
        assert_eq!(refused.refusal, Some("kind-not-constructible-in-this-lane"));
        assert_eq!(refused.kind, "source");
    }


    // The creation path against a REAL daemon on a private socket: `source`/`idle`
    // come from the plain spawn, `created` from the local-split create path, and
    // the settlement claims each kind from the daemon's own reply about the
    // session this boot really created.
    #[cfg(unix)]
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

    // Without a daemon client (the headless lane) the write settlement reports no
    // daemon facts at all instead of defaulted ones, and keeps the honest
    // non-pass.
    #[tokio::test]
    async fn backend_write_settlement_reports_no_unobserved_daemon_facts() {
        assert!(
            qa_daemon_client().is_none(),
            "this test asserts the no-client path; no test may install a client first"
        );
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("barriers");
        std::fs::create_dir_all(&dir).unwrap();
        arm(&dir, WRITE_BARRIER, TEST_RUN_ID, TEST_OPERATION_ID);
        let channel = Arc::new(QaBarrierChannel::new(dir.clone(), TEST_RUN_ID.to_string()));
        channel.scan_and_ack_arms();
        let state = NativeTerminalSurfaceHostState::default();

        settle_backend_write_barrier(
            &channel,
            &state,
            "qa-headless-write",
            Some(TEST_OPERATION_ID),
            Some(ReleaseOutcome::Released),
            true,
            12.5,
        )
        .await;

        let lines = read_lines(&dir, WRITE_BARRIER);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["stage"], json!("backend_write_settled"));
        assert_eq!(lines[0]["daemonFacts"], Value::Null);
        assert_eq!(
            lines[0]["stageProgress"]["backendWriteCompleted"],
            json!(true)
        );
        assert_eq!(lines[0]["classifierVerdict"], json!("Unknown"));
        assert_eq!(lines[0]["evidenceMissing"], json!(true));
        let missing = lines[0]["evidenceMissingFields"].as_array().unwrap();
        for field in ["readerPaused", "kernelStopped", "suspended"] {
            assert!(
                missing.iter().any(|entry| entry == field),
                "{field} must be reported as missing"
            );
        }
    }
}
