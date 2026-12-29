//! The phone's supervisor bot management (plan per-supervisor-lease D22). Each route is one
//! [`SupervisorBotsAction`] run by the service the owner socket uses
//! ([`crate::hub_runtime::bots`]). Access is the supervisor start's: a view-only machine device
//! may list, and only a machine Control device the agent-control policy admits may change. A
//! `move` is also what another machine of the account sends ([`crate::supervisor_move`]), so it
//! is admitted like the lease release that machine may already ask for (`release-to`).

use super::*;

use crate::daemon::protocol::SupervisorBotsAction;

pub type BotQuery =
    Result<axum::extract::Query<SupervisorBotQuery>, axum::extract::rejection::QueryRejection>;

fn invalid(message: &str) -> Response {
    reference_chat_error(ScopeErrorCode::InvalidRequest, message)
}

/// Authenticates the device, then builds the action: an unknown caller learns nothing about its
/// own request's shape.
async fn run(
    state: Arc<RemoteGatewayState>,
    headers: HeaderMap,
    query: BotQuery,
    mutates: bool,
    action: impl FnOnce(Option<String>) -> Result<SupervisorBotsAction, Response>,
) -> Response {
    match agent_control_service::http_device_async(&state, &headers, mutates).await {
        Ok(device) => run_as(state, device, query, action).await,
        Err(response) => response,
    }
}

async fn run_as(
    state: Arc<RemoteGatewayState>,
    device: DeviceInfo,
    query: BotQuery,
    action: impl FnOnce(Option<String>) -> Result<SupervisorBotsAction, Response>,
) -> Response {
    let Ok(axum::extract::Query(query)) = query else {
        return invalid("the query must be [supervisorId]");
    };
    let action = match action(query.supervisor_id) {
        Ok(action) => action,
        Err(response) => return response,
    };
    let by = format!("remote:{}", device.id);
    match crate::hub_runtime::bots::run(&state, action, &by).await {
        Ok(value) => no_store(value),
        Err(failure) => service_refusal(&failure),
    }
}

/// `GET /api/v1/supervisor/bots`.
pub async fn http_list(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: BotQuery,
) -> Response {
    run(state, headers, query, false, |_| {
        Ok(SupervisorBotsAction::List)
    })
    .await
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NameBody {
    name: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveBody {
    to: String,
}

/// `POST /api/v1/supervisor/bots` with `{"name": "Work"}`.
pub async fn http_create(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: BotQuery,
    body: axum::body::Bytes,
) -> Response {
    run(state, headers, query, true, |_| {
        serde_json::from_slice::<NameBody>(&body)
            .map(|body| SupervisorBotsAction::Create { name: body.name })
            .map_err(|_| invalid("the body must be {name}"))
    })
    .await
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnhostBody {
    supervisor_id: String,
}

/// `POST /api/v1/supervisor/bots/unhost`. The body, `{supervisorId}`, names the bot the owner
/// confirmed; an older client sends none.
pub async fn http_unhost(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: BotQuery,
    body: axum::body::Bytes,
) -> Response {
    run(state, headers, query, true, |_| {
        if body.is_empty() {
            return Ok(SupervisorBotsAction::Unhost {
                supervisor_id: None,
            });
        }
        serde_json::from_slice::<UnhostBody>(&body)
            .map(|body| SupervisorBotsAction::Unhost {
                supervisor_id: Some(body.supervisor_id),
            })
            .map_err(|_| invalid("the body must be {supervisorId}"))
    })
    .await
}

/// `POST /api/v1/supervisor/bots/{id}/rename|host|move|delete|stop-session|start-session`:
/// `rename` takes `{name}`, `move` takes `{to}` (a machine), the others no body.
pub async fn http_change(
    State(state): State<Arc<RemoteGatewayState>>,
    axum::extract::Path((supervisor_id, verb)): axum::extract::Path<(String, String)>,
    headers: HeaderMap,
    query: BotQuery,
    body: axum::body::Bytes,
) -> Response {
    let admitted = if verb == "move" {
        agent_control_service::http_machine_peer_async(&state, &headers, true)
            .await
            .map_err(|response| *response)
    } else {
        agent_control_service::http_device_async(&state, &headers, true).await
    };
    let device = match admitted {
        Ok(device) => device,
        Err(response) => return response,
    };
    run_as(state, device, query, |named| {
        if named.is_some_and(|named| named != supervisor_id) {
            return Err(invalid("supervisorId in the query names another bot"));
        }
        Ok(match verb.as_str() {
            "rename" => SupervisorBotsAction::Rename {
                supervisor_id,
                name: serde_json::from_slice::<NameBody>(&body)
                    .map_err(|_| invalid("the body must be {name}"))?
                    .name,
            },
            "host" => SupervisorBotsAction::Host { supervisor_id },
            "move" => SupervisorBotsAction::Move {
                supervisor_id,
                to: serde_json::from_slice::<MoveBody>(&body)
                    .map_err(|_| invalid("the body must be {to}"))?
                    .to,
            },
            "delete" => SupervisorBotsAction::Delete { supervisor_id },
            // The owner's Stop supervisor and its start: the bot this machine hosts only.
            "stop-session" => SupervisorBotsAction::StopSession {
                supervisor_id: Some(supervisor_id),
            },
            "start-session" => SupervisorBotsAction::StartSession {
                supervisor_id: Some(supervisor_id),
            },
            _ => {
                return Err(reference_chat_error(
                    ScopeErrorCode::NotFound,
                    "no such supervisor bot action",
                ))
            }
        })
    })
    .await
}
