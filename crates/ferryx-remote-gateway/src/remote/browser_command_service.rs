//! One browser command on a paired host, forwarded over the relay the remote UI already uses.
//!
//! All pure forwarding logic lives in `ferryx_browser_host::remote::browser_command_service`;
//! this module keeps only the thin `RemoteGatewayState` adapter signature.

use std::sync::Arc;

use crate::daemon::protocol::DaemonResponse;
use crate::remote::browser_backend::BrowserCommandContext;
use crate::remote::state::RemoteGatewayState;

pub use ferryx_browser_host::remote::browser_command_service::*;

/// Forward one browser command to a paired host. Executes once: a lost answer is
/// `OPERATION_OUTCOME_UNKNOWN` and is not sent again, because a mutation may have applied.
pub async fn forward_browser(
    _state: &Arc<RemoteGatewayState>,
    hosts: &crate::paired_host::service::PairedHostService,
    host_id: String,
    ctx: BrowserCommandContext,
) -> DaemonResponse {
    forward_browser_context(hosts, host_id, ctx).await
}

/// Verifies the calling local controller and builds the secret-free [`ForwardedController`]
/// identity attached to `/api/v1/browser/agent` requests.
async fn build_forwarded_controller(
    state: &Arc<RemoteGatewayState>,
    controller_auth: Option<ferryx_daemon_client::daemon::protocol::DaemonBrowserControllerAuth>,
) -> Result<crate::browser::agent::ForwardedController, DaemonResponse> {
    let auth = controller_auth.map(|cred| ferryx_browser_host::browser_cli::ControllerAuth {
        id: cred.id,
        secret: cred.secret,
    });
    let local =
        crate::browser::agent::runtime::inspect_local_controller_for_forward(auth.as_ref(), None)
            .await
            .map_err(ipc_error_to_daemon)?;
    let source_machine_id = crate::remote::server::load_gateway_identity(Arc::clone(state))
        .await
        .ok()
        .map(|identity| identity.machine_id);
    Ok(crate::browser::agent::ForwardedController {
        controller_id: local.controller_id,
        label: local.label,
        granted_scopes: local.granted_scopes,
        source_machine_id,
    })
}

