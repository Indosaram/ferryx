//! Pending daemon update commands (todo 9): the "Restart terminals now" action and its re-read.
//! Both talk to the previous daemon only over the frozen control channel.
//!
//! Older background service commands (todo 11): list the predecessor generations the running
//! daemon still routes to, and retire one the owner confirmed. Both need `predecessorRetireV1`;
//! a daemon without it (Windows, older builds) answers `UNSUPPORTED` before any request is sent.

use super::error::{IpcError, IpcErrorCode};
use crate::daemon::client::DaemonClient;
use crate::daemon::crash_supervisor::RestartLog;
use crate::daemon::protocol::{DaemonResponse, PredecessorInfo, RetireSessionResult};
use crate::daemon::update_pending::RestartOutcome;
use serde::Serialize;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonUpdatePendingStatus {
    pub running_version: Option<String>,
    pub live_sessions: Option<u32>,
    pub retire_requested: bool,
}

/// Re-reads Inventory after CountChanged. RetireWhenIdle is never sent twice in one GUI run.
#[tauri::command]
pub async fn cmd_daemon_update_pending_status(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
) -> Result<DaemonUpdatePendingStatus, IpcError> {
    let pending = daemon_client.update_pending_status().await;
    Ok(DaemonUpdatePendingStatus {
        running_version: pending.running_version,
        live_sessions: pending.live_sessions,
        retire_requested: pending.retire_requested,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSupervisionStatus {
    pub banner: Option<String>,
}

/// The newest crash-supervisor refusal from `daemon-crash.log`. Not routed through the daemon: the
/// daemon is down exactly when this is needed.
#[tauri::command]
pub async fn cmd_daemon_supervision_status() -> Result<DaemonSupervisionStatus, IpcError> {
    crate::ipc::run_blocking(|| {
        Ok(DaemonSupervisionStatus {
            banner: RestartLog::for_runtime().and_then(|log| log.latest_banner()),
        })
    })
    .await
}

/// Sends control Shutdown { confirm_live_sessions } exactly once, after the user confirmed n.
#[tauri::command]
pub async fn cmd_daemon_restart_previous_terminals(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    confirm_live_sessions: u32,
) -> Result<RestartOutcome, IpcError> {
    daemon_client
        .restart_previous_version_terminals(confirm_live_sessions)
        .await
}

/// Keeps the daemon's refusal code and details, so the desktop tells refusals apart by code alone.
fn predecessor_failure(response: DaemonResponse, operation: &str) -> IpcError {
    match response {
        DaemonResponse::Error {
            message,
            code,
            details,
        } => {
            let code = code
                .as_deref()
                .map(IpcErrorCode::from_code_str)
                .unwrap_or(IpcErrorCode::InternalError);
            let error = IpcError::new(code, message);
            match details {
                Some(details) => error.with_details(details),
                None => error,
            }
        }
        _ => IpcError::internal(format!("Unexpected daemon {operation} response")),
    }
}

fn predecessors_from(response: DaemonResponse) -> Result<Vec<PredecessorInfo>, IpcError> {
    match response {
        DaemonResponse::ListPredecessorsOk { predecessors } => Ok(predecessors),
        other => Err(predecessor_failure(other, "list predecessors")),
    }
}

fn retire_results_from(response: DaemonResponse) -> Result<Vec<RetireSessionResult>, IpcError> {
    match response {
        DaemonResponse::RetirePredecessorOk { results } => Ok(results),
        other => Err(predecessor_failure(other, "retire predecessor")),
    }
}

/// Older daemon generations still serving sessions or idling. Read-only.
#[tauri::command]
pub async fn cmd_daemon_predecessors(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
) -> Result<Vec<PredecessorInfo>, IpcError> {
    predecessors_from(daemon_client.list_predecessors().await?)
}

/// Retires one older generation. `start` and `confirm_sessions` are exactly what the owner saw;
/// the daemon refuses when either no longer matches. Sent once and never retried.
#[tauri::command]
pub async fn cmd_daemon_retire_predecessor(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    pid: u32,
    start: u64,
    confirm_sessions: Vec<String>,
) -> Result<Vec<RetireSessionResult>, IpcError> {
    retire_results_from(
        daemon_client
            .retire_predecessor(pid, start, confirm_sessions)
            .await?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::protocol::RetireSessionOutcome;
    use serde_json::json;

    #[test]
    fn predecessor_refusals_keep_their_code_and_details() {
        let changed = retire_results_from(DaemonResponse::Error {
            message: "anything".into(),
            code: Some("SESSIONS_CHANGED".into()),
            details: Some(json!({ "sessionIds": ["a", "b"] })),
        })
        .unwrap_err();
        let wire = serde_json::to_value(&changed).unwrap();
        assert_eq!(wire["code"], "SESSIONS_CHANGED");
        assert_eq!(wire["details"], json!({ "sessionIds": ["a", "b"] }));

        for code in [
            "UNSUPPORTED",
            "PREDECESSOR_NOT_FOUND",
            "PREDECESSOR_IDENTITY",
            "PREDECESSOR_SESSION_INHERITED",
            "PREDECESSOR_SESSION_SHARED",
            "PREDECESSOR_HAS_LOCAL_SESSIONS",
            "RETAINED_RECORD_MISSING",
            "PREDECESSOR_STILL_ALIVE",
            "PREDECESSOR_RESPAWNED",
        ] {
            let error = predecessors_from(DaemonResponse::Error {
                message: "anything".into(),
                code: Some(code.into()),
                details: None,
            })
            .unwrap_err();
            let wire = serde_json::to_value(&error).unwrap();
            assert_eq!(wire["code"], code);
            assert!(wire.get("details").is_none());
        }
    }

    #[test]
    fn an_untyped_or_unexpected_reply_is_internal() {
        let untyped = predecessors_from(DaemonResponse::Error {
            message: "Malformed request".into(),
            code: None,
            details: None,
        })
        .unwrap_err();
        assert_eq!(untyped.code, IpcErrorCode::InternalError);
        assert_eq!(
            retire_results_from(DaemonResponse::Pong).unwrap_err().code,
            IpcErrorCode::InternalError
        );
    }

    #[test]
    fn predecessor_replies_serialize_for_the_desktop() {
        let listed = predecessors_from(DaemonResponse::ListPredecessorsOk {
            predecessors: vec![PredecessorInfo {
                pid: 41,
                start: 1_765_000_000_123_456,
                version: Some("2026.1207.1".into()),
                session_ids: vec!["s1".into()],
                rss_bytes: None,
            }],
        })
        .unwrap();
        assert_eq!(
            serde_json::to_value(&listed).unwrap(),
            json!([{
                "pid": 41,
                "start": 1_765_000_000_123_456u64,
                "version": "2026.1207.1",
                "sessionIds": ["s1"],
                "rssBytes": null,
            }])
        );

        let results = retire_results_from(DaemonResponse::RetirePredecessorOk {
            results: vec![RetireSessionResult {
                session_id: "s1".into(),
                outcome: RetireSessionOutcome::Failed,
                code: Some("RESTORE_FAILED".into()),
                details: None,
            }],
        })
        .unwrap();
        assert_eq!(
            serde_json::to_value(&results).unwrap(),
            json!([{ "sessionId": "s1", "outcome": "failed", "code": "RESTORE_FAILED" }])
        );
    }
}
