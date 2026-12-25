//! A standby's link to the machine holding the supervisor lease. Supervisor requests from the
//! owner's CLI/MCP and observations of this machine's own panes are forwarded to the holder
//! over the paired-host channel. Forwarding needs an agent-control grant on the holder: when
//! this machine has none, it redeems one through the account (same account machines only).
//! Without an account session the state is "not paired to holder" and nothing is forwarded.

use crate::paired_host::client::Operation;

/// Whether the holder changes stored state or types into a pane when it accepts `operation`,
/// so a request that sent it stays answered even if this machine's bot is switched away.
pub fn holder_writes(operation: &Operation) -> bool {
    use crate::remote::server::supervisor_api::peer::SupervisorPeerControl;
    use ferryx_hub_proto::supervisor_chat::ChatOp;
    match operation {
        Operation::SupervisorConverse { .. } | Operation::SupervisorObserve { .. } => true,
        Operation::SupervisorRequest { envelope } => super::request_writes(envelope),
        Operation::LaneLifecycle { operation, .. } => super::lifecycle_writes(operation),
        Operation::SupervisorControl { action, .. } => {
            serde_json::from_value::<SupervisorPeerControl>(action.clone())
                .is_ok_and(|control| control.mutates())
        }
        Operation::SupervisorPeerChat { op, .. } => {
            serde_json::from_value::<ChatOp>(op.clone()).is_ok_and(|op| op.mutates())
        }
        _ => false,
    }
}
