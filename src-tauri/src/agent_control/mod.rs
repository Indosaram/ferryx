//! Agent-neutral control surface over every live PTY session the daemon owns.
//!
//! Core types, event bus, confirmed delivery, fence ratchet, inbox, pending input, policy, secret
//! sealing, and send queue live in `ferryx_agent_control`; this module re-exports them at their
//! canonical `crate::agent_control::*` paths and wires the `RemoteGatewayState` / `ferryx_hub`
//! shims.

pub use ferryx_agent_control::{
    capability_advertised, derive_status, exit_code_for, failure, parse_agents_cli, request_daemon,
    request_daemon_value, required_capability, run_agents_cli, spawn_child_depth, AgentControlOp,
    AgentControlState, AgentStateSource, AgentTier, AskHold, AskPayload, AskSecretRequest,
    ClearUnknownDraftPayload, DerivedStatus, HostResourcesPayload, InboxAnswerPayload,
    InboxCancelPayload, Lineage, NextActionHint, ObserverTiming, ParsedAgents, ProviderReport,
    ScheduledSendPayload, SendMode, TeamMachineOp, TriagePayload, TriageState, UsageError,
    WaitMode, AGENTS_USAGE, AGENT_CONTROL_ACK_CAPABILITY, AGENT_CONTROL_CAPABILITY,
    AGENT_CONTROL_CHILD_RESULT_CAPABILITY, AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY,
    AGENT_CONTROL_EPISODE_ACK_CAPABILITY, AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY,
    AGENT_CONTROL_RECEIPTS_CAPABILITY, AGENT_CONTROL_REMOTE_CAPABILITY,
    AGENT_CONTROL_SPAWN_CAPABILITY, AGENT_CONTROL_TURN_RESULT_CAPABILITY,
    AGENT_CONTROL_WAIT_MULTI_CAPABILITY, AGENT_NOT_INSTALLED_CODE, EXIT_INVALID, EXIT_NOT_FOUND,
    EXIT_OK, EXIT_OTHER, EXIT_REFUSED, SPAWN_LIMIT_CODE, SPAWN_MAX_CHILDREN, SPAWN_MAX_DEPTH,
};

pub use ferryx_agent_control::{
    events, inbox, model_readback, observer_timing, parent_watch, policy, secret_seal, send_queue,
    turn_result,
};

pub mod delivery;
pub mod fence;
pub use ferryx_remote_gateway::agent_control::outcome;
pub mod pending_input;
