//! The Supervisor view over the gateway: a paired phone reads the same snapshot the desktop
//! shows and pauses or resumes one lane. Changes reach it as `supervisorChanged` machine events.
//!
//! Access follows agent control: a mirror device is refused outright, a view-only machine device
//! may read, and only a machine Control device may pause. The lane key travels in the body
//! because the relay's path segments do not admit every key a person might name.

use super::*;

use crate::hub_runtime::{HubStartError, LanePauseError};
pub use ferryx_daemon_client::remote::server::supervisor_api::{
    SUPERVISOR_AGENT_MEMORY_SYNC_CAPABILITY, SUPERVISOR_CAPABILITY,
    SUPERVISOR_CHAT_PEER_CAPABILITY, SUPERVISOR_LANE_LIFECYCLE_CAPABILITY,
    SUPERVISOR_MEMORY_SYNC_CAPABILITY, SUPERVISOR_OBSERVE_CAPABILITY, SUPERVISOR_PEER_CAPABILITY,
    SUPERVISOR_SETTINGS_CAPABILITY,
};

/// The wire code an ended lane (closed, failed or verified done) is refused with.
pub const SUPERVISOR_INVALID_STATE_CODE: &str = "INVALID_STATE";

/// The wire code a daemon without an open hub answers with, as the desktop's own request does.
pub const SUPERVISOR_UNAVAILABLE_CODE: &str = "SUPERVISOR_UNAVAILABLE";

/// The wire code a standby daemon answers with: another machine holds the supervisor lease.
pub const SUPERVISOR_STANDBY_CODE: &str = "SUPERVISOR_STANDBY";

#[path = "supervisor_bots_api.rs"]
pub mod bots;

#[path = "supervisor_peer_api.rs"]
pub mod peer;

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorBotQuery {
    #[serde(default)]
    pub supervisor_id: Option<String>,
}

pub fn extract_supervisor_id_opt(value: &mut serde_json::Value) -> Result<Option<String>, ()> {
    let Some(obj) = value.as_object_mut() else {
        return Ok(None);
    };
    let Some(raw) = obj.remove("supervisorId") else {
        return Ok(None);
    };
    match raw {
        // An explicit null is not "absent": it is refused like any other non-string.
        serde_json::Value::String(id) => Ok(Some(id)),
        _ => Err(()),
    }
}

/// The one bot a request names through its query and body; two different ids are refused.
pub fn merge_bot_ids(
    query: Option<String>,
    body: Option<String>,
) -> Result<Option<String>, Response> {
    match (query, body) {
        (Some(query), Some(body)) if query != body => Err(reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "supervisorId in the query and the body differ",
        )),
        (query, body) => Ok(query.or(body)),
    }
}

pub async fn require_hosted_bot_http(
    state: &RemoteGatewayState,
    supervisor_id: Option<&str>,
    absent: crate::hub_runtime::AbsentBot,
) -> Result<(), Response> {
    crate::hub_runtime::require_hosted_bot_async(Some(state), supervisor_id, absent)
        .await
        .map(|_| ())
        .map_err(|failure| service_refusal(&failure))
}

fn supervisor_id_from_bytes(body: &axum::body::Bytes) -> Result<Option<String>, Response> {
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(None);
    }
    let mut value: serde_json::Value = serde_json::from_slice(body)
        .map_err(|_| reference_chat_error(ScopeErrorCode::InvalidRequest, "invalid JSON body"))?;
    extract_supervisor_id_opt(&mut value).map_err(|()| {
        reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "supervisorId must be a string",
        )
    })
}

/// `POST /api/v1/supervisor/observe`: a standby's observation of its own panes (keystrokes,
/// relayed input, worker report), applied here as if local with `host_id` the paired host key
/// this holder binds the sender machine's panes under.
/// A machine Control device: a same-account machine peer regardless of the agent-control
/// switch, any other device only when the policy admits it. The sender is the machine the
/// account vouched for (else the device's installation id), never a body field; a view-only or
/// mirror device is refused (403) before the body is read.
pub async fn http_observe(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<SupervisorBotQuery>,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let device = match agent_control_service::http_machine_peer_async(&state, &headers, true).await
    {
        Ok(device) => device,
        Err(response) => return *response,
    };
    let Ok(Json(mut observation)) = body else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the body must be one observation",
        );
    };
    let Ok(body_bot) = extract_supervisor_id_opt(&mut observation) else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "supervisorId must be a string",
        );
    };
    let supervisor_id = match merge_bot_ids(query.supervisor_id, body_bot) {
        Ok(bot_id) => bot_id,
        Err(response) => return response,
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        supervisor_id.as_deref(),
        crate::hub_runtime::AbsentBot::Default,
    )
    .await
    {
        return response;
    }
    let hosts = crate::supervisor_move::paired_host_views().await;
    let sender = crate::hub_runtime::Observer {
        account_machine: device.account_machine_id.as_deref(),
        installation: device.installation_id.as_deref(),
    };
    match crate::hub_runtime::apply_observation(sender, &hosts, observation).await {
        Ok(value) => {
            crate::hub_runtime::mark_changed(&value);
            no_store(value)
        }
        Err(failure) => service_refusal(&failure),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct LaneLifecycleBody {
    operation: String,
    #[serde(default)]
    body: serde_json::Value,
    #[serde(
        default,
        deserialize_with = "ferryx_agent_control_proto::fence::deserialize_optional_supervisor_id"
    )]
    supervisor_id: Option<String>,
}

