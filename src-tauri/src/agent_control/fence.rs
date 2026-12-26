//! Gateway and hub fence-push adapter over [`ferryx_agent_control::fence`].

pub use ferryx_agent_control::fence::*;
#[cfg(feature = "hub")]
pub use ferryx_hub_runtime::agent_control_fence::{
    admit_stamped, dispatcher_fence_gate, DaemonFencePush,
};

/// Stamp a supervisor input and admit it on this machine's own daemon (the in-process
/// gateway), right before it is handed to the pane.
#[cfg(not(feature = "hub"))]
pub async fn admit_stamped(
    gateway: &crate::remote::state::RemoteGatewayState,
) -> Result<(), FenceRefusal> {
    admit_stamped_on(&gateway.supervisor_fence).await
}
