//! `supervisor/peer/{read,converse,control}` on the lease holder: a standby desktop of the same
//! account reads, converses with and controls this supervisor over the paired end-to-end
//! channel only (the relay never proxies these routes in plaintext).
//!
//! Access is the same-account machine rule of [`agent_control_service::http_machine_peer`]: an
//! enrolled machine of this account is served even with the agent-control switch off, unless the
//! owner excluded it; any other device follows the switch. A daemon on standby answers
//! `SUPERVISOR_STANDBY`. Every call runs on this daemon's own hub through entry points that never
//! forward (a standby forwards before reaching them), attributed to the caller machine
//! (`peer:<machineId>`), so a request never bounces between machines.

use super::*;

use ferryx_agent_control_proto::AgentControlOp;
use crate::daemon::protocol::{
    SupervisorDispatchAction, SupervisorEngineAction, SupervisorGoalAction, SupervisorReadAction,
    SupervisorSetupAction,
};
use crate::hub_runtime::SupervisorCaller;

/// The wire code for a pane host this holder has no paired host for.
pub(crate) const REMOTE_HOST_UNMAPPED_CODE: &str = "REMOTE_HOST_UNMAPPED";

/// One panel control a standby desktop sends its holder (`POST supervisor/peer/control`).
/// `hostId` is the holder's own name for the pane's machine: absent or `local` is the holder.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum SupervisorPeerControl {
    SetPaused {
        lane_key: String,
        paused: bool,
    },
    GlobalPause {
        paused: bool,
    },
    Goal {
        request: SupervisorGoalAction,
    },
    HandOver {
        host_id: String,
        session_id: String,
        instruction: String,
    },
    /// The owner's tap on one option of a decision card.
    Answer {
        #[serde(default)]
        host_id: Option<String>,
        session_id: String,
        prompt_id: String,
        screen_revision: String,
        option_index: u32,
        #[serde(default)]
        request_id: Option<String>,
    },
    Stop {
        #[serde(default)]
        host_id: Option<String>,
        session_id: String,
        #[serde(default)]
        request_id: Option<String>,
    },
    /// Any other agent-control operation the desktop's panel runs on a pane.
    Team {
        #[serde(default)]
        host_id: Option<String>,
        operation: AgentControlOp,
    },
    Undo {
        id: i64,
    },
    Setup {
        request: SupervisorSetupAction,
    },
    Settings {
        #[serde(default)]
        enabled: Option<bool>,
    },
    Engine {
        request: SupervisorEngineAction,
    },
    Dispatch {
        request: SupervisorDispatchAction,
    },
}

impl SupervisorPeerControl {
    /// Whether the control changes stored state or types into a pane.
    pub(crate) fn mutates(&self) -> bool {
        match self {
            Self::SetPaused { .. }
            | Self::GlobalPause { .. }
            | Self::HandOver { .. }
            | Self::Answer { .. }
            | Self::Stop { .. }
            | Self::Undo { .. } => true,
            Self::Goal { request } => request.mutates(),
            Self::Team { operation, .. } => operation.mutates(),
            Self::Setup { request } => !matches!(
                request,
                SupervisorSetupAction::Status | SupervisorSetupAction::ProjectMemory
            ),
            Self::Settings { enabled } => enabled.is_some(),
            Self::Engine { request } => !matches!(request, SupervisorEngineAction::Status),
            Self::Dispatch { request } => request.mutates(),
        }
    }
}

/// The admitted caller machine and its audit actor, or the refusal: the same-account machine
/// rule first (before any body is read), then `SUPERVISOR_STANDBY` when this daemon is not
/// the holder. The machine is the one the account vouched for, else the device's installation.
async fn admit(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
    mutation: bool,
    supervisor_id: Option<&str>,
    invalid_bot: bool,
) -> Result<(SupervisorCaller, String), Response> {
    let device = agent_control_service::http_machine_peer_async(state, headers, mutation)
        .await
        .map_err(|response| *response)?;
    if invalid_bot {
        return Err(reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "supervisorId must be a string",
        ));
    }
    if let Err(failure) = crate::hub_runtime::require_hosted_bot_async(
        Some(state),
        supervisor_id,
        crate::hub_runtime::AbsentBot::Default,
    )
    .await
    {
        return Err(service_refusal(&failure));
    }
    if let Some(refusal) = crate::hub_runtime::standby_refusal() {
        return Err(service_refusal(&refusal));
    }
    let machine_id = device
        .account_machine_id
        .or(device.installation_id)
        .unwrap_or(device.id);
    let by = format!("peer:{machine_id}");
    Ok((SupervisorCaller::Peer { machine_id }, by))
}