/// `POST /api/v1/supervisor/lane-lifecycle`: a standby machine forwards desktop lane-lifecycle
/// operations (`read`, `identities`, `apply`, `pin-tabs`, `import`, `order`) to the holder so
/// sidebar state stays single-source across machines. Always executes against this machine's
/// local hub only (never re-forwards) and returns the hub's `{status, value}` envelope inside
/// 200 OK so domain statuses such as 409 conflict cross the paired transport intact.
pub async fn http_lane_lifecycle(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<SupervisorBotQuery>,
    body: Result<Json<LaneLifecycleBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(response) =
        agent_control_service::http_machine_peer_async(&state, &headers, true).await
    {
        return *response;
    }
    let Ok(Json(mut request)) = body else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the body must be a lane lifecycle request",
        );
    };
    let body_bot = match extract_supervisor_id_opt(&mut request.body) {
        Ok(bot) => bot,
        Err(()) => {
            return reference_chat_error(
                ScopeErrorCode::InvalidRequest,
                "supervisorId must be a string",
            );
        }
    };
    let bot_id = match merge_bot_ids(request.supervisor_id, body_bot)
        .and_then(|body| merge_bot_ids(query.supervisor_id, body))
    {
        Ok(bot_id) => bot_id,
        Err(response) => return response,
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        bot_id.as_deref(),
        crate::hub_runtime::AbsentBot::Default,
    )
    .await
    {
        return response;
    }
    match crate::hub_runtime::lane_lifecycle_local(&request.operation, request.body).await {
        Ok((status, value)) => no_store(serde_json::json!({ "status": status, "value": value })),
        Err(failure) => service_refusal(&failure),
    }
}

/// `POST /api/v1/supervisor/pause` body. With `laneKey` it pauses or resumes that one lane (the
/// original contract). Without it the owner pauses or resumes the whole supervisor (`{paused}`,
/// the frozen panel contract): the hub-wide flag recovery and answers read before they act.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PauseBody {
    #[serde(default)]
    lane_key: Option<String>,
    paused: bool,
    #[serde(
        default,
        deserialize_with = "ferryx_agent_control_proto::fence::deserialize_present_supervisor_id"
    )]
    supervisor_id: Option<String>,
}

pub async fn http_snapshot(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    if let Err(response) = agent_control_service::http_device_async(&state, &headers, false).await {
        return response;
    }
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        );
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        query.supervisor_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(crate::hub_runtime::supervisor_snapshot(&state).await),
    )
        .into_response()
}

/// `GET /api/v1/supervisor/panel`: the whole panel in one snapshot. Owner only: it carries
/// prompt bodies, so only a machine Control device agent control admits may read it.
pub async fn http_panel(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    if let Err(response) = agent_control_service::http_device_async(&state, &headers, true).await {
        return response;
    }
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        );
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        query.supervisor_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    no_store(serde_json::json!(
        crate::hub_runtime::supervisor_panel(&state).await
    ))
}

/// `GET /api/v1/supervisor/prs`: the pull-request lane, ordered by who acts next. Owner only,
/// like the panel. Before the hub's first refresh (or without a hub generation in this daemon)
/// it is an empty lane with `outage: null` and `refreshedAtMs: 0`; a signed-out or missing `gh`
/// is an empty lane naming the outage, never an error status. The body is the lane's feed
/// (`{status, prs, outage, refreshedAtMs}`), the same shape as the desktop read and `panel.prs`.
pub async fn http_prs(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    if let Err(response) = agent_control_service::http_device_async(&state, &headers, true).await {
        return response;
    }
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        );
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        query.supervisor_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    let lane =
        crate::hub_runtime::supervisor_prs().unwrap_or(ferryx_hub::supervisor::pr_lane::PrLane {
            prs: Vec::new(),
            outage: None,
            refreshed_at_ms: 0,
        });
    no_store(serde_json::json!(lane.feed()))
}

/// `GET /api/v1/fleet/sessions`: `{sessions}` in the fleet shape. Owner only. This gateway has
/// no path to the hub's paired-host fleet, so the list is this computer's sessions mapped the
/// same way the hub maps each machine.
pub async fn http_fleet_sessions(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = agent_control_service::http_device_async(&state, &headers, true).await {
        return response;
    }
    let sessions = crate::hub_runtime::panel_autonomy::fleet_sessions(&state).await;
    crate::hub_runtime::admitted_is_hosted();
    no_store(serde_json::json!({ "sessions": sessions }))
}

