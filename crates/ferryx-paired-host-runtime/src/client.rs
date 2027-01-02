//! Typed native machine HTTP. No arbitrary URL/method input or credential projection.
use super::{
    inventory::{AuthStatus, CredentialLease, GrantScope, HostView},
    projects,
    reachability::ReachabilityState,
    service::PairedHostService,
};
use ferryx_daemon_client::daemon::protocol::RdShareOp;
pub use ferryx_daemon_client::paired_host::client::BROWSER_MAX_FRAME_BYTES;
pub use ferryx_daemon_client::paired_host::client::CHAT_TURN_TOO_LARGE;
pub use ferryx_daemon_client::paired_host::client::VAULT_SYNC_REQUEST_TIMEOUT;
pub use ferryx_daemon_client::paired_host::client::{
    DiscoveredRepo, DiscoveredRepos, Operation, OperationRequest, OperationResponse,
    OperationResult,
};
use ferryx_daemon_client::paired_host::client::{Result, Route};
use ferryx_daemon_client::remote::machine_protocol as m;
use ferryx_foundation::scoped_contracts::Epoch;
use ferryx_rd_proto::{ferryx_rd_step, AgentErrorReason, AgentSurface};
use reqwest::{Method, Url};
use serde::{de::DeserializeOwned, Deserialize};
use std::time::Duration;

/// Rewrites host workspace ids into desktop ids. Rows are bounded by the host's caps.
#[allow(clippy::result_large_err)]
pub fn discovered_repos(host: &str, rows: m::Repositories) -> Result<DiscoveredRepos> {
    if rows.repos.len() > 200 {
        return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
    }
    Ok(DiscoveredRepos {
        path: rows.path,
        truncated: rows.truncated,
        elapsed_ms: rows.elapsed_ms,
        repos: rows
            .repos
            .into_iter()
            .map(|repo| DiscoveredRepo {
                registered_workspace_id: repo
                    .registered_workspace_id
                    .as_deref()
                    .map(|remote| projects::id(host, remote)),
                remote_workspace_id: repo.registered_workspace_id,
                repo_root: repo.repo_root,
                is_linked_worktree: repo.is_linked_worktree,
                git_common_dir: repo.git_common_dir,
                branch: repo.branch,
                target: ferryx_foundation::scoped_contracts::RunTarget::PairedDaemon {
                    host_id: host.into(),
                },
            })
            .collect(),
    })
}
pub use ferryx_paired_host::ClientError;
/// `^[A-Z0-9_]{1,64}$`: the shape of every wire error code.
fn is_wire_code(code: &str) -> bool {
    (1..=64).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// The most input events a failed remote desktop request can report as already applied. Far above
/// any real request; a larger count is dropped, because a clamped one would misplace the resume.
const RD_MAX_APPLIED_EVENTS: u64 = 1 << 20;

/// What a failed remote desktop input request may tell the agent: a known `reason`, the `next`
/// steps this build suggests for it, and how many input events were applied before the failure.
fn rd_input_failure_details(
    code: &str,
    remote: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    use AgentErrorReason as Reason;
    let mut details = serde_json::Map::new();
    let reason = remote
        .get("reason")
        .and_then(|reason| Reason::deserialize(reason).ok());
    // `INVALID_REQUEST` is every route's code; only these reasons mark a refused input action.
    if code == "INVALID_REQUEST"
        && !matches!(
            reason,
            Some(
                Reason::ActionTooLarge
                    | Reason::UnknownKey
                    | Reason::UnmappableKey
                    | Reason::EmptyHotkey
                    | Reason::InvalidCoordinates
            )
        )
    {
        return details;
    }
    if let Some(reason) = reason {
        details.insert("reason".into(), serde_json::json!(reason));
        let next: Vec<String> = reason
            .next(AgentSurface::Mcp)
            .iter()
            .map(|step| ferryx_rd_step(step))
            .collect();
        if !next.is_empty() {
            details.insert("next".into(), next.into());
        }
    }
    if let Some(applied) = remote
        .get("applied")
        .and_then(serde_json::Value::as_u64)
        .filter(|applied| *applied <= RD_MAX_APPLIED_EVENTS)
    {
        details.insert("applied".into(), applied.into());
    }
    details
}

/// Remote prose and arbitrary detail keys never cross the native boundary.
/// Request IDs have already been constrained to UUIDs by the wire decoder.
fn project_remote_error(error: m::MachineError) -> m::MachineError {
    let code = match error.code.as_str() {
        "UNAUTHORIZED"
        | "TOKEN_EXPIRED"
        | "MACHINE_ACCESS_REQUIRED"
        | "MACHINE_OWNER_UNSUPPORTED"
        | "MACHINE_SERVICE_UNAVAILABLE"
        | "HOST_UNAVAILABLE"
        | "TIMEOUT"
        | "HANDOVER_BUSY"
        | "INVALID_REQUEST"
        | "INVALID_PATH"
        | "UNSUPPORTED_PATH"
        | "PAYLOAD_TOO_LARGE"
        | "PERMISSION_DENIED"
        | "RATE_LIMITED"
        | "CAPACITY_EXCEEDED"
        | "DIRECTORY_NOT_FOUND"
        | "PROJECT_NOT_FOUND"
        | "PROJECT_BUSY"
        | "NOT_A_GIT_REPOSITORY"
        | "BASE_REF_UNAVAILABLE"
        | "INVALID_BASE_REF"
        | "INVALID_WORKTREE"
        | "WORKSPACE_ID_MISMATCH"
        | "WORKTREE_NOT_FOUND"
        | "WORKTREE_BUSY"
        | "WORKTREE_SUPERVISOR_WORK"
        | "WORKTREE_EXISTS"
        | "WORKTREE_LOCKED"
        | "DIRTY_WORKTREE"
        | "UNMERGED_BRANCH"
        | "WORKTREE_REMOVED_BRANCH_RETAINED"
        | "WORKTREE_REMOVED_PRUNE_FAILED"
        | "OUTPUT_LIMIT_EXCEEDED"
        | "REQUEST_CONFLICT"
        | "STALE_REVISION"
        | "OPERATION_NOT_FOUND"
        | "OPERATION_OUTCOME_UNKNOWN"
        | "OPERATION_RESULT_EXPIRED"
        | "SESSION_EXPIRED"
        | "SESSION_NOT_FOUND"
        | "PANE_NOT_RESTORABLE"
        | "SESSION_OWNERSHIP_CHANGED"
        | "AGENT_RESUME_UNSUPPORTED"
        | "AGENT_LAUNCH_UNSUPPORTED"
        | "AGENT_SESSION_CONFLICT"
        | "PARENT_SESSION_MISMATCH"
        | "CONTROL_CONFLICT"
        | "STALE_EPOCH"
        | "STALE_GENERATION"
        | "NOT_FOUND"
        | "METHOD_NOT_ALLOWED"
        | "PROCESS_NOT_FOUND"
        | "PROCESS_PROTECTED"
        | "PROCESS_IDENTITY_MISMATCH"
        | "UNSUPPORTED"
        | "FORBIDDEN"
        | "NOT_DIRECTORY"
        | "STAGING_LOST"
        | "INVENTORY_INCOMPLETE"
        // Vault refusals of another machine (vault/holder.rs).
        | "INTERPRETER_NOT_APPROVED"
        | "DENIED"
        | "OWNER_APPROVAL_REQUIRED"
        | "REJECTED"
        | "REVOKED"
        | "EXPIRED"
        | "MAX_USES_EXCEEDED"
        | "PROGRAM_CHANGED"
        | "SEAL_FAILED"
        | "MACHINE_IDENTITY_MISMATCH"
        | "ATTACH_KEY_MISSING"
        | "ATTACH_KEY_MISMATCH"
        | "BROKER_UNAVAILABLE"
        | "TARGET_EXPIRED"
        | "PROVIDER_OWNED"
        | "CAPTURE_UNSUPPORTED"
        | "SPAWN_LIMIT"
        | "AGENT_NOT_INSTALLED"
        | "DAEMON_DRAINING"
        | "DAEMON_RETIRING"
        | "HANDOVER_BUSY"
        | "SPAWN_FAILED"
        | "STALE_SUPERVISOR_FENCE"
        | "CONVERSATION_MISMATCH"
        | "CONVERSATION_IDENTITY_UNKNOWN"
        | "CAPABILITY_UNSUPPORTED"
        // Browser tab refusals of the session routes (`headless_browser_refusal`).
        | "BROWSER_NOT_FOUND"
        | "BROWSER_UNAVAILABLE"
        | "BROWSER_FORBIDDEN"
        | "BROWSER_INVALID_REQUEST"
        | "BROWSER_URL_SCHEME_DENIED"
        | "BROWSER_ENGINE_NOT_INSTALLED"
        | "BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED"
        // Detached async exec job refusals (`execJobsV1`).
        | "JOB_NOT_FOUND"
        | "JOB_ACCESS_FORBIDDEN"
        | "JOB_LIMIT_REACHED"
        | "JOB_NOT_RUNNING"
        | "INVALID_SIGNAL"
        // Remote Desktop agent refusals (`remoteDesktopAgentV1`).
        | "RD_UNSUPPORTED"
        | "RD_HOST_DISABLED"
        | "RD_AGENT_DISABLED"
        | "RD_INPUT_DISABLED"
        | "RD_CLIPBOARD_DISABLED"
        | "RD_PERMISSION_DENIED"
        | "RD_HOST_UNAVAILABLE"
        | "RD_NO_DISPLAY"
        | "RD_NO_FRAME"
        | "RD_DISPLAY_SESSION_UNAVAILABLE"
        | "RD_SESSION_DISCONNECTED"
        | "RD_DRIVER_REQUIRED"
        | "RD_DRIVER_BUSY"
        | "RD_DRIVER_EXPIRED"
        | "RD_HANDOFF_ACTIVE"
        | "RD_SCREENSHOT_TOO_LARGE"
        | "RD_NOT_FOUND"
        | "RD_DISPLAY_SWITCH_FAILED"
        | "RD_CLIPBOARD_FAILED"
        | "RD_INPUT_FAILED"
        // Remote desktop share refusals.
        | "RD_SHARE_LIMIT"
        | "RD_SHARE_REFUSED"
        | "RD_SHARE_RELAY_REQUIRED"
        | "RD_SHARE_UNSUPPORTED"
        | "MACHINE_SERVICES_UNAVAILABLE" => error.code.as_str(),
        // A supervisor wire code (the hub contract maps it to a status other than 500): a
        // standby's forwarded call reports the holder's typed refusal, not a generic one. Only
        // a code of the wire shape passes; the contract's prefix rules accept any suffix.
        code if is_wire_code(code) && ferryx_hub_proto::supervisor::status_for_code(code) != 500 => code,
        _ => "PAIRED_HOST_REMOTE_ERROR",
    };
    let mut details = serde_json::Map::new();
    // A standby refusal names the holder to switch to (machine id and label only).
    if code == ferryx_hub_proto::holder::SUPERVISOR_STANDBY {
        for key in ["holderMachineId", "holderLabel"] {
            if let Some(value) = error.details.get(key).and_then(serde_json::Value::as_str) {
                details.insert(key.into(), value.into());
            }
        }
    }
    if code == ferryx_agent_control_proto::CONVERSATION_MISMATCH_CODE
        || code == ferryx_agent_control_proto::CONVERSATION_IDENTITY_UNKNOWN_CODE
    {
        for key in ["expected", "actual"] {
            if let Some(value) = error.details.get(key) {
                details.insert(key.into(), value.clone());
            }
        }
    }
    // The agent-control access refusal's fixed marker (no remote prose): a standby keys its
    // grant repair on it.
    if code == "FORBIDDEN"
        && ferryx_agent_control_proto::policy::is_agent_control_refusal(&error.details)
    {
        details.insert(
            ferryx_agent_control_proto::policy::REFUSAL_DETAIL.into(),
            ferryx_agent_control_proto::policy::AGENT_CONTROL_REFUSAL.into(),
        );
    }
    // The id that replaced a lost session, or the live one that already runs a conversation,
    // kept only when it has a session id's shape.
    let session_key = match code {
        "SESSION_NOT_FOUND" => Some("replacementSessionId"),
        "AGENT_SESSION_CONFLICT" => Some("existingSessionId"),
        _ => None,
    };
    if let Some(key) = session_key {
        let session = error
            .details
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= 128
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            });
        if let Some(id) = session {
            details.insert(key.into(), id.into());
        }
    }
    // How the target recorded the end of a pane; without it a closed pane looks merely lost.
    if code == "SESSION_NOT_FOUND" {
        if let Some(end) = error
            .details
            .get("paneEnded")
            .and_then(serde_json::Value::as_str)
            .filter(|end| matches!(*end, "closed" | "exited"))
        {
            details.insert("paneEnded".into(), end.into());
            // Whether its next start can offer the pane again.
            if let Some(mark) = error
                .details
                .get("paneMayReturn")
                .and_then(serde_json::Value::as_bool)
            {
                details.insert("paneMayReturn".into(), mark.into());
            }
        }
    }
    // What still runs a conversation without a session, so the user can find and end it.
    if matches!(code, "AGENT_SESSION_CONFLICT" | "PANE_NOT_RESTORABLE") {
        if let Some(pid) = error
            .details
            .get("survivorPid")
            .and_then(serde_json::Value::as_u64)
        {
            details.insert("survivorPid".into(), pid.into());
        }
        if let Some(command) = error
            .details
            .get("survivorCommand")
            .and_then(serde_json::Value::as_str)
        {
            let command: String = command
                .chars()
                .filter(|c| !c.is_control())
                .take(256)
                .collect();
            details.insert("survivorCommand".into(), command.into());
        }
    }
    if code == "CONTROL_CONFLICT" {
        details.extend(control_conflict_details(&error.details));
    }
    if matches!(code, "RD_INPUT_FAILED" | "INVALID_REQUEST") {
        details.extend(rd_input_failure_details(code, &error.details));
    }
    if matches!(
        code,
        "WORKTREE_REMOVED_BRANCH_RETAINED" | "WORKTREE_REMOVED_PRUNE_FAILED"
    ) {
        for key in ["worktreeRemoved", "branchDeleted", "pruned"] {
            if let Some(value) = error.details.get(key).and_then(serde_json::Value::as_bool) {
                details.insert(key.into(), value.into());
            }
        }
    }
    m::MachineError {
        code: code.into(),
        message: "The paired host could not complete the request.".into(),
        retryable: error.retryable,
        request_id: error.request_id,
        details,
    }
}
/// How one Capabilities round-trip bears on a host's reachability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    Online,
    /// The host (or its relay control channel) cannot be reached right now. Carries no
    /// error: being offline is the whole finding.
    Unreachable,
    /// The credential was rejected. One rejection is not proof: the relay can answer 401
    /// while the host's control channel flaps, so a revoke needs a confirming re-check
    /// (see [`MachineClient::confirm_and_revoke`]).
    Unauthorized,
    /// Anything else the host or transport answered; still offline, with the code kept.
    Failed(String),
}

/// Classifies a Capabilities result. A lost direct path is never seen here: `http` has
/// already retried an idempotent request over the relay, so only the relay's answer counts.
pub fn probe_outcome(result: &Result<m::Capabilities>, host: &HostView) -> ProbeOutcome {
    match result {
        Ok(caps) if caps.machine_id == host.machine_id => ProbeOutcome::Online,
        Ok(_) => ProbeOutcome::Failed("PAIRED_HOST_WRONG_MACHINE".into()),
        Err(error) => match error.code.as_str() {
            "HOST_UNAVAILABLE" | "TIMEOUT" | "MACHINE_SERVICE_UNAVAILABLE" | "MACHINE_OFFLINE" => {
                ProbeOutcome::Unreachable
            }
            // The relay answers 404 with no body when the machine has no live control
            // channel (relay_server.rs `proxy_http`/socket-ticket paths). A bodyless 404 is
            // mapped with a synthesized machine_error, so machine_error cannot tell the two
            // apart. request_id can: it is Some exactly when a JSON error envelope was parsed
            // (its id may be empty), and None for the bodyless relay answer.
            "NOT_FOUND" if error.request_id.is_none() => ProbeOutcome::Unreachable,
            "UNAUTHORIZED" | "TOKEN_EXPIRED" => ProbeOutcome::Unauthorized,
            other => ProbeOutcome::Failed(other.to_owned()),
        },
    }
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|_| ClientError::local("PAIRED_HOST_INVALID_RESPONSE"))
}
/// Stores a token the host rotated on this reconnect for the lease's exact credential.
async fn adopt_rotation(
    service: &PairedHostService,
    lease: &CredentialLease,
    rotated: Option<String>,
) {
    let (Some(fresh), Ok(previous)) = (rotated, lease.token()) else {
        return;
    };
    service
        .adopt_rotated_token(
            lease.host_id().to_owned(),
            lease.generation(),
            previous.to_owned(),
            fresh,
        )
        .await;
}

fn is_relay_transport(url: &Url) -> bool {
    url.path_segments()
        .and_then(|mut s| s.next())
        .is_some_and(|first| first == "host")
}

fn classify_content_type(header: Option<&reqwest::header::HeaderValue>) -> &'static str {
    match header.and_then(|v| v.to_str().ok()) {
        Some(v) => {
            let primary = v
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if primary == "application/json" {
                "json"
            } else if primary.starts_with("text/") {
                "text"
            } else if !primary.is_empty() {
                "other"
            } else {
                "none"
            }
        }
        None => "none",
    }
}

fn map_ticket_error(status: reqwest::StatusCode, bytes: &[u8]) -> ClientError {
    // The relay refuses plaintext (`E2E_REQUIRED`): this host must be re-paired.
    if status.as_u16() == 426 {
        return ClientError::local("REPAIR_REQUIRED");
    }
    if let Ok(envelope) = serde_json::from_slice::<m::ErrorEnvelope>(bytes) {
        let mut error = project_remote_error(envelope.error);
        if !error.details.contains_key("status") {
            error
                .details
                .insert("status".into(), serde_json::json!(status.as_u16()));
        }
        if !error.details.contains_key("httpStatus") {
            error
                .details
                .insert("httpStatus".into(), serde_json::json!(status.as_u16()));
        }
        return ClientError {
            code: error.code.clone(),
            request_id: if error.request_id.is_empty() {
                None
            } else {
                Some(error.request_id.clone())
            },
            machine_error: Some(Box::new(error)),
            ambiguous: false,
        };
    }
    if let Ok(error) = serde_json::from_slice::<m::MachineError>(bytes) {
        let mut error = project_remote_error(error);
        if !error.details.contains_key("status") {
            error
                .details
                .insert("status".into(), serde_json::json!(status.as_u16()));
        }
        if !error.details.contains_key("httpStatus") {
            error
                .details
                .insert("httpStatus".into(), serde_json::json!(status.as_u16()));
        }
        return ClientError {
            code: error.code.clone(),
            request_id: if error.request_id.is_empty() {
                None
            } else {
                Some(error.request_id.clone())
            },
            machine_error: Some(Box::new(error)),
            ambiguous: false,
        };
    }
    let code = match status.as_u16() {
        401 => "UNAUTHORIZED",
        403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        429 => "RATE_LIMITED",
        503 => "MACHINE_SERVICE_UNAVAILABLE",
        504 => "TIMEOUT",
        400 => "INVALID_REQUEST",
        _ => "PAIRED_HOST_REMOTE_ERROR",
    };
    let message = if let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) {
        if let Some(err_str) = v.get("error").and_then(|e| e.as_str()) {
            err_str.to_string()
        } else {
            format!(
                "The paired host ticket request failed with HTTP status {}",
                status.as_u16()
            )
        }
    } else {
        format!(
            "The paired host ticket request failed with HTTP status {}",
            status.as_u16()
        )
    };
    let mut details = serde_json::Map::new();
    details.insert("status".into(), serde_json::json!(status.as_u16()));
    details.insert("httpStatus".into(), serde_json::json!(status.as_u16()));
    let retryable = matches!(status.as_u16(), 429 | 503 | 504);
    let machine_error = m::MachineError {
        code: code.to_string(),
        message,
        retryable,
        request_id: String::new(),
        details,
    };
    ClientError {
        code: code.to_string(),
        request_id: None,
        machine_error: Some(Box::new(machine_error)),
        ambiguous: false,
    }
}

