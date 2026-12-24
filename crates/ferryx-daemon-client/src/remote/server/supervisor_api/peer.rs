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

use crate::daemon::protocol::SupervisorDispatchAction;
use crate::daemon::protocol::SupervisorEngineAction;
use crate::daemon::protocol::SupervisorGoalAction;
use crate::daemon::protocol::SupervisorSetupAction;
use ferryx_agent_control_proto::AgentControlOp;

/// One panel control a standby desktop sends its holder (`POST supervisor/peer/control`).
/// `hostId` is the holder's own name for the pane's machine: absent or `local` is the holder.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SupervisorPeerControl {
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
    pub fn mutates(&self) -> bool {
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
