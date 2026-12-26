//! One browser command on a paired host, forwarded over the relay the remote UI already uses.
//!
//! The CLI reaches this through `DaemonRequest::Browser { host_id: Some(..) }`, exactly as
//! `agents --host` reaches `DaemonRequest::AgentControl`. The daemon does the branching, so no
//! second transport exists and a command is never re-issued after an ambiguous answer.

use std::sync::Arc;

use crate::daemon::protocol::DaemonResponse;
use crate::remote::browser_backend::BrowserCommandContext;
use crate::remote::server::BROWSER_REMOTE_CAPABILITY;
use crate::remote::state::RemoteGatewayState;

/// The wire error a browser refusal travels as on the daemon socket. The code keeps the
/// typed names the browser backend already uses, so a caller can tell a forbidden command
/// from a missing browser without parsing the message.
pub(crate) fn browser_error_response(
    error: crate::remote::browser_backend::RemoteBrowserError,
) -> DaemonResponse {
    use crate::remote::browser_backend::RemoteBrowserError as E;
    let code = match &error {
        E::Unavailable(_) => "BROWSER_UNAVAILABLE",
        E::NotFound(_) => "BROWSER_NOT_FOUND",
        E::Forbidden(_) => "BROWSER_FORBIDDEN",
        E::InvalidRequest(_) => "BROWSER_INVALID_REQUEST",
        E::WaitTimeout => "BROWSER_WAIT_TIMEOUT",
        E::TargetNotFound(_) => "BROWSER_TARGET_NOT_FOUND",
        E::StaleFrame(_) => "BROWSER_STALE_FRAME",
        E::StaleIdentity(_) => "BROWSER_STALE_IDENTITY",
        E::StaleGeneration(_) => "BROWSER_STALE_GENERATION",
        E::StaleRef(_) => "BROWSER_STALE_REF",
        E::SchemeDenied(_) => "BROWSER_URL_SCHEME_DENIED",
        E::ExecutionFailed(_) => "BROWSER_EXECUTION_FAILED",
        E::DialogBlocking { .. } => "BROWSER_DIALOG_BLOCKING",
        E::EngineNotInstalled { .. } => "BROWSER_ENGINE_NOT_INSTALLED",
        E::EngineOffscreenUnsupported { .. } => "BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED",
        E::ProfileInUse { .. } => "BROWSER_PROFILE_IN_USE",
        _ => "BROWSER_FAILED",
    };
    DaemonResponse::Error {
        message: error.to_string(),
        code: Some(code.into()),
        details: crate::remote::browser_ws::remote_browser_error_details(&error),
    }
}

/// Forward one browser command to a paired host. Executes once: a lost answer is
/// `OPERATION_OUTCOME_UNKNOWN` and is not sent again, because a mutation may have applied.
pub(crate) async fn forward_browser(
    _state: &Arc<RemoteGatewayState>,
    hosts: &crate::paired_host::service::PairedHostService,
    host_id: String,
    ctx: BrowserCommandContext,
) -> DaemonResponse {
    forward_browser_context(hosts, host_id, ctx).await
}

async fn forward_browser_context(
    hosts: &crate::paired_host::service::PairedHostService,
    host_id: String,
    ctx: BrowserCommandContext,
) -> DaemonResponse {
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
            };
        }
    };
    let host = match crate::cli::host_ref::resolve_host(&known, &host_id) {
        Ok(host) => host,
        Err(miss) => return host_miss(miss),
    };
    let request = crate::paired_host::client::OperationRequest {
        host_id: host.host_id,
        generation: host.generation,
        operation: browser_operation(ctx),
    };
    match crate::paired_host::client::MachineClient::new()
        .execute(hosts, request)
        .await
    {
        Ok(response) => match response.result {
            crate::paired_host::client::OperationResult::Browser(value) => {
                DaemonResponse::BrowserOk { result: value }
            }
            other => DaemonResponse::Error {
                code: Some("INTERNAL".into()),
                message: format!("unexpected answer for a browser command: {other:?}"),
                details: None,
            },
        },
        // The command may have reached the host. Say so instead of inviting a retry.
        Err(error) if error.ambiguous || error.code == "OPERATION_OUTCOME_UNKNOWN" => {
            DaemonResponse::Error {
                code: Some("OPERATION_OUTCOME_UNKNOWN".into()),
                message: format!(
                    "the paired host may have applied the browser command; it was not sent again ({host_id})"
                ),
                details: None,
            }
        }
        Err(error) => {
            let code = error
                .machine_error
                .as_ref()
                .map(|machine| machine.code.as_str())
                .unwrap_or(error.code.as_str());
            DaemonResponse::Error {
                code: Some(crate::remote::agent_control_service::forward_code(code)),
                message: error
                    .machine_error
                    .as_ref()
                    .map(|machine| machine.message.clone())
                    .unwrap_or_else(|| error.code.clone()),
                // A blocking dialog keeps its type: the paired client drops all remote prose,
                // so the dialog's text does not cross the relay.
                details: error
                    .machine_error
                    .as_ref()
                    .filter(|_| code == "BROWSER_DIALOG_BLOCKING")
                    .and_then(|machine| machine.details.get("type").cloned())
                    .map(|kind| serde_json::json!({ "type": kind })),
            }
        }
    }
}