fn coded(code: &str, message: String) -> Response {
    service_refusal(&ferryx_hub::supervisor::request::RequestFailure::new(
        code, message,
    ))
}

/// `POST /api/v1/supervisor/peer/read` `{view, ...}`: one [`SupervisorReadAction`]. The
/// `snapshot` view also names this holder's paired hosts: `hostMachines` maps each host id to
/// its machine, and `selfHostIdOnHolder` is the caller's own host id here (null when unpaired).
pub(crate) async fn http_peer_read(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let mut parsed_value = body.ok().map(|Json(v)| v);
    let (supervisor_id, invalid_bot) = match parsed_value.as_mut() {
        Some(value) => match super::extract_supervisor_id_opt(value) {
            Ok(id) => (id, false),
            Err(()) => (None, true),
        },
        None => (None, false),
    };
    let (caller, by) = match admit(
        &state,
        &headers,
        false,
        supervisor_id.as_deref(),
        invalid_bot,
    )
    .await
    {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    let Some(Ok(request)) = parsed_value.map(serde_json::from_value::<SupervisorReadAction>) else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the body must be one supervisor read {view}",
        );
    };
    let snapshot = matches!(request, SupervisorReadAction::Snapshot);
    tracing::debug!(%by, "supervisor peer read");
    let mut value =
        match crate::hub_runtime::supervisor_read_local(&state, caller.clone(), request).await {
            Ok(value) => value,
            Err(failure) => return service_refusal(&failure),
        };
    if let (true, SupervisorCaller::Peer { machine_id }, Some(fields)) =
        (snapshot, &caller, value.as_object_mut())
    {
        let (self_host, machines) = host_machines(&state, machine_id).await;
        fields.insert("selfHostIdOnHolder".into(), self_host);
        fields.insert("hostMachines".into(), machines);
    }
    no_store(value)
}

/// The caller's host id on this holder and `{hostId: machineId}` for every paired host; both
/// null when the inventory cannot be read, so the caller never takes a failed read for none.
async fn host_machines(
    state: &RemoteGatewayState,
    machine_id: &str,
) -> (serde_json::Value, serde_json::Value) {
    let listed = match state.paired_hosts() {
        Some(hosts) => hosts.list().await,
        None => Ok(Vec::new()),
    };
    let hosts = match listed {
        Ok(hosts) => hosts,
        Err(error) => {
            tracing::warn!(code = %error.code, "a peer snapshot could not read the paired hosts");
            return (serde_json::Value::Null, serde_json::Value::Null);
        }
    };
    let self_host = hosts
        .iter()
        .find(|host| host.machine_id == machine_id)
        .map(|host| host.host_id.clone());
    let machines: serde_json::Map<String, serde_json::Value> = hosts
        .into_iter()
        .map(|host| (host.host_id, serde_json::Value::String(host.machine_id)))
        .collect();
    (
        serde_json::json!(self_host),
        serde_json::Value::Object(machines),
    )
}

/// `POST /api/v1/supervisor/peer/converse {text, mentions, requestId, questionId}`: one owner
/// message from the standby's composer, answered by this supervisor on the app channel.
pub(crate) async fn http_peer_converse(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let mut parsed_value = body.ok().map(|Json(v)| v);
    let (supervisor_id, invalid_bot) = match parsed_value.as_mut() {
        Some(value) => match super::extract_supervisor_id_opt(value) {
            Ok(id) => (id, false),
            Err(()) => (None, true),
        },
        None => (None, false),
    };
    let (caller, by) = match admit(
        &state,
        &headers,
        true,
        supervisor_id.as_deref(),
        invalid_bot,
    )
    .await
    {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    let Some(Ok(input)) = parsed_value
        .map(serde_json::from_value::<ferryx_hub::supervisor::transcript::ConverseInput>)
    else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the body must be {text, mentions, requestId}",
        );
    };
    tracing::info!(%by, request_id = %input.request_id, "supervisor peer converse");
    match crate::hub_runtime::supervisor_converse(&state, caller, input).await {
        Ok(answer) => no_store(answer),
        Err(failure) => service_refusal(&failure),
    }
}

