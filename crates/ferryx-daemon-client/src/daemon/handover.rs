use serde::{Deserialize, Serialize};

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

/// The predecessor's held supervisor lease at handover commit: the machine identity and fence
/// the successor renews with, and the local stand-down deadline of the current grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorLeaseTransfer {
    pub machine_id: String,
    pub fence: u64,
    /// Stand-down deadline of the grant (request send time + TTL - margin), wall clock in
    /// milliseconds since the Unix epoch. Predecessor and successor share the machine's clock.
    pub deadline_unix_ms: u64,
    /// The supervisor bot the lease is for. A record written before bots existed parses as
    /// [`ferryx_hub_proto::supervisor_home::DEFAULT_SUPERVISOR_ID`]; a successor hosting another bot
    /// ignores the transfer.
    #[serde(
        default = "default_supervisor_id",
        deserialize_with = "ferryx_agent_control_proto::fence::deserialize_supervisor_id"
    )]
    pub supervisor_id: String,
}

fn default_supervisor_id() -> String {
    ferryx_hub_proto::supervisor_home::DEFAULT_SUPERVISOR_ID.to_owned()
}

/// The supervisor lease client as the handover commit sees it (plan todo 9): frozen at the
/// commit decision, its held lease written into the decision record for the successor.
pub trait SupervisorLeaseHandover: Send + Sync {
    /// Stops every further lease request and returns the held lease, `None` when not held.
    fn freeze_for_handover(&self) -> Option<SupervisorLeaseTransfer>;
    /// The decision was not written: renewing resumes.
    fn thaw_after_failed_handover(&self);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervisor_lease_transfer_enforces_one_supervisor_id_wire_rule() {
        let absent: SupervisorLeaseTransfer = serde_json::from_value(serde_json::json!({
            "machineId": "mach-a",
            "fence": 3,
            "deadlineUnixMs": 9999
        }))
        .unwrap();
        assert_eq!(absent.supervisor_id, "default");

        let work: SupervisorLeaseTransfer = serde_json::from_value(serde_json::json!({
            "machineId": "mach-a",
            "fence": 3,
            "deadlineUnixMs": 9999,
            "supervisorId": "work"
        }))
        .unwrap();
        assert_eq!(work.supervisor_id, "work");

        let overlong = "a".repeat(33);
        for bad in [
            serde_json::json!(null),
            serde_json::json!(123),
            serde_json::json!(true),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!(""),
            serde_json::json!("Work"),
            serde_json::json!("../x"),
            serde_json::json!("1abc"),
            serde_json::json!(overlong),
        ] {
            let payload = serde_json::json!({
                "machineId": "mach-a",
                "fence": 3,
                "deadlineUnixMs": 9999,
                "supervisorId": bad
            });
            assert!(
                serde_json::from_value::<SupervisorLeaseTransfer>(payload).is_err(),
                "SupervisorLeaseTransfer must refuse supervisorId {bad}"
            );
        }
    }
}