/// Claims the driver lease of `browser_id` on a paired host. The host keys the lease to the
/// caller's paired device and answers with the full fencing tuple (`leaseEpoch`, `deviceId`,
/// `connectionId`, `browserInstanceId`, `desktopEpoch`, `documentGeneration`) plus
/// `expiresInMs`; the caller sends that tuple with every later command, release and heartbeat.
pub(crate) async fn claim_driver(
    hosts: &crate::paired_host::service::PairedHostService,
    host_id: String,
    browser_id: String,
) -> DaemonResponse {
    let ctx = BrowserCommandContext {
        browser_id,
        command: "driverClaim".into(),
        ..BrowserCommandContext::default()
    };
    forward_browser_context(hosts, host_id, ctx).await
}

/// Releases the driver lease `lease` names on a paired host.
pub(crate) async fn release_driver(
    hosts: &crate::paired_host::service::PairedHostService,
    host_id: String,
    browser_id: String,
    lease: crate::daemon::browser_command::BrowserLeaseFields,
) -> DaemonResponse {
    forward_browser_context(
        hosts,
        host_id,
        driver_context(browser_id, "driverRelease", lease),
    )
    .await
}

/// Keeps the driver lease `lease` names alive on a paired host (15 s TTL per beat).
pub(crate) async fn heartbeat_driver(
    hosts: &crate::paired_host::service::PairedHostService,
    host_id: String,
    browser_id: String,
    lease: crate::daemon::browser_command::BrowserLeaseFields,
) -> DaemonResponse {
    forward_browser_context(
        hosts,
        host_id,
        driver_context(browser_id, "driverHeartbeat", lease),
    )
    .await
}

/// A lease call on the browser channel: the command names the action, the lease fields name
/// the lease, in the decimal-string form the host reads.
fn driver_context(
    browser_id: String,
    command: &str,
    lease: crate::daemon::browser_command::BrowserLeaseFields,
) -> BrowserCommandContext {
    BrowserCommandContext {
        browser_id,
        command: command.into(),
        params: None,
        document_generation: lease.document_generation.map(|value| value.to_string()),
        browser_instance_id: lease.browser_instance_id,
        desktop_epoch: lease.desktop_epoch.map(|value| value.to_string()),
        lease_epoch: lease.lease_epoch.map(|value| value.to_string()),
        device_id: lease.device_id,
        connection_id: lease.connection_id,
    }
}

/// The capability a peer must advertise before a browser command is written to it.
pub(crate) const REQUIRED_CAPABILITY: &str = BROWSER_REMOTE_CAPABILITY;

/// The machine operation one browser command travels as, the full fencing tuple included.
fn browser_operation(ctx: BrowserCommandContext) -> crate::paired_host::client::Operation {
    crate::paired_host::client::Operation::Browser {
        browser_id: ctx.browser_id,
        command: ctx.command,
        params: ctx.params,
        lease_epoch: ctx.lease_epoch,
        device_id: ctx.device_id,
        connection_id: ctx.connection_id,
        browser_instance_id: ctx.browser_instance_id,
        desktop_epoch: ctx.desktop_epoch,
        document_generation: ctx.document_generation,
    }
}

/// The refusal for a token that names no single paired host. The token is resolved by
/// `cli::host_ref::resolve_host` (host id, display label or machine id), so `ferryx <name>
/// capabilities` and `ferryx-cli exec --host <name>` accept the same names; an ambiguous name
/// carries its candidates in the details.
fn host_miss(miss: crate::cli::host_ref::HostMiss) -> DaemonResponse {
    let details = miss.details();
    DaemonResponse::Error {
        code: Some(miss.code.into()),
        message: miss.message,
        details,
    }
}

