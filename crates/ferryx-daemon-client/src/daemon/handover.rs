use std::time::Duration;


/// Stable prefix of every refusal produced by the spawn/handover gate: the token
/// `retain_spawn_owner` returns to a spawn that arrives while a handover is prepared, and
/// the token `prepare_handover`, `commit_handover_v4` and `commit_handover_v5` return
/// while a spawn is in flight.
///
/// The token is the caller's retry signal, so it is part of the contract: the gate reopens
/// as soon as the last in-flight spawn's `SpawnOwnerGuard` drops, and a caller that
/// receives the refusal must retry rather than read it as a structural handover failure.
/// Every refusal also names the guard identity (the handover status, or the in-flight
/// spawn count), so a blocked handover is observable instead of a bare token.
pub const HANDOVER_BUSY: &str = "HANDOVER_BUSY";

/// Bounded wait for in-flight requests to finish before a commit decision is written.
pub const COMMIT_DRAIN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);