pub async fn http_pause(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
    body: Result<Json<PauseBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let device = match agent_control_service::http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        );
    };
    let Ok(Json(body)) = body else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the pause body must be {paused} or {laneKey, paused}",
        );
    };
    let bot_id = match merge_bot_ids(query.supervisor_id, body.supervisor_id) {
        Ok(bot_id) => bot_id,
        Err(response) => return response,
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        bot_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    let by = format!("remote:{}", device.id);
    let Some(lane_key) = body.lane_key else {
        return match crate::hub_runtime::set_supervisor_paused(&state, body.paused, &by).await {
            Ok(changed) => {
                no_store(serde_json::json!({ "paused": body.paused, "changed": changed }))
            }
            Err(error) => control_refusal(&error),
        };
    };
    match crate::hub_runtime::set_lane_paused(&state, &lane_key, body.paused, &by).await {
        Ok(changed) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({
                "laneKey": lane_key,
                "paused": body.paused,
                "changed": changed,
            })),
        )
            .into_response(),
        Err(error) => pause_refusal(&error),
    }
}

/// The machine error envelope one direct-control refusal answers with.
fn control_refusal(error: &crate::hub_runtime::SupervisorControlError) -> Response {
    use crate::hub_runtime::SupervisorControlError as Refused;
    use ferryx_hub::supervisor::undo::UndoError;
    let status = match error {
        Refused::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        Refused::NoOwnerHome => StatusCode::BAD_REQUEST,
        Refused::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
        Refused::Undo(UndoError::NotSupported) => StatusCode::UNPROCESSABLE_ENTITY,
        Refused::Undo(UndoError::Nothing(_)) => StatusCode::NOT_FOUND,
        Refused::Undo(UndoError::Stale(_)) => StatusCode::CONFLICT,
        Refused::Undo(UndoError::Storage(_)) => StatusCode::INTERNAL_SERVER_ERROR,
        Refused::Undo(UndoError::Failed(_)) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    machine_error_with_details(
        status,
        error.code(),
        &error.to_string(),
        serde_json::Map::new(),
    )
}

/// `POST /api/v1/supervisor/actions/{id}/undo`: the panel's Undo on one action-log line. Only a
/// machine Control device the agent-control policy admits may undo; no body.
pub async fn http_action_undo(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
    body: axum::body::Bytes,
) -> Response {
    let device = match agent_control_service::http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        );
    };
    let body_bot = match supervisor_id_from_bytes(&body) {
        Ok(bot) => bot,
        Err(response) => return response,
    };
    let bot_id = match merge_bot_ids(query.supervisor_id, body_bot) {
        Ok(bot_id) => bot_id,
        Err(response) => return response,
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        bot_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    let Ok(id) = id.parse::<i64>() else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the action id must be a number",
        );
    };
    tracing::info!(device = %device.id, id, "supervisor action undo requested");
    match crate::hub_runtime::undo_supervisor_action(&state, id).await {
        Ok(()) => no_store(serde_json::json!({ "undone": id })),
        Err(error) => control_refusal(&error),
    }
}

/// The machine error envelope one pause refusal answers with.
pub fn pause_refusal(error: &LanePauseError) -> Response {
    let message = error.to_string();
    let (status, code) = match error {
        LanePauseError::Unavailable => {
            (StatusCode::SERVICE_UNAVAILABLE, SUPERVISOR_UNAVAILABLE_CODE)
        }
        LanePauseError::NotFound(_) => (StatusCode::NOT_FOUND, "NOT_FOUND"),
        LanePauseError::Ended(_) => (StatusCode::CONFLICT, SUPERVISOR_INVALID_STATE_CODE),
        LanePauseError::Storage(_) => (StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR"),
        LanePauseError::Supervisor(failure) => return service_refusal(failure),
    };
    machine_error_with_details(status, code, &message, serde_json::Map::new())
}

/// `POST /api/v1/supervisor/start`: start the stopped hub, as `ferryx hub start` does. No body.
/// Only a machine Control device the agent-control policy admits may start it; the daemon is
/// never restarted, so live PTY sessions stay up.
pub async fn http_start(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
    body: axum::body::Bytes,
) -> Response {
    let device = match agent_control_service::http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        );
    };
    let body_bot = match supervisor_id_from_bytes(&body) {
        Ok(bot) => bot,
        Err(response) => return response,
    };
    let bot_id = match merge_bot_ids(query.supervisor_id, body_bot) {
        Ok(bot_id) => bot_id,
        Err(response) => return response,
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        bot_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    let by = format!("remote:{}", device.id);
    match crate::hub_runtime::start_supervisor(&state, &by).await {
        Ok(started) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({ "started": started })),
        )
            .into_response(),
        Err(error) => start_refusal(&error),
    }
}