/// Reads one paired host's advertised capabilities.
///
/// A read is safe to repeat, so an ambiguous answer is reported as unknown rather than being
/// treated as a failure of the host.
pub(crate) async fn forward_capabilities(
    hosts: &crate::paired_host::service::PairedHostService,
    host_id: String,
) -> DaemonResponse {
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
    let host = match crate::cli::host_ref::resolve_host(&known, &host_id) {
        Ok(host) => host,
        Err(miss) => return host_miss(miss),
    };
    let request = crate::paired_host::client::OperationRequest {
        host_id: host.host_id,
        generation: host.generation,
        operation: crate::paired_host::client::Operation::Capabilities,
    };
    match crate::paired_host::client::MachineClient::new()
        .execute(hosts, request)
        .await
    {
        Ok(response) => match response.result {
            crate::paired_host::client::OperationResult::Capabilities(capabilities) => {
                match serde_json::to_value(capabilities) {
                    Ok(capabilities) => DaemonResponse::HostCapabilitiesOk { capabilities },
                    Err(error) => DaemonResponse::Error {
                        code: Some("INTERNAL".into()),
                        message: format!("the host capabilities could not be encoded: {error}"),
                        details: None,
                    },
                }
            }
            other => DaemonResponse::Error {
                code: Some("INTERNAL".into()),
                message: format!("unexpected answer for a capabilities read: {other:?}"),
                details: None,
            },
        },
        Err(error) => DaemonResponse::Error {
            code: Some(crate::remote::agent_control_service::forward_code(
                error
                    .machine_error
                    .as_ref()
                    .map(|machine| machine.code.as_str())
                    .unwrap_or(error.code.as_str()),
            )),
            message: error
                .machine_error
                .as_ref()
                .map(|machine| machine.message.clone())
                .unwrap_or_else(|| error.code.clone()),
            details: None,
        },
    }
}

