use crate::worktree::WorktreeIdentity;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum MachineTerminalControl {
    AcknowledgeAgentOutcome {
        generation: crate::scoped_contracts::Epoch,
    },
    Resize {
        generation: crate::scoped_contracts::Epoch,
        cols: u16,
        rows: u16,
    },
    Signal {
        generation: crate::scoped_contracts::Epoch,
        signal: String,
        #[serde(default, rename = "intentId")]
        intent_id: Option<String>,
    },
    Ping,
    Scroll {
        generation: crate::scoped_contracts::Epoch,
        rows: i16,
    },
    /// Asks for the deferred history an `attached` boundary offered (`deferredHistory`).
    HistoryBackfill {
        generation: crate::scoped_contracts::Epoch,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlChallenge {
    pub nonce: String,
    pub timestamp: u64,
    /// Identity of the relay issuing this challenge, mixed into the signed
    /// transcript so a signature is bound to one relay.
    ///
    /// Without it every relay shares the constant audience `"relay"`, and a
    /// signature captured by relay A is replayable against relay B for the same
    /// machine. Optional on the wire so a client that predates the field still
    /// authenticates against the legacy audience.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    /// Optional features this relay serves on the control channel (for example
    /// [`SUPERVISOR_LEASE_CAPABILITY`]). Absent on the wire when empty, so a daemon that
    /// predates the field ignores it and an older relay simply never sends it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlAuth {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrollment_token: Option<String>,
    pub machine_id: String,
    pub display_name: String,
    pub public_key: String,
    pub signature: String,
    pub timestamp: u64,
    /// Optional per-install device key sent by enrolled machines so the relay can backfill
    /// pre-upgrade account records whose `device_key` is still null. Omitted when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlAuthResponse {
    pub success: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterPairingPin {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    pub pin: String,
    pub pairing_token: String,
    pub machine_id: String,
    pub expires_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterPairingPinAck {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    pub pin: String,
    pub machine_id: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountGrantOfferDelivery {
    pub machine_id: String,
    pub envelope: crate::remote::account_protocol::AccountGrantOfferEnvelope,
    /// The account service's signature over the submission
    /// ([`crate::remote::account_grants::submission_signing_input`]), forwarded so the machine
    /// can check it against the account key it pinned. An older relay omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_signature: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountGrantOfferDelivered {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    pub status: String,
}

/// Capability a relay advertises in its control challenge when it answers supervisor lease
/// requests on the control channel.
pub const SUPERVISOR_LEASE_CAPABILITY: &str = "supervisorLeaseV1";

/// Capability a relay advertises next to [`SUPERVISOR_LEASE_CAPABILITY`] when it leases each
/// supervisor bot of an account separately (`supervisorId` on the lease frames) and answers
/// the bot registry frames ([`SupervisorBotRequest`]). A daemon leases a bot other than
/// [`DEFAULT_SUPERVISOR_ID`] only from a relay that advertises it.
pub const SUPERVISOR_LEASE_V2_CAPABILITY: &str = "supervisorLeaseV2";

/// The bot every account has; a lease frame without `supervisorId` addresses it.
pub use crate::account::supervisor_bots::DEFAULT_SUPERVISOR_ID;

/// The bot a lease frame addresses: its `supervisorId`, else [`DEFAULT_SUPERVISOR_ID`].
fn supervisor_or_default(supervisor_id: &Option<String>) -> &str {
    supervisor_id.as_deref().unwrap_or(DEFAULT_SUPERVISOR_ID)
}

/// Request header on the daemon's control upgrade listing the optional features the daemon
/// serves. A relay that predates it ignores unknown headers.
pub const DAEMON_CAPABILITIES_HEADER: &str = "x-ferryx-daemon-capabilities";

/// Capability a daemon advertises in [`DAEMON_CAPABILITIES_HEADER`] when it can serve a
/// browser bridge session as a raw WebSocket frame bridge ([`WsBridgeOpen`]).
pub const DAEMON_WS_BRIDGE_CAPABILITY: &str = "wsBridgeV1";

/// Capability a daemon advertises next to [`DAEMON_WS_BRIDGE_CAPABILITY`] when its frame bridge
/// batches writes (`relay_client::forward_ws_messages` feeds and flushes once per burst). The
/// wire protocol is unchanged; the relay splices only for this token, because a daemon that
/// advertises `wsBridgeV1` alone (v2026.1216.1) writes every message with its own flush and
/// burns more CPU spliced than on the duplex bridge.
pub const DAEMON_WS_BRIDGE_BATCHED_CAPABILITY: &str = "wsBridgeV2";

/// The [`DAEMON_CAPABILITIES_HEADER`] value of a daemon with the batched frame bridge. It keeps
/// `wsBridgeV1` so a relay that predates `wsBridgeV2` still splices for it.
pub const DAEMON_WS_BRIDGE_CAPABILITIES: &str = "wsBridgeV1, wsBridgeV2";

/// Capability a daemon advertises in [`DAEMON_CAPABILITIES_HEADER`] when it can move its data
/// traffic to a home relay node. Only such a machine may be routed to a node.
/// The relay lists it in [`ControlChallenge::capabilities`] for such a daemon, and neither side
/// sends a [`HomeRelayFrame`] to a peer that did not offer it.
pub const HOME_RELAY_CAPABILITY: &str = "homeRelayV1";

/// Request header on a daemon's control upgrade to a data node: the decimal route epoch it
/// arrives under, which the node presents when it asks control to admit the machine.
pub const ROUTE_EPOCH_HEADER: &str = "x-ferryx-route-epoch";

/// The relay node that serves a machine's data traffic, under one route epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeRoute {
    pub node_id: String,
    pub origin: String,
    /// From 1 to 2^53 - 1; a higher one is newer.
    pub route_epoch: u64,
}

/// What a client learns about a machine's home. Responses flatten an `Option` of it, so both
/// fields are absent for a machine on the canonical relay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeRelay {
    pub home_origin: String,
    pub route_epoch: u64,
}

/// Whether new sessions may go to a machine's home node or only over its directory channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HomeRelayState {
    Home,
    Fallback,
}

/// The home route frames on the canonical relay's control channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum HomeRelayFrame {
    /// Relay to daemon: the machine's home is this node.
    #[serde(rename = "homeRelayV1")]
    Announce(HomeRoute),
    /// Daemon to relay, once per connection: the route the daemon saved, if any.
    #[serde(rename = "homeRelayRouteV1")]
    SavedRoute {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        route: Option<HomeRoute>,
    },
    /// Daemon to relay: whether its home serves it under this epoch.
    #[serde(rename = "homeRelayStateV1", rename_all = "camelCase")]
    State {
        route_epoch: u64,
        state: HomeRelayState,
    },
}

impl HomeRelayFrame {
    /// Reads a control frame by its `type` alone. `None` is another frame; `Some(Err(_))` is a
    /// malformed home relay frame, which must not be tried as anything else.
    pub fn parse(text: &str) -> Option<Result<Self, serde_json::Error>> {
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        matches!(
            value.get("type")?.as_str()?,
            "homeRelayV1" | "homeRelayRouteV1" | "homeRelayStateV1"
        )
        .then(|| serde_json::from_value(value))
    }
}

/// Version carried by every ws-bridge handshake frame.
pub const WS_BRIDGE_VERSION: u8 = 1;

/// First frame (Text) the relay sends on the data half of a `ws_bridge` session: the gateway
/// WebSocket the daemon must open on loopback and the device token to open it with.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsBridgeOpen {
    pub v: u8,
    pub target: String,
    pub authorization: String,
}