/// The machine error envelope one start refusal answers with. A standby names the holder in
/// `details` as `{holderMachineId, holderLabel}`.
pub fn start_refusal(error: &HubStartError) -> Response {
    let mut details = serde_json::Map::new();
    let (status, code) = match error {
        HubStartError::Unavailable => {
            (StatusCode::SERVICE_UNAVAILABLE, SUPERVISOR_UNAVAILABLE_CODE)
        }
        HubStartError::HandedOver => (StatusCode::CONFLICT, SUPERVISOR_INVALID_STATE_CODE),
        HubStartError::Storage(_) => (StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR"),
        HubStartError::Standby {
            holder_machine_id,
            holder_label,
        } => {
            details.insert(
                "holderMachineId".into(),
                serde_json::json!(holder_machine_id),
            );
            details.insert("holderLabel".into(), serde_json::json!(holder_label));
            (StatusCode::CONFLICT, SUPERVISOR_STANDBY_CODE)
        }
    };
    machine_error_with_details(status, code, &error.to_string(), details)
}

/// The machine error envelope a setup refusal answers with. A standby names the holder in
/// `details` as `{holderMachineId, holderLabel}`.
fn setup_refusal(error: &crate::hub_runtime::SetupError) -> Response {
    if let crate::hub_runtime::SetupError::Standby(failure) = error {
        return service_refusal(failure);
    }
    let code = error.code();
    let status = match code {
        SUPERVISOR_UNAVAILABLE_CODE => StatusCode::SERVICE_UNAVAILABLE,
        // Retryable: Slack did not name the owner's team yet; nothing was provisioned.
        crate::hub_runtime::SLACK_TEAM_UNRESOLVED => StatusCode::SERVICE_UNAVAILABLE,
        SUPERVISOR_INVALID_STATE_CODE => StatusCode::CONFLICT,
        other => StatusCode::from_u16(ferryx_hub::supervisor::request::status_for_code(other))
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
    };
    machine_error_with_details(status, code, &error.to_string(), serde_json::Map::new())
}

/// `GET /api/v1/supervisor/setup`: the shared SetupStatus. Any non-mirror device may read it.
pub async fn http_setup_status(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    if let Err(response) = agent_control_service::http_device_async(&state, &headers, false).await {
        return response;
    }
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        );
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        query.supervisor_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    match crate::hub_runtime::supervisor_setup_status(&state).await {
        Ok(value) => no_store(value),
        Err(error) => setup_refusal(&error),
    }
}

/// `POST /api/v1/supervisor/setup` `{importMemory, projects: [{name, path}]}`: runs automatic
/// setup. Only a machine Control device the agent-control policy admits may run it; the daemon
/// is never restarted, so live PTY sessions stay up.
pub async fn http_setup_run(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(response) = agent_control_service::http_device_async(&state, &headers, true).await {
        return response;
    }
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        );
    };
    let Ok(Json(mut value)) = body else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the setup body must be {importMemory, projects: [{name, path}]}",
        );
    };
    let Ok(body_bot) = extract_supervisor_id_opt(&mut value) else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "supervisorId must be a string",
        );
    };
    let bot_id = match merge_bot_ids(query.supervisor_id, body_bot) {
        Ok(bot_id) => bot_id,
        Err(response) => return response,
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        bot_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    let Ok(request) = serde_json::from_value::<crate::hub_runtime::SetupRunRequest>(value) else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the setup body must be {importMemory, projects: [{name, path}]}",
        );
    };
    match crate::hub_runtime::supervisor_setup_run(&state, request).await {
        Ok(value) => no_store(value),
        Err(error) => setup_refusal(&error),
    }
}