fn ipc_error_to_daemon(error: crate::ipc::error::IpcError) -> DaemonResponse {
    let code = serde_json::to_value(&error.code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{:?}", error.code));
    DaemonResponse::Error {
        message: error.message,
        code: Some(code),
        details: error.details,
    }
}

fn paired_client_error_to_daemon(
    host_id: &str,
    error: crate::paired_host::client::ClientError,
) -> DaemonResponse {
    if error.ambiguous || error.code == crate::remote::browser_agent_ws::OPERATION_OUTCOME_UNKNOWN {
        return DaemonResponse::Error {
            code: Some(crate::remote::browser_agent_ws::OPERATION_OUTCOME_UNKNOWN.into()),
            message: format!(
                "the paired host may have applied the browser command; it was not sent again ({host_id})"
            ),
            details: None,
        };
    }
    let code = error
        .machine_error
        .as_ref()
        .map(|machine| machine.code.as_str())
        .unwrap_or(error.code.as_str());
    DaemonResponse::Error {
        code: Some(crate::remote::agent_control_service::forward_code(code)),
        message: error
            .machine_error
            .as_ref()
            .map(|machine| machine.message.clone())
            .unwrap_or_else(|| error.code.clone()),
        details: error
            .machine_error
            .as_ref()
            .filter(|_| code == "BROWSER_DIALOG_BLOCKING")
            .and_then(|machine| machine.details.get("type").cloned())
            .map(|kind| serde_json::json!({ "type": kind })),
    }
}

/// Verifies the calling local controller and builds the secret-free [`ForwardedController`]
/// identity attached to `/api/v1/browser/agent` requests.
async fn build_forwarded_controller(
    state: &Arc<RemoteGatewayState>,
    controller_auth: Option<crate::daemon::protocol::DaemonBrowserControllerAuth>,
) -> Result<crate::remote::browser_agent_ws::ForwardedController, DaemonResponse> {
    let auth = controller_auth.map(|cred| crate::ipc::browser_cli::ControllerAuth {
        id: cred.id,
        secret: cred.secret,
    });
    let local = crate::browser::agent::service::inspect_local_controller_for_forward(
        auth.as_ref(),
        None,
    )
    .await
    .map_err(ipc_error_to_daemon)?;
    let source_machine_id = crate::remote::server::load_gateway_identity(Arc::clone(state))
        .await
        .ok()
        .map(|identity| identity.machine_id);
    Ok(crate::remote::browser_agent_ws::ForwardedController {
        controller_id: local.controller_id,
        label: local.label,
        granted_scopes: local.granted_scopes,
        source_machine_id,
    })
}

/// Maps a [`BrowserCliRequest`] to the legacy `browserRemoteV1` command subset for paired hosts
/// that do not advertise `browserAgentV1`.
fn legacy_command_for_cli_request(
    request: &crate::ipc::browser_cli::BrowserCliRequest,
) -> Result<(String, String, Option<serde_json::Value>), (&'static str, String)> {
    use crate::browser::model::{BrowserAutomationAction, BrowserWaitCondition};
    use crate::ipc::browser_cli::BrowserCliRequest as R;

    match request {
        R::Navigate { browser_id, url } => Ok((
            browser_id.clone(),
            "navigate".into(),
            Some(serde_json::json!({ "url": url })),
        )),
        R::Back { browser_id } => Ok((browser_id.clone(), "back".into(), None)),
        R::Forward { browser_id } => Ok((browser_id.clone(), "forward".into(), None)),
        R::Reload { browser_id } => Ok((browser_id.clone(), "reload".into(), None)),
        R::Snapshot { browser_id } => Ok((browser_id.clone(), "snapshot".into(), None)),
        R::SnapshotText {
            browser_id,
            max_chars,
        } => Ok((
            browser_id.clone(),
            "snapshot".into(),
            Some(serde_json::json!({ "mode": "text", "maxChars": max_chars })),
        )),
        R::Act { request } => match &request.action {
            BrowserAutomationAction::Click { reference } => Ok((
                request.browser_id.clone(),
                "click".into(),
                Some(serde_json::json!({
                    "reference": reference,
                    "documentGeneration": request.generation,
                })),
            )),
            BrowserAutomationAction::Fill { reference, value } => Ok((
                request.browser_id.clone(),
                "fill".into(),
                Some(serde_json::json!({
                    "reference": reference,
                    "value": value,
                    "documentGeneration": request.generation,
                })),
            )),
            BrowserAutomationAction::Keypress { key } => Ok((
                request.browser_id.clone(),
                "keypress".into(),
                Some(serde_json::json!({
                    "key": key,
                    "documentGeneration": request.generation,
                })),
            )),
            _ => Err((
                "BROWSER_UNSUPPORTED_ON_HOST",
                "target host lacks browserAgentV1; only click, fill and keypress actions are supported on legacy hosts"
                    .into(),
            )),
        },
        R::Wait {
            browser_id,
            condition,
        } => {
            let (inner, timeout_ms) = match condition {
                BrowserWaitCondition::WithTimeout { inner, timeout_ms } => {
                    (inner.as_ref(), Some(*timeout_ms))
                }
                other => (other, None),
            };
            if matches!(inner, BrowserWaitCondition::Function { .. }) {
                return Err((
                    "BROWSER_EVAL_REQUIRES_LOCAL_APPROVAL",
                    "target host lacks browserAgentV1; wait --function is refused on legacy hosts"
                        .into(),
                ));
            }
            let cond_val = serde_json::to_value(inner)
                .map_err(|e| ("BROWSER_CLI_REQUEST_INVALID", e.to_string()))?;
            Ok((
                browser_id.clone(),
                "wait".into(),
                Some(serde_json::json!({ "condition": cond_val, "timeoutMs": timeout_ms })),
            ))
        }
        R::Eval { .. } => Err((
            "BROWSER_EVAL_REQUIRES_LOCAL_APPROVAL",
            "target host lacks browserAgentV1; eval is refused on legacy browserRemoteV1 hosts"
                .into(),
        )),
        _ => Err((
            "BROWSER_UNSUPPORTED_ON_HOST",
            "target host lacks browserAgentV1; upgrade the target host or use the legacy subset (list, open, close, navigate, back, forward, reload, snapshot, click, fill, keypress, wait)"
                .into(),
        )),
    }
}

fn legacy_session_entries_from_value(
    host: &crate::paired_host::inventory::HostView,
    value: &serde_json::Value,
) -> (
    Vec<crate::browser::model::BrowserSessionSummary>,
    Vec<crate::remote::browser_agent_ws::MachineTabEntry>,
) {
    use crate::browser::model::{BrowserEngine, BrowserProfileId, BrowserSessionSummary};
    use crate::remote::browser_agent_ws::{MachineTabEntry, MachineTabOwner, MachineTabState};

    let items = value.as_array().cloned().unwrap_or_default();
    let mut sessions = Vec::with_capacity(items.len());
    let mut machine_tabs = Vec::with_capacity(items.len());
    for item in items {
        let Some(browser_id) = item
            .get("browserId")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let title = item
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let url = item
            .get("url")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let visible = item
            .get("visible")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let tab_id = item
            .get("tabId")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| browser_id.clone());
        let owner = item
            .get("owner")
            .and_then(|v| serde_json::from_value::<MachineTabOwner>(v.clone()).ok())
            .unwrap_or_else(|| {
                if crate::remote::headless_browser_backend::is_headless_browser_id(&browser_id) {
                    MachineTabOwner::Headless
                } else {
                    MachineTabOwner::Desktop
                }
            });
        let tab_state = item
            .get("state")
            .and_then(|v| serde_json::from_value::<MachineTabState>(v.clone()).ok())
            .unwrap_or(MachineTabState::Live);
        let profile_id_str = item
            .get("profileId")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let is_agent_tab = item
            .get("isAgentTab")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let machine_id = item
            .get("machineId")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| host.machine_id.clone());

        let profile_id = profile_id_str
            .as_deref()
            .and_then(BrowserProfileId::from_id)
            .filter(|p| !p.is_private())
            .unwrap_or(BrowserProfileId::Default);
        sessions.push(BrowserSessionSummary {
            browser_id: browser_id.clone(),
            webview_label: browser_id.clone(),
            workspace_id: None,
            profile_id,
            url: url.clone().unwrap_or_default(),
            title: title.clone(),
            visible,
            engine: BrowserEngine::Chromium,
            zoom_factor: 1.0,
            suspended: tab_state == MachineTabState::Asleep,
        });
        machine_tabs.push(MachineTabEntry {
            machine_id,
            host_id: Some(host.host_id.clone()),
            host_label: Some(host.display_label.clone()),
            tab_id,
            browser_id,
            owner,
            state: tab_state,
            title,
            url,
            profile_id: profile_id_str,
            is_agent_tab,
            visible,
        });
    }
    (sessions, machine_tabs)
}

