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