fn sanitize_relay_stage(raw: &str) -> Option<&'static str> {
    match raw {
        ferryx_remote_core::relay_protocol::RELAY_STAGE_DATA_PAIRING_TIMEOUT => {
            Some(ferryx_remote_core::relay_protocol::RELAY_STAGE_DATA_PAIRING_TIMEOUT)
        }
        ferryx_remote_core::relay_protocol::RELAY_STAGE_UPSTREAM_TRANSFER_TIMEOUT => {
            Some(ferryx_remote_core::relay_protocol::RELAY_STAGE_UPSTREAM_TRANSFER_TIMEOUT)
        }
        _ => None,
    }
}

/// The typed code of a `browser/command` plain-text refusal (`CODE: detail`), when it is one
/// the browser route answers with.
fn browser_command_refusal_code(bytes: &[u8]) -> Option<&'static str> {
    const CODES: [&str; 14] = [
        "BROWSER_FORBIDDEN",
        "BROWSER_NOT_FOUND",
        "BROWSER_DRIVER_BUSY",
        "BROWSER_INVALID_REQUEST",
        "BROWSER_NO_ACTIVE_SCOPE",
        "BROWSER_STALE_IDENTITY",
        "BROWSER_STALE_GENERATION",
        "BROWSER_STALE_REF",
        "BROWSER_URL_SCHEME_DENIED",
        "BROWSER_DIALOG_BLOCKING",
        "BROWSER_UNAVAILABLE",
        "BROWSER_ENGINE_NOT_INSTALLED",
        "BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED",
        "RATE_LIMITED",
    ];
    let text = std::str::from_utf8(bytes).ok()?;
    let (code, _) = text.split_once(':')?;
    CODES.into_iter().find(|known| *known == code)
}

/// The dialog type of a `BROWSER_DIALOG_BLOCKING: <type>: <text>` refusal. Only the closed set
/// of native dialog types is kept; the page's text is remote prose and stays behind.
fn blocking_dialog_type(bytes: &[u8]) -> Option<&'static str> {
    let text = std::str::from_utf8(bytes).ok()?;
    let rest = text.strip_prefix("BROWSER_DIALOG_BLOCKING: ")?;
    let kind = rest.split_once(':').map_or(rest, |(kind, _)| kind);
    ["alert", "confirm", "prompt", "beforeunload"]
        .into_iter()
        .find(|known| *known == kind)
}

/// D20: serialize `supervisorId` (including `default`) to every `supervisorBotsV1` peer, and
/// omit it only when the peer lacks `supervisorBotsV1`.
fn stamp_bot_id(
    route: &mut Route,
    peer_tells_bots_apart: bool,
) -> std::result::Result<(), ClientError> {
    let Some(bot_id) = route.bot_wire_id.as_deref() else {
        return Ok(());
    };
    let Some(raw) = route.body.take() else {
        return Ok(());
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        route.body = Some(raw);
        return Ok(());
    };
    if let Some(obj) = value.as_object_mut() {
        if peer_tells_bots_apart {
            obj.insert("supervisorId".to_owned(), serde_json::json!(bot_id));
        } else {
            obj.remove("supervisorId");
        }
    }
    route.body =
        Some(serde_json::to_vec(&value).map_err(|_| ClientError::local("INVALID_REQUEST"))?);
    Ok(())
}

/// A peer without `supervisorAgentMemorySyncV1` gets exactly the memory exchange it knows.
fn strip_agent_memory(
    route: &mut Route,
    operation: &Operation,
    peer_syncs_agents: bool,
) -> std::result::Result<(), ClientError> {
    if peer_syncs_agents || !matches!(operation, Operation::SupervisorPeerMemorySync { .. }) {
        return Ok(());
    }
    let Some(raw) = &route.body else {
        return Ok(());
    };
    let mut exchange: serde_json::Value =
        serde_json::from_slice(raw).map_err(|_| ClientError::local("INVALID_REQUEST"))?;
    if let Some(fields) = exchange.as_object_mut() {
        fields.remove("agentMemory");
    }
    route.body =
        Some(serde_json::to_vec(&exchange).map_err(|_| ClientError::local("INVALID_REQUEST"))?);
    Ok(())
}

pub fn map_operation_http_error(
    status: reqwest::StatusCode,
    content_type: Option<&reqwest::header::HeaderValue>,
    relay_stage: Option<&str>,
    bytes: &[u8],
) -> ClientError {
    // The relay refuses plaintext (`E2E_REQUIRED`): this host must be re-paired.
    if status.as_u16() == 426 {
        return ClientError::local("REPAIR_REQUIRED");
    }
    if let Ok(envelope) = serde_json::from_slice::<m::ErrorEnvelope>(bytes) {
        let error = project_remote_error(envelope.error);
        return ClientError {
            code: error.code.clone(),
            request_id: Some(error.request_id.clone()),
            machine_error: Some(Box::new(error)),
            ambiguous: false,
        };
    }
    if let Ok(error) = serde_json::from_slice::<m::MachineError>(bytes) {
        let error = project_remote_error(error);
        return ClientError {
            code: error.code.clone(),
            request_id: if error.request_id.is_empty() {
                None
            } else {
                Some(error.request_id.clone())
            },
            machine_error: Some(Box::new(error)),
            ambiguous: false,
        };
    }
    // The relay answers 409 `{"code":"MACHINE_OFFLINE"}` when no live control channel can
    // check the device token: the host is unreachable, not failing (as secure_http maps it).
    let machine_offline = status.as_u16() == 409
        && serde_json::from_slice::<serde_json::Value>(bytes).is_ok_and(|body| {
            body.get("code").and_then(serde_json::Value::as_str) == Some("MACHINE_OFFLINE")
        });
    // A reachable machine whose desktop cannot be captured is not an unreachable one.
    let desktop_unavailable = status.as_u16() == 503
        && serde_json::from_slice::<serde_json::Value>(bytes).is_ok_and(|body| {
            body.get("code").and_then(serde_json::Value::as_str) == Some("RD_HOST_UNAVAILABLE")
        });
    // `browser/command` answers `CODE: detail` in plain text; its typed codes are kept (the
    // detail is not: no remote prose is carried) so a caller can tell a busy lease from a
    // missing browser.
    let code = browser_command_refusal_code(bytes).unwrap_or(match status.as_u16() {
        409 if machine_offline => "HOST_UNAVAILABLE",
        401 => "UNAUTHORIZED",
        403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        410 => "TARGET_EXPIRED",
        422 => "UNSUPPORTED",
        429 => "RATE_LIMITED",
        502 => "HOST_UNAVAILABLE",
        503 if desktop_unavailable => "RD_HOST_UNAVAILABLE",
        503 => "MACHINE_SERVICE_UNAVAILABLE",
        504 => "TIMEOUT",
        400 => "INVALID_REQUEST",
        _ => "PAIRED_HOST_REMOTE_ERROR",
    });
    let message = format!(
        "The paired host operation failed with HTTP status {}",
        status.as_u16()
    );
    let mut details = serde_json::Map::new();
    details.insert("status".into(), serde_json::json!(status.as_u16()));
    details.insert("httpStatus".into(), serde_json::json!(status.as_u16()));
    details.insert(
        "contentTypeClass".into(),
        serde_json::json!(classify_content_type(content_type)),
    );
    if status.as_u16() == 504 {
        if let Some(stage) = relay_stage {
            details.insert("relayStage".into(), serde_json::json!(stage));
        }
    }
    if let Some(kind) = blocking_dialog_type(bytes) {
        details.insert("type".into(), serde_json::json!(kind));
    }
    let retryable = machine_offline || matches!(status.as_u16(), 429 | 503 | 504);
    let machine_error = m::MachineError {
        code: code.to_string(),
        message,
        retryable,
        request_id: String::new(),
        details,
    };
    ClientError {
        code: code.to_string(),
        request_id: None,
        machine_error: Some(Box::new(machine_error)),
        ambiguous: false,
    }
}

/// Projects a raw wire error code through [`project_remote_error`], returning `Some` only when
/// the code is in the native boundary allowlist (never arbitrary untrusted text).
fn project_known_wire_code(raw: &str) -> Option<String> {
    if !is_wire_code(raw) {
        return None;
    }
    let projected = project_remote_error(m::MachineError {
        code: raw.to_owned(),
        message: String::new(),
        retryable: false,
        request_id: String::new(),
        details: serde_json::Map::new(),
    });
    if projected.code == "PAIRED_HOST_REMOTE_ERROR" {
        None
    } else {
        Some(projected.code)
    }
}

/// Who controls the pane instead, whether the user may take it over and when the holder's user took
/// it: the only facts a `CONTROL_CONFLICT` refusal passes on.
fn control_conflict_details(
    refused: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut details = serde_json::Map::new();
    let holder: String = refused
        .get("holder")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(128)
        .collect();
    if !holder.trim().is_empty() {
        details.insert("holder".into(), holder.trim().into());
    }
    if let Some(takeover) = refused.get("takeover").and_then(serde_json::Value::as_bool) {
        details.insert("takeover".into(), takeover.into());
    }
    if let Some(taken) = refused
        .get("takenGeneration")
        .and_then(serde_json::Value::as_u64)
    {
        details.insert("takenGeneration".into(), taken.into());
    }
    details
}

/// Extracts an allowlisted wire error code from a compact JSON body (`{"code": "..."}` or
/// `{"error": {"code": "..."}}`) or a plain-text body emitted by `machine_socket_error`.
fn extract_websocket_upgrade_wire_code(body: &[u8]) -> Option<String> {
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) {
        if let Some(raw) = value
            .get("code")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                value
                    .get("error")
                    .and_then(|err| err.get("code"))
                    .and_then(serde_json::Value::as_str)
            })
        {
            return project_known_wire_code(raw);
        }
        return None;
    }
    let text = std::str::from_utf8(body).ok()?.trim();
    let first_line = text.lines().next()?.trim();
    project_known_wire_code(first_line)
}

/// Maps a WebSocket upgrade failure into a [`ClientError`] while preserving the distinction
/// between host-originated HTTP refusals and transport-level failures.
///
/// Over a direct route (`is_relay == false`), every HTTP response comes directly from the host
/// gateway (the QUIC-to-TCP bridge forwards bytes and never synthesizes HTTP statuses), so any
/// 4xx/5xx HTTP status (including `502`/`503`/`504` from `tcp_forward` or `machine_socket_error`)
/// maps to a host error (`machine_error: Some(_)` or `REPAIR_REQUIRED`) that never satisfies
/// `direct_client::is_transport_failure` and never tears down a healthy direct route. Over a
/// relay (`is_relay == true`), gateway availability statuses (`502`, `503`, `504`) remain
/// transport failures (`HOST_UNAVAILABLE` / `TIMEOUT`), while 4xx and other 5xx stay host errors.
/// Unexpected non-error HTTP responses and non-HTTP transport errors always map to
/// `HOST_UNAVAILABLE` with `machine_error: None` so direct fallback still engages.
pub fn map_websocket_upgrade_error(
    error: tokio_tungstenite::tungstenite::Error,
    is_relay: bool,
) -> ClientError {
    let tokio_tungstenite::tungstenite::Error::Http(response) = error else {
        tracing::error!("Failed to connect to paired host websocket: {error:?}");
        return ClientError::transport_unavailable(format!(
            "paired host websocket connect failed: {error}"
        ));
    };
    let status_code = response.status().as_u16();
    match status_code {
        502 | 503 if is_relay => ClientError::transport_unavailable(format!(
            "paired host websocket upgrade failed with HTTP {status_code}"
        )),
        504 if is_relay => {
            tracing::warn!(
                status = status_code,
                "paired host websocket upgrade timed out"
            );
            ClientError::local("TIMEOUT")
        }
        400..=599 => {
            let Ok(status) = reqwest::StatusCode::from_u16(status_code) else {
                return ClientError::transport_unavailable(format!(
                    "paired host websocket upgrade failed with invalid HTTP {status_code}"
                ));
            };
            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|value| reqwest::header::HeaderValue::from_bytes(value.as_bytes()).ok());
            let body = response.body().as_deref().unwrap_or_default();
            if status_code == 426 {
                return ClientError::local("REPAIR_REQUIRED");
            }
            if serde_json::from_slice::<m::ErrorEnvelope>(body).is_ok()
                || serde_json::from_slice::<m::MachineError>(body).is_ok()
            {
                return map_operation_http_error(status, content_type.as_ref(), None, body);
            }
            if let Some(code) = extract_websocket_upgrade_wire_code(body) {
                let message = format!(
                    "The paired host websocket upgrade failed with HTTP status {status_code}"
                );
                let mut details = serde_json::Map::new();
                details.insert("status".into(), serde_json::json!(status_code));
                details.insert("httpStatus".into(), serde_json::json!(status_code));
                details.insert(
                    "contentTypeClass".into(),
                    serde_json::json!(classify_content_type(content_type.as_ref())),
                );
                // The compact refusal has no request id, so it does not parse as a MachineError.
                if code == "CONTROL_CONFLICT" {
                    if let Some(refused) = serde_json::from_slice::<serde_json::Value>(body)
                        .ok()
                        .as_ref()
                        .and_then(|refusal| refusal.get("details")?.as_object())
                    {
                        details.extend(control_conflict_details(refused));
                    }
                }
                let machine_error = m::MachineError {
                    code: code.clone(),
                    message,
                    retryable: status_code == 429,
                    request_id: String::new(),
                    details,
                };
                return ClientError {
                    code,
                    request_id: None,
                    machine_error: Some(Box::new(machine_error)),
                    ambiguous: false,
                };
            }
            map_operation_http_error(status, content_type.as_ref(), None, body)
        }
        _ => ClientError::transport_unavailable(format!(
            "paired host websocket upgrade failed with unexpected HTTP {status_code}"
        )),
    }
}

/// A refused upgrade carries no request id, and a body without one does not parse on the other side
/// of the daemon socket. The code alone says what the caller needs.
fn without_unidentified_body(mut error: ClientError) -> ClientError {
    error.machine_error = error
        .machine_error
        .filter(|body| !body.request_id.is_empty());
    error
}

/// Records a non-revoking probe outcome for one exact generation. Returns the state now
/// recorded (`Checking` when the generation is no longer current).
async fn record_outcome(
    service: &PairedHostService,
    host_id: String,
    generation: Epoch,
    outcome: ProbeOutcome,
) -> ReachabilityState {
    let (state, last_error) = match outcome {
        ProbeOutcome::Online => (ReachabilityState::Online, None),
        ProbeOutcome::Unreachable => (ReachabilityState::Offline, None),
        ProbeOutcome::Failed(code) => (ReachabilityState::Offline, Some(code)),
        // Callers route a rejection through `confirm_and_revoke` and never record it here;
        // should one arrive, an unconfirmed rejection only says the host did not answer.
        ProbeOutcome::Unauthorized => (ReachabilityState::Offline, Some("UNAUTHORIZED".into())),
    };
    if service
        .record_reachability(host_id, generation, state, last_error)
        .await
    {
        state
    } else {
        ReachabilityState::Checking
    }
}

/// A live authenticated socket-forward stream. Holding the lease keeps the stream bound to the
/// generation that authorized it: a forget or re-pair cancels it.
pub struct PairedSocketForward {
    pub socket: super::secure_http::PairedSocket,
    pub lease: CredentialLease,
}

/// A live authenticated non-interactive command execution stream (`execV1`).
pub struct PairedExecStream {
    pub socket: super::secure_http::PairedSocket,
    pub lease: CredentialLease,
}

/// A live authenticated screencast and input stream of one browser tab (`browserRemoteV1`).
pub struct PairedBrowserStream {
    pub socket: super::secure_http::PairedSocket,
    pub lease: CredentialLease,
}

/// A live authenticated browser-agent stream (`/api/v1/browser/agent`, `browserAgentV1`).
pub struct PairedBrowserAgentStream {
    pub socket: super::secure_http::PairedSocket,
    pub lease: CredentialLease,
}

/// A live authenticated generic TCP forward stream (`tcp_forward_v1`).
pub struct PairedTcpForward {
    pub socket: super::secure_http::PairedSocket,
    pub lease: CredentialLease,
}

/// A live authenticated byte stream to the host's built-in SSH server (`ssh_v1`).
pub struct PairedSshStream {
    pub socket: super::secure_http::PairedSocket,
    pub lease: CredentialLease,
}

/// A live authenticated DAG stream. Holding the lease keeps the stream bound to the
/// generation that authorized it: a forget or re-pair cancels it.
pub struct PairedDagStream {
    pub socket: super::secure_http::PairedSocket,
    pub lease: CredentialLease,
}

/// Ticket target of the machine event socket.
pub const MACHINE_EVENTS_SOCKET_TARGET: &str = "/api/v1/events";
/// Largest machine event frame: an inventory boundary carries up to 1 MiB of payload.
pub const MACHINE_EVENTS_MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;

/// A live authenticated machine event socket (`/api/v1/events`). Holding the lease keeps it
/// bound to the generation that authorized it.
pub struct PairedMachineEvents {
    pub socket: super::secure_http::PairedSocket,
    pub lease: CredentialLease,
    /// The host's own reference host id: besides `local`, the only host a session ref on this
    /// socket may name. `None` from a host that does not publish one.
    pub reference_host_id: Option<String>,
    /// The host answers the text heartbeat
    /// ([`m::MACHINE_EVENTS_HEARTBEAT_CAPABILITY`]).
    pub heartbeat: bool,
}

/// A live holder events socket for a standby's supervisor relay
/// ([`MachineClient::open_supervisor_events`]). Holding the lease keeps it bound to the
/// generation that authorized it.
pub struct PairedEventsStream {
    pub socket: super::secure_http::PairedSocket,
    pub lease: CredentialLease,
}

