use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Socket route a DAG ticket may be minted against.
pub const DAG_SOCKET_TARGET: &str = "/api/v1/workspace/dag";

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
pub struct AccountGrantOfferDelivery {
    pub machine_id: String,
    pub envelope: crate::account_protocol::AccountGrantOfferEnvelope,
    /// The account service's signature over the submission
    /// ([`crate::account_grants::submission_signing_input`]), forwarded so the machine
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

/// Capability a relay advertises next to [`SUPERVISOR_LEASE_V2_CAPABILITY`] when it accepts
/// multi-bot hosting reports (`hostingBots` on [`SupervisorBotList`]) for one machine hosting
/// multiple supervisor bots simultaneously.
pub const SUPERVISOR_LEASE_V3_CAPABILITY: &str = "supervisorLeaseV3";

/// The bot every account has; a lease frame without `supervisorId` addresses it.
pub use crate::supervisor_lease::DEFAULT_SUPERVISOR_ID;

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

pub use crate::home_relay::{HomeRelay, HomeRelayState};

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
        deserialize_with = "crate::supervisor_lease::deserialize_optional_supervisor_id"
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
        deserialize_with = "crate::supervisor_lease::deserialize_optional_supervisor_id"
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
        deserialize_with = "crate::supervisor_lease::deserialize_optional_supervisor_id"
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
        deserialize_with = "crate::supervisor_lease::deserialize_optional_supervisor_id"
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
    /// Multi-bot hosting report (`supervisorLeaseV3`): the full set of bots the asking machine
    /// hosts now (`[]` when it hosts none). When present, takes precedence over `hosting`;
    /// omitted when absent so pre-v3 relays and peers see the exact v2 wire shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosting_bots: Option<Vec<String>>,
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
    #[serde(deserialize_with = "crate::supervisor_lease::deserialize_supervisor_id")]
    pub supervisor_id: String,
    pub name: String,
}

/// Deletes a bot that no machine holds; [`DEFAULT_SUPERVISOR_ID`] cannot be deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorBotDelete {
    pub request_id: String,
    #[serde(deserialize_with = "crate::supervisor_lease::deserialize_supervisor_id")]
    pub supervisor_id: String,
}

/// Read-only: which machine holds the bot's lease. Never counts the asker as a lease contact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorHolderLookup {
    pub request_id: String,
    #[serde(deserialize_with = "crate::supervisor_lease::deserialize_supervisor_id")]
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
    #[serde(deserialize_with = "crate::supervisor_lease::deserialize_supervisor_id")]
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
    #[serde(deserialize_with = "crate::supervisor_lease::deserialize_supervisor_id")]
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
    #[serde(deserialize_with = "crate::supervisor_lease::deserialize_supervisor_id")]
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

/// Capability a relay advertises in its control challenge when it holds push credentials for at
/// least one provider and answers [`PushAlertSend`] frames on the control channel.
pub const PUSH_ALERT_CAPABILITY: &str = "push-alert-v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PushPlatform {
    Apns,
    Fcm,
}

/// Daemon-to-relay request to deliver a sealed phone alert. The relay validates the envelope
/// shape and size and never logs `token` or `envelope`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub struct PushAlertSend {
    pub request_id: String,
    pub platform: PushPlatform,
    pub token: String,
    #[serde(default)]
    pub sandbox: bool,
    #[serde(default)]
    pub urgent: bool,
    pub envelope: serde_json::Value,
}

impl std::fmt::Debug for PushAlertSend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushAlertSend")
            .field("request_id", &self.request_id)
            .field("platform", &self.platform)
            .field("token", &"<redacted>")
            .field("sandbox", &self.sandbox)
            .field("urgent", &self.urgent)
            .field("envelope", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PushAlertOutcome {
    Delivered,
    Gone,
    RateLimited,
    Refused,
    Unavailable,
}

/// The relay's one reply to every [`PushAlertSend`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub struct PushAlertAck {
    pub request_id: String,
    pub outcome: PushAlertOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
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

pub const SESSION_TRANSFER_TIMEOUT: Duration = Duration::from_secs(3600);
/// Lifetime of a spliced remote desktop session. A viewer watches for hours, and the bytes stay
/// end to end encrypted (TLS-PSK inside Noise), so only the one-day ceiling of the maho relay
/// protocol applies.
pub const REMOTE_DESKTOP_SESSION_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// What an opaque session carries, as the allocating client declared it. Only its lifetime
/// differs; the relay never parses the spliced frames either way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionKind {
    #[default]
    Http,
    RemoteDesktop,
}

impl SessionKind {
    /// How long a spliced session of this kind may live.
    pub fn lifetime(self) -> Duration {
        match self {
            SessionKind::Http => SESSION_TRANSFER_TIMEOUT,
            SessionKind::RemoteDesktop => REMOTE_DESKTOP_SESSION_TIMEOUT,
        }
    }
}

/// The close reason and refusal code of a machine whose account enrollment is gone.
pub const MACHINE_REVOKED_REASON: &str = "MACHINE_REVOKED";

pub const RELAY_STAGE_HEADER: &str = "x-ferryx-relay-stage";
/// Set on every response to an `?e2e=1` attach allocation.
pub const RELAY_E2E_HEADER: &str = "x-ferryx-relay-e2e";
pub const RELAY_STAGE_DATA_PAIRING_TIMEOUT: &str = "data_pairing_timeout";
pub const RELAY_STAGE_UPSTREAM_TRANSFER_TIMEOUT: &str = "upstream_transfer_timeout";

