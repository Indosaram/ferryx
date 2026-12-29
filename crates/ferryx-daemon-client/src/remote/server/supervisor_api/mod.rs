//! Capabilities the supervisor HTTP routes (`ferryx` `remote/supervisor_api.rs`) advertise.

pub mod peer;

/// Capability a machine Control device sees while this daemon has the hub open.
pub const SUPERVISOR_CAPABILITY: &str = "supervisorV1";

/// Capability of a machine whose owner devices read and change the per-project decision switches
/// and the cron automations (`supervisor/project-memory`, `supervisor/cron`).
pub const SUPERVISOR_SETTINGS_CAPABILITY: &str = "supervisorSettingsV1";

/// Capability of a holder that applies a standby's pane observations (`POST supervisor/observe`).
pub const SUPERVISOR_OBSERVE_CAPABILITY: &str = "supervisorObserveV1";

/// Capability of a holder that serves forwarded lane lifecycle operations (`POST supervisor/lane-lifecycle`).
pub const SUPERVISOR_LANE_LIFECYCLE_CAPABILITY: &str = "supervisorLaneLifecycleV1";

/// Capability of a holder that serves a standby desktop's reads, converse and panel controls
/// (`POST supervisor/peer/{read,converse,control}`).
pub const SUPERVISOR_PEER_CAPABILITY: &str = "supervisorPeerV1";

/// Capability of a holder that runs a standby's supervisor chat ops (`POST supervisor/peer/chat`,
/// end-to-end only; `remote/supervisor_chat_peer_api.rs`).
pub const SUPERVISOR_CHAT_PEER_CAPABILITY: &str = "supervisorChatPeerV1";

/// Capability of a machine that serves one synced-memory exchange round on any lease role
/// (`POST supervisor/peer/memory-sync`, end-to-end only; `remote/supervisor_memory_peer_api.rs`).
pub const SUPERVISOR_MEMORY_SYNC_CAPABILITY: &str = "supervisorMemorySyncV1";

/// Capability of a machine whose memory exchange also carries the memory of its agent harnesses
/// (`agentMemory` in the same rounds). Which harnesses it supports is in each round, not here.
pub const SUPERVISOR_AGENT_MEMORY_SYNC_CAPABILITY: &str = "supervisorAgentMemorySyncV1";