/// The owner gate of the settings routes: a machine Control device the agent-control policy
/// admits, naming a bot this daemon hosts.
async fn require_settings_owner(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Result<Option<String>, Response> {
    agent_control_service::http_device_async(state, headers, true).await?;
    let Ok(axum::extract::Query(query)) = query else {
        return Err(reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        ));
    };
    require_hosted_bot_http(
        state,
        query.supervisor_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await?;
    Ok(query.supervisor_id)
}

/// `GET /api/v1/supervisor/project-memory`: the per-project decision switches. Owner only.
pub async fn http_project_memory(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    if let Err(response) = require_settings_owner(&state, &headers, query).await {
        return response;
    }
    let request = crate::daemon::protocol::SupervisorSetupAction::ProjectMemory;
    match crate::hub_runtime::supervisor_setup(&state, request).await {
        Ok(value) => no_store(value),
        Err(error) => setup_refusal(&error),
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectMemoryWrite {
    repo_identity: String,
    enabled: bool,
}

/// `POST /api/v1/supervisor/project-memory` `{repoIdentity, enabled}`: turns one switch and
/// answers the fresh list. Owner only.
pub async fn http_set_project_memory(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(response) = require_settings_owner(&state, &headers, query).await {
        return response;
    }
    let Some(write) = body
        .ok()
        .and_then(|Json(value)| serde_json::from_value::<ProjectMemoryWrite>(value).ok())
    else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the body must be {repoIdentity, enabled}",
        );
    };
    let request = crate::daemon::protocol::SupervisorSetupAction::SetProjectMemory {
        repo_identity: write.repo_identity,
        enabled: write.enabled,
    };
    match crate::hub_runtime::supervisor_setup(&state, request).await {
        Ok(value) => no_store(value),
        Err(error) => setup_refusal(&error),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CronProxyRequest {
    method: String,
    path: String,
    #[serde(default)]
    body: Option<serde_json::Value>,
}

/// `POST /api/v1/supervisor/cron` `{method, path, body?}`: the desktop's `cmd_hub_cron` for a
/// paired owner device, with the same route allow list. Answers `{status, value}`. Owner only.
pub async fn http_cron(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let supervisor_id = match require_settings_owner(&state, &headers, query).await {
        Ok(supervisor_id) => supervisor_id,
        Err(response) => return response,
    };
    let Some(request) = body
        .ok()
        .and_then(|Json(value)| serde_json::from_value::<CronProxyRequest>(value).ok())
    else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the body must be {method, path, body?}",
        );
    };
    match crate::ipc_supervisor::hub_cron(request.method, request.path, request.body, supervisor_id)
        .await
    {
        Ok(value) => no_store(value),
        Err(error) => cron_refusal(&error),
    }
}

fn cron_refusal(error: &crate::ipc::IpcError) -> Response {
    use crate::ipc::IpcErrorCode;
    let status = match error.code {
        IpcErrorCode::InvalidRequest => StatusCode::BAD_REQUEST,
        IpcErrorCode::HostUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let code = serde_json::to_value(&error.code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "INTERNAL_ERROR".to_owned());
    machine_error_with_details(status, &code, &error.message, serde_json::Map::new())
}

/// `POST /api/v1/supervisor/adopt-all`: adopts every adoptable legacy lane as the owner.
/// Machine Control devices only.
pub async fn http_adopt_all(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
    body: axum::body::Bytes,
) -> Response {
    let device = match agent_control_service::http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        );
    };
    let body_bot = match supervisor_id_from_bytes(&body) {
        Ok(bot) => bot,
        Err(response) => return response,
    };
    let bot_id = match merge_bot_ids(query.supervisor_id, body_bot) {
        Ok(bot_id) => bot_id,
        Err(response) => return response,
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        bot_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    let caller = crate::hub_runtime::SupervisorCaller::Remote {
        device_id: device.id.clone(),
    };
    match crate::hub_runtime::supervisor_adopt_all(&state, caller).await {
        Ok(value) => no_store(value),
        Err(error) => setup_refusal(&error),
    }
}

/// The machine error envelope a shared supervisor service refusal answers with: its own HTTP
/// status (400/403/404/409/503) and stable code.
pub fn service_refusal(failure: &ferryx_hub::supervisor::request::RequestFailure) -> Response {
    let status = StatusCode::from_u16(failure.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut details = serde_json::Map::new();
    if let Some((holder_machine_id, holder_label)) = &failure.holder {
        details.insert(
            "holderMachineId".into(),
            serde_json::json!(holder_machine_id),
        );
        details.insert("holderLabel".into(), serde_json::json!(holder_label));
    }
    if let Some(user_message) = &failure.user_message {
        details.insert("userMessage".into(), serde_json::json!(user_message));
    }
    if let Some(action) = &failure.action {
        details.insert("action".into(), serde_json::json!(action));
    }
    machine_error_with_details(status, &failure.code, &failure.message, details)
}

pub fn no_store(value: serde_json::Value) -> Response {
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(value),
    )
        .into_response()
}

/// `POST /api/v1/supervisor/request`: one unified request envelope. Mirror devices are refused
/// (403) and only machine Control devices the agent-control policy admits may send it; a
/// standby of the same account forwarding its owner's request is admitted regardless of the
/// switch. The device never names the actor, the daemon's owner identity is used.
pub async fn http_request(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let device = match agent_control_service::http_machine_peer_async(&state, &headers, true).await
    {
        Ok(device) => device,
        Err(response) => return *response,
    };
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        );
    };
    let Ok(Json(mut envelope)) = body else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the body must be a supervisor request envelope",
        );
    };
    let Ok(body_bot) = extract_supervisor_id_opt(&mut envelope) else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "supervisorId must be a string",
        );
    };
    let bot_id = match merge_bot_ids(query.supervisor_id, body_bot) {
        Ok(bot_id) => bot_id,
        Err(response) => return response,
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        bot_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    let caller = crate::hub_runtime::SupervisorCaller::Remote {
        device_id: device.id.clone(),
    };
    match crate::hub_runtime::supervisor_request(&state, caller, envelope).await {
        Ok(receipt) => no_store(receipt),
        Err(failure) => service_refusal(&failure),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ConversationQuery {
    project_id: String,
    #[serde(default)]
    after: Option<i64>,
    #[serde(default)]
    supervisor_id: Option<String>,
}

/// `GET /api/v1/supervisor/conversation?projectId=...&after=...`.
pub async fn http_conversation(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<ConversationQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    let device = match agent_control_service::http_device_async(&state, &headers, false).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be projectId[&after]",
        );
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        query.supervisor_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    let caller = crate::hub_runtime::SupervisorCaller::Remote {
        device_id: device.id.clone(),
    };
    match crate::hub_runtime::supervisor_conversation(
        &state,
        caller,
        &query.project_id,
        query.after.unwrap_or(0),
    )
    .await
    {
        Ok(page) => no_store(page),
        Err(failure) => service_refusal(&failure),
    }
}

/// `POST /api/v1/supervisor/converse {text, mentions, requestId}`: one owner message answered
/// by the supervisor on the `app` channel; both rows land in the app transcript. Only a machine
/// Control device the agent-control policy admits may send it; any other device is 403.
pub async fn http_converse(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let device = match agent_control_service::http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        );
    };
    let Ok(Json(mut value)) = body else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the body must be {text, mentions, requestId}",
        );
    };
    let Ok(body_bot) = extract_supervisor_id_opt(&mut value) else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "supervisorId must be a string",
        );
    };
    let bot_id = match merge_bot_ids(query.supervisor_id, body_bot) {
        Ok(bot_id) => bot_id,
        Err(response) => return response,
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        bot_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    let Ok(input) =
        serde_json::from_value::<ferryx_hub::supervisor::transcript::ConverseInput>(value)
    else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the body must be {text, mentions, requestId}",
        );
    };
    let caller = crate::hub_runtime::SupervisorCaller::Remote {
        device_id: device.id.clone(),
    };
    match crate::hub_runtime::supervisor_converse(&state, caller, input).await {
        Ok(answer) => no_store(answer),
        Err(failure) => service_refusal(&failure),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TranscriptQuery {
    #[serde(default)]
    cursor: Option<i64>,
    #[serde(default)]
    supervisor_id: Option<String>,
}

/// `GET /api/v1/supervisor/transcript?cursor=`: one page of the app transcript, oldest first.
pub async fn http_transcript(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<axum::extract::Query<TranscriptQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if let Err(response) = agent_control_service::http_device_async(&state, &headers, false).await {
        return response;
    }
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(ScopeErrorCode::InvalidRequest, "the query must be [cursor]");
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        query.supervisor_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    match crate::hub_runtime::supervisor_transcript(&state, query.cursor.unwrap_or(0)).await {
        Ok(page) => no_store(page),
        Err(failure) => service_refusal(&failure),
    }
}

/// `GET /api/v1/supervisor/memory`: the owner's native memory receipts with their provenance.
/// Without the engine in this daemon it is 503 `MEMORY_UNAVAILABLE`, never an empty success.
pub async fn http_memory(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    let device = match agent_control_service::http_device_async(&state, &headers, false).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        );
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        query.supervisor_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    let caller = crate::hub_runtime::SupervisorCaller::Remote {
        device_id: device.id.clone(),
    };
    match crate::hub_runtime::supervisor_memory(&state, caller).await {
        Ok(value) => no_store(value),
        Err(failure) => service_refusal(&failure),
    }
}