impl std::fmt::Debug for WsBridgeOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WsBridgeOpen")
            .field("v", &self.v)
            .field("target", &self.target)
            .field("authorization", &"<redacted>")
            .finish()
    }
}

/// The daemon's answer (Text) to [`WsBridgeOpen`]: `ready` once the gateway accepted the
/// upgrade, otherwise the HTTP status that refused it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsBridgeReady {
    pub v: u8,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

/// Asks for the account's supervisor lease. The machine and its account come from the
/// authenticated control socket, never from this frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorLeaseAcquire {
    pub request_id: String,
    /// The supervisor bot (`supervisorLeaseV2`); absent means [`DEFAULT_SUPERVISOR_ID`].
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::agent_control::fence::deserialize_optional_supervisor_id"
    )]
    pub supervisor_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorLeaseRenew {
    pub request_id: String,
    /// The supervisor bot (`supervisorLeaseV2`); absent means [`DEFAULT_SUPERVISOR_ID`].
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::agent_control::fence::deserialize_optional_supervisor_id"
    )]
    pub supervisor_id: Option<String>,
    pub fence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
}

/// Releases the lease and records the final checkpoint; `reserved_for` hands the released fence
/// to another machine of the same account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorLeaseRelease {
    pub request_id: String,
    /// The supervisor bot (`supervisorLeaseV2`); absent means [`DEFAULT_SUPERVISOR_ID`].
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::agent_control::fence::deserialize_optional_supervisor_id"
    )]
    pub supervisor_id: Option<String>,
    pub fence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved_for: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorLeaseQuery {
    pub request_id: String,
    /// The supervisor bot (`supervisorLeaseV2`); absent means [`DEFAULT_SUPERVISOR_ID`].
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::agent_control::fence::deserialize_optional_supervisor_id"
    )]
    pub supervisor_id: Option<String>,
    /// The asking machine told the owner that no machine holds the lease, for the free span
    /// the relay last showed it: the relay records the first such reporter of the span
    /// ([`SupervisorLeaseNoHolder::reported_by`]). An older relay ignores the field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_holder_reported: bool,
}

/// Daemon-to-relay supervisor lease frames, tagged like the relay's other control requests
/// (`{"type":"SupervisorLeaseAcquire","requestId":...}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SupervisorLeaseRequest {
    SupervisorLeaseAcquire(SupervisorLeaseAcquire),
    SupervisorLeaseRenew(SupervisorLeaseRenew),
    SupervisorLeaseRelease(SupervisorLeaseRelease),
    SupervisorLeaseQuery(SupervisorLeaseQuery),
}

impl SupervisorLeaseRequest {
    pub fn request_id(&self) -> &str {
        match self {
            SupervisorLeaseRequest::SupervisorLeaseAcquire(request) => &request.request_id,
            SupervisorLeaseRequest::SupervisorLeaseRenew(request) => &request.request_id,
            SupervisorLeaseRequest::SupervisorLeaseRelease(request) => &request.request_id,
            SupervisorLeaseRequest::SupervisorLeaseQuery(request) => &request.request_id,
        }
    }

    /// The bot the frame leases; a frame from a daemon that predates bots leases
    /// [`DEFAULT_SUPERVISOR_ID`].
    pub fn supervisor_id(&self) -> &str {
        supervisor_or_default(match self {
            SupervisorLeaseRequest::SupervisorLeaseAcquire(request) => &request.supervisor_id,
            SupervisorLeaseRequest::SupervisorLeaseRenew(request) => &request.supervisor_id,
            SupervisorLeaseRequest::SupervisorLeaseRelease(request) => &request.supervisor_id,
            SupervisorLeaseRequest::SupervisorLeaseQuery(request) => &request.supervisor_id,
        })
    }
}

/// Lists the account's live supervisor bots with their holders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorBotList {
    pub request_id: String,
    /// What the asking machine hosts now (`""` when it hosts no bot), recorded before the list is
    /// read; absent in a plain list. A relay that predates it ignores it and only lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosting: Option<String>,
}

/// Registers a new bot; the relay derives its id from `name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorBotCreate {
    pub request_id: String,
    pub name: String,
}

/// Renames a bot; its id never changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorBotRename {
    pub request_id: String,
    #[serde(deserialize_with = "crate::agent_control::fence::deserialize_supervisor_id")]
    pub supervisor_id: String,
    pub name: String,
}

/// Deletes a bot that no machine holds; [`DEFAULT_SUPERVISOR_ID`] cannot be deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorBotDelete {
    pub request_id: String,
    #[serde(deserialize_with = "crate::agent_control::fence::deserialize_supervisor_id")]
    pub supervisor_id: String,
}

/// Read-only: which machine holds the bot's lease. Never counts the asker as a lease contact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorHolderLookup {
    pub request_id: String,
    #[serde(deserialize_with = "crate::agent_control::fence::deserialize_supervisor_id")]
    pub supervisor_id: String,
}

/// One chat token, as the SHA-256 (lowercase hex) of the raw token; the relay never sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorTokenFingerprint {
    /// `slack`, `telegram`, `discord`, ...
    pub platform: String,
    pub sha256: String,
}

/// Adds chat tokens to the bot's claims; a token another bot of the account claimed is refused
/// with `CHAT_TOKEN_IN_USE` and nothing changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorTokenClaim {
    pub request_id: String,
    #[serde(deserialize_with = "crate::agent_control::fence::deserialize_supervisor_id")]
    pub supervisor_id: String,
    #[serde(default)]
    pub fingerprints: Vec<SupervisorTokenFingerprint>,
    /// Also release the bot's other claims. Honoured only for the machine that holds the
    /// bot's lease; from any other machine the claim stays additive.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replace: bool,
    /// Release only claims made at or before this per-account revision. When `None`, `replace`
    /// frees nothing so an older client never deletes a newer claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_before_revision: Option<u64>,
}