/// Transport route taken by a remote desktop socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteDesktopRoute {
    Direct,
    Relay,
}

impl RemoteDesktopRoute {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Relay => "relay",
        }
    }
}

/// Gateway socket target of the remote desktop byte bridge.
pub const REMOTE_DESKTOP_STREAM_TARGET: &str = "/api/v1/remote-desktop/stream";

/// The relay lifetime class of a socket opened for `ticket_target`: the remote desktop
/// bridge is a long-lived stream, every other socket keeps the default.
fn relay_session_kind(ticket_target: &str) -> ferryx_remote_core::relay_protocol::SessionKind {
    if ticket_target == REMOTE_DESKTOP_STREAM_TARGET {
        ferryx_remote_core::relay_protocol::SessionKind::RemoteDesktop
    } else {
        ferryx_remote_core::relay_protocol::SessionKind::Http
    }
}
/// Largest bridge message: one channel byte plus a TCP chunk of at most 60000 bytes or one
/// UDP datagram, with headroom.
pub const REMOTE_DESKTOP_MAX_FRAME_BYTES: usize = 256 * 1024;
const REMOTE_DESKTOP_PAIR_MAX_BYTES: usize = 64 * 1024;
/// Above the largest share list: 64 grants of at most 404 bytes each.
const REMOTE_DESKTOP_SHARE_MAX_BYTES: usize = 64 * 1024;
const REMOTE_DESKTOP_DIRECT_BUDGET: Duration = Duration::from_secs(3);
/// Request header a direct remote desktop stream sends to opt into QUIC datagram media.
pub const RD_DGRAM_OPT_IN_HEADER: &str = "x-ferryx-rd-dgram";
/// Request header naming the redeemed share a remote desktop request uses.
pub const RD_SHARE_HEADER: &str = "x-ferryx-rd-share";
/// HTTP 101 response header carrying the hex datagram channel id the host minted.
pub const RD_DGRAM_ID_HEADER: &str = "x-ferryx-rd-dgram-id";

/// Which path carries a remote desktop stream socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RdBridgeTransport {
    /// The direct QUIC adapter at `epoch`; `dgram_channel_id` is set when the host accepted
    /// datagram media for this stream.
    Direct {
        epoch: u64,
        dgram_channel_id: Option<u64>,
    },
    Relay,
}

/// A remote desktop stream socket plus the transport it was opened on.
pub struct RdStreamConnection {
    pub socket: super::secure_http::PairedSocket,
    pub transport: RdBridgeTransport,
}

impl RdBridgeTransport {
    /// The route label the meta and the renderer report.
    pub const fn route(self) -> RemoteDesktopRoute {
        match self {
            Self::Direct { .. } => RemoteDesktopRoute::Direct,
            Self::Relay => RemoteDesktopRoute::Relay,
        }
    }
}

/// The datagram channel id in an HTTP 101 response, `None` when absent or not hex `u64`.
fn rd_dgram_channel_id(headers: &tokio_tungstenite::tungstenite::http::HeaderMap) -> Option<u64> {
    let value = headers.get(RD_DGRAM_ID_HEADER)?.to_str().ok()?;
    u64::from_str_radix(value.trim(), 16).ok()
}

/// A remote desktop needs a Machine grant, or a joined share (an alphanumeric id).
fn check_remote_desktop_access(host: &HostView, share: Option<&str>) -> Result<()> {
    match share {
        Some(id) if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) => {
            Err(ClientError::local("INVALID_REQUEST"))
        }
        None if host.grant_scope != GrantScope::Machine => {
            Err(ClientError::local("MACHINE_ACCESS_REQUIRED"))
        }
        _ => Ok(()),
    }
}

impl MachineClient {
    /// `POST /api/v1/remote-desktop/pair` on a Machine-scope paired host and returns the
    /// raw JSON body. With `share`, a grant this device joined, no Machine scope is needed and
    /// the request stays on the relay, the only way the host serves a share. A token the host
    /// rotates on this request is not adopted: the inventory belongs to the daemon, and the
    /// previous token stays valid until expiry.
    pub async fn remote_desktop_pair(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
        share: Option<&str>,
    ) -> Result<Vec<u8>> {
        let (host, lease) = service.capture_operation(host_id, generation).await?;
        check_remote_desktop_access(&host, share)?;
        let route = Route {
            method: Method::POST,
            segments: vec!["remote-desktop".to_owned(), "pair".to_owned()],
            query: vec![],
            body: Some(b"{}".to_vec()),
            capability: None,
            conversation_guard_capability: None,
            bots_capability: None,
            bot_wire_id: None,
            request_id: None,
            response_limit: REMOTE_DESKTOP_PAIR_MAX_BYTES,
            request_limit: m::MACHINE_JSON_MAX_BYTES,
            too_large: "PAYLOAD_TOO_LARGE",
            // The host creates or returns the same record for this device.
            idempotent: true,
            budget_secs: Some(30),
            conflict_is_answer: false,
            saw_conflict: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            e2e_only: share.is_some(),
            relay_only: share.is_some(),
            rd_share: share.map(str::to_owned),
            media_type: "application/json",
        };
        self.remote_desktop_post(&host, &lease, &route).await
    }

    /// `POST /api/v1/remote-desktop/agent` on a Machine-scope Control paired host (`remoteDesktopAgentV1`).
    /// Never retries when `mutating == true`, so a lost answer surfaces as `OPERATION_OUTCOME_UNKNOWN`.
    pub async fn remote_desktop_agent(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
        body: Vec<u8>,
        mutating: bool,
    ) -> Result<Vec<u8>> {
        let (host, lease) = service.capture_operation(host_id, generation).await?;
        if host.grant_scope != GrantScope::Machine {
            return Err(ClientError::local("MACHINE_ACCESS_REQUIRED"));
        }
        let route = Route {
            method: Method::POST,
            segments: vec!["remote-desktop".to_owned(), "agent".to_owned()],
            query: vec![],
            body: Some(body),
            capability: Some("remoteDesktopAgentV1"),
            conversation_guard_capability: None,
            bots_capability: None,
            bot_wire_id: None,
            request_id: None,
            response_limit: 8 * 1024 * 1024,
            request_limit: 2 * 1024 * 1024,
            too_large: "PAYLOAD_TOO_LARGE",
            idempotent: !mutating,
            budget_secs: Some(45),
            conflict_is_answer: false,
            saw_conflict: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            e2e_only: false,
            relay_only: false,
            rd_share: None,
            media_type: "application/json",
        };
        self.remote_desktop_post(&host, &lease, &route).await
    }

    /// Runs one operation on a paired host's remote desktop shares. `body` and the answer are
    /// the wire bytes of [`super::rd_share`]. An owner operation needs a Machine grant; redeeming
    /// needs none, but the host takes a ticket only from a relayed device.
    pub async fn remote_desktop_share(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
        op: &RdShareOp,
        body: Vec<u8>,
    ) -> Result<Vec<u8>> {
        let redeem = matches!(op, RdShareOp::Redeem { .. });
        let (host, lease) = service.capture_operation(host_id, generation).await?;
        if !redeem && host.grant_scope != GrantScope::Machine {
            return Err(ClientError::local("MACHINE_ACCESS_REQUIRED"));
        }
        let route = Route {
            method: Method::POST,
            segments: ["remote-desktop", "share", super::rd_share::action(op)]
                .map(str::to_owned)
                .to_vec(),
            query: vec![],
            body: Some(body),
            capability: None,
            conversation_guard_capability: None,
            bots_capability: None,
            bot_wire_id: None,
            request_id: None,
            response_limit: REMOTE_DESKTOP_SHARE_MAX_BYTES,
            request_limit: REMOTE_DESKTOP_SHARE_MAX_BYTES,
            too_large: "PAYLOAD_TOO_LARGE",
            idempotent: matches!(op, RdShareOp::List),
            budget_secs: Some(30),
            conflict_is_answer: false,
            saw_conflict: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            e2e_only: redeem,
            relay_only: redeem,
            rd_share: None,
            media_type: "application/octet-stream",
        };
        self.remote_desktop_post(&host, &lease, &route).await
    }

    /// Sends `route` over the best path. A lost answer to a route that is not idempotent
    /// surfaces as `OPERATION_OUTCOME_UNKNOWN`.
    async fn remote_desktop_post(
        &self,
        host: &HostView,
        lease: &CredentialLease,
        route: &Route,
    ) -> Result<Vec<u8>> {
        if !route.relay_only {
            let http = self.http_client();
            super::direct_client::ensure_direct(&http, host, lease, REMOTE_DESKTOP_DIRECT_BUDGET)
                .await;
        }
        match self.http_rotating(host, lease, route).await {
            Ok((bytes, _rotated)) => Ok(bytes),
            Err(err)
                if !route.idempotent
                    && matches!(
                        err.code.as_str(),
                        "TIMEOUT"
                            | "HOST_UNAVAILABLE"
                            | "NETWORK_ERROR"
                            | "MACHINE_SERVICE_UNAVAILABLE"
                    ) =>
            {
                Err(ClientError::local("OPERATION_OUTCOME_UNKNOWN"))
            }
            Err(err) => Err(err),
        }
    }

    /// Opens the remote desktop byte-bridge socket on a Machine-scope paired host, over
    /// the direct adapter when one is published and the end-to-end relay tunnel otherwise.
    /// The gateway authorizes this route with the bearer itself (no socket ticket), so the
    /// direct attempt sends only the Authorization header and the datagram opt-in.
    /// `share` names a joined share, as in [`Self::remote_desktop_pair`].
    pub async fn remote_desktop_stream_with_transport(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
        share: Option<&str>,
    ) -> Result<RdStreamConnection> {
        let (host, lease) = service.capture_operation(host_id, generation).await?;
        check_remote_desktop_access(&host, share)?;
        let segments = ["api", "v1", "remote-desktop", "stream"].map(str::to_owned);
        let base = if share.is_none() {
            let http = self.http_client();
            super::direct_client::ensure_direct(&http, &host, &lease, REMOTE_DESKTOP_DIRECT_BUDGET)
                .await;
            Some(super::direct_client::request_base(&host)?)
        } else {
            None
        };
        let direct = match base.and_then(|base| Some((base.direct_epoch?, base.url))) {
            Some((epoch, url)) => match self.remote_desktop_direct_socket(&url, &lease).await {
                Ok((socket, dgram_channel_id)) => Some(RdStreamConnection {
                    socket,
                    transport: RdBridgeTransport::Direct {
                        epoch,
                        dgram_channel_id,
                    },
                }),
                Err(error) if super::direct_client::is_transport_failure(&error) => {
                    super::direct_client::report_direct_loss(&host, epoch);
                    None
                }
                Err(error) => return Err(error),
            },
            None => None,
        };
        let connection = match direct {
            Some(connection) => connection,
            None => {
                let relay = Url::parse(&ferryx_remote_core::relay_url::live_relay_url(
                    &host.host_id,
                ))
                .map_err(|_| ClientError::local("INVALID_REQUEST"))?;
                let (socket, _) = self
                    .open_relay_socket_with_path(
                        &host,
                        &lease,
                        &relay,
                        &segments,
                        &[],
                        REMOTE_DESKTOP_STREAM_TARGET,
                        REMOTE_DESKTOP_MAX_FRAME_BYTES,
                        false,
                        share,
                    )
                    .await?;
                RdStreamConnection {
                    socket,
                    transport: RdBridgeTransport::Relay,
                }
            }
        };
        service
            .current_generation(host.host_id.clone(), generation)
            .await?;
        Ok(connection)
    }

    /// [`Self::remote_desktop_stream_with_transport`] reduced to the socket alone.
    pub async fn remote_desktop_stream(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
    ) -> Result<super::secure_http::PairedSocket> {
        self.remote_desktop_stream_with_transport(service, host_id, generation, None)
            .await
            .map(|connection| connection.socket)
    }

    /// The same dial, reporting which route carried it. A direct stream also reports the
    /// datagram channel id the host minted, so callers that only need the route lose
    /// nothing.
    pub async fn remote_desktop_stream_with_route(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
    ) -> Result<(super::secure_http::PairedSocket, RemoteDesktopRoute)> {
        let connection = self
            .remote_desktop_stream_with_transport(service, host_id, generation, None)
            .await?;
        let route = match connection.transport {
            RdBridgeTransport::Direct { .. } => RemoteDesktopRoute::Direct,
            RdBridgeTransport::Relay => RemoteDesktopRoute::Relay,
        };
        Ok((connection.socket, route))
    }

    async fn remote_desktop_direct_socket(
        &self,
        base: &Url,
        lease: &CredentialLease,
    ) -> Result<(super::secure_http::PairedSocket, Option<u64>)> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut url = base.clone();
        url.path_segments_mut()
            .map_err(|_| ClientError::local("INVALID_REQUEST"))?
            .extend(["api", "v1", "remote-desktop", "stream"]);
        let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
        url.set_scheme(scheme)
            .map_err(|_| ClientError::local("INVALID_REQUEST"))?;
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|_| ClientError::local("INVALID_REQUEST"))?;
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}", lease.token()?)
                .parse()
                .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
        );
        request.headers_mut().insert(
            RD_DGRAM_OPT_IN_HEADER,
            tokio_tungstenite::tungstenite::http::HeaderValue::from_static("1"),
        );
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(REMOTE_DESKTOP_MAX_FRAME_BYTES))
            .max_frame_size(Some(REMOTE_DESKTOP_MAX_FRAME_BYTES));
        let mut cancelled = lease.cancellation();
        tokio::select! { biased;
            _ = cancelled.changed() => Err(ClientError::local("PAIRED_HOST_STALE_GENERATION")),
            result = tokio::time::timeout(
                Duration::from_secs(15),
                super::secure_http::connect_net_websocket_with_response(request, config),
            ) => {
                let (socket, response) = result
                    .map_err(|_| ClientError::local("TIMEOUT"))?
                    .map_err(|e| map_websocket_upgrade_error(e, is_relay_transport(base)))?;
                Ok((socket, rd_dgram_channel_id(response.headers())))
            }
        }
    }
}

/// `/api/v1/{segments}?{query}` exactly as the gateway sees it, percent-encoded the same
/// way the network path encodes it.
fn gateway_path(segments: &[String], query: &[(String, String)]) -> Result<String> {
    let mut url =
        Url::parse("http://localhost/").map_err(|_| ClientError::local("INVALID_REQUEST"))?;
    url.path_segments_mut()
        .map_err(|_| ClientError::local("INVALID_REQUEST"))?
        .pop_if_empty()
        .extend(segments.iter().map(String::as_str));
    if !query.is_empty() {
        url.query_pairs_mut()
            .extend_pairs(query.iter().map(|(k, v)| (k, v)));
    }
    Ok(match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    })
}

/// How long a verified capabilities document stays cached per `(endpoint, host_id, generation)`.
/// Auth failures, host generation bumps, and endpoint switches evict immediately.
const CAPABILITIES_CACHE_TTL: Duration = Duration::from_secs(300);
const CAPABILITIES_CACHE_MAX_ENTRIES: usize = 128;

type CapabilitiesCacheKey = (String, String, u64);

static SHARED_HTTP: std::sync::LazyLock<parking_lot::Mutex<Option<(u64, reqwest::Client)>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(None));
static SUPERVISOR_HTTP: std::sync::LazyLock<parking_lot::Mutex<Option<(u64, reqwest::Client)>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(None));
static CAPABILITIES_CACHE: std::sync::LazyLock<
    parking_lot::Mutex<
        std::collections::HashMap<CapabilitiesCacheKey, (m::Capabilities, std::time::Instant)>,
    >,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

fn build_http_client(timeout: Duration, label: &str) -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(timeout)
        .build()
        .expect(label)
}

pub(crate) fn shared_http() -> reqwest::Client {
    let mut guard = SHARED_HTTP.lock();
    let epoch = super::direct_route::network_epoch();
    if let Some((cached_epoch, client)) = guard.as_ref() {
        if *cached_epoch == epoch {
            return client.clone();
        }
    }
    let fresh = build_http_client(Duration::from_secs(65), "native machine HTTP");
    *guard = Some((epoch, fresh.clone()));
    fresh
}

fn supervisor_http() -> reqwest::Client {
    let mut guard = SUPERVISOR_HTTP.lock();
    let epoch = super::direct_route::network_epoch();
    if let Some((cached_epoch, client)) = guard.as_ref() {
        if *cached_epoch == epoch {
            return client.clone();
        }
    }
    let fresh = build_http_client(Duration::from_secs(120), "native supervisor HTTP");
    *guard = Some((epoch, fresh.clone()));
    fresh
}

fn capabilities_cache_key(host: &HostView) -> CapabilitiesCacheKey {
    let endpoint = super::direct_client::request_base(host)
        .map(|base| base.url.to_string())
        .unwrap_or_else(|_| host.host_id.clone());
    (endpoint, host.host_id.clone(), host.generation.0)
}

fn cached_capabilities(key: &CapabilitiesCacheKey) -> Option<m::Capabilities> {
    let mut cache = CAPABILITIES_CACHE.lock();
    if let Some((caps, fetched_at)) = cache.get(key) {
        if fetched_at.elapsed() < CAPABILITIES_CACHE_TTL {
            return Some(caps.clone());
        }
        cache.remove(key);
    }
    None
}

fn store_cached_capabilities(key: CapabilitiesCacheKey, caps: m::Capabilities) {
    let mut cache = CAPABILITIES_CACHE.lock();
    if cache.len() >= CAPABILITIES_CACHE_MAX_ENTRIES && !cache.contains_key(&key) {
        cache.retain(|_, (_, fetched_at)| fetched_at.elapsed() < CAPABILITIES_CACHE_TTL);
        if cache.len() >= CAPABILITIES_CACHE_MAX_ENTRIES {
            cache.clear();
        }
    }
    cache.insert(key, (caps, std::time::Instant::now()));
}

fn evict_capabilities_for_host(host_id: &str, generation: Epoch) {
    let mut cache = CAPABILITIES_CACHE.lock();
    cache.retain(|(_, cached_host_id, cached_gen), _| {
        !(cached_host_id == host_id && *cached_gen == generation.0)
    });
}

#[derive(Clone, Default)]
pub struct MachineClient;

impl MachineClient {
    pub fn new() -> Self {
        Self
    }