/// Legacy fallback path for paired hosts that do not advertise `browserAgentV1`.
/// Routes `List`/`Open`/`Close` via `Operation::BrowserSessions`/`BrowserOpen`/`BrowserClose`
/// and the closed command subset via `Operation::Browser` (`browserRemoteV1`).
async fn fallback_legacy_browser_request(
    hosts: &crate::paired_host::service::PairedHostService,
    host: &crate::paired_host::inventory::HostView,
    original_host_arg: &str,
    request: crate::ipc::browser_cli::BrowserCliRequest,
) -> DaemonResponse {
    use crate::ipc::browser_cli::{BrowserCliRequest as R, BrowserCliResponse};

    match request {
        R::List | R::TabList => {
            let op_req = crate::paired_host::client::OperationRequest {
                host_id: host.host_id.clone(),
                generation: host.generation,
                operation: crate::paired_host::client::Operation::BrowserSessions,
            };
            match crate::paired_host::client::MachineClient::new()
                .execute(hosts, op_req)
                .await
            {
                Ok(resp) => match resp.result {
                    crate::paired_host::client::OperationResult::Browser(value) => {
                        let (sessions, machine_tabs) =
                            legacy_session_entries_from_value(host, &value);
                        let cli_resp = BrowserCliResponse::List { sessions };
                        DaemonResponse::BrowserAgentForwardOk {
                            response: serde_json::to_value(cli_resp)
                                .unwrap_or(serde_json::Value::Null),
                            machine_tabs: serde_json::to_value(machine_tabs).ok(),
                        }
                    }
                    other => DaemonResponse::Error {
                        code: Some("INTERNAL".into()),
                        message: format!("unexpected answer for browser sessions: {other:?}"),
                        details: None,
                    },
                },
                Err(error) => paired_client_error_to_daemon(&host.host_id, error),
            }
        }
        R::Open { url, .. } | R::TabNew { url: Some(url), .. } => {
            let op_req = crate::paired_host::client::OperationRequest {
                host_id: host.host_id.clone(),
                generation: host.generation,
                operation: crate::paired_host::client::Operation::BrowserOpen { url },
            };
            match crate::paired_host::client::MachineClient::new()
                .execute(hosts, op_req)
                .await
            {
                Ok(resp) => match resp.result {
                    crate::paired_host::client::OperationResult::Browser(value) => {
                        let browser_id = value
                            .get("browserId")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let title = value
                            .get("title")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string);
                        let opened_url = value
                            .get("url")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let visible = value
                            .get("visible")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(true);
                        let profile_id = value
                            .get("profileId")
                            .and_then(serde_json::Value::as_str)
                            .and_then(crate::browser::model::BrowserProfileId::from_id)
                            .unwrap_or(crate::browser::model::BrowserProfileId::Default);
                        let cli_resp = BrowserCliResponse::Opened {
                            browser: crate::browser::model::BrowserSessionSummary {
                                browser_id: browser_id.clone(),
                                webview_label: browser_id,
                                workspace_id: None,
                                profile_id,
                                url: opened_url,
                                title,
                                visible,
                                engine: crate::browser::model::BrowserEngine::Chromium,
                                zoom_factor: 1.0,
                                suspended: false,
                            },
                            adoption: crate::browser::adoption::BrowserAdoption {
                                adopted: Some(false),
                                reason: Some("headless".into()),
                            },
                        };
                        DaemonResponse::BrowserAgentForwardOk {
                            response: serde_json::to_value(cli_resp)
                                .unwrap_or(serde_json::Value::Null),
                            machine_tabs: None,
                        }
                    }
                    other => DaemonResponse::Error {
                        code: Some("INTERNAL".into()),
                        message: format!("unexpected answer for browser open: {other:?}"),
                        details: None,
                    },
                },
                Err(error) => paired_client_error_to_daemon(&host.host_id, error),
            }
        }
        R::Close { browser_id }
        | R::TabClose {
            browser_id: Some(browser_id),
            ..
        } => {
            let op_req = crate::paired_host::client::OperationRequest {
                host_id: host.host_id.clone(),
                generation: host.generation,
                operation: crate::paired_host::client::Operation::BrowserClose { browser_id },
            };
            match crate::paired_host::client::MachineClient::new()
                .execute(hosts, op_req)
                .await
            {
                Ok(_) => DaemonResponse::BrowserAgentForwardOk {
                    response: serde_json::to_value(BrowserCliResponse::Closed)
                        .unwrap_or(serde_json::Value::Null),
                    machine_tabs: None,
                },
                Err(error) => paired_client_error_to_daemon(&host.host_id, error),
            }
        }
        other => {
            let (browser_id, command_name, params) = match legacy_command_for_cli_request(&other) {
                Ok(mapped) => mapped,
                Err((code, message)) => {
                    return DaemonResponse::Error {
                        code: Some(code.into()),
                        message,
                        details: None,
                    }
                }
            };
            let runtime_dir = crate::daemon::server::get_runtime_dir();
            let stored_lease = crate::daemon::browser_command::lease_path(
                &runtime_dir,
                original_host_arg,
                &browser_id,
            )
            .ok()
            .and_then(|path| crate::daemon::browser_command::load_lease(&path).ok().flatten())
            .or_else(|| {
                crate::daemon::browser_command::lease_path(
                    &runtime_dir,
                    &host.host_id,
                    &browser_id,
                )
                .ok()
                .and_then(|path| crate::daemon::browser_command::load_lease(&path).ok().flatten())
            })
            .unwrap_or_default();
            let ctx = if matches!(command_name.as_str(), "snapshot" | "getState") {
                BrowserCommandContext {
                    browser_id: browser_id.clone(),
                    command: command_name.clone(),
                    params,
                    ..BrowserCommandContext::default()
                }
            } else {
                BrowserCommandContext {
                    browser_id: browser_id.clone(),
                    command: command_name.clone(),
                    params,
                    document_generation: stored_lease.document_generation.map(|v| v.to_string()),
                    browser_instance_id: stored_lease.browser_instance_id,
                    desktop_epoch: stored_lease.desktop_epoch.map(|v| v.to_string()),
                    lease_epoch: stored_lease.lease_epoch.map(|v| v.to_string()),
                    device_id: stored_lease.device_id,
                    connection_id: stored_lease.connection_id,
                }
            };
            match forward_browser_context(hosts, host.host_id.clone(), ctx).await {
                DaemonResponse::BrowserOk { result } => {
                    let value = result.get("value").cloned().unwrap_or(result);
                    let cli_resp = match &other {
                        R::Navigate { .. }
                        | R::Back { .. }
                        | R::Forward { .. }
                        | R::Reload { .. } => BrowserCliResponse::Navigated,
                        R::Wait { .. } => BrowserCliResponse::Waited,
                        R::Act { .. } => BrowserCliResponse::Acted {
                            outcome: crate::browser::model::BrowserActOutcome {
                                dispatched: true,
                                applied: None,
                            },
                        },
                        R::Snapshot { .. } => {
                            match serde_json::from_value::<
                                crate::browser::model::BrowserAutomationSnapshot,
                            >(value.clone())
                            {
                                Ok(snapshot) => BrowserCliResponse::Snapshot { snapshot },
                                Err(_) => BrowserCliResponse::Evaluated {
                                    result: Some(value.to_string()),
                                    truncated: false,
                                },
                            }
                        }
                        R::SnapshotText { browser_id, .. } => BrowserCliResponse::SnapshotText {
                            browser_id: browser_id.clone(),
                            generation: value
                                .get("generation")
                                .and_then(serde_json::Value::as_u64)
                                .unwrap_or(0),
                            url: value
                                .get("url")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            title: value
                                .get("title")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            text: value
                                .get("text")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            truncated: value
                                .get("truncated")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false),
                        },
                        _ => BrowserCliResponse::Navigated,
                    };
                    DaemonResponse::BrowserAgentForwardOk {
                        response: serde_json::to_value(cli_resp)
                            .unwrap_or(serde_json::Value::Null),
                        machine_tabs: None,
                    }
                }
                other_resp => other_resp,
            }
        }
    }
}