/// `POST /api/v1/supervisor/memory`: a `teach` or `forget` envelope, served like any request.
pub async fn http_memory_post(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let device = match agent_control_service::http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        );
    };
    let Ok(Json(mut envelope)) = body else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the body must be a teach or forget envelope",
        );
    };
    let Ok(body_bot) = extract_supervisor_id_opt(&mut envelope) else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "supervisorId must be a string",
        );
    };
    let bot_id = match merge_bot_ids(query.supervisor_id, body_bot) {
        Ok(bot_id) => bot_id,
        Err(response) => return response,
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        bot_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    if !matches!(
        envelope.get("action").and_then(serde_json::Value::as_str),
        Some("teach" | "forget")
    ) {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the memory route takes only teach or forget",
        );
    }
    let caller = crate::hub_runtime::SupervisorCaller::Remote {
        device_id: device.id.clone(),
    };
    match crate::hub_runtime::supervisor_request(&state, caller, envelope).await {
        Ok(receipt) => no_store(receipt),
        Err(failure) => service_refusal(&failure),
    }
}

/// The machine error envelope a move refusal answers with (`SUPERVISOR_STANDBY` details
/// `{holderMachineId, holderLabel}`, `SUPERVISOR_FORCE_REQUIRED` details
/// `{holderLabel, checkpointAt}`).
fn move_refusal(error: crate::supervisor_checkpoint::MoveError) -> Response {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    machine_error_with_details(status, &error.code, &error.message, *error.details)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct AdoptArchivedBody {
    /// The archived goals to adopt; missing or empty adopts every adoptable goal (`--all`).
    #[serde(default)]
    goal_ids: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "ferryx_agent_control_proto::fence::deserialize_present_supervisor_id"
    )]
    supervisor_id: Option<String>,
}