/// Notification pushed down the control channel when a client asks to open
/// a new session against this daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncomingSessionNotice {
    pub session_id: String,
    #[serde(default)]
    pub opaque: bool,
    /// The data half carries a raw WebSocket frame bridge (`WsBridgeOpen`) instead of a byte
    /// stream. This relay never sets it; daemons still serve the relays that do.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ws_bridge: bool,
}

/// How long a grant delivery waits for the daemon's acknowledgement before the caller is
/// told the machine did not answer.
pub const GRANT_DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Audience used before challenges carried one.
///
/// A client that predates the audience field signs this constant, so the relay keeps
/// accepting it; a relay that sets a distinct audience no longer shares a transcript
/// with any other deployment.
pub const LEGACY_CONTROL_AUDIENCE: &str = "relay";

pub fn valid_socket_target(target: &str) -> bool {
    target == "/api/v1/events"
        || target.strip_prefix("/api/v1/terminal/").is_some_and(|id| {
            !id.is_empty()
                && id.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':')
                })
        })
        || target.strip_prefix("/api/v1/browser/").is_some_and(|id| {
            !id.is_empty()
                && id.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':')
                })
        })
        || target == DAG_SOCKET_TARGET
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
        let envelope = crate::account_protocol::AccountGrantOfferEnvelope {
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

    #[test]
    fn push_alert_wire_roundtrips_and_redacts_debug() {
        use serde_json::json;
        assert_eq!(PUSH_ALERT_CAPABILITY, "push-alert-v1");

        let envelope = json!({
            "v": 1,
            "grant": "dev-grant-01",
            "id": "notif-0001",
            "kind": "decision",
            "seq": 42,
            "structural_key": "decision:sess-abc:tool_approval",
            "nonce": "AAECAwQFBgcICQoL",
            "ct": "MbjVKG3m4CJDMnfFb2LR"
        });
        let apns_send = PushAlertSend {
            request_id: "p1".into(),
            platform: PushPlatform::Apns,
            token: "deadbeef00112233".into(),
            sandbox: true,
            urgent: true,
            envelope: envelope.clone(),
        };
        let debug = format!("{apns_send:?}");
        assert!(!debug.contains("deadbeef00112233"));
        assert!(!debug.contains("MbjVKG3m4CJDMnfFb2LR"));

        assert_wire(
            apns_send,
            json!({
                "type": "PushAlertSend",
                "requestId": "p1",
                "platform": "apns",
                "token": "deadbeef00112233",
                "sandbox": true,
                "urgent": true,
                "envelope": envelope
            }),
        );
        assert_wire(
            PushAlertSend {
                request_id: "p2".into(),
                platform: PushPlatform::Fcm,
                token: "fcm-secret-token".into(),
                sandbox: false,
                urgent: false,
                envelope: json!({"v": 1}),
            },
            json!({
                "type": "PushAlertSend",
                "requestId": "p2",
                "platform": "fcm",
                "token": "fcm-secret-token",
                "sandbox": false,
                "urgent": false,
                "envelope": {"v": 1}
            }),
        );

        for (outcome, wire_outcome, code) in [
            (PushAlertOutcome::Delivered, "delivered", None),
            (PushAlertOutcome::Gone, "gone", None),
            (
                PushAlertOutcome::RateLimited,
                "rate-limited",
                Some("RATE_LIMITED"),
            ),
            (
                PushAlertOutcome::Refused,
                "refused",
                Some("INVALID_ENVELOPE"),
            ),
            (
                PushAlertOutcome::Unavailable,
                "unavailable",
                Some("PUSH_UNAVAILABLE"),
            ),
        ] {
            let mut expected = json!({
                "type": "PushAlertAck",
                "requestId": "p1",
                "outcome": wire_outcome,
            });
            if let Some(code) = code {
                expected["code"] = json!(code);
            }
            assert_wire(
                PushAlertAck {
                    request_id: "p1".into(),
                    outcome,
                    code: code.map(str::to_owned),
                },
                expected,
            );
        }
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
                    hosting_bots: None,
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
    fn supervisor_lease_v3_hosting_bots_wire_roundtrips_and_stays_v2_compatible() {
        use serde_json::json;

        assert_eq!(SUPERVISOR_LEASE_V3_CAPABILITY, "supervisorLeaseV3");
        assert_wire(
            SupervisorBotRequest::SupervisorBotList(SupervisorBotList {
                request_id: "l3".into(),
                hosting: None,
                hosting_bots: Some(vec!["default".into(), "work".into()]),
            }),
            json!({
                "type": "SupervisorBotList",
                "requestId": "l3",
                "hostingBots": ["default", "work"]
            }),
        );
        assert_wire(
            SupervisorBotRequest::SupervisorBotList(SupervisorBotList {
                request_id: "l3-empty".into(),
                hosting: None,
                hosting_bots: Some(Vec::new()),
            }),
            json!({
                "type": "SupervisorBotList",
                "requestId": "l3-empty",
                "hostingBots": []
            }),
        );

        // Pre-v3 payloads omit `hostingBots` and round-trip without adding the field.
        let v2_wire = json!({"type": "SupervisorBotList", "requestId": "l2", "hosting": "work"});
        let decoded: SupervisorBotRequest = serde_json::from_value(v2_wire.clone()).unwrap();
        assert_eq!(
            decoded,
            SupervisorBotRequest::SupervisorBotList(SupervisorBotList {
                request_id: "l2".into(),
                hosting: Some("work".into()),
                hosting_bots: None,
            })
        );
        assert_eq!(serde_json::to_value(&decoded).unwrap(), v2_wire);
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
    }

    #[test]
    fn malformed_wire_values_are_rejected() {
        use serde_json::json;
        assert!(
            serde_json::from_value::<ControlChallenge>(json!({"nonce": "n", "timestamp": -1}))
                .is_err()
        );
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