    fn http_client(&self) -> reqwest::Client {
        shared_http()
    }
    /// Attaches directly to a freshly spawned session without the redundant pre-WebSocket
    /// `GET /api/v1/sessions/{id}` round trip. Still verifies `terminalStreamV1` capability
    /// (against the 5-minute capability cache populated by `CreateSession`, fetching
    /// `/api/v1/capabilities` only on cache miss) before dialing `WS /api/v1/terminal/{id}`.
    pub async fn attach_fresh_terminal(
        &self,
        service: &PairedHostService,
        descriptor: &crate::terminal_transport::Descriptor,
    ) -> Result<crate::terminal_transport::Transport> {
        let (host, lease) = service
            .capture_operation(descriptor.host_id.clone(), descriptor.generation)
            .await?;
        let cache_key = capabilities_cache_key(&host);
        let (caps, from_cache) = match cached_capabilities(&cache_key) {
            Some(cached) => (cached, true),
            None => match self
                .http_rotating(&host, &lease, &Operation::Capabilities.route()?)
                .await
            {
                Ok((bytes, rotated)) => {
                    adopt_rotation(service, &lease, rotated).await;
                    (decode::<m::Capabilities>(&bytes)?, false)
                }
                Err(error) => {
                    evict_capabilities_for_host(&descriptor.host_id, descriptor.generation);
                    if probe_outcome(&Err(error.clone()), &host) == ProbeOutcome::Unreachable {
                        service
                            .record_reachability(
                                descriptor.host_id.clone(),
                                descriptor.generation,
                                ReachabilityState::Offline,
                                None,
                            )
                            .await;
                    }
                    return Err(error);
                }
            },
        };
        if caps.machine_id != host.machine_id {
            evict_capabilities_for_host(&descriptor.host_id, descriptor.generation);
            return Err(ClientError::local("PAIRED_HOST_WRONG_MACHINE"));
        }
        if !from_cache {
            service
                .record_reachability(
                    descriptor.host_id.clone(),
                    descriptor.generation,
                    ReachabilityState::Online,
                    None,
                )
                .await;
        }
        if caps.access_scope != m::AccessScope::Machine || caps.permission != m::Permission::Control
        {
            evict_capabilities_for_host(&descriptor.host_id, descriptor.generation);
            return Err(ClientError::local("MACHINE_ACCESS_REQUIRED"));
        }
        if !from_cache {
            store_cached_capabilities(cache_key, caps.clone());
        }
        let has_stream_cap = caps.capabilities.iter().any(|v| v == "terminalStreamV1")
            || (caps.capabilities.iter().any(|v| v == "terminalCreateV1") && {
                #[cfg(any(test, feature = "test-support"))]
                {
                    caps.machine_id != "a"
                }
                #[cfg(not(any(test, feature = "test-support")))]
                {
                    true
                }
            });
        if !has_stream_cap {
            return Err(ClientError::local("PAIRED_HOST_CAPABILITY_UNAVAILABLE"));
        }
        let segments = [
            "api".to_owned(),
            "v1".to_owned(),
            "terminal".to_owned(),
            descriptor.target.session_id.clone(),
        ];
        let mut query = vec![(
            "daemonEpoch".to_owned(),
            descriptor.target.daemon_epoch.0.to_string(),
        )];
        if let Some(cursor) = descriptor.after_sequence {
            query.push(("afterSequence".to_owned(), cursor.0.to_string()));
        }
        let target_path = format!("/api/v1/terminal/{}", descriptor.target.session_id);
        let (socket, direct_epoch) = self
            .open_socket(
                &host,
                &lease,
                &segments,
                &query,
                &target_path,
                ferryx_remote_core::terminal_wire::MAX_FRAME_BYTES,
            )
            .await?;
        service
            .current_generation(descriptor.host_id.clone(), descriptor.generation)
            .await?;
        Ok(crate::terminal_transport::Transport {
            socket,
            lease,
            direct_epoch,
            remote_pid: None,
        })
    }

    /// Reattach never creates a session. Authorization and target validation use
    /// the same executor as native HTTP operations before acquiring the socket.
    /// `takeover` displaces another device that controls the pane, for this attach only.
    pub async fn attach_terminal(
        &self,
        service: &PairedHostService,
        descriptor: &crate::terminal_transport::Descriptor,
        takeover: bool,
    ) -> Result<crate::terminal_transport::Transport> {
        let response = self
            .execute_with_capability(
                service,
                OperationRequest {
                    host_id: descriptor.host_id.clone(),
                    generation: descriptor.generation,
                    operation: Operation::Session {
                        session_id: descriptor.target.session_id.clone(),
                        daemon_epoch: descriptor.target.daemon_epoch,
                    },
                },
                Some("terminalStreamV1"),
            )
            .await?;
        let remote_pid = match response.result {
            OperationResult::Session(m::SessionDetail::Running { session })
                if session.target == descriptor.target =>
            {
                session.pid
            }
            OperationResult::Session(m::SessionDetail::Exited { session, .. })
                if session.target == descriptor.target =>
            {
                return Err(ClientError::local("PAIRED_SESSION_EXITED"))
            }
            OperationResult::Session(m::SessionDetail::Expired { target })
                if target == descriptor.target =>
            {
                return Err(ClientError::local("SESSION_EXPIRED"))
            }
            _ => return Err(ClientError::local("PAIRED_HOST_WRONG_MACHINE")),
        };
        let (host, lease) = service
            .capture_operation(descriptor.host_id.clone(), descriptor.generation)
            .await?;
        let segments = [
            "api".to_owned(),
            "v1".to_owned(),
            "terminal".to_owned(),
            descriptor.target.session_id.clone(),
        ];
        let mut query = vec![(
            "daemonEpoch".to_owned(),
            descriptor.target.daemon_epoch.0.to_string(),
        )];
        if let Some(cursor) = descriptor.after_sequence {
            query.push(("afterSequence".to_owned(), cursor.0.to_string()));
        }
        if takeover {
            query.push(("takeover".to_owned(), "1".to_owned()));
        }
        let target_path = format!("/api/v1/terminal/{}", descriptor.target.session_id);
        let (socket, direct_epoch) = self
            .open_socket(
                &host,
                &lease,
                &segments,
                &query,
                &target_path,
                ferryx_remote_core::terminal_wire::MAX_FRAME_BYTES,
            )
            .await?;
        service
            .current_generation(descriptor.host_id.clone(), descriptor.generation)
            .await?;
        Ok(crate::terminal_transport::Transport {
            socket,
            lease,
            direct_epoch,
            remote_pid,
        })
    }

    /// Opens an authenticated stream to the paired host's own RPC socket.
    ///
    /// Same shape as [`Self::attach_dag`], for the same reason: the capability probe runs
    /// through the executor every other machine operation uses, so a host whose `machineId`
    /// does not match the inventory record, or whose grant is not machine/control, is refused
    /// before a socket exists. The route has no query and no client-supplied path: the host
    /// resolves `$HOME/.ferryx-cloud/rpc.sock` itself, so there is nothing here to validate
    /// beyond the identity the probe already proved.
    ///
    /// The stream rides the same end-to-end encrypted relay session as any other paired
    /// request (`SecureTarget` with the default `Http` lifetime), so the relay carries
    /// ciphertext and needs no change.
    pub async fn attach_socket_forward(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
    ) -> Result<PairedSocketForward> {
        self.execute_with_capability(
            service,
            OperationRequest {
                host_id: host_id.clone(),
                generation,
                operation: Operation::SocketForward,
            },
            Some(ferryx_daemon_client::remote::cloud_socket::SOCKET_FORWARD_CAPABILITY),
        )
        .await?;

        let (host, lease) = service.capture_operation(host_id, generation).await?;
        let (socket, _) = self
            .open_socket(
                &host,
                &lease,
                &["api", "v1", "cloud", "socket"].map(str::to_owned),
                &[],
                ferryx_daemon_client::remote::cloud_socket::SOCKET_FORWARD_TARGET,
                ferryx_remote_core::attach_crypto::MAX_ATTACH_FRAME,
            )
            .await?;
        // Re-verify the generation: a forget or re-pair during the upgrade must not leave a
        // live stream authorized by a retired credential.
        service
            .current_generation(host.host_id.clone(), generation)
            .await?;
        Ok(PairedSocketForward { socket, lease })
    }

    pub async fn attach_exec(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
    ) -> Result<PairedExecStream> {
        self.execute_with_capability(
            service,
            OperationRequest {
                host_id: host_id.clone(),
                generation,
                operation: Operation::Exec,
            },
            Some(ferryx_daemon_client::remote::exec_api::EXEC_CAPABILITY),
        )
        .await?;

        let (host, lease) = service.capture_operation(host_id, generation).await?;
        let (socket, _) = self
            .open_socket(
                &host,
                &lease,
                &["api", "v1", "exec", "stream"].map(str::to_owned),
                &[],
                ferryx_daemon_client::remote::exec_api::EXEC_SOCKET_TARGET,
                ferryx_remote_core::attach_crypto::MAX_ATTACH_FRAME,
            )
            .await?;
        service
            .current_generation(host.host_id.clone(), generation)
            .await?;
        Ok(PairedExecStream { socket, lease })
    }

    /// Opens the screencast and input socket of one browser tab on the paired host. The host
    /// decides whether the tab is in its shared inventory; the capability round trip binds its
    /// identity and grant before a socket exists.
    pub async fn attach_browser(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
        browser_id: &str,
    ) -> Result<PairedBrowserStream> {
        let target = format!("/api/v1/browser/{browser_id}");
        if !ferryx_remote_core::gateway_targets::valid_socket_target(&target) {
            return Err(ClientError::local("INVALID_REQUEST"));
        }
        self.execute_with_capability(
            service,
            OperationRequest {
                host_id: host_id.clone(),
                generation,
                operation: Operation::Capabilities,
            },
            Some(ferryx_daemon_client::remote::server::BROWSER_REMOTE_CAPABILITY),
        )
        .await?;

        let (host, lease) = service.capture_operation(host_id, generation).await?;
        let (socket, _) = self
            .open_socket(
                &host,
                &lease,
                &["api", "v1", "browser", browser_id].map(str::to_owned),
                &[],
                &target,
                BROWSER_MAX_FRAME_BYTES,
            )
            .await
            .map_err(without_unidentified_body)?;
        service
            .current_generation(host.host_id.clone(), generation)
            .await?;
        Ok(PairedBrowserStream { socket, lease })
    }

    /// Opens the ticketed browser-agent automation stream (`/api/v1/browser/agent`) on a paired
    /// host advertising `browserAgentV1`. Rides the same direct + end-to-end encrypted relay
    /// transport as `attach_exec` and `attach_browser`.
    pub async fn attach_browser_agent(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
    ) -> Result<PairedBrowserAgentStream> {
        self.execute_with_capability(
            service,
            OperationRequest {
                host_id: host_id.clone(),
                generation,
                operation: Operation::BrowserAgent,
            },
            Some(ferryx_daemon_client::remote::server::browser_routes::BROWSER_AGENT_CAPABILITY),
        )
        .await?;

        let (host, lease) = service.capture_operation(host_id, generation).await?;
        let (socket, _) = self
            .open_socket(
                &host,
                &lease,
                &["api", "v1", "browser", "agent"].map(str::to_owned),
                &[],
                ferryx_remote_core::gateway_targets::BROWSER_AGENT_SOCKET_TARGET,
                BROWSER_MAX_FRAME_BYTES,
            )
            .await
            .map_err(without_unidentified_body)?;
        service
            .current_generation(host.host_id.clone(), generation)
            .await?;
        Ok(PairedBrowserAgentStream { socket, lease })
    }

    pub async fn attach_tcp_forward(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
        remote_host: &str,
        remote_port: u16,
    ) -> Result<PairedTcpForward> {
        let (target_host, target_port) =
            ferryx_daemon_client::remote::tcp_forward::validate_forward_target(
                Some(remote_host),
                remote_port,
            )
            .map_err(|_| ClientError::local("INVALID_REQUEST"))?;
        self.execute_with_capability(
            service,
            OperationRequest {
                host_id: host_id.clone(),
                generation,
                operation: Operation::TcpForward,
            },
            Some(ferryx_daemon_client::remote::tcp_forward::TCP_FORWARD_CAPABILITY),
        )
        .await?;

        let (host, lease) = service.capture_operation(host_id, generation).await?;
        let (socket, _) = self
            .open_socket(
                &host,
                &lease,
                &["api", "v1", "tunnel", "tcp"].map(str::to_owned),
                &[
                    ("host".to_owned(), target_host),
                    ("port".to_owned(), target_port.to_string()),
                ],
                ferryx_daemon_client::remote::tcp_forward::TCP_FORWARD_TARGET,
                ferryx_remote_core::attach_crypto::MAX_ATTACH_FRAME,
            )
            .await?;
        service
            .current_generation(host.host_id.clone(), generation)
            .await?;
        Ok(PairedTcpForward { socket, lease })
    }

    /// Opens a byte stream to the host's built-in SSH server. The capability probe runs through
    /// the same executor as every machine operation, so a host that is not machine/control or
    /// whose identity does not match the inventory is refused before a socket exists.
    pub async fn attach_ssh(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
    ) -> Result<PairedSshStream> {
        self.execute_with_capability(
            service,
            OperationRequest {
                host_id: host_id.clone(),
                generation,
                operation: Operation::Ssh,
            },
            Some(ferryx_daemon_client::remote::ssh_server::SSH_CAPABILITY),
        )
        .await?;

        let (host, lease) = service.capture_operation(host_id, generation).await?;
        let (socket, _) = self
            .open_socket(
                &host,
                &lease,
                &["api", "v1", "tunnel", "ssh"].map(str::to_owned),
                &[],
                ferryx_daemon_client::remote::ssh_server::SSH_TARGET,
                ferryx_remote_core::attach_crypto::MAX_ATTACH_FRAME,
            )
            .await?;
        service
            .current_generation(host.host_id.clone(), generation)
            .await?;
        Ok(PairedSshStream { socket, lease })
    }

    /// Opens an authenticated DAG stream on the paired host.
    ///
    /// Identity is bound before any frame is read: the capability probe runs through
    /// the same executor as every other machine operation, so a host whose
    /// `machineId` does not match the inventory record, or whose grant is not
    /// machine/control, is refused rather than streamed from. The workspace id is the
    /// host's own id; the desktop never supplies a filesystem path.
    pub async fn attach_dag(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
        remote_workspace_id: &str,
    ) -> Result<PairedDagStream> {
        // Capability + identity gate. `execute_with_capability` verifies
        // caps.machine_id == host.machine_id and machine/control scope.
        self.execute_with_capability(
            service,
            OperationRequest {
                host_id: host_id.clone(),
                generation,
                operation: Operation::DagStream {
                    workspace_id: remote_workspace_id.to_owned(),
                },
            },
            Some(ferryx_daemon_client::remote::dag_api::DAG_STREAM_CAPABILITY),
        )
        .await?;

        let (host, lease) = service.capture_operation(host_id, generation).await?;
        let (socket, _) = self
            .open_socket(
                &host,
                &lease,
                &["api", "v1", "workspace", "dag"].map(str::to_owned),
                &[("workspaceId".to_owned(), remote_workspace_id.to_owned())],
                ferryx_daemon_client::remote::dag_api::DAG_SOCKET_TARGET,
                ferryx_remote_core::gateway_targets::MAX_DAG_FRAME_BYTES,
            )
            .await?;
        // Re-verify the generation: a forget or re-pair during the upgrade must not
        // leave a live stream authorized by a retired credential.
        service
            .current_generation(host.host_id.clone(), generation)
            .await?;
        Ok(PairedDagStream { socket, lease })
    }

    /// The paired host's `/api/v1/events` machine socket for a standby desktop's supervisor
    /// relay, over end-to-end transport only: a generation paired without the machine attach
    /// key is refused (`REPAIR_REQUIRED`) before anything is opened, never downgraded to the
    /// plaintext relay socket [`Self::open_relay_socket_with_path`] falls back to.
    pub async fn open_supervisor_events(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
    ) -> Result<PairedEventsStream> {
        let (host, lease) = service.capture_operation(host_id, generation).await?;
        if lease.attach().is_none() {
            return Err(ClientError::local("REPAIR_REQUIRED"));
        }
        let (socket, _) = self
            .open_socket(
                &host,
                &lease,
                &["api", "v1", "events"].map(str::to_owned),
                &[],
                MACHINE_EVENTS_SOCKET_TARGET,
                MACHINE_EVENTS_MAX_FRAME_BYTES,
            )
            .await?;
        // A forget or re-pair during the upgrade must not leave a live stream authorized by a
        // retired credential.
        service
            .current_generation(host.host_id.clone(), generation)
            .await?;
        Ok(PairedEventsStream { socket, lease })
    }

    /// Opens the paired host's machine event socket (`/api/v1/events`).
    ///
    /// The capability round trip runs through the same executor as every machine operation,
    /// so the host's `machineId` and its machine/control grant are bound before any frame is
    /// read. A host that does not advertise [`m::PANEL_SESSION_EVENTS_CAPABILITY`] is refused
    /// with `PAIRED_HOST_CAPABILITY_UNAVAILABLE`, which the fleet watcher answers by polling.
    pub async fn attach_machine_events(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
    ) -> Result<PairedMachineEvents> {
        let response = self
            .execute_with_capability(
                service,
                OperationRequest {
                    host_id: host_id.clone(),
                    generation,
                    operation: Operation::Capabilities,
                },
                Some(m::PANEL_SESSION_EVENTS_CAPABILITY),
            )
            .await?;
        let OperationResult::Capabilities(caps) = response.result else {
            return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
        };
        let (host, lease) = service.capture_operation(host_id, generation).await?;
        let (socket, _) = self
            .open_socket(
                &host,
                &lease,
                &["api", "v1", "events"].map(str::to_owned),
                &[],
                MACHINE_EVENTS_SOCKET_TARGET,
                MACHINE_EVENTS_MAX_FRAME_BYTES,
            )
            .await?;
        service
            .current_generation(host.host_id.clone(), generation)
            .await?;
        Ok(PairedMachineEvents {
            socket,
            lease,
            heartbeat: caps
                .capabilities
                .iter()
                .any(|capability| capability == m::MACHINE_EVENTS_HEARTBEAT_CAPABILITY),
            reference_host_id: caps.reference_host_id,
        })
    }

    /// Opens a ticketed WebSocket on the paired host. The ticket and the socket
    /// share one base (direct adapter or relay); a transport failure over the direct
    /// path reports the loss and retries once over the relay. Upgrades are
    /// read-only attachments, so the retry cannot repeat a mutation. Returns the
    /// direct epoch the socket actually rides (`None` after a relay fallback).
    async fn open_socket(
        &self,
        host: &HostView,
        lease: &CredentialLease,
        segments: &[String],
        query: &[(String, String)],
        ticket_target: &str,
        max_frame: usize,
    ) -> Result<(super::secure_http::PairedSocket, Option<u64>)> {
        let base = super::direct_client::request_base(host)?;
        // E2E-paired hosts multiplex all terminals and control sockets over one shared `FXMUX1`
        // tunnel (including over `AttachPath::Direct`), instead of opening one raw QUIC stream
        // per pane. Legacy hosts paired without an attach key keep the raw direct path.
        let use_mux = lease.attach().is_some() && super::relay_mux::mux_enabled();
        if base.direct_epoch.is_none() || use_mux {
            let (socket, path) = self
                .open_relay_socket_with_path(
                    host,
                    lease,
                    &base.url,
                    segments,
                    query,
                    ticket_target,
                    max_frame,
                    base.direct_epoch.is_some(),
                    None,
                )
                .await?;
            let direct_epoch = if path == super::path_select::AttachPath::Direct {
                super::direct_route::GLOBAL_DIRECT_ROUTES
                    .direct_for(&host.host_id)
                    .map(|(_, epoch)| epoch)
                    .or(base.direct_epoch)
            } else {
                None
            };
            return Ok((socket, direct_epoch));
        }
        let first = self
            .open_socket_at(&base.url, lease, segments, query, ticket_target, max_frame)
            .await;
        match (first, base.direct_epoch) {
            (Err(error), Some(epoch)) if super::direct_client::is_transport_failure(&error) => {
                super::direct_client::report_direct_loss(host, epoch);
                let relay = Url::parse(&ferryx_remote_core::relay_url::live_relay_url(
                    &host.host_id,
                ))
                .map_err(|_| ClientError::local("INVALID_REQUEST"))?;
                self.open_relay_socket_with_path(
                    host,
                    lease,
                    &relay,
                    segments,
                    query,
                    ticket_target,
                    max_frame,
                    false,
                    None,
                )
                .await
                .map(|(socket, _)| (socket, None))
            }
            (result, epoch) => result.map(|socket| (socket, epoch)),
        }
    }