/// Daemon-to-relay supervisor bot registry frames (`supervisorLeaseV2`), tagged like the lease
/// frames.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SupervisorBotRequest {
    SupervisorBotList(SupervisorBotList),
    SupervisorBotCreate(SupervisorBotCreate),
    SupervisorBotRename(SupervisorBotRename),
    SupervisorBotDelete(SupervisorBotDelete),
    SupervisorHolderLookup(SupervisorHolderLookup),
    SupervisorTokenClaim(SupervisorTokenClaim),
}

impl SupervisorBotRequest {
    pub fn request_id(&self) -> &str {
        match self {
            SupervisorBotRequest::SupervisorBotList(request) => &request.request_id,
            SupervisorBotRequest::SupervisorBotCreate(request) => &request.request_id,
            SupervisorBotRequest::SupervisorBotRename(request) => &request.request_id,
            SupervisorBotRequest::SupervisorBotDelete(request) => &request.request_id,
            SupervisorBotRequest::SupervisorHolderLookup(request) => &request.request_id,
            SupervisorBotRequest::SupervisorTokenClaim(request) => &request.request_id,
        }
    }
}

/// The machine holding a bot's live lease (not released, within expiry plus grace).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorBotHolder {
    pub machine_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub fence: u64,
    /// Seconds until the lease expires on the relay's clock (0 once only the grace is left).
    pub expires_in_secs: u64,
}

/// One live supervisor bot of the account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorBotEntry {
    #[serde(deserialize_with = "crate::agent_control::fence::deserialize_supervisor_id")]
    pub supervisor_id: String,
    pub name: String,
    /// `None` for [`DEFAULT_SUPERVISOR_ID`] until it is renamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<SupervisorBotHolder>,
    /// The machines that host the bot, with or without its lease.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosted_by: Vec<String>,
}

/// The other bot that already claimed a token (`CHAT_TOKEN_IN_USE`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorTokenConflict {
    #[serde(deserialize_with = "crate::agent_control::fence::deserialize_supervisor_id")]
    pub supervisor_id: String,
    pub name: String,
    pub platform: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SupervisorBotOutcome {
    Ok,
    Refused,
    Unavailable,
}

/// The relay's one reply to every [`SupervisorBotRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub struct SupervisorBotAck {
    pub request_id: String,
    pub outcome: SupervisorBotOutcome,
    /// `SupervisorBotList`: every live bot, `default` first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bots: Option<Vec<SupervisorBotEntry>>,
    /// The bot a create, rename or holder lookup is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot: Option<SupervisorBotEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<SupervisorTokenConflict>,
    /// `SupervisorTokenClaim`: the per-account revision stamped on the accepted claims.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_revision: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SupervisorLeaseOutcome {
    Granted,
    Renewed,
    Released,
    Refused,
    Unavailable,
}

/// The relay's one reply to every supervisor lease request. Durations are seconds on the
/// relay's clock at the moment it answered; the daemon never sends a time of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub struct SupervisorLeaseAck {
    pub request_id: String,
    pub outcome: SupervisorLeaseOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_secs: Option<u64>,
    /// Set on a takeover acquire: seconds until the previous holder's local deadline could
    /// still be live (its `expires_at + GRACE_SECS - now`, clamped at 0; 0 after a release).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_expires_in_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_machine_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    /// Machines of the asking account that sent a lease request for the same bot to this relay
    /// recently (sorted relay machine ids, the asker included). `None` from a relay that predates
    /// the field, so a daemon never reads an older relay's silence as "no peer supports leases".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_capable_machines: Option<Vec<String>>,
    /// Machines of the asking account that spoke to this relay about supervisor bots recently,
    /// whichever bot it was about (sorted relay machine ids, the asker included): what
    /// `account_machine_count` can be compared with. `None` from a relay that predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_lease_machines: Option<Vec<String>>,
    /// Set when the described row was released (not merely lapsed). `None` for a held or lapsed
    /// row, and from a relay that predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released: Option<SupervisorLeaseReleased>,
    /// Set on a query answer that shows the lease free: how long the account has been without
    /// a holder and who told the owner. `None` for any other answer, and from a relay that
    /// predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_holder: Option<SupervisorLeaseNoHolder>,
}

/// The account's current span without a lease holder, as the relay records it. Lives in the
/// relay's store, so it survives a daemon restart and a relay session flap.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorLeaseNoHolder {
    /// Seconds since the lease went free (released, or lapsed past its TTL plus grace) on the
    /// relay's clock; `None` when the account never had a lease row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_for_secs: Option<u64>,
    /// When the lease went free, relay time: the span's anchor, the same in every answer about
    /// the span, so a machine binds what it told the owner to the span it was about. `None`
    /// when the account never had a lease row, and from a relay that predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<u64>,
    /// The free row's fence: with [`Self::since`], the span's key (a release, regrant and
    /// release inside one second is another span). `None` like `since`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fence: Option<u64>,
    /// The first machine that told the owner about this span; `None` while nobody has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_by: Option<String>,
}

/// How a released lease row was released: by a move (`reservedFor` set, the releasing holder
/// stood down and recorded its final checkpoint) or plainly.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorLeaseReleased {
    /// The move target the release reserved the row for (kept after the reservation lapsed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved_for: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved_for_label: Option<String>,
    /// Seconds until only `reserved_for` may take the row no longer; 0 once the reservation
    /// lapsed (or the relay epoch moved past it). Set with `reserved_for`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reservation_expires_in_secs: Option<u64>,
    /// Whether the row's checkpoint is the state its holder ended with, recorded by the release
    /// itself. False when the release recorded none (a machine removed from the account) or the
    /// row predates the relay's epoch. `None` from a relay that does not tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_checkpoint: Option<bool>,
}

