//! Switch-debug and pane-liveness IPC commands.
//!
//! Pure debug sink, sanitization, WebView traffic accounting, and pane-liveness
//! classification live in [`ferryx_foundation::debug`].

pub use ferryx_foundation::debug::*;

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_switch_debug_log(entry: SwitchDebugEntry) -> Result<(), crate::ipc::IpcError> {
    log_switch_debug_entry(std::env::temp_dir(), entry).await
}

/// Persists a webview batch with the same per-entry processing as [`cmd_switch_debug_log`], in
/// order. A failing entry does not stop the ones after it; the first error is returned.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_switch_debug_log_batch(
    entries: Vec<SwitchDebugEntry>,
) -> Result<(), crate::ipc::IpcError> {
    log_switch_debug_entries(std::env::temp_dir(), entries).await
}

#[cfg(feature = "native-terminal")]
pub fn collect_pane_liveness(
    session_id: &str,
    state: &crate::native_terminal::surface_host::NativeTerminalSurfaceHostState,
) -> PaneLivenessVerdict {
    match state.session_liveness_observation(session_id) {
        Some(snapshot) => classify_pane_liveness(&snapshot),
        None => PaneLivenessVerdict::Unknown,
    }
}

#[cfg(test)]
mod wire_envelope_tests {
    use crate::daemon::protocol::{DaemonResponse, DaemonSessionDetails};

    #[test]
    fn pane_liveness_diagnostics_full_wire_envelope_codec() {
        let legacy_wire = r#"{
            "type": "describeSessionOk",
            "session": {
                "sessionId": "legacy-session-1",
                "cols": 80,
                "rows": 24,
                "running": true
            }
        }"#;
        let decoded_legacy: DaemonResponse =
            serde_json::from_str(legacy_wire).expect("decode legacy DaemonResponse envelope");
        match decoded_legacy {
            DaemonResponse::DescribeSessionOk { session, .. } => {
                assert_eq!(session.session_id, "legacy-session-1");
                assert!(session.running);
                assert!(!session.suspended);
                assert_eq!(session.reader_paused, None);
                assert_eq!(session.kernel_stopped, None);
                assert_eq!(session.registry_suspended, None);
                assert_eq!(session.suspension_source, None);
            }
            _ => panic!("expected DescribeSessionOk"),
        }

        let new_wire = r#"{
            "type": "describeSessionOk",
            "session": {
                "sessionId": "new-session-1",
                "cols": 120,
                "rows": 40,
                "running": true,
                "readerPaused": true,
                "kernelStopped": false,
                "registrySuspended": true,
                "suspensionSource": "unknown"
            }
        }"#;
        let decoded_new: DaemonResponse = serde_json::from_str(new_wire)
            .expect("decode new DaemonResponse envelope with diagnostics");
        match decoded_new {
            DaemonResponse::DescribeSessionOk { session, .. } => {
                assert_eq!(session.session_id, "new-session-1");
                assert_eq!(session.reader_paused, Some(true));
                assert_eq!(session.kernel_stopped, Some(false));
                assert_eq!(session.registry_suspended, Some(true));
                assert_eq!(session.suspension_source.as_deref(), Some("unknown"));
            }
            _ => panic!("expected DescribeSessionOk"),
        }

        let details =
            DaemonSessionDetails::new(crate::daemon::protocol::DaemonSessionDetailsParams {
                session_id: "sess-compat".into(),
                workspace_id: Some("ws-1".into()),
                worktree: None,
                cwd: Some("/path".into()),
                cols: 80,
                rows: 24,
                running: true,
                start_sequence: Some(1),
                end_sequence: Some(10),
                last_output_age_ms: None,
                suspended: false,
            });
        let resp = DaemonResponse::DescribeSessionOk {
            session: details,
            daemon_epoch: None,
        };
        let serialized_wire =
            serde_json::to_string(&resp).expect("serialize DaemonResponse envelope");
        assert!(!serialized_wire.contains("readerPaused"));
        assert!(!serialized_wire.contains("kernelStopped"));
        assert!(!serialized_wire.contains("registrySuspended"));
        assert!(!serialized_wire.contains("suspensionSource"));
    }
}