/// `POST /api/v1/supervisor/adopt-archived` on the machine whose archived supervisor owns the
/// goals: `ferryx hub adopt-archived` for a phone (and for a Windows standby, whose CLI may not
/// mutate the supervisor over the daemon socket). Each listed goal is adopted with one
/// [`crate::hub_runtime::adopt_archived_in_process`] call, submitting it to the holder in
/// process (never over the daemon socket); no ids adopts every adoptable goal. Answers 200
/// `{adopted: [AdoptReport...]}` as the CLI prints it, a goal whose adoption failed as a whole
/// reported as `{goalId, adopted: false, error}`. When every entry failed with an error, the
/// first error is the typed answer instead, so a refused send is never a success. A machine
/// Control device the agent-control policy admits only, as for a move; not a machine-peer
/// route.
pub async fn http_adopt_archived(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
    body: Result<Json<AdoptArchivedBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let device = match agent_control_service::http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        );
    };
    let Ok(Json(body)) = body else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the body must be {goalIds?}",
        );
    };
    let bot_id = match merge_bot_ids(query.supervisor_id, body.supervisor_id) {
        Ok(bot_id) => bot_id,
        Err(response) => return response,
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        bot_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    let selections: Vec<Option<String>> = match body.goal_ids.filter(|ids| !ids.is_empty()) {
        Some(ids) => ids.into_iter().map(Some).collect(),
        None => vec![None],
    };
    let mut adopted = Vec::new();
    for selection in selections {
        match crate::hub_runtime::adopt_archived_in_process(&state, &device.id, selection.clone())
            .await
        {
            Ok(reports) => {
                adopted.extend(
                    reports
                        .into_iter()
                        .map(|report| serde_json::to_value(report).unwrap_or_default()),
                );
            }
            Err(failure) => adopted.push(serde_json::json!({
                "goalId": selection,
                "adopted": false,
                "error": failure.to_json(),
            })),
        }
    }
    match all_failed(&adopted) {
        Some(failure) => service_refusal(&failure),
        None => no_store(serde_json::json!({ "adopted": adopted })),
    }
}

/// The first entry's refusal when every adopt entry carries an error (and there is at least
/// one), read back from its `RequestFailure::to_json` shape; `None` otherwise.
fn all_failed(
    adopted: &[serde_json::Value],
) -> Option<ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::RequestFailure;
    let errors: Vec<&serde_json::Value> = adopted
        .iter()
        .filter_map(|entry| entry.get("error").filter(|error| !error.is_null()))
        .collect();
    if errors.is_empty() || errors.len() != adopted.len() {
        return None;
    }
    let error = errors[0];
    let text = |key: &str| {
        error
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    let code = text("code").unwrap_or_else(|| "INTERNAL".to_owned());
    let mut failure = RequestFailure::new(&code, text("message").unwrap_or_default());
    if let Some(status) = error
        .get("status")
        .and_then(serde_json::Value::as_u64)
        .and_then(|s| u16::try_from(s).ok())
    {
        failure.status = status;
    }
    if error.get("holderMachineId").is_some() || error.get("holderLabel").is_some() {
        failure.holder = Some((text("holderMachineId"), text("holderLabel")));
    }
    Some(failure)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ReleaseToBody {
    target_machine_id: String,
    #[serde(
        default,
        deserialize_with = "ferryx_agent_control_proto::fence::deserialize_present_supervisor_id"
    )]
    supervisor_id: Option<String>,
    /// The target's capabilities that the release depends on; a build that sends none is old.
    #[serde(default)]
    capabilities: Vec<String>,
}

impl ReleaseToBody {
    /// The refusal of a target that could not open this hub's database; `None` when it can.
    pub(crate) fn target_refusal(&self) -> Option<crate::supervisor_checkpoint::MoveError> {
        use ferryx_agent_control_proto::fence;
        let reads_work_core = ferryx_agent_control_proto::capability_advertised(
            &self.capabilities,
            fence::SUPERVISOR_WORK_CORE_CAPABILITY,
        );
        (!reads_work_core).then(|| {
            crate::supervisor_checkpoint::MoveError::new(
                409,
                fence::SUPERVISOR_PEER_TOO_OLD,
                "the machine taking the supervisor cannot open this hub; update it first",
            )
        })
    }
}

/// `POST /api/v1/supervisor/release-to` on the holder, reached by the move target over the
/// paired encrypted channel: stops the hub, publishes the final checkpoint and releases the
/// lease reserved for `targetMachineId`. Answers `{checkpointId}`. A target without
/// `supervisorWorkCoreV1` in `capabilities` is refused with 409 `SUPERVISOR_PEER_TOO_OLD`. A
/// same-account machine peer is admitted regardless of the agent-control switch.
pub async fn http_release_to(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
    body: Result<Json<ReleaseToBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(response) =
        agent_control_service::http_machine_peer_async(&state, &headers, true).await
    {
        return *response;
    }
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        );
    };
    let Ok(Json(body)) = body else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the body must be {targetMachineId}",
        );
    };
    // Before the hub stops: a refused target leaves it running and the lease where it is.
    if let Some(refusal) = body.target_refusal() {
        return move_refusal(refusal);
    }
    let bot_id = match merge_bot_ids(query.supervisor_id, body.supervisor_id) {
        Ok(bot_id) => bot_id,
        Err(response) => return response,
    };
    if let Err(response) = require_hosted_bot_http(
        &state,
        bot_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return response;
    }
    match crate::hub_runtime::release_supervisor_to(&body.target_machine_id).await {
        Ok(checkpoint_id) => {
            crate::hub_runtime::mark_committed();
            no_store(serde_json::json!({ "checkpointId": checkpoint_id }))
        }
        Err(error) => move_refusal(error),
    }
}