/// `POST /api/v1/supervisor/peer/control`: one [`SupervisorPeerControl`]; a malformed or
/// unknown action is 400 `INVALID_REQUEST` and changes nothing.
pub(crate) async fn http_peer_control(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let mut parsed_value = body.ok().map(|Json(v)| v);
    let (supervisor_id, invalid_bot) = match parsed_value.as_mut() {
        Some(value) => match super::extract_supervisor_id_opt(value) {
            Ok(id) => (id, false),
            Err(()) => (None, true),
        },
        None => (None, false),
    };
    let (caller, by) = match admit(
        &state,
        &headers,
        true,
        supervisor_id.as_deref(),
        invalid_bot,
    )
    .await
    {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    let Some(Ok(action)) = parsed_value.map(serde_json::from_value::<SupervisorPeerControl>) else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the body must be one supervisor control {action}",
        );
    };
    tracing::info!(%by, "supervisor peer control");
    use crate::hub_runtime as hub;
    match action {
        SupervisorPeerControl::SetPaused { lane_key, paused } => {
            match hub::set_lane_paused_gated(
                &state,
                &lane_key,
                paused,
                &by,
                hub::PauseGate::default(),
            )
            .await
            {
                Ok(changed) => no_store(
                    serde_json::json!({ "laneKey": lane_key, "paused": paused, "changed": changed }),
                ),
                Err(error) => pause_refusal(&error),
            }
        }
        SupervisorPeerControl::GlobalPause { paused } => {
            match hub::set_supervisor_paused(&state, paused, &by).await {
                Ok(changed) => {
                    no_store(serde_json::json!({ "paused": paused, "changed": changed }))
                }
                Err(error) => control_refusal(&error),
            }
        }
        SupervisorPeerControl::Goal { request } => {
            match hub::supervisor_goal_local(&state, caller, request).await {
                Ok(snapshot) => no_store(snapshot),
                Err(error) => coded(error.code(), error.to_string()),
            }
        }
        SupervisorPeerControl::HandOver {
            host_id,
            session_id,
            instruction,
        } => {
            if let Err(response) = pane_host(&state, Some(&host_id)).await {
                return response;
            }
            match hub::panel_autonomy::hand_to_supervisor_local(
                &caller,
                &host_id,
                &session_id,
                &instruction,
            )
            .await
            {
                Some(Ok(admission)) => {
                    no_store(serde_json::json!({ "goalId": admission.receipt.goal_id }))
                }
                Some(Err(error)) => coded(error.code(), error.to_string()),
                None => coded(
                    SUPERVISOR_UNAVAILABLE_CODE,
                    "the supervisor hub is not open in this daemon".into(),
                ),
            }
        }
        SupervisorPeerControl::Answer {
            host_id,
            session_id,
            prompt_id,
            screen_revision,
            option_index,
            request_id,
        } => {
            let answer = crate::remote::reference_chat::types::ReferencePromptAnswer {
                option_index: Some(option_index),
                ..Default::default()
            };
            let op = AgentControlOp::Answer {
                session_id,
                prompt_id,
                screen_revision,
                answer,
                request_id,
            };
            agent_control(&state, &by, host_id, op).await
        }
        SupervisorPeerControl::Stop {
            host_id,
            session_id,
            request_id,
        } => {
            agent_control(
                &state,
                &by,
                host_id,
                AgentControlOp::Stop {
                    session_id,
                    request_id,
                },
            )
            .await
        }
        SupervisorPeerControl::Team { host_id, operation } => {
            agent_control(&state, &by, host_id, operation).await
        }
        SupervisorPeerControl::Undo { id } => match hub::undo_supervisor_action(&state, id).await {
            Ok(()) => no_store(serde_json::json!({ "undone": id })),
            Err(error) => control_refusal(&error),
        },
        SupervisorPeerControl::Setup { request } => {
            match hub::supervisor_setup_local(&state, caller, request).await {
                Ok(value) => no_store(value),
                Err(error) => setup_refusal(&error),
            }
        }
        SupervisorPeerControl::Settings { enabled } => {
            match hub::supervisor_settings(&state, enabled).await {
                Ok(value) => no_store(value),
                Err(error) => control_refusal(&error),
            }
        }
        SupervisorPeerControl::Engine { request } => {
            match hub::supervisor_engine(&state, request).await {
                Ok(value) => no_store(value),
                Err(error) => coded(error.code(), error.to_string()),
            }
        }
        SupervisorPeerControl::Dispatch { request } => {
            match hub::supervisor_dispatch(&state, request).await {
                Ok(value) => no_store(value),
                Err(error) => coded(error.code(), error.to_string()),
            }
        }
    }
}