impl SupervisorLeaseReleased {
    /// Whether the row's checkpoint is its holder's newest state: what the relay says, and always
    /// for a move, whose holder stood down before it released. `None` when the relay is too old
    /// to say.
    pub fn records_final_state(&self) -> Option<bool> {
        if self.reserved_for.is_some() {
            return Some(true);
        }
        self.final_checkpoint
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimPairingPin {
    pub pin: Option<String>,
    pub pairing_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingPinClaimed {
    pub pin: String,
    pub machine_id: String,
    pub claimed_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PairingState {
    Created,
    Registering,
    Ready,
    Claimed,
    Consumed,
    Expired,
    Cancelled,
}

impl PairingState {
    /// Checks a transition without mutating state. Callers must atomically apply it.
    pub fn can_transition_to(&self, target: &PairingState) -> bool {
        match target {
            Self::Expired | Self::Cancelled => *self != Self::Consumed,
            _ => matches!(
                (self, target),
                (Self::Created, Self::Registering)
                    | (Self::Expired, Self::Registering)
                    | (Self::Consumed, Self::Registering)
                    | (Self::Registering, Self::Ready)
                    | (Self::Ready, Self::Claimed)
                    | (Self::Claimed, Self::Consumed)
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpRequestFrame {
    pub stream_id: String,
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpResponseFrame {
    pub stream_id: String,
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SocketTicketRequest {
    pub machine_id: String,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SocketTicketResponse {
    pub ticket: String,
    pub expires_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RemoteTerminalTabInfo {
    #[serde(alias = "tabId")]
    pub id: String,
    #[serde(alias = "tabLabel", alias = "title")]
    pub label: String,
    #[serde(
        default,
        alias = "activity_state",
        alias = "state",
        skip_serializing_if = "Option::is_none"
    )]
    pub activity_state: Option<String>,
    #[serde(default, alias = "agent_type", skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(
        default,
        alias = "worktree_slug",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_slug: Option<String>,
    #[serde(
        default,
        alias = "worktree_label",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_label: Option<String>,
    #[serde(default, alias = "session_id", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Absent means the desktop did not say. A live registry session is never served as exited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running: Option<bool>,
    /// Provider session of an exited agent pane. Same wire shape as a sessions-list row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_session: Option<crate::daemon::protocol::AgentProviderSession>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteWorktreeAttention {
    pub workspace_id: String,
    pub worktree_slug: Option<String>,
    pub worktree_label: Option<String>,
    pub state: Option<String>,
}

/// One desktop session that waits on the user or finished unseen, in any project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSessionAttention {
    pub backend_session_id: String,
    pub workspace_id: String,
    #[serde(default)]
    pub worktree_slug: Option<String>,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RemoteActiveDesktopSelection {
    #[serde(default)]
    pub attention_inventory: Vec<RemoteWorktreeAttention>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_attention: Vec<RemoteSessionAttention>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub worktree_slug: Option<String>,
    #[serde(default)]
    pub worktree_label: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default, alias = "activeTabId")]
    pub tab_id: Option<String>,
    #[serde(default, alias = "tabs")]
    pub terminal_tabs: Vec<RemoteTerminalTabInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSelectWorkspaceRequest {
    pub workspace_id: String,
    #[serde(default)]
    pub create_terminal: bool,
    #[serde(default)]
    pub worktree: Option<WorktreeIdentity>,
    #[serde(default)]
    pub worktree_slug: Option<String>,
    #[serde(default)]
    pub worktree_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default, alias = "activeTabId")]
    pub tab_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSelectionRequestPayload {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub create_terminal: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeIdentity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteTerminalSession {
    pub session_id: String,
    pub title: Option<String>,
    pub workspace_id: Option<String>,
    pub worktree_label: Option<String>,
    pub running: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteProjectInfo {
    pub workspace_id: String,
    pub worktrees: Vec<RemoteWorktreeInfo>,
    /// Display label of the SSH host that owns this project; absent for local projects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RemoteWorktreeInfo {
    pub worktree_slug: Option<String>,
    pub worktree_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteWorkspaceState {
    pub projects: Vec<RemoteProjectInfo>,
    pub active_context: RemoteActiveDesktopSelection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_epoch: Option<crate::scoped_contracts::Epoch>,
    pub active_workspace_id: String,
    pub worktrees: Vec<RemoteWorktreeInfo>,
    pub sessions: Vec<RemoteTerminalSession>,
    /// Every waiting or unseen-done desktop session across all projects.
    #[serde(default)]
    pub session_attention: Vec<RemoteSessionAttention>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteCreateWorktreeRequest {
    pub workspace_id: String,
    pub worktree: WorktreeIdentity,
    pub base_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDeleteWorktreeRequest {
    pub workspace_id: String,
    pub worktree: WorktreeIdentity,
    pub delete_branch: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ClientControlMessage {
    AcknowledgeAgentOutcome,
    /// `generation` fences the write to one remote connection, as before. The sequenced-input
    /// identity is optional: a client that negotiated `inputAckV1` sends all of it, and an older
    /// client sends none and keeps the exact frame it always sent.
    #[serde(rename_all = "camelCase")]
    RemoteWrite {
        generation: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_instance_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pty_incarnation: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_epoch: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_seq: Option<u64>,
        /// Lowercase hex SHA-256 of `data`, so a replayed sequence number with other bytes is
        /// refused instead of applied.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payload_sha256: Option<String>,
    },
    RemoteResize {
        generation: String,
        cols: u16,
        rows: u16,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    Signal {
        signal: String,
    },
    Ping,
    Scroll {
        rows: i16,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ServerControlMessage {
    RemoteStatus {
        state: crate::terminal::remote::RemoteConnectionState,
        generation: String,
    },
    Pong,
    Error {
        message: String,
    },
    /// The host's input fence for one client after a sequenced write: every sequence up to
    /// `accepted_seq` was taken, and up to `committed_seq` reached the PTY writer.
    #[serde(rename_all = "camelCase")]
    InputAck {
        client_instance_id: String,
        pty_incarnation: String,
        input_epoch: u64,
        accepted_seq: u64,
        committed_seq: u64,
    },
    /// The input fence restarted (a new PTY incarnation, a handover, a dropped epoch): the client
    /// discards unacknowledged input and continues at `next_epoch`, sequence 1.
    #[serde(rename_all = "camelCase")]
    InputReset {
        pty_incarnation: String,
        next_epoch: u64,
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteEventMessage {
    pub event: String,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoteGridCursorVisualStyle {
    Bar,
    Block,
    Underline,
    BlockHollow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteGridCursor {
    pub x: u16,
    pub y: u16,
    pub visible: bool,
    pub blinking: bool,
    pub wide_tail: bool,
    pub visual_style: RemoteGridCursorVisualStyle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteGridRun {
    pub text: String,
    pub fg: Option<[u8; 3]>,
    pub bg: Option<[u8; 3]>,
    pub attrs: u8,
    /// Grid columns this run occupies (wide cells count 2). Lets DOM renderers
    /// snap run boundaries to the terminal grid so the cursor overlay aligns
    /// with CJK/Hangul text.
    pub cells: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteGridLine {
    pub index: u16,
    pub runs: Vec<RemoteGridRun>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum RemoteGridFrame {
    #[serde(rename = "grid")]
    Grid {
        cols: u16,
        rows: u16,
        cursor: RemoteGridCursor,
        lines: Vec<RemoteGridLine>,
    },
    #[serde(rename = "gridDiff")]
    GridDiff {
        cols: u16,
        rows: u16,
        cursor: RemoteGridCursor,
        lines: Vec<RemoteGridLine>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_bridge_capabilities_header_lists_v1_and_batched_v2() {
        let listed: Vec<&str> = DAEMON_WS_BRIDGE_CAPABILITIES
            .split(',')
            .map(str::trim)
            .collect();
        let expected = [
            DAEMON_WS_BRIDGE_CAPABILITY,
            DAEMON_WS_BRIDGE_BATCHED_CAPABILITY,
        ];
        assert_eq!(listed, expected);
    }

    #[test]
    fn account_grant_delivery_wire_shape_is_stable() {
        let envelope = crate::remote::account_protocol::AccountGrantOfferEnvelope {
            machine_id: "machine-1".into(),
            enrollment_epoch: "2".into(),
            sealed: "c2VhbGVk".into(),
        };
        let delivery = AccountGrantOfferDelivery {
            machine_id: "machine-1".into(),
            envelope: envelope.clone(),
            account_signature: None,
        };
        assert_wire(
            delivery,
            serde_json::json!({
                "machineId": "machine-1",
                "envelope": {
                    "machineId": "machine-1",
                    "enrollmentEpoch": "2",
                    "sealed": "c2VhbGVk"
                }
            }),
        );
        assert_wire(
            AccountGrantOfferDelivery {
                machine_id: "machine-1".into(),
                envelope,
                account_signature: Some("c2ln".into()),
            },
            serde_json::json!({
                "machineId": "machine-1",
                "envelope": {
                    "machineId": "machine-1",
                    "enrollmentEpoch": "2",
                    "sealed": "c2VhbGVk"
                },
                "accountSignature": "c2ln"
            }),
        );
        assert_wire(
            AccountGrantOfferDelivered {
                grant_id: Some("grant-1".into()),
                status: "ready".into(),
            },
            serde_json::json!({ "grantId": "grant-1", "status": "ready" }),
        );
        assert_wire(
            AccountGrantOfferDelivered {
                grant_id: None,
                status: "ACCOUNT_OFFER_EXPIRED".into(),
            },
            serde_json::json!({ "status": "ACCOUNT_OFFER_EXPIRED" }),
        );
    }

    fn assert_wire<T>(value: T, expected: serde_json::Value)
    where
        T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let encoded = serde_json::to_string(&value).expect("serialize wire model");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&encoded).unwrap(),
            expected
        );
        assert_eq!(serde_json::from_str::<T>(&encoded).unwrap(), value);
        assert_eq!(serde_json::from_value::<T>(expected).unwrap(), value);
    }

    #[test]
    fn workspace_state_carries_session_attention_and_reads_legacy_payloads() {
        use serde_json::json;
        let state = RemoteWorkspaceState {
            projects: Vec::new(),
            active_context: RemoteActiveDesktopSelection::default(),
            daemon_epoch: None,
            active_workspace_id: "ws-a".into(),
            worktrees: Vec::new(),
            sessions: Vec::new(),
            session_attention: vec![RemoteSessionAttention {
                backend_session_id: "pty-1".into(),
                workspace_id: "ws-b".into(),
                worktree_slug: Some("feat".into()),
                state: "waiting".into(),
                agent_type: Some("claude".into()),
            }],
        };
        let value = serde_json::to_value(&state).unwrap();
        assert_eq!(
            value["sessionAttention"],
            json!([{
                "backendSessionId": "pty-1",
                "workspaceId": "ws-b",
                "worktreeSlug": "feat",
                "state": "waiting",
                "agentType": "claude"
            }])
        );
        assert!(value["activeContext"].get("sessionAttention").is_none());
        let legacy: RemoteWorkspaceState = serde_json::from_value(json!({
            "projects": [], "activeContext": {}, "activeWorkspaceId": "ws-a",
            "worktrees": [], "sessions": []
        }))
        .unwrap();
        assert!(legacy.session_attention.is_empty());
        let selection: RemoteActiveDesktopSelection = serde_json::from_value(json!({
            "sessionAttention": [{ "backendSessionId": "pty-2", "workspaceId": "ws-c", "state": "done" }]
        }))
        .unwrap();
        assert_eq!(selection.session_attention[0].worktree_slug, None);
        assert_eq!(selection.session_attention[0].agent_type, None);
    }

    #[test]
    fn control_handshake_wire_roundtrips() {
        use serde_json::json;
        assert_wire(
            ControlChallenge {
                nonce: "nonce".into(),
                timestamp: u64::MAX,
                audience: None,
                capabilities: Vec::new(),
            },
            json!({"nonce": "nonce", "timestamp": u64::MAX}),
        );
        // A relay that binds its origin sends it; a client signs exactly this value.
        assert_wire(
            ControlChallenge {
                nonce: "nonce".into(),
                timestamp: 7,
                audience: Some("relay.ferryx.dev".into()),
                capabilities: Vec::new(),
            },
            json!({"nonce": "nonce", "timestamp": 7, "audience": "relay.ferryx.dev"}),
        );
        // A relay that serves supervisor leases says so; an older daemon ignores the field.
        assert_wire(
            ControlChallenge {
                nonce: "nonce".into(),
                timestamp: 7,
                audience: None,
                capabilities: vec![SUPERVISOR_LEASE_CAPABILITY.into()],
            },
            json!({"nonce": "nonce", "timestamp": 7, "capabilities": ["supervisorLeaseV1"]}),
        );
        assert_wire(
            ControlAuth {
                enrollment_token: None,
                machine_id: "machine".into(),
                display_name: "Desktop".into(),
                public_key: "key".into(),
                signature: "signature".into(),
                timestamp: 42,
                device_key: None,
            },
            json!({"machineId": "machine", "displayName": "Desktop", "publicKey": "key", "signature": "signature", "timestamp": 42}),
        );
        assert_wire(
            ControlAuth {
                enrollment_token: None,
                machine_id: "machine".into(),
                display_name: "Desktop".into(),
                public_key: "key".into(),
                signature: "signature".into(),
                timestamp: 42,
                device_key: Some("ab".repeat(32)),
            },
            json!({
                "machineId": "machine",
                "displayName": "Desktop",
                "publicKey": "key",
                "signature": "signature",
                "timestamp": 42,
                "deviceKey": "ab".repeat(32)
            }),
        );
        assert_wire(
            ControlAuthResponse {
                success: true,
                error: None,
            },
            json!({"success": true, "error": null}),
        );
        assert_wire(
            ControlAuthResponse {
                success: false,
                error: Some("invalid signature".into()),
            },
            json!({"success": false, "error": "invalid signature"}),
        );
    }

    #[test]
    fn supervisor_lease_wire_roundtrips() {
        use serde_json::json;
        assert_wire(
            SupervisorLeaseRequest::SupervisorLeaseAcquire(SupervisorLeaseAcquire {
                request_id: "r1".into(),
                supervisor_id: None,
                checkpoint_id: Some("ck1".into()),
                force: false,
            }),
            json!({"type": "SupervisorLeaseAcquire", "requestId": "r1", "checkpointId": "ck1", "force": false}),
        );
        assert_wire(
            SupervisorLeaseRequest::SupervisorLeaseRelease(SupervisorLeaseRelease {
                request_id: "r2".into(),
                supervisor_id: None,
                fence: 3,
                checkpoint_id: None,
                reserved_for: Some("mach-b".into()),
            }),
            json!({"type": "SupervisorLeaseRelease", "requestId": "r2", "fence": 3, "reservedFor": "mach-b"}),
        );
        assert_wire(
            SupervisorLeaseAck {
                request_id: "r1".into(),
                outcome: SupervisorLeaseOutcome::Unavailable,
                fence: None,
                holder_machine_id: None,
                holder_label: None,
                expires_in_secs: None,
                previous_expires_in_secs: None,
                checkpoint_id: None,
                account_machine_count: None,
                reason_code: Some("LEASE_UNSUPPORTED".into()),
                lease_capable_machines: None,
                account_lease_machines: None,
                released: None,
                no_holder: None,
            },
            json!({"type": "SupervisorLeaseAck", "requestId": "r1", "outcome": "unavailable", "reasonCode": "LEASE_UNSUPPORTED"}),
        );
        assert_wire(
            SupervisorLeaseAck {
                request_id: "q".into(),
                outcome: SupervisorLeaseOutcome::Released,
                fence: None,
                holder_machine_id: None,
                holder_label: None,
                expires_in_secs: None,
                previous_expires_in_secs: None,
                checkpoint_id: None,
                account_machine_count: Some(2),
                reason_code: None,
                lease_capable_machines: Some(vec!["mach-a".into()]),
                account_lease_machines: None,
                released: None,
                no_holder: None,
            },
            json!({"type": "SupervisorLeaseAck", "requestId": "q", "outcome": "released", "accountMachineCount": 2, "leaseCapableMachines": ["mach-a"]}),
        );
        assert_wire(
            SupervisorLeaseAck {
                request_id: "q".into(),
                outcome: SupervisorLeaseOutcome::Released,
                fence: Some(3),
                holder_machine_id: Some("mach-a".into()),
                holder_label: None,
                expires_in_secs: Some(0),
                previous_expires_in_secs: None,
                checkpoint_id: None,
                account_machine_count: None,
                reason_code: None,
                lease_capable_machines: None,
                account_lease_machines: None,
                released: Some(SupervisorLeaseReleased {
                    reserved_for: Some("mach-b".into()),
                    reserved_for_label: Some("Laptop B".into()),
                    reservation_expires_in_secs: Some(90),
                    final_checkpoint: Some(true),
                }),
                no_holder: None,
            },
            json!({"type": "SupervisorLeaseAck", "requestId": "q", "outcome": "released", "fence": 3,
                "holderMachineId": "mach-a", "expiresInSecs": 0,
                "released": {"reservedFor": "mach-b", "reservedForLabel": "Laptop B", "reservationExpiresInSecs": 90, "finalCheckpoint": true}}),
        );
    }

    /// A v1 frame (no `supervisorId`) parses and leases `default`; a v2 frame names its bot,
    /// and the bot registry frames and their ack keep their camelCase tagged wire shape.
    #[test]
    fn supervisor_lease_v2_wire_roundtrips() {
        use serde_json::json;
        let v1: SupervisorLeaseRequest = serde_json::from_value(
            json!({"type": "SupervisorLeaseRenew", "requestId": "r", "fence": 4}),
        )
        .unwrap();
        assert_eq!(v1.supervisor_id(), DEFAULT_SUPERVISOR_ID);
        assert_wire(
            SupervisorLeaseRequest::SupervisorLeaseQuery(SupervisorLeaseQuery {
                request_id: "q".into(),
                supervisor_id: Some("work".into()),
                no_holder_reported: false,
            }),
            json!({"type": "SupervisorLeaseQuery", "requestId": "q", "supervisorId": "work"}),
        );
        assert_wire(
            SupervisorBotRequest::SupervisorTokenClaim(SupervisorTokenClaim {
                request_id: "t".into(),
                supervisor_id: "work".into(),
                fingerprints: vec![SupervisorTokenFingerprint {
                    platform: "slack".into(),
                    sha256: "ab".repeat(32),
                }],
                replace: false,
                release_before_revision: None,
            }),
            json!({"type": "SupervisorTokenClaim", "requestId": "t", "supervisorId": "work",
                "fingerprints": [{"platform": "slack", "sha256": "ab".repeat(32)}]}),
        );
        for (hosting, wire) in [
            (None, json!({"type": "SupervisorBotList", "requestId": "l"})),
            (
                Some("work"),
                json!({"type": "SupervisorBotList", "requestId": "l", "hosting": "work"}),
            ),
        ] {
            assert_wire(
                SupervisorBotRequest::SupervisorBotList(SupervisorBotList {
                    request_id: "l".into(),
                    hosting: hosting.map(str::to_owned),
                }),
                wire,
            );
        }
        assert_wire(
            SupervisorBotRequest::SupervisorHolderLookup(SupervisorHolderLookup {
                request_id: "h".into(),
                supervisor_id: "work".into(),
            }),
            json!({"type": "SupervisorHolderLookup", "requestId": "h", "supervisorId": "work"}),
        );
        assert_wire(
            SupervisorBotAck {
                request_id: "c".into(),
                outcome: SupervisorBotOutcome::Refused,
                bots: None,
                bot: None,
                reason_code: Some("CHAT_TOKEN_IN_USE".into()),
                conflict: Some(SupervisorTokenConflict {
                    supervisor_id: "default".into(),
                    name: "Home".into(),
                    platform: "slack".into(),
                }),
                claim_revision: None,
            },
            json!({"type": "SupervisorBotAck", "requestId": "c", "outcome": "refused",
                "reasonCode": "CHAT_TOKEN_IN_USE",
                "conflict": {"supervisorId": "default", "name": "Home", "platform": "slack"}}),
        );
        assert_wire(
            SupervisorBotAck {
                request_id: "l".into(),
                outcome: SupervisorBotOutcome::Ok,
                bots: Some(vec![SupervisorBotEntry {
                    supervisor_id: "default".into(),
                    name: "default".into(),
                    created_at: None,
                    holder: Some(SupervisorBotHolder {
                        machine_id: "mach-a".into(),
                        label: None,
                        fence: 1,
                        expires_in_secs: 100,
                    }),
                    hosted_by: Vec::new(),
                }]),
                bot: None,
                reason_code: None,
                conflict: None,
                claim_revision: None,
            },
            json!({"type": "SupervisorBotAck", "requestId": "l", "outcome": "ok",
                "bots": [{"supervisorId": "default", "name": "default",
                    "holder": {"machineId": "mach-a", "fence": 1, "expiresInSecs": 100}}]}),
        );
    }

    #[test]
    fn pairing_wire_roundtrips() {
        use serde_json::json;
        assert_wire(
            RegisterPairingPin {
                generation: None,
                pin: "001234".into(),
                pairing_token: "token".into(),
                machine_id: "machine".into(),
                expires_at: 100,
            },
            json!({"pin": "001234", "pairingToken": "token", "machineId": "machine", "expiresAt": 100}),
        );
        assert_wire(
            RegisterPairingPinAck {
                generation: None,
                pin: "001234".into(),
                machine_id: "machine".into(),
                status: "ready".into(),
            },
            json!({"pin": "001234", "machineId": "machine", "status": "ready"}),
        );
        for pin in [None, Some("001234".to_owned())] {
            for pairing_token in [None, Some("token".to_owned())] {
                let expected = json!({"pin": pin, "pairingToken": pairing_token});
                assert_wire(
                    ClaimPairingPin {
                        pin: pin.clone(),
                        pairing_token,
                    },
                    expected,
                );
            }
        }
        assert_wire(
            PairingPinClaimed {
                pin: "001234".into(),
                machine_id: "machine".into(),
                claimed_at: 99,
            },
            json!({"pin": "001234", "machineId": "machine", "claimedAt": 99}),
        );
    }

    #[test]
    fn proxy_wire_roundtrips() {
        use serde_json::json;
        for body in [None, Some(vec![]), Some(vec![0, 127, 128, 255])] {
            let headers =
                HashMap::from([("content-type".into(), "application/octet-stream".into())]);
            let request_json = json!({"streamId": "stream", "method": "POST", "path": "/api?q=1", "headers": headers, "body": body});
            let response_json =
                json!({"streamId": "stream", "status": 201, "headers": headers, "body": body});
            assert_wire(
                HttpRequestFrame {
                    stream_id: "stream".into(),
                    method: "POST".into(),
                    path: "/api?q=1".into(),
                    headers: headers.clone(),
                    body: body.clone(),
                },
                request_json,
            );
            assert_wire(
                HttpResponseFrame {
                    stream_id: "stream".into(),
                    status: 201,
                    headers,
                    body,
                },
                response_json,
            );
        }
        assert_wire(
            SocketTicketRequest {
                machine_id: "machine".into(),
                target: "/ws".into(),
            },
            json!({"machineId": "machine", "target": "/ws"}),
        );
        assert_wire(
            SocketTicketResponse {
                ticket: "ticket".into(),
                expires_at: 100,
            },
            json!({"ticket": "ticket", "expiresAt": 100}),
        );
    }

    #[test]
    fn omitted_optional_fields_deserialize() {
        use serde_json::json;
        assert_eq!(
            serde_json::from_value::<ControlAuthResponse>(json!({"success": true}))
                .unwrap()
                .error,
            None
        );
        let claim: ClaimPairingPin = serde_json::from_value(json!({})).unwrap();
        assert_eq!(
            claim,
            ClaimPairingPin {
                pin: None,
                pairing_token: None
            }
        );
        assert_eq!(
            serde_json::from_value::<HttpRequestFrame>(
                json!({"streamId": "s", "method": "GET", "path": "/", "headers": {}})
            )
            .unwrap()
            .body,
            None
        );
        assert_eq!(
            serde_json::from_value::<HttpResponseFrame>(
                json!({"streamId": "s", "status": 204, "headers": {}})
            )
            .unwrap()
            .body,
            None
        );
    }

    #[test]
    fn pairing_state_wire_roundtrips() {
        for (state, wire) in [
            (PairingState::Created, "created"),
            (PairingState::Registering, "registering"),
            (PairingState::Ready, "ready"),
            (PairingState::Claimed, "claimed"),
            (PairingState::Consumed, "consumed"),
            (PairingState::Expired, "expired"),
            (PairingState::Cancelled, "cancelled"),
        ] {
            assert_wire(state, serde_json::json!(wire));
        }
    }

    #[test]
    fn pairing_state_transition_matrix() {
        use PairingState::*;
        let states = [
            Created,
            Registering,
            Ready,
            Claimed,
            Consumed,
            Expired,
            Cancelled,
        ];
        // Columns use the same order as `states`; cancellation is allowed from
        // every non-Consumed state, as specified by the wire protocol.
        let allowed = [
            [false, true, false, false, false, true, true],
            [false, false, true, false, false, true, true],
            [false, false, false, true, false, true, true],
            [false, false, false, false, true, true, true],
            [false, true, false, false, false, false, false],
            [false, true, false, false, false, true, true],
            [false, false, false, false, false, true, true],
        ];
        for (row, source) in states.iter().enumerate() {
            for (column, target) in states.iter().enumerate() {
                assert_eq!(
                    source.can_transition_to(target),
                    allowed[row][column],
                    "{source:?} -> {target:?}"
                );
            }
        }
    }

    #[test]
    fn malformed_wire_values_are_rejected() {
        use serde_json::json;
        assert!(
            serde_json::from_value::<ControlChallenge>(json!({"nonce": "n", "timestamp": -1}))
                .is_err()
        );
        assert!(serde_json::from_value::<SocketTicketRequest>(
            json!({"machine_id": "m", "target": "/ws"})
        )
        .is_err());
        assert!(serde_json::from_value::<HttpResponseFrame>(
            json!({"streamId": "s", "status": 65536, "headers": {}})
        )
        .is_err());
        assert!(serde_json::from_value::<HttpRequestFrame>(
            json!({"streamId": "s", "method": "POST", "path": "/", "headers": {}, "body": [256]})
        )
        .is_err());
        assert!(serde_json::from_value::<PairingState>(json!("unknown")).is_err());
    }

    #[test]
    fn outcome_acknowledgement_requires_a_generation_on_machine_sockets() {
        let mirror = r#"{"type":"acknowledgeAgentOutcome"}"#;
        assert_eq!(
            serde_json::from_str::<ClientControlMessage>(mirror).unwrap(),
            ClientControlMessage::AcknowledgeAgentOutcome,
        );
        assert!(serde_json::from_str::<MachineTerminalControl>(mirror).is_err());
        let machine = serde_json::from_str::<MachineTerminalControl>(
            r#"{"type":"acknowledgeAgentOutcome","generation":"9"}"#,
        )
        .unwrap();
        assert!(
            matches!(machine, MachineTerminalControl::AcknowledgeAgentOutcome { generation } if generation.0 == 9)
        );
    }

    #[test]
    fn remote_write_input_identity_is_optional_and_input_frames_are_camel_case() {
        use serde_json::json;
        let legacy = json!({"type": "remoteWrite", "generation": "7", "data": "ls\r"});
        let decoded: ClientControlMessage = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(
            decoded,
            ClientControlMessage::RemoteWrite {
                generation: "7".into(),
                data: "ls\r".into(),
                client_instance_id: None,
                pty_incarnation: None,
                input_epoch: None,
                input_seq: None,
                payload_sha256: None,
            }
        );
        assert_eq!(
            serde_json::to_value(&decoded).unwrap(),
            legacy,
            "an older client's frame is unchanged"
        );

        let sequenced = json!({
            "type": "remoteWrite", "generation": "7", "data": "a",
            "clientInstanceId": "c-1", "ptyIncarnation": "inc-1", "inputEpoch": 2, "inputSeq": 9,
            "payloadSha256": "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb"
        });
        let decoded: ClientControlMessage = serde_json::from_value(sequenced.clone()).unwrap();
        assert!(matches!(
            &decoded,
            ClientControlMessage::RemoteWrite {
                input_epoch: Some(2),
                input_seq: Some(9),
                ..
            }
        ));
        assert_eq!(serde_json::to_value(&decoded).unwrap(), sequenced);

        let ack = ServerControlMessage::InputAck {
            client_instance_id: "c-1".into(),
            pty_incarnation: "inc-1".into(),
            input_epoch: 2,
            accepted_seq: 9,
            committed_seq: 8,
        };
        assert_eq!(
            serde_json::to_value(&ack).unwrap(),
            json!({"type": "inputAck", "clientInstanceId": "c-1", "ptyIncarnation": "inc-1",
                "inputEpoch": 2, "acceptedSeq": 9, "committedSeq": 8})
        );
        let reset: ServerControlMessage = serde_json::from_value(json!({
            "type": "inputReset", "ptyIncarnation": "inc-2", "nextEpoch": 3, "reason": "handover"
        }))
        .unwrap();
        assert!(matches!(
            reset,
            ServerControlMessage::InputReset { next_epoch: 3, .. }
        ));
        assert!(serde_json::from_value::<ServerControlMessage>(json!({
            "type": "inputAck", "clientInstanceId": "c-1", "inputEpoch": 2
        }))
        .is_err());
    }

    #[test]
    fn test_client_control_message_scroll_serde_roundtrip() {
        let msg = ClientControlMessage::Scroll { rows: 3 };
        let serialized = serde_json::to_string(&msg).expect("serialize");
        assert_eq!(serialized, r#"{"type":"scroll","rows":3}"#);

        let deserialized: ClientControlMessage =
            serde_json::from_str(r#"{"type":"scroll","rows":3}"#).expect("deserialize positive");
        assert_eq!(deserialized, ClientControlMessage::Scroll { rows: 3 });

        let deserialized_neg: ClientControlMessage =
            serde_json::from_str(r#"{"type":"scroll","rows":-5}"#).expect("deserialize negative");
        assert_eq!(deserialized_neg, ClientControlMessage::Scroll { rows: -5 });

        let malformed =
            serde_json::from_str::<ClientControlMessage>(r#"{"type":"scroll","rows":"abc"}"#);
        assert!(malformed.is_err());
    }

    #[test]
    fn every_protocol_struct_enforces_one_supervisor_id_wire_rule() {
        use serde_json::json;

        let overlong = "a".repeat(33);
        let bad_ids = [
            json!(null),
            json!(123),
            json!(true),
            json!([]),
            json!({}),
            json!(""),
            json!("Work"),
            json!("../x"),
            json!("1abc"),
            json!(overlong),
        ];

        // Optional supervisorId fields: absent = None (default), valid = Some("work").
        let acquire_absent: SupervisorLeaseAcquire =
            serde_json::from_value(json!({"requestId": "r1", "force": false})).unwrap();
        assert_eq!(acquire_absent.supervisor_id, None);
        let renew_absent: SupervisorLeaseRenew =
            serde_json::from_value(json!({"requestId": "r2", "fence": 1})).unwrap();
        assert_eq!(renew_absent.supervisor_id, None);
        let release_absent: SupervisorLeaseRelease =
            serde_json::from_value(json!({"requestId": "r3", "fence": 1})).unwrap();
        assert_eq!(release_absent.supervisor_id, None);
        let query_absent: SupervisorLeaseQuery =
            serde_json::from_value(json!({"requestId": "r4"})).unwrap();
        assert_eq!(query_absent.supervisor_id, None);

        assert_eq!(
            serde_json::from_value::<SupervisorLeaseAcquire>(
                json!({"requestId": "r1", "supervisorId": "work", "force": false})
            )
            .unwrap()
            .supervisor_id
            .as_deref(),
            Some("work")
        );

        for bad in &bad_ids {
            assert!(
                serde_json::from_value::<SupervisorLeaseAcquire>(json!({
                    "requestId": "r1", "supervisorId": bad, "force": false
                }))
                .is_err(),
                "SupervisorLeaseAcquire refused {bad}"
            );
            assert!(
                serde_json::from_value::<SupervisorLeaseRenew>(json!({
                    "requestId": "r2", "supervisorId": bad, "fence": 1
                }))
                .is_err(),
                "SupervisorLeaseRenew refused {bad}"
            );
            assert!(
                serde_json::from_value::<SupervisorLeaseRelease>(json!({
                    "requestId": "r3", "supervisorId": bad, "fence": 1
                }))
                .is_err(),
                "SupervisorLeaseRelease refused {bad}"
            );
            assert!(
                serde_json::from_value::<SupervisorLeaseQuery>(json!({
                    "requestId": "r4", "supervisorId": bad
                }))
                .is_err(),
                "SupervisorLeaseQuery refused {bad}"
            );
            assert!(
                serde_json::from_value::<SupervisorBotRename>(json!({
                    "requestId": "r5", "supervisorId": bad, "name": "Work"
                }))
                .is_err(),
                "SupervisorBotRename refused {bad}"
            );
            assert!(
                serde_json::from_value::<SupervisorBotDelete>(json!({
                    "requestId": "r6", "supervisorId": bad
                }))
                .is_err(),
                "SupervisorBotDelete refused {bad}"
            );
            assert!(
                serde_json::from_value::<SupervisorHolderLookup>(json!({
                    "requestId": "r7", "supervisorId": bad
                }))
                .is_err(),
                "SupervisorHolderLookup refused {bad}"
            );
            assert!(
                serde_json::from_value::<SupervisorTokenClaim>(json!({
                    "requestId": "r8", "supervisorId": bad, "fingerprints": []
                }))
                .is_err(),
                "SupervisorTokenClaim refused {bad}"
            );
            assert!(
                serde_json::from_value::<SupervisorBotEntry>(json!({
                    "supervisorId": bad, "name": "Work"
                }))
                .is_err(),
                "SupervisorBotEntry refused {bad}"
            );
            assert!(
                serde_json::from_value::<SupervisorTokenConflict>(json!({
                    "supervisorId": bad, "name": "Work", "platform": "slack"
                }))
                .is_err(),
                "SupervisorTokenConflict refused {bad}"
            );
        }
    }
}
