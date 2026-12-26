//! Gateway and hub fence-push adapter over [`ferryx_agent_control::fence`].

#[cfg(feature = "hub")]
use std::sync::Arc;

pub use ferryx_agent_control::fence::*;

/// Stamp a supervisor input and admit it on this machine's own daemon (the in-process
/// gateway), right before it is handed to the pane.
pub async fn admit_stamped(
    gateway: &crate::remote::state::RemoteGatewayState,
) -> Result<(), FenceRefusal> {
    admit_stamped_on(&gateway.supervisor_fence).await
}

/// Pushes the holder's fence to this machine's daemon (in process) and to paired hosts
/// (`POST supervisor/fence` over the paired channel), so a machine reached later cannot accept
/// the previous holder's lower fence.
#[cfg(feature = "hub")]
pub struct DaemonFencePush {
    client: crate::daemon::client::DaemonClient,
    gateway: Option<Arc<crate::remote::state::RemoteGatewayState>>,
}

#[cfg(feature = "hub")]
#[async_trait::async_trait]
impl ferryx_hub::supervisor::fence_gate::FencePush for DaemonFencePush {
    async fn hosts(&self) -> Vec<String> {
        use crate::paired_host::inventory::{AuthStatus, GrantScope};
        // Unfenced (account-less, self-hosted, no lease client yet): nothing to push.
        if !matches!(stamp_now(), Ok(Some(_))) {
            return Vec::new();
        }
        match self.client.paired_host_list().await {
            Ok(hosts) => hosts
                .into_iter()
                .filter(|host| {
                    host.grant_scope == GrantScope::Machine
                        && host.auth_status == AuthStatus::Paired
                })
                .map(|host| host.host_id)
                .collect(),
            Err(error) => {
                tracing::warn!(code = %error.code, "paired hosts were not listed for the supervisor fence push; each is pushed before its first dispatch");
                Vec::new()
            }
        }
    }

    fn stand_down(&self) {
        if let Some(source) = hosted_source() {
            source.stand_down();
        }
    }

    fn unfenced_now(&self) -> bool {
        matches!(stamp_now(), Ok(None))
    }

    async fn push_fence(&self, host_id: Option<&str>) -> Result<(), String> {
        let fence = match stamp_now() {
            Ok(Some(fence)) => fence,
            // Account-less or self-hosted: nothing is fenced, so nothing is pushed.
            Ok(None) => return Ok(()),
            Err(refusal) => return Err(format!("{} {}", refusal.code(), refusal.message())),
        };
        let Some(host_id) = host_id else {
            let Some(gateway) = self.gateway.as_ref() else {
                return Err("no in-process daemon to fence".to_owned());
            };
            return gateway
                .supervisor_fence
                .admit_push(&fence)
                .await
                .map_err(|refusal| format!("{} {}", refusal.code(), refusal.message()));
        };
        let hosts = self
            .client
            .paired_host_list()
            .await
            .map_err(|error| format!("{} {}", error.code, error.message))?;
        let host = hosts
            .into_iter()
            .find(|host| host.host_id == host_id)
            .ok_or_else(|| format!("NOT_FOUND no paired host is named {host_id}"))?;
        let request = crate::paired_host::client::OperationRequest {
            host_id: host.host_id,
            generation: host.generation,
            operation: crate::paired_host::client::Operation::SupervisorFence {
                supervisor_id: fence.peer_supervisor_id().map(str::to_owned),
                account: fence.account,
                fence: fence.fence,
            },
        };
        self.client
            .paired_host_operation(request)
            .await
            .map(|_| ())
            .map_err(|error| {
                error
                    .machine_error
                    .as_ref()
                    .map(|machine| format!("{} {}", machine.code, machine.message))
                    .unwrap_or(error.code)
            })
    }
}

/// The dispatcher's fence gate for one holder term (one hub generation). The hub runtime
/// passes it to `Dispatcher::with_fence_gate` when it spawns the dispatcher.
#[cfg(feature = "hub")]
pub fn dispatcher_fence_gate(
    client: crate::daemon::client::DaemonClient,
    gateway: Option<Arc<crate::remote::state::RemoteGatewayState>>,
) -> Arc<ferryx_hub::supervisor::fence_gate::FenceGate> {
    Arc::new(ferryx_hub::supervisor::fence_gate::FenceGate::new(
        Arc::new(DaemonFencePush { client, gateway }),
    ))
}
