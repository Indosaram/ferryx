//! The contract between the control relay and its data nodes, `/internal/node/v1`.
//!
//! These are the wire types both sides share and [`FeedCursor`], the revision rule of the event
//! stream. Control serves them from [`control`].
//!
//! Every request carries the node's bearer token, [`NODE_ID_HEADER`] and [`NODE_CONTRACT_HEADER`];
//! every answer carries [`NODE_CONTRACT_HEADER`]. An answer without it did not come from this API.
//! Status 200 with a [`NodeAnswer`] is a decision; any other status decided nothing about the
//! subject. Seconds are durations counted from when the node sent the request, so the two clocks
//! never have to agree.

use serde::{Deserialize, Serialize};

use crate::account::relay_routes::{MachineRouteRecord, NodeState};
use crate::remote::account_gateway::{
    AccountRefusal, AuthorizeCallerRequest, MachineEntitlementRequest,
};

pub(crate) mod control;
pub mod node;
pub mod recovery;

pub const NODE_ID_HEADER: &str = "x-ferryx-node-id";
pub const NODE_CONTRACT_HEADER: &str = "x-ferryx-node-contract";
pub const NODE_CONTRACT_VERSION: u32 = 1;
/// The contract versions control serves. A release that raises [`NODE_CONTRACT_VERSION`] keeps
/// the previous one here, so nodes can be updated after control.
pub const SUPPORTED_NODE_CONTRACTS: &[u32] = &[NODE_CONTRACT_VERSION];

pub const NODE_UNAUTHORIZED: &str = "NODE_UNAUTHORIZED";
pub const NODE_CONTRACT_UNSUPPORTED: &str = "NODE_CONTRACT_UNSUPPORTED";
/// Control never bound a key to the machine, and a node cannot create the binding.
pub const MACHINE_KEY_UNBOUND: &str = "MACHINE_KEY_UNBOUND";
pub const MACHINE_ID_CLAIMED: &str = "MACHINE_ID_CLAIMED";
/// Close reasons of the event stream, next to [`NODE_UNAUTHORIZED`].
pub const NODE_STREAM_IDLE: &str = "NODE_STREAM_IDLE";
pub const NODE_RESYNC_REQUIRED: &str = "NODE_RESYNC_REQUIRED";

/// Control's decision: the operation's value, or the account service's own refusal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", content = "value", rename_all = "camelCase")]
pub enum NodeAnswer<T> {
    Ok(T),
    Refused(AccountRefusal),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum AuthorizeRequest {
    /// An account session that wants a machine.
    Caller(AuthorizeCallerRequest),
    /// A caller whose device token the machine itself accepted: only the machine's enrollment and
    /// its owner's billing are left to check. Control trusts the node for the device check.
    Machine(MachineEntitlementRequest),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum AuthorizeAnswer {
    Session {
        user_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ends_in_secs: Option<u64>,
    },
    /// Grants nothing. The bearer may still be a device token of the machine.
    NotASession(AccountRefusal),
    MachineAllowed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ends_in_secs: Option<u64>,
    },
}

/// Admission of a daemon's control channel to the node. Control trusts the node that the daemon
/// signed the node's challenge with `public_key`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdmitRequest {
    pub machine_id: String,
    pub public_key: String,
    pub route_epoch: u64,
    /// Chosen by the node, increasing for the life of its process; names this channel in a
    /// later loss report.
    pub channel_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdmitAnswer {
    /// The key control has bound to the machine.
    pub public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrollment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ends_in_secs: Option<u64>,
    pub route: MachineRouteRecord,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeartbeatRequest {
    /// Control channels lost since the last heartbeat that succeeded.
    #[serde(default)]
    pub lost: Vec<LostChannel>,
    /// Relay sessions whose two halves are connected on the node right now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_sessions: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LostChannel {
    pub machine_id: String,
    pub route_epoch: u64,
    pub channel_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeartbeatAnswer {
    pub state: NodeState,
    /// The origin control registered for the node. Its host has to be the node's audience.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotRequest {
    /// Every machine with a control channel or a live session on the node, and every one that lost
    /// its channel lately and could return to the node's cached answers.
    pub machines: Vec<HeldMachine>,
    /// SHA-256 (lowercase hex) of every account session the node holds an answer for.
    #[serde(default)]
    pub sessions: Vec<String>,
    /// Every admission up to this channel generation had ended when the node made this list. A
    /// later one may be missing in it, so control keeps what it admitted since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldMachine {
    pub machine_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrollment_id: Option<String>,
    pub route_epoch: u64,
    /// Absent when the machine has no channel any more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_generation: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotAnswer {
    pub feed_id: String,
    pub revision: u64,
    pub state: NodeState,
    pub machines: Vec<MachineStanding>,
    pub revoked_sessions: Vec<String>,
}

/// Everything control says about a machine the node holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineStanding {
    pub machine_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrollment_id: Option<String>,
    pub access: MachineAccess,
    /// `None` is `node-0`, control's own relay.
    pub route: Option<MachineRouteRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum MachineAccess {
    Allowed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ends_in_secs: Option<u64>,
    },
    /// The owner's remote access is stopped, with the refusal new callers get.
    Suspended(AccountRefusal),
    /// The enrollment the node holds the machine under is gone.
    Revoked,
}

/// A text frame of the event stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum NodeEvent {
    Hello {
        feed_id: String,
        revision: u64,
    },
    Machine {
        revision: u64,
        standing: MachineStanding,
    },
    SessionRevoked {
        revision: u64,
        /// SHA-256 (lowercase hex) of the bearer.
        session: String,
    },
    NodeState {
        revision: u64,
        state: NodeState,
    },
    Alive {
        revision: u64,
    },
}

/// Where a node is in control's feed: at a snapshot, plus the frames applied since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedCursor {
    feed_id: String,
    revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedStep {
    /// The next change: apply it.
    Apply,
    /// The snapshot or an earlier frame already covers it.
    Covered,
    /// A change was missed: take a snapshot before trusting another frame.
    Gap,
}

impl FeedCursor {
    pub fn at(snapshot: &SnapshotAnswer) -> Self {
        Self {
            feed_id: snapshot.feed_id.clone(),
            revision: snapshot.revision,
        }
    }

    pub fn step(&mut self, event: &NodeEvent) -> FeedStep {
        let (revision, is_change) = match event {
            NodeEvent::Hello { feed_id, .. } if *feed_id != self.feed_id => return FeedStep::Gap,
            NodeEvent::Hello { revision, .. } | NodeEvent::Alive { revision } => (*revision, false),
            NodeEvent::Machine { revision, .. }
            | NodeEvent::SessionRevoked { revision, .. }
            | NodeEvent::NodeState { revision, .. } => (*revision, true),
        };
        if revision <= self.revision {
            FeedStep::Covered
        } else if is_change && revision == self.revision + 1 {
            self.revision = revision;
            FeedStep::Apply
        } else {
            FeedStep::Gap
        }
    }
}

#[cfg(test)]
#[path = "relay_node/contract_tests.rs"]
mod contract_tests;