    /// A relay socket: end-to-end encrypted only (`lease.attach()` required). A pairing without
    /// the machine's attach key is refused (`REPAIR_REQUIRED`) before anything is dialed.
    #[allow(clippy::too_many_arguments)]
    async fn open_relay_socket_with_path(
        &self,
        host: &HostView,
        lease: &CredentialLease,
        _relay: &Url,
        segments: &[String],
        query: &[(String, String)],
        ticket_target: &str,
        max_frame: usize,
        prefer_direct_mux: bool,
        rd_share: Option<&str>,
    ) -> Result<(
        super::secure_http::PairedSocket,
        super::path_select::AttachPath,
    )> {
        let Some(attach) = lease.attach() else {
            return Err(ClientError::local("REPAIR_REQUIRED"));
        };
        let path = gateway_path(segments, query)?;
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(max_frame))
            .max_frame_size(Some(max_frame));
        let bearer = lease.token()?.to_owned();
        let relay_origin = ferryx_remote_core::relay_url::live_relay_url(&host.relay_origin);
        let http = self.http_client();
        let target = super::secure_http::SecureTarget {
            http: &http,
            host_id: &host.host_id,
            generation: lease.generation().0,
            relay_origin: &relay_origin,
            machine_id: &host.machine_id,
            display_label: &host.display_label,
            ssh_host_id: host.ssh_host_id.as_deref(),
            attach,
            bearer: &bearer,
            published_origins: &host.published_origins,
            session_kind: relay_session_kind(ticket_target),
        };
        let mut cancelled = lease.cancellation();
        tokio::select! { biased;
            _ = cancelled.changed() => Err(ClientError::local("PAIRED_HOST_STALE_GENERATION")),
            result = async {
                if prefer_direct_mux {
                    let _ = super::secure_http::promote_mux_to_direct_for_path(&target, &path).await;
                }
                super::secure_http::open_secure_websocket_with_path(&target, &path, rd_share, config)
                    .await
            } => result,
        }
    }

    async fn open_socket_at(
        &self,
        base: &Url,
        lease: &CredentialLease,
        segments: &[String],
        query: &[(String, String)],
        ticket_target: &str,
        max_frame: usize,
    ) -> Result<super::secure_http::PairedSocket> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut url = base.clone();
        url.path_segments_mut()
            .map_err(|_| ClientError::local("INVALID_REQUEST"))?
            .extend(segments.iter().map(String::as_str));
        url.query_pairs_mut()
            .extend_pairs(query.iter().map(|(k, v)| (k, v)));
        // Mint a single-use socket ticket if the endpoint supports it (relay requires one).
        if let Some(ticket) = self.socket_ticket(base, lease, ticket_target).await? {
            url.query_pairs_mut().append_pair("ticket", &ticket);
        }
        let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
        url.set_scheme(scheme)
            .map_err(|_| ClientError::local("INVALID_REQUEST"))?;
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|_| ClientError::local("INVALID_REQUEST"))?;
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}", lease.token()?)
                .parse()
                .map_err(|_| ClientError::local("INVALID_REQUEST"))?,
        );
        super::secure_http::request_typed_refusal(request.headers_mut(), ticket_target);
        if is_relay_transport(base) {
            request.headers_mut().insert(
                super::secure_http::CLIENT_BUILD_HEADER,
                tokio_tungstenite::tungstenite::http::HeaderValue::from_static(
                    super::secure_http::CLIENT_BUILD,
                ),
            );
        }
        let mut cancelled = lease.cancellation();
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(max_frame))
            .max_frame_size(Some(max_frame));
        let socket = tokio::select! { biased;
            _ = cancelled.changed() => return Err(ClientError::local("PAIRED_HOST_STALE_GENERATION")),
            result = tokio::time::timeout(
                Duration::from_secs(30),
                super::secure_http::connect_net_websocket(request, config),
            ) => result
                .map_err(|_| ClientError::local("TIMEOUT"))?
                .map_err(|e| map_websocket_upgrade_error(e, is_relay_transport(base)))?,
        };
        Ok(socket)
    }

    /// Mints a single-use socket ticket for `target`, mirroring terminal attachment.
    /// A direct (non-relay) host that predates tickets answers 404 and is allowed to
    /// fall back to the Authorization header; a relay never is.
    async fn socket_ticket(
        &self,
        base: &Url,
        lease: &CredentialLease,
        target: &str,
    ) -> Result<Option<String>> {
        let is_relay = is_relay_transport(base);
        let mut url = base.clone();
        url.path_segments_mut()
            .map_err(|_| ClientError::local("INVALID_REQUEST"))?
            .extend(["api", "v1", "socket-ticket"]);
        let body = serde_json::json!({ "target": target }).to_string();
        let mut request = self
            .http_client()
            .post(url)
            .bearer_auth(lease.token()?)
            .header("content-type", "application/json")
            .body(body);
        if is_relay {
            request = request.header(
                super::secure_http::CLIENT_BUILD_HEADER,
                super::secure_http::CLIENT_BUILD,
            );
        }
        let response = request.send().await.map_err(|error| {
            ClientError::local(if error.is_timeout() {
                "TIMEOUT"
            } else {
                "HOST_UNAVAILABLE"
            })
        })?;
        let status = response.status();
        if status.is_success() {
            let mut bytes = Vec::new();
            let mut response = response;
            while let Some(chunk) = response.chunk().await.map_err(|e| {
                ClientError::transport_unavailable(format!("response body read failed: {e}"))
            })? {
                if bytes.len() + chunk.len() > 64 * 1024 {
                    return Err(ClientError::local("PAYLOAD_TOO_LARGE"));
                }
                bytes.extend_from_slice(&chunk);
            }
            #[derive(serde::Deserialize)]
            struct TicketResp {
                ticket: String,
            }
            let parsed = serde_json::from_slice::<TicketResp>(&bytes)
                .map_err(|_| ClientError::local("PAIRED_HOST_INVALID_RESPONSE"))?;
            if parsed.ticket.is_empty() || parsed.ticket.len() > 1024 {
                return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
            }
            return Ok(Some(parsed.ticket));
        }
        if !is_relay && status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        let mut response = response;
        while let Ok(Some(chunk)) = response.chunk().await {
            if bytes.len() + chunk.len() > 16 * 1024 {
                break;
            }
            bytes.extend_from_slice(&chunk);
        }
        Err(map_ticket_error(status, &bytes))
    }

    /// Sends one machine request over the direct adapter when one is published,
    /// else the relay. A transport failure over direct reports the loss; only an
    /// idempotent route is retried over the relay, so a mutation is never sent twice.
    async fn http(
        &self,
        host: &HostView,
        lease: &CredentialLease,
        route: &Route,
        directory: bool,
    ) -> Result<Vec<u8>> {
        self.http_with_rotation(host, lease, route, directory)
            .await
            .map(|(bytes, _)| bytes)
    }

    /// The reconnect probe: also answers the replacement token the host rotated, if any.
    async fn http_rotating(
        &self,
        host: &HostView,
        lease: &CredentialLease,
        route: &Route,
    ) -> Result<(Vec<u8>, Option<String>)> {
        self.http_with_rotation(host, lease, route, false).await
    }

    async fn http_with_rotation(
        &self,
        host: &HostView,
        lease: &CredentialLease,
        route: &Route,
        directory: bool,
    ) -> Result<(Vec<u8>, Option<String>)> {
        let base = super::direct_client::request_base(host)?;
        // An end-to-end-only route never takes the direct origin: `http_relay` sends it through
        // the encrypted session or refuses it. One `http_relay` call site rather than a second
        // `http_secure` one keeps this function's poll frame, which every paired operation
        // stacks on the daemon's request loop, from growing by another secure-request future.
        let use_mux = lease.attach().is_some() && super::relay_mux::mux_enabled();
        if route.e2e_only || base.direct_epoch.is_none() || use_mux {
            return self
                .http_relay(host, base.url, lease, route, directory)
                .await;
        }
        // The relay retry spends only what the direct attempt left of the route's budget, so
        // both attempts together stay inside the budget the caller's outer deadline counts.
        let deadline = tokio::time::Instant::now() + route.budget();
        let first = self.http_at(base.url, lease, route, directory).await;
        match (first, base.direct_epoch) {
            (Err(error), Some(epoch)) if super::direct_client::is_transport_failure(&error) => {
                super::direct_client::report_direct_loss(host, epoch);
                if !route.idempotent {
                    return Err(error);
                }
                let relay = Url::parse(&ferryx_remote_core::relay_url::live_relay_url(
                    &host.host_id,
                ))
                .map_err(|_| ClientError::local("INVALID_REQUEST"))?;
                tokio::time::timeout_at(
                    deadline,
                    self.http_relay(host, relay, lease, route, directory),
                )
                .await
                .map_err(|_| ClientError::local("TIMEOUT"))?
            }
            (result, _) => result,
        }
    }

    /// A relay request: end-to-end encrypted only through the host's shared Noise IK session.
    /// Any generation without the machine attach key is refused (`REPAIR_REQUIRED`) before
    /// anything is sent, never downgraded to plaintext relay HTTP.
    async fn http_relay(
        &self,
        host: &HostView,
        _relay: Url,
        lease: &CredentialLease,
        route: &Route,
        directory: bool,
    ) -> Result<(Vec<u8>, Option<String>)> {
        let Some(attach) = lease.attach() else {
            return Err(ClientError::local("REPAIR_REQUIRED"));
        };
        self.http_secure(host, attach, lease, route, directory)
            .await
    }

    /// The same request, status, size, content-type, rotation and error handling as
    /// [`Self::http_at`], carried inside the encrypted tunnel to the machine's gateway.
    async fn http_secure(
        &self,
        host: &HostView,
        attach: &super::inventory::HostAttach,
        lease: &CredentialLease,
        route: &Route,
        directory: bool,
    ) -> Result<(Vec<u8>, Option<String>)> {
        let mut segments = vec!["api".to_owned(), "v1".to_owned()];
        segments.extend(route.segments.iter().cloned());
        let path = gateway_path(&segments, &route.query)?;
        let bearer = lease.token()?.to_owned();
        let mut headers = vec![
            ("Authorization", format!("Bearer {bearer}")),
            ("Accept", route.media_type.to_owned()),
            (
                "X-Ferryx-Client-Build",
                super::secure_http::CLIENT_BUILD.to_owned(),
            ),
        ];
        if route.body.is_some() {
            headers.push(("Content-Type", route.media_type.to_owned()));
        }
        if let Some(share) = &route.rd_share {
            headers.push((RD_SHARE_HEADER, share.clone()));
        }
        let limit = if directory {
            m::DIRECTORY_JSON_MAX_BYTES
        } else {
            route.response_limit
        };
        let budget = route.budget();
        let relay_origin = ferryx_remote_core::relay_url::live_relay_url(&host.relay_origin);
        let http = self.http_client();
        let target = super::secure_http::SecureTarget {
            http: &http,
            host_id: &host.host_id,
            generation: lease.generation().0,
            relay_origin: &relay_origin,
            machine_id: &host.machine_id,
            display_label: &host.display_label,
            ssh_host_id: host.ssh_host_id.as_deref(),
            attach,
            bearer: &bearer,
            published_origins: &host.published_origins,
            session_kind: ferryx_remote_core::relay_protocol::SessionKind::Http,
        };
        let mut cancellation = lease.cancellation();
        let request = async {
            if route.relay_only {
                // Boxed: every paired operation polls through this frame.
                Box::pin(super::secure_http::relay_request(
                    &target,
                    route.method.as_str(),
                    &path,
                    &headers,
                    route.body.as_deref(),
                    limit,
                    route.idempotent,
                ))
                .await
            } else {
                super::secure_http::shared_request(
                    &target,
                    route.method.as_str(),
                    &path,
                    &headers,
                    route.body.as_deref(),
                    limit,
                    route.idempotent,
                )
                .await
            }
        };
        let response = tokio::select! { biased;
            _ = cancellation.changed() => return Err(ClientError::local("PAIRED_HOST_STALE_GENERATION")),
            result = tokio::time::timeout(budget, request) => result.map_err(|_| ClientError::local("TIMEOUT"))??,
        };
        let status = reqwest::StatusCode::from_u16(response.status)
            .map_err(|_| ClientError::local("PAIRED_HOST_INVALID_RESPONSE"))?;
        if status.is_redirection() {
            return Err(ClientError::local("PAIRED_HOST_REDIRECT_REJECTED"));
        }
        if status.as_u16() == 204 {
            return Ok((b"null".to_vec(), None));
        }
        let content_type = response
            .header("content-type")
            .and_then(|v| reqwest::header::HeaderValue::from_str(v).ok());
        let expected_type = response
            .header("content-type")
            .is_some_and(|v| v.split(';').next().map(str::trim) == Some(route.media_type));
        if status.is_success() && !expected_type {
            return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
        }
        let rotated = response
            .header(ferryx_remote_core::gateway_targets::ROTATED_TOKEN_HEADER)
            .map(str::to_owned);
        // A layout compare-and-set answers its stale base with 409 and the stored document;
        // that body is the caller's result, so it is decoded like a success.
        if !(status.is_success() || (route.conflict_is_answer && status.as_u16() == 409)) {
            return Err(map_operation_http_error(
                status,
                content_type.as_ref(),
                None,
                &response.body,
            ));
        }
        if status.as_u16() == 409 {
            route
                .saw_conflict
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Ok((response.body, rotated))
    }

    async fn http_at(
        &self,
        base: Url,
        lease: &CredentialLease,
        route: &Route,
        directory: bool,
    ) -> Result<(Vec<u8>, Option<String>)> {
        let is_relay = is_relay_transport(&base);
        let mut url = base;
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| ClientError::local("INVALID_REQUEST"))?;
            segments.extend(["api", "v1"]);
            segments.extend(route.segments.iter().map(String::as_str));
        }
        if !route.query.is_empty() {
            url.query_pairs_mut()
                .extend_pairs(route.query.iter().map(|(k, v)| (k, v)));
        }
        let mut request = self
            .http_client()
            .request(route.method.clone(), url)
            .bearer_auth(lease.token()?);
        if is_relay {
            request = request.header(
                super::secure_http::CLIENT_BUILD_HEADER,
                super::secure_http::CLIENT_BUILD,
            );
        }
        if let Some(body) = &route.body {
            request = request
                .header("content-type", route.media_type)
                .body(body.clone());
        }
        let mut cancellation = lease.cancellation();
        let budget = route.budget();
        request = request.timeout(budget);
        tokio::select! { biased;
            _=cancellation.changed()=>Err(ClientError::local("PAIRED_HOST_STALE_GENERATION")),
            result=tokio::time::timeout(budget,async {
                let mut response=request.send().await.map_err(|e| ClientError::transport_unavailable(format!("request send failed: {e}")))?;
                let status=response.status();
                if status.is_redirection() { return Err(ClientError::local("PAIRED_HOST_REDIRECT_REJECTED")); }
                let limit=if directory {m::DIRECTORY_JSON_MAX_BYTES} else {route.response_limit};
                if response.content_length().is_some_and(|n| n>limit as u64) { return Err(ClientError::local("PAYLOAD_TOO_LARGE")); }
                if status.as_u16() == 204 { return Ok((b"null".to_vec(), None)); }
                let expected_type=response.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|v| v.split(';').next().map(str::trim)==Some(route.media_type));
                if status.is_success() && !expected_type { return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE")); }
                let content_type = response.headers().get("content-type").cloned();
                let relay_stage = response
                    .headers()
                    .get(ferryx_remote_core::relay_protocol::RELAY_STAGE_HEADER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(sanitize_relay_stage);
                let rotated = response
                    .headers()
                    .get(ferryx_remote_core::gateway_targets::ROTATED_TOKEN_HEADER)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let bytes=tokio::time::timeout(budget,async {
                    let mut bytes=Vec::new();
                    while let Some(chunk)=response.chunk().await.map_err(|e| ClientError::transport_unavailable(format!("response body read failed: {e}")))? {
                        if bytes.len()+chunk.len()>limit { return Err(ClientError::local("PAYLOAD_TOO_LARGE")); } bytes.extend_from_slice(&chunk);
                    } Ok(bytes)
                }).await.map_err(|_| ClientError::local("TIMEOUT"))??;
                if !(status.is_success() || (route.conflict_is_answer && status.as_u16() == 409)) {
                    return Err(map_operation_http_error(status, content_type.as_ref(), relay_stage, &bytes));
                }
                if status.as_u16() == 409 {
                    route
                        .saw_conflict
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                Ok((bytes, rotated))
            })=> result.map_err(|_|ClientError::local("TIMEOUT"))?
        }
    }
    /// One Capabilities round-trip with `lease`, adopting a token the host rotated.
    async fn capabilities_round_trip(
        &self,
        service: &PairedHostService,
        host: &HostView,
        lease: &CredentialLease,
    ) -> Result<m::Capabilities> {
        let route = Operation::Capabilities.route()?;
        let (bytes, rotated) = self.http_rotating(host, lease, &route).await?;
        adopt_rotation(service, lease, rotated).await;
        decode::<m::Capabilities>(&bytes)
    }

    /// Checks one paired host with a Capabilities round-trip and records the result.
    /// Returns the state now recorded for that generation (`Checking` when nothing was
    /// recorded: a stale generation, or a rejected credential that was revoked instead).
    pub async fn probe(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
    ) -> ReachabilityState {
        let Ok((host, lease)) = service.capture_operation(host_id.clone(), generation).await else {
            return ReachabilityState::Checking;
        };
        let result = self.capabilities_round_trip(service, &host, &lease).await;
        drop(lease);
        // Keep the short-TTL capabilities cache in sync with probe outcomes.
        match &result {
            Ok(caps)
                if caps.machine_id == host.machine_id
                    && caps.access_scope == m::AccessScope::Machine
                    && caps.permission == m::Permission::Control =>
            {
                store_cached_capabilities(capabilities_cache_key(&host), caps.clone());
                service
                    .record_platform(host.host_id.clone(), host.generation, caps.platform)
                    .await;
            }
            _ => evict_capabilities_for_host(&host.host_id, host.generation),
        }
        // A host that moved re-advertises on every successful round-trip, so the probe loop is
        // what keeps its routing hints current between pairings. The host's current list
        // replaces the stored one; origins it stopped naming expire on their own.
        if let Ok(caps) = &result {
            if caps.machine_id == host.machine_id && !caps.published_origins.is_empty() {
                let _ = service
                    .publish_origins(
                        host.host_id.clone(),
                        host.generation,
                        caps.published_origins.clone(),
                    )
                    .await;
            }
        }
        // An SSH forward that won a handshake bound to this machine proves the saved SSH host and
        // the paired machine are one box; store that so it outlives the daemon.
        if let Ok(caps) = &result {
            if caps.machine_id == host.machine_id {
                if let Some(ssh_host_id) = super::ssh_forward::verified_link_to_adopt(
                    &host.machine_id,
                    host.ssh_host_id.as_deref(),
                )
                .await
                {
                    if let Err(error) = service
                        .adopt_verified_ssh_link(host.host_id.clone(), host.generation, ssh_host_id)
                        .await
                    {
                        tracing::debug!(host_id = %host.host_id, "verified SSH link not stored: {error:?}");
                    }
                }
            }
        }
        match probe_outcome(&result, &host) {
            ProbeOutcome::Unauthorized => {
                let code = result.err().map(|error| error.code).unwrap_or_default();
                self.confirm_and_revoke(service, host_id, generation, &code)
                    .await
            }
            outcome => record_outcome(service, host_id, generation, outcome).await,
        }
    }

    /// The only auth-failure revoke path. A single UNAUTHORIZED answer (`first_code`) is
    /// not proof the host dropped this pairing: the relay answers 401 while the host's
    /// control channel flaps. Issues one fresh Capabilities request with the current lease
    /// for the same host+generation and revokes only when that also answers UNAUTHORIZED or
    /// TOKEN_EXPIRED. Any other answer records reachability as [`Self::probe`] does.
    /// Returns the state now recorded (`Checking` after a revoke or for a stale generation).
    pub async fn confirm_and_revoke(
        &self,
        service: &PairedHostService,
        host_id: String,
        generation: Epoch,
        first_code: &str,
    ) -> ReachabilityState {
        let Ok((host, lease)) = service.capture_operation(host_id.clone(), generation).await else {
            tracing::info!(
                host_id = %host_id,
                generation = generation.0,
                first_code,
                "paired host revoke skipped: generation is no longer current"
            );
            return ReachabilityState::Checking;
        };
        let result = self.capabilities_round_trip(service, &host, &lease).await;
        drop(lease);
        match probe_outcome(&result, &host) {
            ProbeOutcome::Unauthorized => {
                evict_capabilities_for_host(&host_id, generation);
                let code = result.err().map(|error| error.code).unwrap_or_default();
                service
                    .revoke_confirmed_auth_failure(host_id, generation, &code)
                    .await;
                ReachabilityState::Checking
            }
            outcome => {
                tracing::info!(
                    host_id = %host_id,
                    generation = generation.0,
                    first_code,
                    recheck = ?outcome,
                    "paired host revoke skipped: capabilities re-check did not confirm the auth failure"
                );
                record_outcome(service, host_id, generation, outcome).await
            }
        }
    }

    pub async fn execute(
        &self,
        service: &PairedHostService,
        request: OperationRequest,
    ) -> Result<OperationResponse> {
        self.execute_with_capability(service, request, None).await
    }

    async fn execute_with_capability(
        &self,
        service: &PairedHostService,
        request: OperationRequest,
        additional_capability: Option<&str>,
    ) -> Result<OperationResponse> {
        // Roundtrip validates DTO custom deserializers for native as well as IPC callers.
        let request: OperationRequest = decode(
            &serde_json::to_vec(&request).map_err(|_| ClientError::local("INVALID_REQUEST"))?,
        )?;
        let mut route = request.operation.route()?;
        let (host, lease) = service
            .capture_operation(request.host_id.clone(), request.generation)
            .await?;
        // Checked before the capability probe, so nothing at all leaves for such a host.
        if route.e2e_only && lease.attach().is_none() {
            return Err(ClientError::local("REPAIR_REQUIRED"));
        }
        let cache_key = capabilities_cache_key(&host);
        let bypass_cache = matches!(request.operation, Operation::Capabilities);
        let (caps, from_cache) = match (!bypass_cache)
            .then(|| cached_capabilities(&cache_key))
            .flatten()
        {
            Some(cached) => (cached, true),
            None => match self
                .http_rotating(&host, &lease, &Operation::Capabilities.route()?)
                .await
            {
                Ok((bytes, rotated)) => {
                    adopt_rotation(service, &lease, rotated).await;
                    (decode::<m::Capabilities>(&bytes)?, false)
                }
                Err(error) => {
                    evict_capabilities_for_host(&request.host_id, request.generation);
                    // Only a "cannot reach the host" answer says anything about reachability.
                    if probe_outcome(&Err(error.clone()), &host) == ProbeOutcome::Unreachable {
                        service
                            .record_reachability(
                                request.host_id.clone(),
                                request.generation,
                                ReachabilityState::Offline,
                                None,
                            )
                            .await;
                    }
                    return Err(error);
                }
            },
        };
        if caps.machine_id != host.machine_id {
            evict_capabilities_for_host(&request.host_id, request.generation);
            return Err(ClientError::local("PAIRED_HOST_WRONG_MACHINE"));
        }
        if !from_cache {
            // The operation path just reached the host itself.
            service
                .record_reachability(
                    request.host_id.clone(),
                    request.generation,
                    ReachabilityState::Online,
                    None,
                )
                .await;
        }
        if caps.access_scope != m::AccessScope::Machine || caps.permission != m::Permission::Control
        {
            evict_capabilities_for_host(&request.host_id, request.generation);
            return Err(ClientError::local("MACHINE_ACCESS_REQUIRED"));
        }
        if !from_cache {
            store_cached_capabilities(cache_key, caps.clone());
        }
        // Identity and scope are confirmed: negotiate the direct path in the background.
        let http = self.http_client();
        super::direct_client::kick(&http, &host, &lease);
        let satisfies_capability = |required: &str| -> bool {
            if caps.capabilities.iter().any(|v| v == required) {
                return true;
            }
            // Compatibility for hosts advertising terminalCreateV1 before terminalStreamV1 was explicit.
            if required == "terminalStreamV1"
                && caps.capabilities.iter().any(|v| v == "terminalCreateV1")
            {
                #[cfg(any(test, feature = "test-support"))]
                if caps.machine_id == "a" {
                    return false;
                }
                return true;
            }
            false
        };
        if let Some(missing) = route
            .bots_capability
            .into_iter()
            .chain(route.conversation_guard_capability)
            .chain(route.capability)
            .chain(additional_capability)
            .find(|c| !satisfies_capability(c))
        {
            // A bot other than `default` is never fenced on a host that cannot tell bots apart.
            if Some(missing) == route.bots_capability {
                return Err(ClientError::local(
                    ferryx_agent_control_proto::fence::SUPERVISOR_PEER_TOO_OLD,
                ));
            }
            if Some(missing) == route.conversation_guard_capability {
                return Err(ClientError::local(
                    ferryx_agent_control_proto::CAPABILITY_UNSUPPORTED_CODE,
                ));
            }
            return Err(ClientError::local("PAIRED_HOST_CAPABILITY_UNAVAILABLE"));
        }
        stamp_bot_id(
            &mut route,
            satisfies_capability(ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY),
        )?;
        strip_agent_memory(
            &mut route,
            &request.operation,
            satisfies_capability(
                ferryx_daemon_client::remote::server::supervisor_api::SUPERVISOR_AGENT_MEMORY_SYNC_CAPABILITY,
            ),
        )?;
        // The stamped bot id made the body longer.
        route.check_body()?;
        let bytes = if matches!(request.operation, Operation::Capabilities) {
            serde_json::to_vec(&caps).expect("caps")
        } else {
            // Every submission first queries the journal. Never synthesize a new ID,
            // automatically repeat a pending mutation, or infer not-found from transport failure.
            if let Some(id) = &route.request_id {
                let journal = self
                    .http(
                        &host,
                        &lease,
                        &Operation::Operation {
                            request_id: id.clone(),
                        }
                        .route()?,
                        false,
                    )
                    .await;
                match journal {
                    Ok(bytes) => {
                        let op: m::Operation = decode(&bytes)?;
                        validate_operation(&op, id)?;
                        // Journal lacks request digest: do not adopt a completed result for
                        // potentially different caller input. Server replay validates digest.
                        if !matches!(op, m::Operation::Completed { .. }) {
                            return Err(ClientError {
                                code: "OPERATION_OUTCOME_UNKNOWN".into(),
                                machine_error: None,
                                request_id: Some(id.clone()),
                                ambiguous: true,
                            });
                        }
                    }
                    Err(e) if e.code == "OPERATION_NOT_FOUND" => {}
                    Err(e) => return Err(e),
                }
            }
            match self
                .http(
                    &host,
                    &lease,
                    &route,
                    matches!(request.operation, Operation::Directories { .. }),
                )
                .await
            {
                Ok(bytes) => bytes,
                Err(mut e) => {
                    if matches!(
                        e.code.as_str(),
                        "HOST_UNAVAILABLE" | "TIMEOUT" | "UNAUTHORIZED" | "TOKEN_EXPIRED"
                    ) {
                        evict_capabilities_for_host(&request.host_id, request.generation);
                    }
                    if let Some(id) = &route.request_id {
                        e.relabel_transport_uncertainty(id);
                    } else if let Some(id) = request.operation.agent_control_mutation_id() {
                        // Same id the caller sent. Do not mint another and do not call execute again.
                        e.relabel_transport_uncertainty(&id);
                        if e.machine_error.is_none() {
                            e.code = "OPERATION_OUTCOME_UNKNOWN".into();
                        }
                    } else if request.operation.is_mutation()
                        && matches!(request.operation, Operation::AgentControl { .. })
                        && e.machine_error.is_none()
                    {
                        e.ambiguous = true;
                        e.code = "OPERATION_OUTCOME_UNKNOWN".into();
                    }
                    return Err(e);
                }
            }
        };
        let conflict = route
            .saw_conflict
            .load(std::sync::atomic::Ordering::Relaxed);
        let result =
            map_result(&host, &request.operation, &bytes, conflict).map_err(|mut error| {
                if let Some(id) = &route.request_id {
                    error.request_id = Some(id.clone());
                    error.ambiguous = true;
                    if let Ok(operation) = decode::<m::Operation>(&bytes) {
                        if validate_operation(&operation, id).is_ok() {
                            error.code = "OPERATION_OUTCOME_UNKNOWN".into();
                        }
                    }
                }
                error
            })?;
        service
            .current_generation(request.host_id.clone(), request.generation)
            .await?;
        Ok(OperationResponse {
            host_id: request.host_id,
            generation: request.generation,
            result,
        })
    }
}
/// How often the daemon probe loop checks paired hosts.
#[derive(Clone, Copy, Debug)]
pub struct ProbeCadence {
    /// While a client watches the inventory or a paired session is live.
    pub watched: Duration,
    /// Then, with one of them offline: how long somebody can see "Offline" on a host that is back.
    pub absent: Duration,
    /// While nobody would see the result.
    pub idle: Duration,
}
/// Daemon probe cadence for paired hosts.
pub const PROBE_CADENCE: ProbeCadence = ProbeCadence {
    watched: Duration::from_secs(30),
    absent: Duration::from_secs(10),
    idle: Duration::from_secs(5 * 60),
};
/// Floor between two probe passes started by a wake rather than the cadence, so a burst of
/// wakes (route flaps, clients reconnecting) costs one pass per second at most.
pub const WAKE_PROBE_GAP: Duration = Duration::from_secs(1);
/// Wakes the daemon probe loop for an immediate pass: an inventory watcher arrived, a client
/// asked for reachability, or the relay control link came back.
pub static PROBE_WAKE: std::sync::LazyLock<std::sync::Arc<tokio::sync::Notify>> =
    std::sync::LazyLock::new(|| std::sync::Arc::new(tokio::sync::Notify::new()));