/// Where a pane named by `host_id` lives: `None` for this holder (absent, `local`, or its own
/// host id), else one of its paired hosts; any other host is 409 `REMOTE_HOST_UNMAPPED`. The id
/// is the holder's own name for the machine: nothing here remaps it relative to the caller.
async fn pane_host(
    state: &RemoteGatewayState,
    host_id: Option<&str>,
) -> Result<Option<String>, Response> {
    let Some(host_id) = host_id.filter(|host| {
        *host != ferryx_hub::agent_control::LOCAL_HOST_ID
            && *host != crate::remote::reference_chat::files::reference_host_id()
    }) else {
        return Ok(None);
    };
    let known = match state.paired_hosts() {
        Some(hosts) => hosts.list().await.map_err(|error| {
            coded(
                "INVENTORY_INCOMPLETE",
                format!(
                    "the paired-host inventory could not be read: {}",
                    error.code
                ),
            )
        })?,
        None => Vec::new(),
    };
    if known.iter().any(|host| host.host_id == host_id) {
        return Ok(Some(host_id.to_owned()));
    }
    let mut details = serde_json::Map::new();
    details.insert("hostId".into(), serde_json::json!(host_id));
    Err(machine_error_with_details(
        StatusCode::CONFLICT,
        REMOTE_HOST_UNMAPPED_CODE,
        "the supervisor holder has no paired host by that id",
        details,
    ))
}

/// One agent-control operation for a pane: on this holder's own agent-control service, audited
/// under the caller machine, or sent once to the paired host that owns the pane
/// (`Operation::AgentControl`). A lost answer is outcome-unknown and is not sent again.
async fn agent_control(
    state: &Arc<RemoteGatewayState>,
    by: &str,
    host_id: Option<String>,
    op: AgentControlOp,
) -> Response {
    // A recovery card is answered by this machine's scheduler, not by a pane.
    if let Some(handled) = agent_control_service::recovery_card_answer(&op).await {
        return match handled {
            Ok(result) => no_store(result),
            Err(error) => reference_chat_refusal(&error),
        };
    }
    let target = match pane_host(state, host_id.as_deref()).await {
        Ok(target) => target,
        Err(response) => return response,
    };
    let Some(host_id) = target else {
        return match agent_control_service::handle_as(state, op, by, None).await {
            Ok(result) => no_store(result),
            Err(error) => reference_chat_refusal(&error),
        };
    };
    let Some(hosts) = state.paired_hosts() else {
        return coded(
            "INVENTORY_INCOMPLETE",
            "this computer has no paired-host service".into(),
        );
    };
    match agent_control_service::forward_daemon(state, &hosts, host_id, op, None).await {
        crate::daemon::protocol::DaemonResponse::AgentControlOk { result } => no_store(result),
        crate::daemon::protocol::DaemonResponse::Error { message, code, .. } => {
            coded(code.as_deref().unwrap_or("INTERNAL"), message)
        }
        _ => coded(
            "INTERNAL",
            "the paired host answered a different operation".into(),
        ),
    }
}