/// Forwards one full browser-agent request (`BrowserCliRequest` or `AgentRequest`) to a paired
/// host over `/api/v1/browser/agent` (`browserAgentV1`), falling back cleanly to the legacy
/// `browserRemoteV1` subset when the target host lacks `browserAgentV1`.
///
/// Never retries once a request is sent over the WebSocket: a dropped answer returns typed
/// `OPERATION_OUTCOME_UNKNOWN`.
pub(crate) async fn forward_browser_agent(
    state: &Arc<RemoteGatewayState>,
    hosts: &crate::paired_host::service::PairedHostService,
    host_id: String,
    request_value: serde_json::Value,
    is_agent: bool,
    controller_auth: Option<crate::daemon::protocol::DaemonBrowserControllerAuth>,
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
    let host = match crate::cli::host_ref::resolve_host(&known, &host_id) {
        Ok(host) => host,
        Err(miss) => return host_miss(miss),
    };

    let ws_request = if is_agent {
        let agent_req: crate::browser::agent::wire::AgentRequest =
            match serde_json::from_value(request_value.clone()) {
                Ok(req) => req,
                Err(error) => {
                    return DaemonResponse::Error {
                        code: Some(
                            crate::browser::agent::BROWSER_CLI_REQUEST_INVALID.into(),
                        ),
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
        let cli_req: crate::ipc::browser_cli::BrowserCliRequest =
            match serde_json::from_value(request_value.clone()) {
                Ok(req) => req,
                Err(error) => {
                    return DaemonResponse::Error {
                        code: Some(
                            crate::browser::agent::BROWSER_CLI_REQUEST_INVALID.into(),
                        ),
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

    match crate::paired_host::client::MachineClient::new()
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
                            code: Some(
                                crate::remote::browser_agent_ws::OPERATION_OUTCOME_UNKNOWN.into(),
                            ),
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
                        crate::remote::server::BROWSER_AGENT_CAPABILITY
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
pub(crate) async fn list_all_browsers(
    state: &Arc<RemoteGatewayState>,
    hosts: &crate::paired_host::service::PairedHostService,
    controller_auth: Option<crate::daemon::protocol::DaemonBrowserControllerAuth>,
) -> DaemonResponse {
    let forwarded = match build_forwarded_controller(state, controller_auth).await {
        Ok(controller) => controller,
        Err(response) => return response,
    };

    let mut all_tabs: Vec<crate::remote::browser_agent_ws::MachineTabEntry> = Vec::new();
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
                crate::ipc::browser_cli::BrowserCliRequest::List,
            );
            let outcome = match crate::paired_host::client::MachineClient::new()
                .attach_browser_agent(&hosts, host.host_id.clone(), host.generation)
                .await
            {
                Ok(mut stream) => {
                    match crate::remote::browser_agent_ws::exchange_browser_agent_ws(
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
                    }
                }
                Err(error) if error.code == "PAIRED_HOST_CAPABILITY_UNAVAILABLE" => {
                    // Legacy fallback via `Operation::BrowserSessions`.
                    let op_req = crate::paired_host::client::OperationRequest {
                        host_id: host.host_id.clone(),
                        generation: host.generation,
                        operation: crate::paired_host::client::Operation::BrowserSessions,
                    };
                    match crate::paired_host::client::MachineClient::new()
                        .execute(&hosts, op_req)
                        .await
                    {
                        Ok(resp) => match resp.result {
                            crate::paired_host::client::OperationResult::Browser(value) => {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A blocking dialog travels the daemon socket under its own code with `{type, message}`;
    /// without the arm it is BROWSER_FAILED with no details.
    #[test]
    fn a_blocking_dialog_keeps_its_code_and_details_on_the_daemon_socket() {
        let response = browser_error_response(
            crate::remote::browser_backend::RemoteBrowserError::DialogBlocking {
                kind: "prompt".into(),
                message: "Name?".into(),
            },
        );
        let DaemonResponse::Error { code, details, .. } = response else {
            panic!("expected an error response");
        };
        assert_eq!(code.as_deref(), Some("BROWSER_DIALOG_BLOCKING"));
        assert_eq!(
            details,
            Some(serde_json::json!({ "type": "prompt", "message": "Name?" }))
        );
    }

    fn host(
        host_id: &str,
        display_label: &str,
        machine_id: &str,
    ) -> crate::paired_host::inventory::HostView {
        crate::paired_host::inventory::HostView {
            host_id: host_id.into(),
            relay_origin: "https://relay.test".into(),
            machine_id: machine_id.into(),
            display_label: display_label.into(),
            grant_scope: crate::paired_host::inventory::GrantScope::Machine,
            generation: crate::scoped_contracts::Epoch(1),
            auth_status: crate::paired_host::inventory::AuthStatus::Paired,
            online: true,
            ssh_host_id: None,
            device_id: None,
            unavailable_reason: None,
            published_origins: Vec::new(),
        }
    }

    /// 12a: a roster name (display label) or machine id reaches the same host as its host id,
    /// exactly as `ferryx-cli exec --host` resolves it.
    #[test]
    fn forwarding_resolves_a_host_by_id_label_or_machine_id() {
        let known = vec![
            host("h-1", "omarchy", "m-1"),
            host("h-2", "maho-mac", "m-2"),
        ];
        for name in ["h-2", "maho-mac", "m-2"] {
            let found = crate::cli::host_ref::resolve_host(&known, name).expect(name);
            assert_eq!(found.host_id, "h-2", "{name}");
        }
        assert!(crate::cli::host_ref::resolve_host(&known, "nobody").is_err());
    }

    /// 12a: an unknown name still answers NOT_FOUND with the message it had before.
    #[tokio::test]
    async fn an_unknown_name_keeps_its_not_found_error() {
        let root = tempfile::tempdir().unwrap();
        let hosts = crate::paired_host::service::PairedHostService::open_test_loopback(
            root.path().join("paired"),
        );
        let DaemonResponse::Error {
            code,
            message,
            details,
        } = forward_capabilities(&hosts, "nobody".into()).await
        else {
            panic!("expected an error response");
        };
        assert_eq!(code.as_deref(), Some("NOT_FOUND"));
        assert_eq!(message, "no paired host is named nobody");
        assert_eq!(details, None);
    }

    /// 26b: a forwarded command serializes the whole fencing tuple onto the machine operation.
    #[test]
    fn forward_serializes_all_lease_fields() {
        let ctx = driver_context(
            "b1".into(),
            "driverHeartbeat",
            crate::daemon::browser_command::BrowserLeaseFields {
                lease_epoch: Some(7),
                device_id: Some("dev".into()),
                connection_id: Some("conn".into()),
                browser_instance_id: Some("inst".into()),
                desktop_epoch: Some(3),
                document_generation: Some(9),
            },
        );
        let wire = serde_json::to_value(browser_operation(ctx)).unwrap();
        assert_eq!(wire["kind"], "browser");
        assert_eq!(wire["browserId"], "b1");
        assert_eq!(wire["command"], "driverHeartbeat");
        assert_eq!(wire["leaseEpoch"], "7");
        assert_eq!(wire["deviceId"], "dev");
        assert_eq!(wire["connectionId"], "conn");
        assert_eq!(wire["browserInstanceId"], "inst");
        assert_eq!(wire["desktopEpoch"], "3");
        assert_eq!(wire["documentGeneration"], "9");
    }
}