/// Forwards one full browser-agent request (`BrowserCliRequest` or `AgentRequest`) to a paired
/// host over `/api/v1/browser/agent` (`browserAgentV1`), falling back cleanly to the legacy
/// `browserRemoteV1` subset when the target host lacks `browserAgentV1`.
///
/// Never retries once a request is sent over the WebSocket: a dropped answer returns typed
/// `OPERATION_OUTCOME_UNKNOWN`.
pub async fn forward_browser_agent(
    state: &Arc<RemoteGatewayState>,
    hosts: &ferryx_paired_host_runtime::service::PairedHostService,
    host_id: String,
    request_value: serde_json::Value,
    is_agent: bool,
    controller_auth: Option<ferryx_daemon_client::daemon::protocol::DaemonBrowserControllerAuth>,
) -> DaemonResponse {
    let forwarded = match build_forwarded_controller(state, controller_auth).await {
        Ok(controller) => controller,
        Err(response) => return response,
    };
    let known = match hosts.list().await {
        Ok(known) => known,
        Err(error) => {
            return DaemonResponse::Error {
                code: Some("INVENTORY_INCOMPLETE".into()),
                message: format!(
                    "the paired-host inventory could not be read: {} ({})",
                    error.code, error.message
                ),
                details: None,
            }
        }
    };
    let host = match ferryx_paired_host_runtime::host_ref::resolve_host(&known, &host_id) {
        Ok(host) => host,
        Err(miss) => return host_miss(miss),
    };

    let ws_request = if is_agent {
        let agent_req: crate::browser::agent::wire::AgentRequest =
            match serde_json::from_value(request_value.clone()) {
                Ok(req) => req,
                Err(error) => {
                    return DaemonResponse::Error {
                        code: Some(crate::browser::agent::BROWSER_CLI_REQUEST_INVALID.into()),
                        message: format!("invalid agent request: {error}"),
                        details: None,
                    }
                }
            };
        crate::remote::browser_agent_ws::BrowserAgentWsRequest::agent(
            uuid::Uuid::new_v4().to_string(),
            Some(forwarded),
            agent_req,
        )
    } else {
        let cli_req: ferryx_browser_host::browser_cli::BrowserCliRequest =
            match serde_json::from_value(request_value.clone()) {
                Ok(req) => req,
                Err(error) => {
                    return DaemonResponse::Error {
                        code: Some(crate::browser::agent::BROWSER_CLI_REQUEST_INVALID.into()),
                        message: format!("invalid browser request: {error}"),
                        details: None,
                    }
                }
            };
        crate::remote::browser_agent_ws::BrowserAgentWsRequest::browser(
            uuid::Uuid::new_v4().to_string(),
            Some(forwarded),
            cli_req,
        )
    };

    match ferryx_paired_host_runtime::client::MachineClient::new()
        .attach_browser_agent(hosts, host.host_id.clone(), host.generation)
        .await
    {
        Ok(mut stream) => {
            // Single attempt — NEVER retry after sending over the WebSocket!
            match crate::remote::browser_agent_ws::exchange_browser_agent_ws(
                &mut stream.socket,
                &ws_request,
            )
            .await
            {
                Ok(mut ws_resp) => {
                    if let Some(tabs) = ws_resp.machine_tabs.as_mut() {
                        for tab in tabs.iter_mut() {
                            if tab.machine_id.trim().is_empty() || tab.machine_id == "local" {
                                tab.machine_id = host.machine_id.clone();
                            }
                            tab.host_id = Some(host.host_id.clone());
                            tab.host_label = Some(host.display_label.clone());
                        }
                    }
                    let response_val = if is_agent {
                        ws_resp
                            .agent
                            .and_then(|resp| serde_json::to_value(resp).ok())
                    } else {
                        ws_resp
                            .browser
                            .and_then(|resp| serde_json::to_value(resp).ok())
                    };
                    let Some(response) = response_val else {
                        return DaemonResponse::Error {
                            code: Some(crate::browser::agent::OPERATION_OUTCOME_UNKNOWN.into()),
                            message: "target host answered without a browser/agent payload".into(),
                            details: None,
                        };
                    };
                    DaemonResponse::BrowserAgentForwardOk {
                        response,
                        machine_tabs: ws_resp
                            .machine_tabs
                            .and_then(|tabs| serde_json::to_value(tabs).ok()),
                    }
                }
                Err(error) => DaemonResponse::Error {
                    code: Some(error.code().into()),
                    message: error.to_string(),
                    details: None,
                },
            }
        }
        Err(error) if error.code == "PAIRED_HOST_CAPABILITY_UNAVAILABLE" => {
            if is_agent {
                return DaemonResponse::Error {
                    code: Some("TARGET_UNSUPPORTED".into()),
                    message: format!(
                        "paired host '{}' does not advertise {}",
                        host.display_label,
                        ferryx_daemon_client::remote::server::browser_routes::BROWSER_AGENT_CAPABILITY
                    ),
                    details: None,
                };
            }
            let Some(cli_req) = ws_request.browser else {
                return DaemonResponse::Error {
                    code: Some("INTERNAL".into()),
                    message: "missing browser request for legacy fallback".into(),
                    details: None,
                };
            };
            fallback_legacy_browser_request(hosts, &host, &host_id, cli_req).await
        }
        Err(error) => paired_client_error_to_daemon(&host_id, error),
    }
}

