//! Supervisor lease holder refusal constants.

/// Refusal code of a side effect a standby was asked to perform.
pub const SUPERVISOR_STANDBY: &str = "SUPERVISOR_STANDBY";

/// Refusal code when a request addresses a supervisor bot this machine does not host.
pub const SUPERVISOR_NOT_HOSTED: &str = "SUPERVISOR_NOT_HOSTED";

/// Refusal code when a non-default supervisor bot is addressed to a daemon without
/// `supervisorBotsV1`.
pub const SUPERVISOR_DAEMON_TOO_OLD: &str = "SUPERVISOR_DAEMON_TOO_OLD";

/// Refusal code when a non-default supervisor bot is addressed to a peer without
/// `supervisorBotsV1`.
pub const SUPERVISOR_PEER_TOO_OLD: &str = "SUPERVISOR_PEER_TOO_OLD";

/// Refusal code when a foreign bot's holder cannot be resolved or reached (never queued in outbox).
pub const SUPERVISOR_HOLDER_UNREACHABLE: &str = "SUPERVISOR_HOLDER_UNREACHABLE";

/// A standby's call the holder cannot serve: its release predates the standby desktop routes.
pub const SUPERVISOR_HOLDER_OUTDATED: &str = "SUPERVISOR_HOLDER_OUTDATED";

/// A standby's pairing with the holder has no end-to-end key: the owner pairs it again.
pub const SUPERVISOR_HOLDER_REPAIR_REQUIRED: &str = "SUPERVISOR_HOLDER_REPAIR_REQUIRED";