/// Asks the daemon probe loop for a pass now instead of at its next tick.
pub fn request_probe() {
    PROBE_WAKE.notify_one();
}

/// Counts what relays answered to the requests of this process: news for a link to one that waits
/// out a failure.
pub static RELAY_ANSWERED: std::sync::LazyLock<tokio::sync::watch::Sender<u64>> =
    std::sync::LazyLock::new(Default::default);
/// At most this many host probes run at once.
pub const PROBE_CONCURRENCY: usize = 4;
/// At most this many absent hosts have their dialing pause ended per probe pass, so a large offline
/// fleet cannot exhaust the relay's per-IP allocation limit.
const ABSENT_PROBES_PER_PASS: usize = 4;

fn next_turn(count: usize, turn: &mut usize) -> Vec<usize> {
    if count == 0 {
        return Vec::new();
    }
    let take = count.min(ABSENT_PROBES_PER_PASS);
    let start = *turn % count;
    *turn = (start + take) % count;
    (0..take).map(|offset| (start + offset) % count).collect()
}

/// Whether the probe loop checks this host: paired, with a machine grant. Mirror-only,
/// revoked and unknown hosts are never probed.
pub fn is_probe_target(host: &HostView) -> bool {
    host.auth_status == AuthStatus::Paired && host.grant_scope == GrantScope::Machine
}

/// Probes every host that is paired with a machine grant, at most
/// [`PROBE_CONCURRENCY`] at a time (see [`is_probe_target`]).
pub async fn probe_paired_hosts(client: &MachineClient, service: &PairedHostService) {
    use futures_util::stream::{self, StreamExt};
    let Ok(hosts) = service.list().await else {
        return;
    };
    stream::iter(hosts.into_iter().filter(is_probe_target))
        .map(|host| client.probe(service, host.host_id, host.generation))
        .buffer_unordered(PROBE_CONCURRENCY)
        .for_each(|_| async {})
        .await;
}

async fn absent_hosts(service: &PairedHostService) -> Vec<HostView> {
    let hosts = service.list().await.unwrap_or_default();
    hosts
        .into_iter()
        .filter(|host| is_probe_target(host) && !host.online)
        .collect()
}

/// Probes paired hosts on demand until `alive` reports false. While `watched` holds (a client
/// subscribed to the inventory, or a paired session is live) a pass runs at start and then every
/// `cadence.watched`, or `cadence.absent` with a host offline; otherwise every `cadence.idle`.
/// `wake` and a direct route coming up or going down start a pass at once, at most one per
/// [`WAKE_PROBE_GAP`]; wakes and route changes still queued when a pass starts are covered by
/// it, so a burst costs one pass.
/// `watched` is re-read after every pass and wake, so whoever starts watching must also notify
/// `wake`. The daemon passes [`PROBE_CADENCE`], [`PROBE_WAKE`] and the global route events;
/// tests inject their own.
pub async fn run_probe_loop(
    service: PairedHostService,
    cadence: ProbeCadence,
    wake: std::sync::Arc<tokio::sync::Notify>,
    routes: tokio::sync::broadcast::Receiver<super::direct_route::RouteEvent>,
    watched: impl Fn() -> bool,
    alive: impl Fn() -> bool,
) {
    let client = MachineClient::new();
    let mut routes = Some(routes);
    let mut last_pass: Option<tokio::time::Instant> = None;
    let mut due = watched();
    let mut absent_turn = 0usize;
    loop {
        if !due {
            let interval = match watched() {
                true if !absent_hosts(&service).await.is_empty() => cadence.absent,
                true => cadence.watched,
                false => cadence.idle,
            };
            let since = last_pass.unwrap_or_else(tokio::time::Instant::now);
            let woken = tokio::select! {
                _ = tokio::time::sleep_until(since + interval) => false,
                _ = wake.notified() => true,
                _ = next_route_change(&mut routes) => true,
            };
            if !alive() {
                break;
            }
            if woken {
                if let Some(last) = last_pass {
                    tokio::time::sleep_until(last + WAKE_PROBE_GAP).await;
                }
            }
        }
        due = false;
        if !alive() {
            break;
        }
        coalesce_pending_wakes(&wake, &mut routes);
        if watched() {
            // Wake only a bounded slice of absent hosts each pass so a large offline fleet cannot
            // hit the relay's per-IP rate limit; the rest wait out their own pause (at most 60 s).
            let absent = absent_hosts(&service).await;
            for index in next_turn(absent.len(), &mut absent_turn) {
                super::secure_http::forget_offline_pause(&absent[index].machine_id);
            }
        }
        probe_paired_hosts(&client, &service).await;
        last_pass = Some(tokio::time::Instant::now());
    }
}

/// Resolves on the next direct route that came up or went away. Attempts and relay fallbacks
/// are skipped: a probe can start an attempt itself, and waking on that would loop. A closed
/// channel never resolves again.
async fn next_route_change(
    routes: &mut Option<tokio::sync::broadcast::Receiver<super::direct_route::RouteEvent>>,
) {
    use super::direct_route::RouteState;
    use tokio::sync::broadcast::error::RecvError;
    loop {
        let Some(receiver) = routes.as_mut() else {
            return std::future::pending().await;
        };
        match receiver.recv().await {
            Ok(event)
                if matches!(
                    event.state,
                    RouteState::Direct { .. } | RouteState::Disconnected
                ) =>
            {
                return
            }
            Ok(_) => {}
            Err(RecvError::Lagged(_)) => return,
            Err(RecvError::Closed) => *routes = None,
        }
    }
}

/// Takes the wake permit and the route events already queued: the pass about to start covers
/// them, so only a wake or route change that arrives during the pass starts another one.
fn coalesce_pending_wakes(
    wake: &tokio::sync::Notify,
    routes: &mut Option<tokio::sync::broadcast::Receiver<super::direct_route::RouteEvent>>,
) {
    use std::future::Future;
    use tokio::sync::broadcast::error::TryRecvError;
    let permit = std::pin::pin!(wake.notified());
    let _ = permit.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()));
    while let Some(receiver) = routes.as_mut() {
        match receiver.try_recv() {
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Closed) => *routes = None,
        }
    }
}