/// `GET /api/v1/supervisor/checkpoint`: this machine's newest checkpoint archive, its id in
/// [`crate::supervisor_checkpoint::CHECKPOINT_ID_HEADER`]. The archive carries secrets, so
/// a Control agent-control device grant is required (403 otherwise, view-only included): a
/// same-account machine peer regardless of the switch, any other device only when the policy
/// admits it. 404 when none was published.
pub async fn http_checkpoint(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<SupervisorBotQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    let device = match agent_control_service::http_machine_peer_async(&state, &headers, true).await
    {
        Ok(device) => device,
        Err(response) => return *response,
    };
    let Ok(axum::extract::Query(query)) = query else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the query must be [supervisorId]",
        );
    };
    checkpoint_answer(
        &state,
        &device,
        query.supervisor_id.as_deref(),
        &crate::hub_runtime::hosted_state(),
        crate::supervisor_checkpoint::checkpoint_dir_for,
    )
    .await
}

/// Answers `device` the newest checkpoint of the bot `raw` names (the hosted one when absent),
/// from that bot's own store (`dir_of`) and never another's.
///
/// This is the one supervisor read that outlives hosting: after an `unhost` or a switch, the
/// machine that takes the bot next needs the final checkpoint the relay recorded, and only this
/// machine has it. So a bot this machine no longer hosts is served too, to a machine the account
/// vouched for that names it, while the account still has that bot.
pub async fn checkpoint_answer(
    state: &Arc<RemoteGatewayState>,
    device: &crate::remote::auth::DeviceInfo,
    raw: Option<&str>,
    hosted: &crate::hub_runtime::HostedBot,
    dir_of: impl Fn(&ferryx_hub::supervisor_home::SupervisorId) -> Option<std::path::PathBuf>,
) -> Response {
    let admitted = crate::hub_runtime::require_hosted_bot_against(
        hosted,
        raw,
        crate::hub_runtime::AbsentBot::Hosted,
    );
    let bot = match (admitted, raw) {
        (Ok(bot), _) => bot,
        (Err(failure), Some(raw)) if failure.code == crate::hub_runtime::SUPERVISOR_NOT_HOSTED => {
            // The ordinary account pairing does not carry the mark, so a machine of the account
            // may ask without it: the refusal tells it to come back with a grant that does.
            if device.account_machine_id.is_none() {
                return agent_control_service::unvouched_grant_refusal(
                    "only a machine the account vouched for may take the state of a supervisor bot this machine no longer hosts",
                );
            }
            let Ok(bot) = ferryx_hub::supervisor_home::SupervisorId::parse(raw) else {
                return service_refusal(&failure);
            };
            if let Err(failure) = crate::hub_runtime::bots::confirm_exists(state, &bot).await {
                return service_refusal(&failure);
            }
            bot
        }
        (Err(failure), _) => return service_refusal(&failure),
    };
    let read = match dir_of(&bot).map(crate::supervisor_checkpoint::CheckpointStore::new) {
        Some(store) => ferryx_foundation::task::spawn_blocking(move || {
            let newest = store.newest()?;
            let bytes = std::fs::read(store.path_of(&newest.id)).ok()?;
            Some((newest.id, bytes))
        })
        .await
        .ok()
        .flatten(),
        None => None,
    };
    match read {
        Some((id, bytes)) => (
            StatusCode::OK,
            [
                (header::CACHE_CONTROL, "no-store".to_owned()),
                (header::CONTENT_TYPE, "application/zstd".to_owned()),
                (
                    header::HeaderName::from_static(
                        crate::supervisor_checkpoint::CHECKPOINT_ID_HEADER,
                    ),
                    id,
                ),
            ],
            bytes,
        )
            .into_response(),
        None => machine_error_with_details(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "no supervisor checkpoint",
            serde_json::Map::new(),
        ),
    }
}

#[cfg(test)]
mod service_refusal_tests {
    use super::*;
    use ferryx_hub::supervisor::request::{ErrorAction, RequestFailure};

    #[tokio::test]
    async fn service_refusal_serializes_user_message_and_action_in_details() {
        let failure = RequestFailure::new("HARNESS_IN_USE", "harness h-1 is running a turn")
            .with_user_message("Stop the active turn before removing this harness.")
            .with_action(ErrorAction::OpenSettings {
                section: "harnesses".into(),
                label: "Open harnesses".into(),
            });

        let response = service_refusal(&failure);
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body bytes");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(body["error"]["code"], "HARNESS_IN_USE");
        assert_eq!(body["error"]["message"], "harness h-1 is running a turn");
        assert_eq!(
            body["error"]["details"]["userMessage"],
            "Stop the active turn before removing this harness."
        );
        assert_eq!(
            body["error"]["details"]["action"],
            serde_json::json!({
                "kind": "openSettings",
                "section": "harnesses",
                "label": "Open harnesses"
            })
        );

        let plain = RequestFailure::new("NOT_FOUND", "missing thread");
        let plain_response = service_refusal(&plain);
        assert_eq!(plain_response.status(), StatusCode::NOT_FOUND);
        let plain_bytes = axum::body::to_bytes(plain_response.into_body(), usize::MAX)
            .await
            .expect("plain body bytes");
        let plain_body: serde_json::Value =
            serde_json::from_slice(&plain_bytes).expect("plain json");
        assert!(plain_body["error"]["details"].get("userMessage").is_none());
        assert!(plain_body["error"]["details"].get("action").is_none());
    }
}