/// Lists non-private tabs across this local machine and every online paired host (`browser_list`
/// with `host: "all"`), returning unified entries carrying `machineId`, `tabId`, `browserId`,
/// `owner` (`"desktop"` | `"headless"` | `"none"`), and `state` (`"live"` | `"asleep"`).
pub async fn list_all_browsers(
    state: &Arc<RemoteGatewayState>,
    hosts: &ferryx_paired_host_runtime::service::PairedHostService,
    controller_auth: Option<ferryx_daemon_client::daemon::protocol::DaemonBrowserControllerAuth>,
) -> DaemonResponse {
    let forwarded = match build_forwarded_controller(state, controller_auth).await {
        Ok(controller) => controller,
        Err(response) => return response,
    };

    let mut all_tabs: Vec<crate::browser::agent::MachineTabEntry> = Vec::new();
    let mut host_statuses: Vec<serde_json::Value> = Vec::new();

    // 1. Local machine tabs.
    let local_identity = crate::remote::server::load_gateway_identity(Arc::clone(state))
        .await
        .ok();
    let local_machine_id = local_identity
        .as_ref()
        .map(|id| id.machine_id.clone())
        .unwrap_or_else(|| "local".to_string());
    let local_display_name = local_identity
        .as_ref()
        .map(|id| id.display_name.clone())
        .unwrap_or_else(|| "local".to_string());
    let local_host = crate::remote::browser_agent_ws::resolve_agent_host(state);
    match crate::remote::browser_agent_ws::collect_machine_tabs(state, local_host.as_ref()).await {
        Ok(mut tabs) => {
            for tab in &mut tabs {
                tab.host_id = Some("local".to_string());
                tab.host_label = Some(local_display_name.clone());
            }
            host_statuses.push(serde_json::json!({
                "hostId": "local",
                "machineId": local_machine_id,
                "displayLabel": local_display_name,
                "online": true,
                "ok": true,
                "tabCount": tabs.len(),
            }));
            all_tabs.extend(tabs);
        }
        Err(error) => {
            host_statuses.push(serde_json::json!({
                "hostId": "local",
                "machineId": local_machine_id,
                "displayLabel": local_display_name,
                "online": true,
                "ok": false,
                "error": error.to_string(),
            }));
        }
    }

    // 2. Every online paired host (in parallel).
    let paired_hosts = hosts.list().await.unwrap_or_default();
    let online_hosts: Vec<_> = paired_hosts.into_iter().filter(|h| h.online).collect();
    let futures = online_hosts.into_iter().map(|host| {
        let hosts = hosts.clone();
        let forwarded = forwarded.clone();
        async move {
            let ws_req = crate::remote::browser_agent_ws::BrowserAgentWsRequest::browser(
                uuid::Uuid::new_v4().to_string(),
                Some(forwarded),
                ferryx_browser_host::browser_cli::BrowserCliRequest::List,
            );
            let outcome = match ferryx_paired_host_runtime::client::MachineClient::new()
                .attach_browser_agent(&hosts, host.host_id.clone(), host.generation)
                .await
            {
                Ok(mut stream) => match crate::remote::browser_agent_ws::exchange_browser_agent_ws(
                    &mut stream.socket,
                    &ws_req,
                )
                .await
                {
                    Ok(mut ws_resp) => {
                        let mut tabs = ws_resp.machine_tabs.take().unwrap_or_default();
                        for tab in &mut tabs {
                            if tab.machine_id.trim().is_empty() || tab.machine_id == "local" {
                                tab.machine_id = host.machine_id.clone();
                            }
                            tab.host_id = Some(host.host_id.clone());
                            tab.host_label = Some(host.display_label.clone());
                        }
                        Ok(tabs)
                    }
                    Err(error) => Err((error.code().to_string(), error.to_string())),
                },
                Err(error) if error.code == "PAIRED_HOST_CAPABILITY_UNAVAILABLE" => {
                    // Legacy fallback via `Operation::BrowserSessions`.
                    let op_req = ferryx_paired_host_runtime::client::OperationRequest {
                        host_id: host.host_id.clone(),
                        generation: host.generation,
                        operation: ferryx_paired_host_runtime::client::Operation::BrowserSessions,
                    };
                    match ferryx_paired_host_runtime::client::MachineClient::new()
                        .execute(&hosts, op_req)
                        .await
                    {
                        Ok(resp) => match resp.result {
                            ferryx_paired_host_runtime::client::OperationResult::Browser(value) => {
                                let (_, tabs) = legacy_session_entries_from_value(&host, &value);
                                Ok(tabs)
                            }
                            other => Err(("INTERNAL".into(), format!("{other:?}"))),
                        },
                        Err(err) => Err((err.code.clone(), err.code)),
                    }
                }
                Err(error) => Err((error.code.clone(), error.code)),
            };
            (host, outcome)
        }
    });

    for (host, outcome) in futures_util::future::join_all(futures).await {
        match outcome {
            Ok(tabs) => {
                host_statuses.push(serde_json::json!({
                    "hostId": host.host_id,
                    "machineId": host.machine_id,
                    "displayLabel": host.display_label,
                    "online": true,
                    "ok": true,
                    "tabCount": tabs.len(),
                }));
                all_tabs.extend(tabs);
            }
            Err((code, message)) => {
                host_statuses.push(serde_json::json!({
                    "hostId": host.host_id,
                    "machineId": host.machine_id,
                    "displayLabel": host.display_label,
                    "online": true,
                    "ok": false,
                    "errorCode": code,
                    "error": message,
                }));
            }
        }
    }

    DaemonResponse::BrowserListAllOk {
        tabs: serde_json::to_value(all_tabs).unwrap_or_else(|_| serde_json::json!([])),
        hosts: serde_json::to_value(host_statuses).unwrap_or_else(|_| serde_json::json!([])),
    }
}