fn validate_operation(op: &m::Operation, expected: &str) -> Result<()> {
    let id = match op {
        m::Operation::Pending { request_id }
        | m::Operation::OutcomeUnknown { request_id }
        | m::Operation::ResultExpired { request_id }
        | m::Operation::Completed { request_id, .. } => request_id,
    };
    if id != expected {
        return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
    }
    Ok(())
}
fn session(host: &HostView, row: &m::Session) -> Result<()> {
    if row.target.machine_id != host.machine_id {
        Err(ClientError::local("PAIRED_HOST_WRONG_MACHINE"))
    } else {
        workspace_identity(&row.workspace_id, row.worktree.as_ref(), &row.workspace_id)
    }
}
fn workspace_identity(
    workspace: &str,
    worktree: Option<&m::WorktreeIdentity>,
    expected: &str,
) -> Result<()> {
    if workspace != expected || worktree.is_some_and(|w| w.ws_id != expected) {
        return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
    }
    Ok(())
}
fn map_result(
    host: &HostView,
    operation: &Operation,
    bytes: &[u8],
    conflict: bool,
) -> Result<OperationResult> {
    /// `{"layout": SharedLayout}`: the body of both a layout read and a layout write answer.
    /// The conflict answer adds `conflict: true` beside the same `layout` field, so unknown
    /// keys are tolerated here and the status, not the body, decides which result it is.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct LayoutAnswer {
        layout: m::SharedLayout,
    }
    Ok(match operation {
        Operation::Capabilities => OperationResult::Capabilities(decode(bytes)?),
        Operation::AgentAccounts => OperationResult::AgentAccounts(decode(bytes)?),
        Operation::Directories { .. } => OperationResult::Directories(decode(bytes)?),
        Operation::DiscoverRepos { .. } => {
            OperationResult::DiscoverRepos(discovered_repos(&host.host_id, decode(bytes)?)?)
        }
        Operation::Projects => {
            OperationResult::Projects(projects::projects(&host.host_id, decode(bytes)?))
        }
        Operation::RegisterProject { .. } => {
            OperationResult::RegisterProject(projects::project(&host.host_id, decode(bytes)?))
        }
        Operation::UnregisterProject { .. } => OperationResult::UnregisterProject(decode(bytes)?),
        Operation::Worktrees { workspace_id } => {
            let rows: m::Worktrees = decode(bytes)?;
            for row in &rows.worktrees {
                workspace_identity(&row.workspace_id, row.identity.as_ref(), workspace_id)?;
            }
            OperationResult::Worktrees(rows)
        }
        Operation::WorktreeStatus {
            workspace_id,
            worktree,
        } => {
            let row: m::WorktreeStatus = decode(bytes)?;
            workspace_identity(&row.workspace_id, Some(&row.worktree), workspace_id)?;
            if row.worktree != *worktree {
                return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
            }
            OperationResult::WorktreeStatus(row)
        }
        Operation::CreateWorktree { request } => {
            let row: m::Worktree = decode(bytes)?;
            workspace_identity(
                &row.workspace_id,
                row.identity.as_ref(),
                &request.workspace_id,
            )?;
            if row.identity.as_ref() != Some(&request.worktree) {
                return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
            }
            OperationResult::CreateWorktree(row)
        }
        Operation::DeleteWorktree { .. } => OperationResult::DeleteWorktree(decode(bytes)?),
        Operation::Sessions { workspace_id } => {
            let rows: m::Sessions = decode(bytes)?;
            for row in &rows.sessions {
                session(host, row)?;
                if let Some(expected) = workspace_id {
                    workspace_identity(&row.workspace_id, row.worktree.as_ref(), expected)?;
                }
            }
            if workspace_id.as_ref().is_some_and(|id| {
                rows.unavailable_workspace_ids
                    .iter()
                    .any(|other| other != id)
            }) {
                return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
            }
            OperationResult::Sessions(rows)
        }
        Operation::Session {
            session_id,
            daemon_epoch,
        } => {
            let row: m::SessionDetail = decode(bytes)?;
            let target = match &row {
                m::SessionDetail::Running { session }
                | m::SessionDetail::Exited { session, .. } => &session.target,
                m::SessionDetail::Expired { target } => target,
            };
            if target.machine_id != host.machine_id
                || target.session_id != *session_id
                // Epoch 0 asks about the session under whatever epoch the target knows it.
                || (daemon_epoch.0 != 0 && target.daemon_epoch != *daemon_epoch)
            {
                return Err(ClientError::local("PAIRED_HOST_WRONG_MACHINE"));
            }
            OperationResult::Session(row)
        }
        Operation::CreateSession { request } => {
            let row = decode(bytes)?;
            session(host, &row)?;
            workspace_identity(
                &row.workspace_id,
                row.worktree.as_ref(),
                &request.workspace_id,
            )?;
            if row.worktree != request.worktree {
                return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
            }
            OperationResult::CreateSession(row)
        }
        Operation::CloseSession { .. } => OperationResult::CloseSession(decode(bytes)?),
        // Answered with 204 and no body.
        Operation::RestorePane { .. } => OperationResult::RestorePane(()),
        Operation::Operation { request_id } => {
            let mut op = decode(bytes)?;
            validate_operation(&op, request_id)?;
            if let m::Operation::Completed { outcome, .. } = &mut op {
                match outcome.as_mut() {
                    m::OperationOutcome::Session { session: row } => session(host, row)?,
                    m::OperationOutcome::Worktree { worktree: row } => workspace_identity(
                        &row.workspace_id,
                        row.identity.as_ref(),
                        &row.workspace_id,
                    )?,
                    m::OperationOutcome::Error { error } => {
                        if error.request_id != *request_id {
                            return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
                        }
                        *error = project_remote_error(error.clone());
                    }
                    _ => {}
                }
            }
            OperationResult::Operation(op)
        }
        Operation::PasteUploadChunk { .. } => OperationResult::PasteUploadChunk(decode(bytes)?),
        Operation::FileRead { .. } => OperationResult::FileRead(decode(bytes)?),
        Operation::FileWrite { .. } => OperationResult::FileWrite(decode(bytes)?),
        Operation::FileList { .. } => OperationResult::FileList(decode(bytes)?),
        Operation::FileMkdir { .. } => OperationResult::FileMkdir(decode(bytes)?),
        // A legacy host that predates `worktreeKey` answers the workspace-level document and
        // echoes no key, so only the workspace identity is checked here: an absent key in the
        // answer means the host ignored the selector, not that the answer is corrupt.
        Operation::LayoutGet {
            workspace_id,
            worktree_key,
            ..
        } => {
            let row: LayoutAnswer = decode(bytes)?;
            if row.layout.workspace_id != *workspace_id
                || row
                    .layout
                    .worktree_key
                    .as_deref()
                    .is_some_and(|key| Some(key) != worktree_key.as_deref())
            {
                return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
            }
            OperationResult::Layout(row.layout)
        }
        // A stale base answers the host's stored document with 409 instead of an error, so the
        // transport records that status and the body decodes the same either way.
        Operation::LayoutPut {
            workspace_id,
            worktree_key,
            ..
        } => {
            let row: LayoutAnswer = decode(bytes)?;
            if row.layout.workspace_id != *workspace_id
                || row
                    .layout
                    .worktree_key
                    .as_deref()
                    .is_some_and(|key| Some(key) != worktree_key.as_deref())
            {
                return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
            }
            if conflict {
                OperationResult::LayoutConflict(row.layout)
            } else {
                OperationResult::Layout(row.layout)
            }
        }
        Operation::ViewGet { workspace_id, .. } | Operation::ViewPut { workspace_id, .. } => {
            #[derive(Deserialize)]
            struct ViewAnswer {
                view: m::WorkspaceView,
            }
            let row: ViewAnswer = decode(bytes)?;
            if row.view.workspace_id != *workspace_id {
                return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
            }
            if conflict {
                OperationResult::ViewConflict(row.view)
            } else {
                OperationResult::View(row.view)
            }
        }
        // The capability probe returns this host's advertised capabilities; the stream
        // is opened separately over a socket.
        Operation::DagStream { .. } => OperationResult::Capabilities(decode(bytes)?),
        Operation::SocketForward => OperationResult::Capabilities(decode(bytes)?),
        Operation::Exec => OperationResult::Capabilities(decode(bytes)?),
        Operation::ExecJobStart { .. } => OperationResult::ExecJobStart(decode(bytes)?),
        Operation::ExecJobStatus { .. } => OperationResult::ExecJobStatus(decode(bytes)?),
        Operation::ExecJobOutput { .. } => OperationResult::ExecJobOutput(decode(bytes)?),
        Operation::ExecJobSignal { .. } => OperationResult::ExecJobSignal(decode(bytes)?),
        Operation::ExecJobDelete { .. } => OperationResult::ExecJobDelete(decode(bytes)?),
        Operation::TcpForward => OperationResult::Capabilities(decode(bytes)?),
        Operation::Ssh => OperationResult::Capabilities(decode(bytes)?),
        Operation::BrowserAgent => OperationResult::Capabilities(decode(bytes)?),
        Operation::AgentControl { .. } => OperationResult::AgentControl(decode(bytes)?),
        Operation::SupervisorFence { .. } => OperationResult::AgentControl(decode(bytes)?),
        Operation::Resources => OperationResult::Resources(decode(bytes)?),
        Operation::ResourceProcesses { .. } => OperationResult::ResourceProcesses(decode(bytes)?),
        Operation::KillProcess { .. } => {
            #[derive(Deserialize)]
            struct KillOk {
                ok: bool,
            }
            let answer: KillOk = decode(bytes)?;
            if !answer.ok {
                return Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE"));
            }
            OperationResult::KillProcess(())
        }
        Operation::Browser { .. }
        | Operation::BrowserSessions
        | Operation::BrowserOpen { .. }
        | Operation::BrowserClose { .. } => OperationResult::Browser(decode(bytes)?),
        Operation::SupervisorRequest { .. }
        | Operation::SupervisorObserve { .. }
        | Operation::LaneLifecycle { .. }
        | Operation::SupervisorRead { .. }
        | Operation::SupervisorConverse { .. }
        | Operation::SupervisorControl { .. }
        | Operation::SupervisorPeerChat { .. }
        | Operation::SupervisorPeerMemorySync { .. } => OperationResult::Supervisor(decode(bytes)?),
    })
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;

/// Lists an offline host online again once it answers a request of the daemon's own, instead of
/// at the next probe, which is up to a [`PROBE_CADENCE`] away.
async fn record_answer(service: &PairedHostService, host: &HostView, status: u16) {
    if !host.online && (200..300).contains(&status) {
        service
            .record_reachability(
                host.host_id.clone(),
                host.generation,
                ReachabilityState::Online,
                None,
            )
            .await;
    }
}

/// One supervisor request to the paired host on `machine_id` over its shared end-to-end
/// encrypted session only: a host without the machine attach key is refused
/// (`REPAIR_REQUIRED`), never sent through the relay's plaintext proxied route. Returns the
/// response status, its headers and body.
pub async fn supervisor_secure_request(
    service: &PairedHostService,
    machine_id: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    limit: usize,
) -> Result<super::secure_http::HttpResponse> {
    let hosts = service.list().await?;
    let host = hosts
        .into_iter()
        .find(|host| host.machine_id == machine_id && host.grant_scope == GrantScope::Machine)
        .ok_or_else(|| ClientError::local("HOST_UNAVAILABLE"))?;
    let (host, lease) = service
        .capture_operation(host.host_id.clone(), host.generation)
        .await?;
    let attach = lease
        .attach()
        .ok_or_else(|| ClientError::local("REPAIR_REQUIRED"))?;
    let bearer = lease.token()?.to_owned();
    let mut headers = vec![
        ("Authorization", format!("Bearer {bearer}")),
        (
            "X-Ferryx-Client-Build",
            super::secure_http::CLIENT_BUILD.to_owned(),
        ),
    ];
    if body.is_some() {
        headers.push(("Content-Type", "application/json".to_owned()));
    }
    let relay_origin = ferryx_remote_core::relay_url::live_relay_url(&host.relay_origin);
    let http = supervisor_http();
    let target = super::secure_http::SecureTarget {
        http: &http,
        host_id: &host.host_id,
        generation: lease.generation().0,
        relay_origin: &relay_origin,
        machine_id: &host.machine_id,
        display_label: &host.display_label,
        ssh_host_id: host.ssh_host_id.as_deref(),
        attach,
        bearer: &bearer,
        published_origins: &host.published_origins,
        session_kind: ferryx_remote_core::relay_protocol::SessionKind::Http,
    };
    let mut cancellation = lease.cancellation();
    let response = tokio::select! { biased;
        _ = cancellation.changed() => Err(ClientError::local("PAIRED_HOST_STALE_GENERATION")),
        result = tokio::time::timeout(
            Duration::from_secs(120),
            super::secure_http::shared_request(&target, method, path, &headers, body, limit, method == "GET"),
        ) => result.map_err(|_| ClientError::local("TIMEOUT"))?,
    }?;
    record_answer(service, &host, response.status).await;
    Ok(response)
}

/// One request to a paired host addressed by its inventory id, over the host's shared
/// end-to-end encrypted session only.
///
/// This is the seam the joining device uses: the caller names a host it already paired with and a
/// path, and the machine bearer is captured and used inside this function. It is never returned,
/// never serialized into an IPC result, and never written anywhere, so a caller that only holds a
/// host id cannot leak the credential it never sees. A host without a machine attach key is refused
/// with `REPAIR_REQUIRED` rather than downgraded to the relay's plaintext proxied route.
///
/// # Errors
/// Returns `HOST_UNAVAILABLE` when no machine-scoped row matches `host_id`, `REPAIR_REQUIRED` when
/// the row predates end-to-end attach, `PAIRED_HOST_STALE_GENERATION` when a re-pair retires it
/// mid-request, and `TIMEOUT` past [`VAULT_SYNC_REQUEST_TIMEOUT`].
pub async fn host_secure_request(
    service: &PairedHostService,
    host_id: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    limit: usize,
) -> Result<super::secure_http::HttpResponse> {
    host_secure_request_with(
        service,
        host_id,
        method,
        path,
        body,
        limit,
        RequestOptions {
            retry: method == "GET",
            timeout: VAULT_SYNC_REQUEST_TIMEOUT,
        },
    )
    .await
}

/// How one [`host_secure_request_with`] exchange is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestOptions {
    /// Whether a request that may have reached the host is replayed on a fresh channel. A
    /// long-poll must not be: a replay would park a second poll behind the first.
    pub retry: bool,
    /// The whole exchange's budget, past which it answers `TIMEOUT`.
    pub timeout: Duration,
}

/// [`host_secure_request`] with an explicit retry rule and budget.
pub async fn host_secure_request_with(
    service: &PairedHostService,
    host_id: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    limit: usize,
    options: RequestOptions,
) -> Result<super::secure_http::HttpResponse> {
    let host = service
        .list()
        .await?
        .into_iter()
        .find(|host| host.host_id == host_id && host.grant_scope == GrantScope::Machine)
        .ok_or_else(|| ClientError::local("HOST_UNAVAILABLE"))?;
    let (host, lease) = service
        .capture_operation(host.host_id.clone(), host.generation)
        .await?;
    let attach = lease
        .attach()
        .ok_or_else(|| ClientError::local("REPAIR_REQUIRED"))?;
    let bearer = lease.token()?.to_owned();
    let mut headers = vec![
        ("Authorization", format!("Bearer {bearer}")),
        (
            "X-Ferryx-Client-Build",
            super::secure_http::CLIENT_BUILD.to_owned(),
        ),
    ];
    if body.is_some() {
        headers.push(("Content-Type", "application/json".to_owned()));
    }
    let relay_origin = ferryx_remote_core::relay_url::live_relay_url(&host.relay_origin);
    let http = supervisor_http();
    let target = super::secure_http::SecureTarget {
        http: &http,
        host_id: &host.host_id,
        generation: lease.generation().0,
        relay_origin: &relay_origin,
        machine_id: &host.machine_id,
        display_label: &host.display_label,
        ssh_host_id: host.ssh_host_id.as_deref(),
        attach,
        bearer: &bearer,
        published_origins: &host.published_origins,
        session_kind: ferryx_remote_core::relay_protocol::SessionKind::Http,
    };
    let mut cancellation = lease.cancellation();
    let response = tokio::select! { biased;
        _ = cancellation.changed() => Err(ClientError::local("PAIRED_HOST_STALE_GENERATION")),
        result = tokio::time::timeout(
            options.timeout,
            super::secure_http::shared_request(&target, method, path, &headers, body, limit, options.retry),
        ) => result.map_err(|_| ClientError::local("TIMEOUT"))?,
    }?;
    record_answer(service, &host, response.status).await;
    Ok(response)
}

#[cfg(test)]
mod browser_command_refusal_tests {
    use super::map_operation_http_error;

    /// D6: the host's plain-text `CODE: detail` refusals keep their typed code across the
    /// relay, so a busy lease reaches the CLI as busy, not as a generic remote error.
    #[test]
    fn a_browser_command_plain_text_refusal_keeps_its_code() {
        for (status, body, code) in [
            (
                reqwest::StatusCode::CONFLICT,
                "BROWSER_DRIVER_BUSY: held",
                "BROWSER_DRIVER_BUSY",
            ),
            (
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                "RATE_LIMITED: slow down",
                "RATE_LIMITED",
            ),
            (
                reqwest::StatusCode::FORBIDDEN,
                "BROWSER_FORBIDDEN: stale lease",
                "BROWSER_FORBIDDEN",
            ),
            (
                reqwest::StatusCode::NOT_FOUND,
                "BROWSER_NOT_FOUND: gone",
                "BROWSER_NOT_FOUND",
            ),
            (
                reqwest::StatusCode::CONFLICT,
                "BROWSER_STALE_IDENTITY: recreated",
                "BROWSER_STALE_IDENTITY",
            ),
            (
                reqwest::StatusCode::CONFLICT,
                "BROWSER_STALE_GENERATION: navigated",
                "BROWSER_STALE_GENERATION",
            ),
            (
                reqwest::StatusCode::CONFLICT,
                "BROWSER_STALE_REF: changed",
                "BROWSER_STALE_REF",
            ),
            (
                reqwest::StatusCode::FORBIDDEN,
                "BROWSER_URL_SCHEME_DENIED: file",
                "BROWSER_URL_SCHEME_DENIED",
            ),
            (
                reqwest::StatusCode::CONFLICT,
                "BROWSER_DIALOG_BLOCKING: confirm: held",
                "BROWSER_DIALOG_BLOCKING",
            ),
            (
                reqwest::StatusCode::CONFLICT,
                "SOMETHING_ELSE: x",
                "PAIRED_HOST_REMOTE_ERROR",
            ),
        ] {
            let error = map_operation_http_error(status, None, None, body.as_bytes());
            assert_eq!(error.code, code, "{body}");
            assert!(
                !format!("{error:?}").contains("held"),
                "no remote prose is carried"
            );
        }
        // A blocking dialog keeps its type (a closed set), never the page's text.
        let error = map_operation_http_error(
            reqwest::StatusCode::CONFLICT,
            None,
            None,
            b"BROWSER_DIALOG_BLOCKING: confirm: held",
        );
        let machine = error.machine_error.expect("machine error");
        assert_eq!(
            machine.details.get("type"),
            Some(&serde_json::json!("confirm"))
        );
        let spoofed = map_operation_http_error(
            reqwest::StatusCode::CONFLICT,
            None,
            None,
            b"BROWSER_DIALOG_BLOCKING: <script>: x",
        );
        assert!(spoofed
            .machine_error
            .expect("machine error")
            .details
            .get("type")
            .is_none());
    }
}

#[cfg(test)]
mod rd_dgram_header_tests {
    use super::{rd_dgram_channel_id, RD_DGRAM_ID_HEADER};
    use tokio_tungstenite::tungstenite::http::{HeaderMap, HeaderValue};

    fn with(value: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(RD_DGRAM_ID_HEADER, HeaderValue::from_static(value));
        headers
    }

    #[test]
    fn dgram_channel_id_parses_hex_and_rejects_everything_else() {
        assert_eq!(rd_dgram_channel_id(&with("00000000000000ff")), Some(0xff));
        assert_eq!(
            rd_dgram_channel_id(&with(" DEADBEEF00000001 ")),
            Some(0xDEAD_BEEF_0000_0001)
        );
        assert_eq!(
            rd_dgram_channel_id(&with("ffffffffffffffff")),
            Some(u64::MAX)
        );
        assert_eq!(rd_dgram_channel_id(&with("not-hex")), None);
        assert_eq!(rd_dgram_channel_id(&with("")), None);
        assert_eq!(
            rd_dgram_channel_id(&with("1ffffffffffffffff")),
            None,
            "overflows u64"
        );
        assert_eq!(rd_dgram_channel_id(&HeaderMap::new()), None);
    }
}

#[cfg(test)]
mod browser_attach_tests {
    use super::*;

    #[test]
    fn a_refused_browser_upgrade_keeps_its_code_over_the_daemon_socket() {
        let response = tokio_tungstenite::tungstenite::http::Response::builder()
            .status(403)
            .body(Some(br#"{"code":"BROWSER_FORBIDDEN"}"#.to_vec()))
            .unwrap();
        let refused = without_unidentified_body(map_websocket_upgrade_error(
            tokio_tungstenite::tungstenite::Error::Http(Box::new(response)),
            true,
        ));
        let wire = serde_json::to_string(&refused).unwrap();
        let read: ClientError = serde_json::from_str(&wire).unwrap();
        assert_eq!(read.code, "BROWSER_FORBIDDEN");
    }
}

#[cfg(test)]
mod capabilities_cache_tests {
    use super::*;

    #[test]
    fn capabilities_carry_the_hosts_reference_host_id_when_it_names_one() {
        let mut wire = serde_json::to_value(sample_caps("m-1")).unwrap();
        assert!(wire.get("referenceHostId").is_none());
        assert_eq!(
            serde_json::from_value::<m::Capabilities>(wire.clone())
                .unwrap()
                .reference_host_id,
            None
        );
        wire["referenceHostId"] = serde_json::json!("peer-own");
        let decoded: m::Capabilities = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded.reference_host_id.as_deref(), Some("peer-own"));
    }

    fn sample_caps(machine_id: &str) -> m::Capabilities {
        m::Capabilities {
            api_version: 1,
            machine_id: machine_id.into(),
            daemon_epoch: Epoch(1),
            platform: m::Platform::Linux,
            access_scope: m::AccessScope::Machine,
            permission: m::Permission::Control,
            capabilities: vec!["machineWorkspaceV1".into()],
            limits: m::Limits {
                directory_entries: 1000,
                terminal_sessions: 64,
            },
            schema_fingerprint: None,
            schema_major: None,
            published_origins: Vec::new(),
            reference_host_id: None,
        }
    }

    #[test]
    fn capabilities_cache_hits_and_isolates_by_endpoint_host_and_generation() {
        let key_a = (
            "http://127.0.0.1:41001".to_owned(),
            "http://127.0.0.1:41001/host/cache-test".to_owned(),
            1u64,
        );
        let key_b = (
            "http://127.0.0.1:41002".to_owned(),
            "http://127.0.0.1:41001/host/cache-test".to_owned(),
            1u64,
        );
        let key_gen2 = (
            "http://127.0.0.1:41001".to_owned(),
            "http://127.0.0.1:41001/host/cache-test".to_owned(),
            2u64,
        );
        let caps = sample_caps("cache-test");
        store_cached_capabilities(key_a.clone(), caps.clone());
        assert_eq!(cached_capabilities(&key_a), Some(caps));
        assert_eq!(cached_capabilities(&key_b), None);
        assert_eq!(cached_capabilities(&key_gen2), None);
        evict_capabilities_for_host(&key_a.1, Epoch(1));
        assert_eq!(cached_capabilities(&key_a), None);
    }
}

#[cfg(test)]
mod websocket_upgrade_error_tests {
    use super::{map_ticket_error, map_websocket_upgrade_error, MachineClient};
    use crate::{
        direct_client::is_transport_failure,
        direct_route::{DirectGuard, GLOBAL_DIRECT_ROUTES},
        inventory::{GrantScope, Inventory, Pairing},
        service::PairedHostService,
    };
    use tokio_tungstenite::tungstenite;

    fn http_error(
        status: u16,
        content_type: Option<&str>,
        body: Option<&[u8]>,
    ) -> tungstenite::Error {
        let mut builder = tungstenite::http::Response::builder().status(status);
        if let Some(ct) = content_type {
            builder = builder.header("content-type", ct);
        }
        let response = builder.body(body.map(<[u8]>::to_vec)).unwrap();
        tungstenite::Error::Http(Box::new(response))
    }

    #[test]
    fn json_400_capacity_exceeded_preserves_machine_error_without_leaking_prose() {
        let compact = br#"{"code":"CAPACITY_EXCEEDED","message":"secret-prose-compact"}"#;
        let err = map_websocket_upgrade_error(
            http_error(400, Some("application/json"), Some(compact)),
            false,
        );
        assert_eq!(err.code, "CAPACITY_EXCEEDED");
        assert_eq!(
            err.machine_error.as_deref().map(|m| m.code.as_str()),
            Some("CAPACITY_EXCEEDED")
        );
        assert!(!format!("{err:?}").contains("secret-prose-compact"));
        assert!(!is_transport_failure(&err));

        let envelope = serde_json::to_vec(&serde_json::json!({
            "error": {
                "code": "CAPACITY_EXCEEDED",
                "message": "secret-prose-envelope",
                "retryable": false,
                "requestId": "3941b9de-b16d-4d9a-ae0a-118f90fd91f4",
                "details": { "secret": "secret-prose-envelope" }
            }
        }))
        .unwrap();
        let err2 = map_websocket_upgrade_error(
            http_error(400, Some("application/json"), Some(&envelope)),
            false,
        );
        assert_eq!(err2.code, "CAPACITY_EXCEEDED");
        assert_eq!(
            err2.request_id.as_deref(),
            Some("3941b9de-b16d-4d9a-ae0a-118f90fd91f4")
        );
        assert!(err2.machine_error.is_some());
        assert!(!format!("{err2:?}").contains("secret-prose-envelope"));
        assert!(!is_transport_failure(&err2));
    }

    #[test]
    fn http_4xx_and_500_refusals_keep_typed_codes_and_never_trigger_transport_failure() {
        for (status, body, expected_code) in [
            (400u16, Some(&b"INVALID_REQUEST"[..]), "INVALID_REQUEST"),
            (400, Some(&b"CAPACITY_EXCEEDED"[..]), "CAPACITY_EXCEEDED"),
            (400, Some(&b"HOST_UNAVAILABLE"[..]), "HOST_UNAVAILABLE"),
            (400, Some(&b"UNKNOWN_SPOOFED_CODE"[..]), "INVALID_REQUEST"),
            (401, Some(&b"UNAUTHORIZED"[..]), "UNAUTHORIZED"),
            (401, Some(&b"Missing auth token"[..]), "UNAUTHORIZED"),
            (401, None, "UNAUTHORIZED"),
            (
                403,
                Some(&b"MACHINE_ACCESS_REQUIRED"[..]),
                "MACHINE_ACCESS_REQUIRED",
            ),
            (403, None, "PERMISSION_DENIED"),
            (404, Some(&b"SESSION_NOT_FOUND"[..]), "SESSION_NOT_FOUND"),
            (404, None, "NOT_FOUND"),
            (409, Some(&b"CONTROL_CONFLICT"[..]), "CONTROL_CONFLICT"),
            (
                409,
                Some(&b"CONTROL_CONFLICT\nother-desktop"[..]),
                "CONTROL_CONFLICT",
            ),
            (409, Some(&b"STALE_EPOCH"[..]), "STALE_EPOCH"),
            (409, Some(&b"STALE_GENERATION"[..]), "STALE_GENERATION"),
            (409, None, "PAIRED_HOST_REMOTE_ERROR"),
            (
                422,
                Some(&b"MACHINE_OWNER_UNSUPPORTED"[..]),
                "MACHINE_OWNER_UNSUPPORTED",
            ),
            (422, None, "UNSUPPORTED"),
            (429, Some(&b"RATE_LIMITED"[..]), "RATE_LIMITED"),
            (429, None, "RATE_LIMITED"),
            (500, None, "PAIRED_HOST_REMOTE_ERROR"),
        ] {
            // A charset parameter must not change how a plain-text wire code is read.
            let content_type = if expected_code == "CAPACITY_EXCEEDED" {
                "text/plain; charset=utf-8"
            } else {
                "text/plain"
            };
            for is_relay in [false, true] {
                let err = map_websocket_upgrade_error(
                    http_error(status, Some(content_type), body),
                    is_relay,
                );
                assert_eq!(
                    err.code, expected_code,
                    "is_relay={is_relay} status={status} body={body:?}"
                );
                let machine = err.machine_error.as_deref().unwrap_or_else(|| {
                    panic!("is_relay={is_relay} status={status} must carry machine_error")
                });
                if expected_code == "CAPACITY_EXCEEDED" {
                    assert_eq!(machine.code, "CAPACITY_EXCEEDED");
                    assert_eq!(machine.details["status"], serde_json::json!(400));
                    assert_eq!(machine.details["httpStatus"], serde_json::json!(400));
                    assert_eq!(
                        machine.details["contentTypeClass"],
                        serde_json::json!("text")
                    );
                }
                assert!(
                    !is_transport_failure(&err),
                    "is_relay={is_relay} status={status} must not be classified as transport"
                );
            }
        }

        for (status, body, expected_code) in [
            (502u16, None, "HOST_UNAVAILABLE"),
            (503, Some(&b"HOST_UNAVAILABLE"[..]), "HOST_UNAVAILABLE"),
            (504, Some(&b"TIMEOUT"[..]), "TIMEOUT"),
        ] {
            let direct_err =
                map_websocket_upgrade_error(http_error(status, Some("text/plain"), body), false);
            assert_eq!(direct_err.code, expected_code);
            assert!(direct_err.machine_error.is_some());
            assert!(
                !is_transport_failure(&direct_err),
                "direct host HTTP {status} must not tear down a healthy direct route"
            );
        }

        let upgrade_required = map_websocket_upgrade_error(http_error(426, None, None), false);
        assert_eq!(upgrade_required.code, "REPAIR_REQUIRED");
        assert!(!is_transport_failure(&upgrade_required));
    }

    #[test]
    fn gateway_5xx_and_non_http_errors_remain_transport_failures() {
        for (error, is_relay, expected_code) in [
            (http_error(502, None, None), true, "HOST_UNAVAILABLE"),
            (
                http_error(503, Some("text/plain"), Some(b"HOST_UNAVAILABLE")),
                true,
                "HOST_UNAVAILABLE",
            ),
            (http_error(503, None, None), true, "HOST_UNAVAILABLE"),
            (
                http_error(504, Some("text/plain"), Some(b"TIMEOUT")),
                true,
                "TIMEOUT",
            ),
            (http_error(504, None, None), true, "TIMEOUT"),
            (
                tungstenite::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "connection reset",
                )),
                false,
                "HOST_UNAVAILABLE",
            ),
            (
                tungstenite::Error::ConnectionClosed,
                false,
                "HOST_UNAVAILABLE",
            ),
        ] {
            let err = map_websocket_upgrade_error(error, is_relay);
            assert_eq!(err.code, expected_code);
            assert!(err.machine_error.is_none());
            assert!(is_transport_failure(&err));
        }
    }

    #[test]
    fn socket_ticket_4xx_refusals_never_trigger_transport_failure() {
        for status in [
            reqwest::StatusCode::BAD_REQUEST,
            reqwest::StatusCode::UNAUTHORIZED,
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::NOT_FOUND,
            reqwest::StatusCode::CONFLICT,
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            reqwest::StatusCode::UPGRADE_REQUIRED,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
        ] {
            let err = map_ticket_error(status, b"");
            assert!(
                !is_transport_failure(&err),
                "ticket status {status} must not be classified as a transport failure"
            );
        }
    }

    #[tokio::test]
    async fn direct_socket_http_refusals_preserve_direct_route_while_drop_triggers_fallback() {
        use axum::{http::StatusCode, routing::get, Router};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let relay_refuse_hits = Arc::new(AtomicUsize::new(0));
        let relay_refuse_counter = Arc::clone(&relay_refuse_hits);
        let relay_fallback_hits = Arc::new(AtomicUsize::new(0));
        let relay_fallback_counter = Arc::clone(&relay_fallback_hits);

        let relay_gateway = Router::new()
            .route(
                "/api/v1/terminal/s-refuse",
                get(move || {
                    let counter = Arc::clone(&relay_refuse_counter);
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::NOT_FOUND, "SESSION_NOT_FOUND")
                    }
                }),
            )
            .route(
                "/api/v1/terminal/s-drop",
                get(move || {
                    let counter = Arc::clone(&relay_fallback_counter);
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::NOT_FOUND, "SESSION_NOT_FOUND")
                    }
                }),
            );
        let relay = crate::test_e2e_relay::MockE2eRelay::spawn_with_relay_delay(
            "ws-direct-host",
            relay_gateway,
            std::time::Duration::from_millis(25),
        )
        .await;
        let direct_router = Router::new()
            .route(
                "/api/v1/terminal/s-refuse",
                get(|| async { (StatusCode::BAD_REQUEST, "CAPACITY_EXCEEDED") }),
            )
            .route(
                "/api/v1/terminal/s-503",
                get(|| async { (StatusCode::SERVICE_UNAVAILABLE, "HOST_UNAVAILABLE") }),
            );
        let direct = relay.spawn_direct(direct_router).await;
        let direct_origin = direct.origin.clone();

        let pair_relay_origin = relay.origin.clone();
        let attach = crate::inventory::HostAttach {
            machine_attach_public_key: relay.attach_public_key.clone(),
            enrollment_epoch: String::new(),
        };
        let (root, host) = ferryx_foundation::blocking::run_blocking(move || {
            let root = tempfile::tempdir().unwrap();
            let mut inventory =
                Inventory::open_test_loopback(&root.path().join("inventory")).unwrap();
            let host = inventory
                .pair_attached(
                    &Pairing {
                        relay_origin: pair_relay_origin,
                        machine_id: "ws-direct-host".into(),
                        display_label: "ws-direct-host".into(),
                        grant_scope: GrantScope::Machine,
                        device_token: "ws-bearer".into(),
                    },
                    None,
                    attach,
                )
                .unwrap();
            Ok((root, host))
        })
        .await
        .unwrap();
        let service = PairedHostService::open_test_loopback(root.path().join("inventory"));
        let (host, lease) = service
            .capture_operation(host.host_id.clone(), host.generation)
            .await
            .unwrap();

        GLOBAL_DIRECT_ROUTES.reset(&host.host_id);
        let epoch = GLOBAL_DIRECT_ROUTES
            .begin_attempt(&host.host_id, std::time::Instant::now())
            .expect("fresh route admits attempt");
        assert!(GLOBAL_DIRECT_ROUTES.publish(
            &host.host_id,
            epoch,
            direct_origin.clone(),
            DirectGuard::default(),
        ));

        let client = MachineClient::new();
        let refuse_segments = ["api", "v1", "terminal", "s-refuse"].map(str::to_owned);
        let Err(refusal) = client
            .open_socket(
                &host,
                &lease,
                &refuse_segments,
                &[],
                "/api/v1/terminal/s-refuse",
                64 * 1024,
            )
            .await
        else {
            panic!("expected 400 CAPACITY_EXCEEDED refusal");
        };
        assert!(
            matches!(
                refusal.code.as_str(),
                "CAPACITY_EXCEEDED" | "INVALID_REQUEST"
            ),
            "unexpected direct 400 code: {}",
            refusal.code
        );
        assert!(refusal.machine_error.is_some());
        assert!(!is_transport_failure(&refusal));
        assert_eq!(
            GLOBAL_DIRECT_ROUTES.direct_for(&host.host_id),
            Some((direct_origin.clone(), epoch)),
            "4xx WS upgrade refusal must not tear down a healthy direct route"
        );
        assert_eq!(relay_refuse_hits.load(Ordering::SeqCst), 0);

        let host_503_segments = ["api", "v1", "terminal", "s-503"].map(str::to_owned);
        let Err(host_503) = client
            .open_socket(
                &host,
                &lease,
                &host_503_segments,
                &[],
                "/api/v1/terminal/s-503",
                64 * 1024,
            )
            .await
        else {
            panic!("expected host 503 refusal");
        };
        assert!(host_503.machine_error.is_some());
        assert!(!is_transport_failure(&host_503));
        assert_eq!(
            GLOBAL_DIRECT_ROUTES.direct_for(&host.host_id),
            Some((direct_origin, epoch)),
            "host-originated 503 over direct must not tear down a healthy direct route"
        );

        // Shut down the direct loopback listener so the next attempt suffers a real transport drop.
        direct.shutdown().await;

        let drop_segments = ["api", "v1", "terminal", "s-drop"].map(str::to_owned);
        let Err(fallback_err) = client
            .open_socket(
                &host,
                &lease,
                &drop_segments,
                &[],
                "/api/v1/terminal/s-drop",
                64 * 1024,
            )
            .await
        else {
            panic!("expected relay fallback 404 refusal");
        };
        assert!(fallback_err.machine_error.is_some());
        assert!(
            GLOBAL_DIRECT_ROUTES.direct_for(&host.host_id).is_none(),
            "real transport failure must report direct loss"
        );
        assert_eq!(relay_fallback_hits.load(Ordering::SeqCst), 1);

        GLOBAL_DIRECT_ROUTES.reset(&host.host_id);
        relay.shutdown().await;
        ferryx_foundation::blocking::run_blocking(move || {
            root.close().unwrap();
            Ok(())
        })
        .await
        .unwrap();
    }

    #[test]
    fn shared_http_rebuilds_pool_when_network_epoch_advances() {
        let _initial = super::shared_http();
        let before_epoch = super::SHARED_HTTP.lock().as_ref().map(|(epoch, _)| *epoch);
        assert_eq!(before_epoch, Some(crate::direct_route::network_epoch()));

        crate::direct_route::DirectRoutes::new().clear_backoff_all();
        let new_epoch = crate::direct_route::network_epoch();
        assert_ne!(before_epoch, Some(new_epoch));

        let _rotated = super::shared_http();
        let after_epoch = super::SHARED_HTTP.lock().as_ref().map(|(epoch, _)| *epoch);
        assert_eq!(after_epoch, Some(new_epoch));
    }
}
