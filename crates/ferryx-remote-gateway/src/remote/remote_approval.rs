//! Remote-attested approval flow for headless machines (plan todo 13).
//!
//! Pending vault approvals and high-risk headless browser approvals (`RemoteBrowserApprovalHook`)
//! are offered to online same-account paired machines running the desktop app. Approving runs OS
//! presence on the approving machine and signs an Ed25519 envelope (plus a `keyferryx-core`
//! `RemoteAttestation` for vault approvals) binding:
//! - domain separator (`ferryx-remote-approval-decision-v1\0`),
//! - target device id,
//! - approval id,
//! - request digest,
//! - target-issued single-use 32-byte nonce,
//! - decision (`approve` / `deny`, plus `interpreterApproved` and `ttl`),
//! - expiry (`120 s`),
//! - signer device id.
//!
//! Denying requires NO local OS presence. Local-only sensitive operations (`reveal`, export,
//! device approval, policy changes, removing a device) NEVER accept remote attestation.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use ed25519_dalek::{Signature, VerifyingKey};
use keyferryx_core::audit::{Event, Record};
use keyferryx_core::identity::{DeviceId, Identity};
use keyferryx_core::lease::ArgSlot;
use keyferryx_core::presence::PresenceError;
use keyferryx_core::service::broker::DEFAULT_PRESENCE_TIMEOUT;
use keyferryx_core::service::protocol::{ApprovalInfo, ApprovalKind, WirePurpose};
use keyferryx_core::service::{approval_request_digest, Broker, BrokerError, RemoteAttestation};
use parking_lot::{Mutex, RwLock};
use rand::rngs::OsRng;
use rand::RngCore as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tokio::sync::{broadcast, oneshot};
use uuid::Uuid;

use crate::remote::browser_agent_ws::{
    RemoteBrowserApprovalDecision, RemoteBrowserApprovalHook, RemoteBrowserApprovalRequest,
};
use crate::remote::machine_events::MachineEvents;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_paired_host_runtime::client as paired_host_client;
use ferryx_paired_host_runtime::inventory::GrantScope;
use ferryx_paired_host_runtime::service::PairedHostService;
use ferryx_vault::broker_host::VaultBrokerSlot;
use ferryx_vault::owner_ipc::{OwnerError, OwnerResult};

/// Gateway capability advertised to paired Machine + Control devices.
/// Domain separator for signed remote approval decision envelopes.
pub use ferryx_vault::account_mailbox_state::{
    RemoteApprovalError, VaultDeviceVerifier, APPROVAL_ACTION_LOCAL_ONLY, APPROVAL_ALREADY_DECIDED,
    APPROVAL_DIGEST_MISMATCH, APPROVAL_EXPIRED, APPROVAL_FORBIDDEN_TRANSPORT,
    APPROVAL_INTERPRETER_REFUSED, APPROVAL_INVALID_REQUEST, APPROVAL_INVALID_TTL,
    APPROVAL_NONCE_REPLAYED, APPROVAL_NOT_FOUND, APPROVAL_PRESENCE_DENIED, APPROVAL_SELF_SIGNED,
    APPROVAL_SIGNATURE_INVALID, APPROVAL_SIGNER_REVOKED, APPROVAL_WRONG_TARGET,
    REMOTE_APPROVAL_CAPABILITY,
};

/// HTTP status code returned by `/api/v1/vault/approvals/{approval_id}/decide`.
#[must_use]
pub fn remote_approval_http_status(error: &RemoteApprovalError) -> axum::http::StatusCode {
    axum::http::StatusCode::from_u16(error.http_status_u16())
        .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
}

pub const REMOTE_APPROVAL_ENVELOPE_DOMAIN: &[u8] = b"ferryx-remote-approval-decision-v1\0";
/// Domain separator for browser approval request digests.
pub const REMOTE_BROWSER_DIGEST_DOMAIN: &[u8] = b"ferryx-browser-approval-digest-v1\0";
/// Maximum lifetime of a remote approval offer and attestation (seconds).
pub const REMOTE_APPROVAL_TTL_SECS: u64 = 120;
/// Maximum allowed clock skew above `REMOTE_APPROVAL_TTL_SECS` on incoming envelopes.
const MAX_CLOCK_SKEW_SECS: u64 = 30;
/// Maximum HTTP body size accepted on `/api/v1/vault/approvals/{approval_id}/decide`.
pub const REMOTE_APPROVAL_BODY_MAX_BYTES: usize = 64 * 1024;
/// Bounded timeout for fetching pending remote approval offers from one peer.
const REMOTE_APPROVAL_LIST_TIMEOUT: Duration = Duration::from_secs(10);
/// Bounded timeout for delivering a signed remote approval decision to one peer.
const REMOTE_APPROVAL_DECIDE_TIMEOUT: Duration = Duration::from_secs(20);
/// Maximum response size accepted when reading pending approvals from a paired host.
const REMOTE_APPROVAL_LIST_MAX_BYTES: usize = 256 * 1024;
/// Bounded in-memory audit ring size for remote approval decisions and refusals.
pub const MAX_REMOTE_APPROVAL_AUDIT_ENTRIES: usize = 256;

/// Event emitted (over `/api/v1/events` and desktop event bridge) when a remote approval is offered.
pub use ferryx_remote_core::gateway_targets::{
    REMOTE_APPROVAL_OFFERED_EVENT, REMOTE_APPROVAL_RESOLVED_EVENT,
};

/// Desktop event sink signature matching `VaultBrokerSlot::ApprovalsSink`.
pub type RemoteApprovalEventSink = Arc<dyn Fn(&'static str, Value) + Send + Sync>;
/// attestation (`reveal`, export, device approval, policy changes, removing a device).
#[must_use]
pub fn is_local_only_action(action: &str) -> bool {
    matches!(
        action.trim().to_ascii_lowercase().as_str(),
        "reveal"
            | "owner_reveal"
            | "vault.reveal"
            | "export"
            | "vault.export"
            | "item.export"
            | "device_approval"
            | "device.approve"
            | "devices.approve_join"
            | "device.join"
            | "policy"
            | "policy.apply"
            | "policy_change"
            | "owner_policy_apply"
            | "remove_device"
            | "device.remove"
            | "devices.remove"
    )
}

/// Rejects any local-only action with [`RemoteApprovalError::ActionLocalOnly`].
pub fn ensure_remote_eligible_action(action: &str) -> Result<(), RemoteApprovalError> {
    if is_local_only_action(action) {
        return Err(RemoteApprovalError::ActionLocalOnly(action.to_owned()));
    }
    Ok(())
}

/// Whether a remote approval offer originated from the vault broker or the headless browser hook.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoteApprovalKind {
    Vault,
    Browser,
}

/// Metadata-only pending approval offered by a headless target to online same-account app peers.
/// Never carries secret values, cookies, or page contents.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteApprovalOffer {
    pub approval_id: Uuid,
    pub kind: RemoteApprovalKind,
    pub target_device_id: String,
    pub target_machine_name: String,
    /// Populated by the approving desktop machine so it knows which paired host owns this offer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_host_id: Option<String>,
    pub agent_label: String,
    pub item_title: String,
    pub operation: String,
    pub use_summary: String,
    pub request_digest_b64: String,
    pub nonce_b64: String,
    pub expires_at: u64,
    #[serde(default)]
    pub interpreter_requested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_ttl: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
}

/// Decision signed by an approving machine.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoteApprovalDecisionKind {
    Approve,
    Deny,
}

/// Signed decision envelope sent to `POST /api/v1/vault/approvals/{approval_id}/decide`.
///
/// For vault approvals with `decision == Approve`, also carries the inner `keyferryx-core`
/// [`RemoteAttestation`] signed by the same approving device key so the target resolves via
/// `Broker::owner_decide_attested`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteApprovalDecisionEnvelope {
    pub target_device_id: String,
    pub approval_id: Uuid,
    pub request_digest_b64: String,
    pub nonce_b64: String,
    pub decision: RemoteApprovalDecisionKind,
    #[serde(default)]
    pub interpreter_approved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<i64>,
    pub expires_at: u64,
    pub signer_device_id: String,
    pub signature_b64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_attestation: Option<RemoteAttestation>,
}

/// Parameters for building a signed [`RemoteApprovalDecisionEnvelope`].
pub struct RawEnvelopeSignInput<'a> {
    pub target_device_id: &'a str,
    pub approval_id: Uuid,
    pub request_digest: [u8; 32],
    pub nonce: [u8; 32],
    pub decision: RemoteApprovalDecisionKind,
    pub interpreter_approved: bool,
    pub ttl: Option<i64>,
    pub expires_at: u64,
    pub action: Option<String>,
    pub include_vault_attestation: bool,
}

impl RemoteApprovalDecisionEnvelope {
    /// Canonical domain-separated preimage signed by `signer_device_id`.
    pub fn preimage(&self) -> Result<Vec<u8>, RemoteApprovalError> {
        let digest = decode_32_b64(&self.request_digest_b64, "requestDigestB64")?;
        let nonce = decode_32_b64(&self.nonce_b64, "nonceB64")?;
        Ok(build_envelope_preimage(
            &self.target_device_id,
            self.approval_id,
            &digest,
            &nonce,
            self.decision,
            self.interpreter_approved,
            self.ttl,
            self.expires_at,
            &self.signer_device_id,
        ))
    }

    /// Low-level signing helper covering every bound field.
    #[must_use]
    pub fn sign_raw(signer: &Identity, input: RawEnvelopeSignInput<'_>) -> Self {
        let signer_device_id = signer.device_id().to_string();
        let preimage = build_envelope_preimage(
            input.target_device_id,
            input.approval_id,
            &input.request_digest,
            &input.nonce,
            input.decision,
            input.interpreter_approved,
            input.ttl,
            input.expires_at,
            &signer_device_id,
        );
        let signature = signer.sign(&preimage);
        let vault_attestation = (input.include_vault_attestation
            && input.decision == RemoteApprovalDecisionKind::Approve)
            .then(|| {
                RemoteAttestation::sign(
                    signer,
                    input.approval_id,
                    input.request_digest,
                    input.interpreter_approved,
                    input.ttl,
                )
            });
        Self {
            target_device_id: input.target_device_id.to_owned(),
            approval_id: input.approval_id,
            request_digest_b64: BASE64.encode(input.request_digest),
            nonce_b64: BASE64.encode(input.nonce),
            decision: input.decision,
            interpreter_approved: input.interpreter_approved,
            ttl: input.ttl,
            expires_at: input.expires_at,
            signer_device_id,
            signature_b64: BASE64.encode(signature.to_bytes()),
            action: input.action,
            vault_attestation,
        }
    }

    /// Signs an `Approve` decision for `offer` (after local OS presence succeeded).
    pub fn sign_approve(
        signer: &Identity,
        offer: &RemoteApprovalOffer,
        interpreter_approved: bool,
        ttl: Option<i64>,
        now_secs: u64,
    ) -> Result<Self, RemoteApprovalError> {
        ensure_remote_eligible_action(&offer.operation)?;
        let digest = decode_32_b64(&offer.request_digest_b64, "requestDigestB64")?;
        let nonce = decode_32_b64(&offer.nonce_b64, "nonceB64")?;
        let cap = now_secs.saturating_add(REMOTE_APPROVAL_TTL_SECS);
        let expires_at = if offer.expires_at > 0 {
            cap.min(offer.expires_at)
        } else {
            cap
        };
        Ok(Self::sign_raw(
            signer,
            RawEnvelopeSignInput {
                target_device_id: &offer.target_device_id,
                approval_id: offer.approval_id,
                request_digest: digest,
                nonce,
                decision: RemoteApprovalDecisionKind::Approve,
                interpreter_approved,
                ttl,
                expires_at,
                action: None,
                include_vault_attestation: offer.kind == RemoteApprovalKind::Vault,
            },
        ))
    }

    /// Signs a `Deny` decision for `offer`. Requires NO local OS presence.
    pub fn sign_deny(
        signer: &Identity,
        offer: &RemoteApprovalOffer,
        now_secs: u64,
    ) -> Result<Self, RemoteApprovalError> {
        let digest = decode_32_b64(&offer.request_digest_b64, "requestDigestB64")?;
        let nonce = decode_32_b64(&offer.nonce_b64, "nonceB64")?;
        let cap = now_secs.saturating_add(REMOTE_APPROVAL_TTL_SECS);
        let expires_at = if offer.expires_at > 0 {
            cap.min(offer.expires_at)
        } else {
            cap
        };
        Ok(Self::sign_raw(
            signer,
            RawEnvelopeSignInput {
                target_device_id: &offer.target_device_id,
                approval_id: offer.approval_id,
                request_digest: digest,
                nonce,
                decision: RemoteApprovalDecisionKind::Deny,
                interpreter_approved: false,
                ttl: None,
                expires_at,
                action: None,
                include_vault_attestation: false,
            },
        ))
    }
}

#[allow(clippy::too_many_arguments)]
fn build_envelope_preimage(
    target_device_id: &str,
    approval_id: Uuid,
    request_digest: &[u8; 32],
    nonce: &[u8; 32],
    decision: RemoteApprovalDecisionKind,
    interpreter_approved: bool,
    ttl: Option<i64>,
    expires_at: u64,
    signer_device_id: &str,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        REMOTE_APPROVAL_ENVELOPE_DOMAIN.len()
            + 4
            + target_device_id.len()
            + 16
            + 32
            + 32
            + 1
            + 1
            + 9
            + 8
            + 4
            + signer_device_id.len(),
    );
    out.extend_from_slice(REMOTE_APPROVAL_ENVELOPE_DOMAIN);
    out.extend_from_slice(&(target_device_id.len() as u32).to_be_bytes());
    out.extend_from_slice(target_device_id.as_bytes());
    out.extend_from_slice(approval_id.as_bytes());
    out.extend_from_slice(request_digest);
    out.extend_from_slice(nonce);
    out.push(match decision {
        RemoteApprovalDecisionKind::Approve => 1,
        RemoteApprovalDecisionKind::Deny => 0,
    });
    out.push(u8::from(interpreter_approved));
    match ttl {
        None => out.push(0),
        Some(secs) => {
            out.push(1);
            out.extend_from_slice(&secs.to_be_bytes());
        }
    }
    out.extend_from_slice(&expires_at.to_be_bytes());
    out.extend_from_slice(&(signer_device_id.len() as u32).to_be_bytes());
    out.extend_from_slice(signer_device_id.as_bytes());
    out
}

/// Canonical SHA-256 digest binding a pending browser approval request.
#[must_use]
pub fn browser_approval_request_digest(
    approval_id: Uuid,
    request: &RemoteBrowserApprovalRequest,
) -> [u8; 32] {
    let encoded = serde_json::to_vec(request).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(REMOTE_BROWSER_DIGEST_DOMAIN);
    hasher.update(approval_id.as_bytes());
    hasher.update(&encoded);
    let digest = hasher.finalize();
    let mut out = [0_u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Broadcast dismissal event closing cards on all other machines once a decision lands.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteApprovalResolvedEvent {
    pub approval_id: Uuid,
    pub target_device_id: String,
}

/// Response returned by `POST /api/v1/vault/approvals/{approval_id}/decide` and
/// `cmd_vault_remote_approval_decide`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteApprovalDecisionResponse {
    pub ok: bool,
    pub approval_id: Uuid,
    pub decision: RemoteApprovalDecisionKind,
    pub resolved_by_device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_method: Option<String>,
}

/// Input from the approving desktop UI (`cmd_vault_remote_approval_decide`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecideRemoteApprovalInput {
    pub target_host_id: String,
    pub approval_id: Uuid,
    pub approve: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<i64>,
    #[serde(default)]
    pub interpreter_approved: bool,
    /// Optional offer snapshot supplied by the UI when the offer arrived directly without a
    /// prior list poll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer: Option<RemoteApprovalOffer>,
}

/// Secret-free audit record capturing every remote approval decision and refusal.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteApprovalAuditEntry {
    pub timestamp_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<RemoteApprovalKind>,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer_device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_device_id: Option<String>,
}

struct PendingEntry {
    offer: RemoteApprovalOffer,
    request_digest: [u8; 32],
    nonce: [u8; 32],
    expires_at: u64,
    kind: PendingBackend,
}

enum PendingBackend {
    Vault {
        principal: String,
        item_id: Option<String>,
    },
    Browser {
        tool: String,
        principal: String,
        reply: oneshot::Sender<RemoteBrowserApprovalDecision>,
    },
}

#[derive(Clone, Debug)]
struct DecidedEntry {
    winner_signer_device_id: String,
    winner_nonce: [u8; 32],
    decision: RemoteApprovalDecisionKind,
    decided_at: u64,
}

struct ServiceInner {
    pending: HashMap<Uuid, PendingEntry>,
    /// Approval IDs currently inside an async broker resolution call (serializes concurrent
    /// submissions without permanently marking `decided` on recoverable broker errors).
    in_flight: HashSet<Uuid>,
    decided: HashMap<Uuid, DecidedEntry>,
    /// Consumed 32-byte nonces with the expiry timestamp after which expiry alone blocks replay.
    consumed_nonces: HashMap<[u8; 32], u64>,
    audit_log: VecDeque<RemoteApprovalAuditEntry>,
    target_machine_name: Option<String>,
    target_device_id_override: Option<String>,
    now_fn: Arc<dyn Fn() -> u64 + Send + Sync>,
    approval_timeout: Duration,
    online_app_peers_override: Option<bool>,
    /// Offers received on this desktop machine from paired headless targets.
    cached_remote_offers: HashMap<Uuid, RemoteApprovalOffer>,
    /// Dismissed offer IDs mapped to dismissal timestamp (unix secs) for bounded pruning.
    dismissed_remote_ids: HashMap<Uuid, u64>,
}

impl Default for ServiceInner {
    fn default() -> Self {
        Self {
            pending: HashMap::new(),
            in_flight: HashSet::new(),
            decided: HashMap::new(),
            consumed_nonces: HashMap::new(),
            audit_log: VecDeque::new(),
            target_machine_name: None,
            target_device_id_override: None,
            now_fn: Arc::new(system_now_secs),
            approval_timeout: Duration::from_secs(REMOTE_APPROVAL_TTL_SECS),
            online_app_peers_override: None,
            cached_remote_offers: HashMap::new(),
            dismissed_remote_ids: HashMap::new(),
        }
    }
}

/// Coordinates target-side pending remote approvals, verification, browser approval hook, and
/// approving-side offer aggregation & signing.
#[derive(Clone)]
pub struct RemoteApprovalService {
    inner: Arc<Mutex<ServiceInner>>,
    vault: Arc<RwLock<Option<Arc<VaultBrokerSlot>>>>,
    machine_events: Arc<RwLock<Option<Arc<MachineEvents>>>>,
    paired_hosts: Arc<RwLock<Option<PairedHostService>>>,
    desktop_event_sink: Arc<RwLock<Option<RemoteApprovalEventSink>>>,
    device_verifier: Arc<RwLock<Option<Arc<dyn VaultDeviceVerifier>>>>,
    offered_tx: broadcast::Sender<RemoteApprovalOffer>,
    resolved_tx: broadcast::Sender<RemoteApprovalResolvedEvent>,
}

impl Default for RemoteApprovalService {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteApprovalService {
    #[must_use]
    pub fn new() -> Self {
        let (offered_tx, _) = broadcast::channel(64);
        let (resolved_tx, _) = broadcast::channel(64);
        Self {
            inner: Arc::new(Mutex::new(ServiceInner::default())),
            vault: Arc::new(RwLock::new(None)),
            machine_events: Arc::new(RwLock::new(None)),
            paired_hosts: Arc::new(RwLock::new(None)),
            desktop_event_sink: Arc::new(RwLock::new(None)),
            device_verifier: Arc::new(RwLock::new(None)),
            offered_tx,
            resolved_tx,
        }
    }

    pub fn set_vault_broker(&self, vault: Arc<VaultBrokerSlot>) {
        *self.vault.write() = Some(vault);
    }

    pub fn set_machine_events(&self, events: Arc<MachineEvents>) {
        *self.machine_events.write() = Some(events);
    }

    pub fn set_paired_hosts(&self, hosts: PairedHostService) {
        *self.paired_hosts.write() = Some(hosts);
    }

    pub fn set_desktop_event_sink(&self, sink: RemoteApprovalEventSink) {
        *self.desktop_event_sink.write() = Some(sink);
    }

    pub fn set_device_verifier(&self, verifier: Arc<dyn VaultDeviceVerifier>) {
        *self.device_verifier.write() = Some(verifier);
    }

    pub fn set_target_machine_name(&self, name: impl Into<String>) {
        self.inner.lock().target_machine_name = Some(name.into());
    }

    pub fn set_target_device_id_override(&self, device_id: impl Into<String>) {
        self.inner.lock().target_device_id_override = Some(device_id.into());
    }

    /// Injects a deterministic clock (unix seconds) for expiry tests without sleeps.
    pub fn set_clock(&self, now_fn: Arc<dyn Fn() -> u64 + Send + Sync>) {
        self.inner.lock().now_fn = now_fn;
    }

    /// Overrides the browser approval wait timeout (defaults to 120s).
    pub fn set_approval_timeout(&self, timeout: Duration) {
        self.inner.lock().approval_timeout = timeout;
    }

    /// Overrides online same-account app peer detection (for deterministic tests).
    pub fn set_online_app_peers_override(&self, available: Option<bool>) {
        self.inner.lock().online_app_peers_override = available;
    }

    /// Subscribes to newly offered pending approvals on this target.
    #[must_use]
    pub fn subscribe_offered(&self) -> broadcast::Receiver<RemoteApprovalOffer> {
        self.offered_tx.subscribe()
    }

    /// Subscribes to resolved/dismissed approval notifications on this target.
    #[must_use]
    pub fn subscribe_resolved(&self) -> broadcast::Receiver<RemoteApprovalResolvedEvent> {
        self.resolved_tx.subscribe()
    }

    /// Snapshot of the secret-free remote approval audit ring.
    #[must_use]
    pub fn audit_entries(&self) -> Vec<RemoteApprovalAuditEntry> {
        self.inner.lock().audit_log.iter().cloned().collect()
    }

    fn now_secs(&self) -> u64 {
        let clock = Arc::clone(&self.inner.lock().now_fn);
        clock()
    }

    async fn resolve_target_machine_name(&self) -> String {
        if let Some(name) = self.inner.lock().target_machine_name.clone() {
            return name;
        }
        let resolved = ferryx_foundation::task::spawn_blocking(|| {
            ferryx_remote_core::local_hostname::local_hostname_label_blocking()
                .unwrap_or_else(|| "Headless machine".to_owned())
        })
        .await
        .unwrap_or_else(|_| "Headless machine".to_owned());
        // A name set while the hostname was being read wins over the hostname: the read must
        // not overwrite it (an approval sync started by the broker's publish raced the owner's
        // name this way, and the offer then named the host instead).
        self.inner
            .lock()
            .target_machine_name
            .get_or_insert(resolved)
            .clone()
    }

    async fn resolve_target_device_id(&self) -> Option<String> {
        if let Some(override_id) = self.inner.lock().target_device_id_override.clone() {
            return Some(override_id);
        }
        let slot = self.vault.read().clone()?;
        slot.broker()
            .await
            .map(|broker| broker.device_id().to_string())
    }

    async fn live_broker(&self) -> Option<Arc<Broker>> {
        let slot = self.vault.read().clone()?;
        slot.broker().await
    }

    fn publish_offered(&self, offer: &RemoteApprovalOffer) {
        let _ = self.offered_tx.send(offer.clone());
        if let Some(events) = self.machine_events.read().clone() {
            if let Ok(payload) = serde_json::to_value(offer) {
                events.publish(REMOTE_APPROVAL_OFFERED_EVENT, None, None, payload);
            }
        }
    }

    fn publish_resolved(&self, approval_id: Uuid, target_device_id: String) {
        let event = RemoteApprovalResolvedEvent {
            approval_id,
            target_device_id,
        };
        let _ = self.resolved_tx.send(event.clone());
        if let Ok(payload) = serde_json::to_value(&event) {
            if let Some(events) = self.machine_events.read().clone() {
                events.publish(REMOTE_APPROVAL_RESOLVED_EVENT, None, None, payload.clone());
            }
            if let Some(sink) = self.desktop_event_sink.read().clone() {
                sink(REMOTE_APPROVAL_RESOLVED_EVENT, payload);
            }
        }
    }

    fn record_memory_audit(&self, entry: RemoteApprovalAuditEntry) {
        let mut inner = self.inner.lock();
        if inner.audit_log.len() >= MAX_REMOTE_APPROVAL_AUDIT_ENTRIES {
            inner.audit_log.pop_front();
        }
        inner.audit_log.push_back(entry);
    }

    /// Records a refusal in both the in-memory ring and the broker's signed audit chain (when live).
    pub async fn audit_refusal(
        &self,
        approval_id: Option<Uuid>,
        kind: Option<RemoteApprovalKind>,
        code: &str,
        signer_device_id: Option<&str>,
        target_device_id: Option<&str>,
    ) {
        let now = self.now_secs();
        self.record_memory_audit(RemoteApprovalAuditEntry {
            timestamp_secs: now,
            approval_id,
            kind,
            outcome: "rejected".to_owned(),
            code: Some(code.to_owned()),
            signer_device_id: signer_device_id.map(str::to_owned),
            target_device_id: target_device_id.map(str::to_owned),
        });
        if let Some(broker) = self.live_broker().await {
            let principal = signer_device_id
                .map(|id| format!("remote_approver:{id}"))
                .unwrap_or_else(|| "remote_approver:unknown".to_owned());
            let denial_reason = code.to_owned();
            let _ = ferryx_foundation::task::spawn_blocking(move || {
                broker.append_audit_record(Record {
                    event: Event::Rejected,
                    principal,
                    item_id: None,
                    lease_id: None,
                    purpose_kind: Some("remote_approval".to_owned()),
                    approver: None,
                    denial_reason: Some(denial_reason),
                })
            })
            .await;
        }
    }

    async fn audit_resolution(
        &self,
        broker: Option<Arc<Broker>>,
        approval_id: Uuid,
        kind: RemoteApprovalKind,
        decision: RemoteApprovalDecisionKind,
        principal: String,
        item_id: Option<String>,
        purpose_kind: String,
        signer_device_id: String,
        target_device_id: String,
    ) {
        let now = self.now_secs();
        let outcome = match decision {
            RemoteApprovalDecisionKind::Approve => "approved",
            RemoteApprovalDecisionKind::Deny => "denied",
        };
        self.record_memory_audit(RemoteApprovalAuditEntry {
            timestamp_secs: now,
            approval_id: Some(approval_id),
            kind: Some(kind),
            outcome: outcome.to_owned(),
            code: None,
            signer_device_id: Some(signer_device_id.clone()),
            target_device_id: Some(target_device_id),
        });
        if let Some(broker) = broker {
            let (event, approver, denial_reason) = match decision {
                RemoteApprovalDecisionKind::Approve => (
                    Event::Approved,
                    Some(format!("remote_attested:{signer_device_id}")),
                    None,
                ),
                RemoteApprovalDecisionKind::Deny => (
                    Event::Rejected,
                    Some(format!("remote_denied:{signer_device_id}")),
                    Some("remote_owner_rejected".to_owned()),
                ),
            };
            let _ = ferryx_foundation::task::spawn_blocking(move || {
                broker.append_audit_record(Record {
                    event,
                    principal,
                    item_id,
                    lease_id: None,
                    purpose_kind: Some(purpose_kind),
                    approver,
                    denial_reason,
                })
            })
            .await;
        }
    }

    /// Synchronizes pending vault broker approvals into target-issued offers with fresh 32-byte
    /// nonces, and broadcasts `remoteApprovalResolved` for any vault approval decided locally or
    /// timed out.
    pub async fn sync_broker_approvals(&self, broker: &Arc<Broker>) {
        let broker_for_read = Arc::clone(broker);
        let read = ferryx_foundation::task::spawn_blocking(move || {
            let approvals = broker_for_read.owner_approvals_list()?;
            let items = broker_for_read.owner_items_list().unwrap_or_default();
            Ok::<_, BrokerError>((approvals, items))
        })
        .await;
        let Ok(Ok((approvals, items))) = read else {
            return;
        };
        let target_device_id = broker.device_id().to_string();
        let target_machine_name = self.resolve_target_machine_name().await;
        let item_titles: HashMap<String, String> = items
            .into_iter()
            .map(|item| (item.id.to_string(), item.title))
            .collect();
        let now = self.now_secs();

        let live_ids: HashSet<Uuid> = approvals.iter().map(|info| info.id).collect();
        let mut newly_offered = Vec::new();
        let mut resolved_ids = Vec::new();

        {
            let mut inner = self.inner.lock();
            // Any tracked vault approval no longer in the broker was decided locally or timed out.
            let stale_vault_ids: Vec<Uuid> = inner
                .pending
                .iter()
                .filter_map(|(id, entry)| {
                    matches!(entry.kind, PendingBackend::Vault { .. })
                        .then_some(*id)
                        .filter(|id| !live_ids.contains(id))
                })
                .collect();
            for stale_id in stale_vault_ids {
                if let Some(removed) = inner.pending.remove(&stale_id) {
                    inner
                        .decided
                        .entry(stale_id)
                        .or_insert_with(|| DecidedEntry {
                            winner_signer_device_id: target_device_id.clone(),
                            winner_nonce: removed.nonce,
                            decision: RemoteApprovalDecisionKind::Deny,
                            decided_at: now,
                        });
                    resolved_ids.push((stale_id, removed.offer.target_device_id));
                }
            }

            for info in approvals {
                if inner.pending.contains_key(&info.id) {
                    continue;
                }
                let digest = approval_request_digest(&info);
                let nonce = random_nonce_32();
                let expires_at = now.saturating_add(REMOTE_APPROVAL_TTL_SECS);
                let offer = build_vault_offer(
                    &info,
                    &item_titles,
                    &target_device_id,
                    &target_machine_name,
                    &digest,
                    &nonce,
                    expires_at,
                );
                let principal = info.principal.clone();
                let item_id = info.item_id.as_ref().map(ToString::to_string);
                inner.pending.insert(
                    info.id,
                    PendingEntry {
                        offer: offer.clone(),
                        request_digest: digest,
                        nonce,
                        expires_at,
                        kind: PendingBackend::Vault { principal, item_id },
                    },
                );
                newly_offered.push(offer);
            }
        }

        for offer in &newly_offered {
            self.publish_offered(offer);
        }
        for (id, device_id) in resolved_ids {
            self.publish_resolved(id, device_id);
        }
    }

    /// Clears tracked vault approvals when the local broker drains or hands over.
    pub fn clear_vault_approvals(&self) {
        let resolved: Vec<(Uuid, String)> = {
            let mut inner = self.inner.lock();
            let ids: Vec<Uuid> = inner
                .pending
                .iter()
                .filter_map(|(id, entry)| {
                    matches!(entry.kind, PendingBackend::Vault { .. }).then_some(*id)
                })
                .collect();
            ids.into_iter()
                .filter_map(|id| {
                    inner
                        .pending
                        .remove(&id)
                        .map(|entry| (id, entry.offer.target_device_id))
                })
                .collect()
        };
        for (id, device_id) in resolved {
            self.publish_resolved(id, device_id);
        }
    }

    /// Lists all active, unexpired, remote-eligible pending approvals on this target.
    /// Never includes local-only actions (`reveal`, export, device approval, policy, removal).
    pub async fn list_pending_offers(&self) -> Vec<RemoteApprovalOffer> {
        if let Some(broker) = self.live_broker().await {
            self.sync_broker_approvals(&broker).await;
        }
        let now = self.now_secs();
        let mut expired = Vec::new();
        let offers: Vec<RemoteApprovalOffer> = {
            let mut inner = self.inner.lock();
            let expired_ids: Vec<Uuid> = inner
                .pending
                .iter()
                .filter_map(|(id, entry)| (now >= entry.expires_at).then_some(*id))
                .collect();
            for id in expired_ids {
                if let Some(entry) = inner.pending.remove(&id) {
                    if let PendingBackend::Browser { reply, .. } = entry.kind {
                        let _ = reply.send(RemoteBrowserApprovalDecision::Denied {
                            code: APPROVAL_EXPIRED.to_owned(),
                            message: "remote browser approval request expired".to_owned(),
                        });
                    }
                    expired.push((id, entry.offer.target_device_id));
                }
            }
            let mut active: Vec<RemoteApprovalOffer> = inner
                .pending
                .values()
                .filter(|entry| !is_local_only_action(&entry.offer.operation))
                .map(|entry| entry.offer.clone())
                .collect();
            active.sort_by_key(|offer| (offer.expires_at, offer.approval_id));
            active
        };
        for (id, device_id) in expired {
            self.publish_resolved(id, device_id);
        }
        offers
    }

    async fn lookup_active_signer_key(
        &self,
        signer_device_id: &str,
    ) -> Result<Option<[u8; 32]>, RemoteApprovalError> {
        if let Some(verifier) = self.device_verifier.read().clone() {
            return verifier.active_device_ed25519_pub(signer_device_id);
        }
        let Some(broker) = self.live_broker().await else {
            return Err(RemoteApprovalError::BrokerUnavailable);
        };
        let parsed = match signer_device_id.parse::<DeviceId>() {
            Ok(id) => id,
            Err(_) => return Ok(None),
        };
        ferryx_foundation::task::spawn_blocking(move || {
            let store = broker
                .store_for_test()
                .map_err(|_| RemoteApprovalError::BrokerUnavailable)?;
            let device = store
                .get_device(parsed)
                .map_err(|_| RemoteApprovalError::BrokerUnavailable)?;
            Ok(device
                .filter(|dev| dev.revoked_at.is_none())
                .map(|dev| dev.ed25519_pub))
        })
        .await
        .map_err(|_| RemoteApprovalError::BrokerUnavailable)?
    }

    /// Verifies and applies one signed decision envelope on this target machine.
    ///
    /// Enforces every security invariant and audits every refusal with its typed error code:
    /// 1. Local-only actions (`reveal`, export, device approval, policy, device removal) refused.
    /// 2. Target device id matches self (`APPROVAL_WRONG_TARGET`).
    /// 3. Self-signed attestation refused (`APPROVAL_SELF_SIGNED`).
    /// 4. Not expired (`APPROVAL_EXPIRED`, 120s max).
    /// 5. Signer is an active, unrevoked enrolled vault device (`APPROVAL_SIGNER_REVOKED`).
    /// 6. Nonce unused / single-use (`APPROVAL_NONCE_REPLAYED`) and first-valid-wins (`APPROVAL_ALREADY_DECIDED`).
    /// 7. Digest matches stored pending request (`APPROVAL_DIGEST_MISMATCH`).
    /// 8. Strict Ed25519 signature verification over canonical preimage (`APPROVAL_SIGNATURE_INVALID`).
    /// 9. Vault approvals resolve via `Broker::owner_decide_attested` (Approve) or `owner_decide(false)` (Deny);
    ///    browser approvals resolve their pending `RemoteBrowserApprovalHook` waiter.
    /// 10. Broadcasts `remoteApprovalResolved` so all other machines close their cards.
    pub async fn submit_decision(
        &self,
        envelope: RemoteApprovalDecisionEnvelope,
    ) -> Result<RemoteApprovalDecisionResponse, RemoteApprovalError> {
        let broker = self.live_broker().await;
        if let Some(ref live) = broker {
            self.sync_broker_approvals(live).await;
        }
        let target_device_id = self
            .resolve_target_device_id()
            .await
            .ok_or(RemoteApprovalError::BrokerUnavailable)?;
        let now = self.now_secs();

        // 1. Local-only action guard.
        if let Some(action) = envelope.action.as_deref() {
            if let Err(err) = ensure_remote_eligible_action(action) {
                self.audit_refusal(
                    Some(envelope.approval_id),
                    None,
                    err.code(),
                    Some(&envelope.signer_device_id),
                    Some(&target_device_id),
                )
                .await;
                return Err(err);
            }
        }

        // 2. Target device id must match self.
        if envelope.target_device_id != target_device_id {
            let err = RemoteApprovalError::WrongTarget;
            self.audit_refusal(
                Some(envelope.approval_id),
                None,
                err.code(),
                Some(&envelope.signer_device_id),
                Some(&target_device_id),
            )
            .await;
            return Err(err);
        }

        // 3. Target must NEVER accept an attestation signed by itself.
        if envelope.signer_device_id == target_device_id {
            let err = RemoteApprovalError::SelfSigned;
            self.audit_refusal(
                Some(envelope.approval_id),
                None,
                err.code(),
                Some(&envelope.signer_device_id),
                Some(&target_device_id),
            )
            .await;
            return Err(err);
        }

        // 4. Envelope expiry check (120 s cap).
        if now >= envelope.expires_at {
            let err = RemoteApprovalError::Expired;
            self.audit_refusal(
                Some(envelope.approval_id),
                None,
                err.code(),
                Some(&envelope.signer_device_id),
                Some(&target_device_id),
            )
            .await;
            return Err(err);
        }
        if envelope.expires_at > now.saturating_add(REMOTE_APPROVAL_TTL_SECS + MAX_CLOCK_SKEW_SECS)
        {
            let err = RemoteApprovalError::InvalidRequest("expiry exceeds 120s bound".to_owned());
            self.audit_refusal(
                Some(envelope.approval_id),
                None,
                err.code(),
                Some(&envelope.signer_device_id),
                Some(&target_device_id),
            )
            .await;
            return Err(err);
        }

        // 5. Decode fixed-width fields.
        let envelope_digest = match decode_32_b64(&envelope.request_digest_b64, "requestDigestB64")
        {
            Ok(bytes) => bytes,
            Err(err) => {
                self.audit_refusal(
                    Some(envelope.approval_id),
                    None,
                    err.code(),
                    Some(&envelope.signer_device_id),
                    Some(&target_device_id),
                )
                .await;
                return Err(err);
            }
        };
        let envelope_nonce = match decode_32_b64(&envelope.nonce_b64, "nonceB64") {
            Ok(bytes) => bytes,
            Err(err) => {
                self.audit_refusal(
                    Some(envelope.approval_id),
                    None,
                    err.code(),
                    Some(&envelope.signer_device_id),
                    Some(&target_device_id),
                )
                .await;
                return Err(err);
            }
        };
        let sig_bytes = match BASE64.decode(&envelope.signature_b64) {
            Ok(bytes) => bytes,
            Err(_) => {
                let err = RemoteApprovalError::SignatureInvalid;
                self.audit_refusal(
                    Some(envelope.approval_id),
                    None,
                    err.code(),
                    Some(&envelope.signer_device_id),
                    Some(&target_device_id),
                )
                .await;
                return Err(err);
            }
        };
        let signature = match Signature::from_slice(&sig_bytes) {
            Ok(sig) => sig,
            Err(_) => {
                let err = RemoteApprovalError::SignatureInvalid;
                self.audit_refusal(
                    Some(envelope.approval_id),
                    None,
                    err.code(),
                    Some(&envelope.signer_device_id),
                    Some(&target_device_id),
                )
                .await;
                return Err(err);
            }
        };

        // 6. Signer must be an active, unrevoked enrolled vault device.
        let signer_pub = match self
            .lookup_active_signer_key(&envelope.signer_device_id)
            .await?
        {
            Some(pub_bytes) => pub_bytes,
            None => {
                let err = RemoteApprovalError::SignerRevoked;
                self.audit_refusal(
                    Some(envelope.approval_id),
                    None,
                    err.code(),
                    Some(&envelope.signer_device_id),
                    Some(&target_device_id),
                )
                .await;
                return Err(err);
            }
        };

        // 7. Check pending/decided/consumed-nonce/digest/expiry state before claiming.
        let precheck = {
            let mut inner = self.inner.lock();
            prune_old_nonces(&mut inner, now);
            if let Some(decided) = inner.decided.get(&envelope.approval_id) {
                let exact_replay = inner.consumed_nonces.contains_key(&envelope_nonce)
                    && decided.winner_signer_device_id == envelope.signer_device_id
                    && ct_eq_bytes(&decided.winner_nonce, &envelope_nonce)
                    && decided.decision == envelope.decision;
                if exact_replay {
                    Err((RemoteApprovalError::NonceReplayed, None))
                } else {
                    Err((RemoteApprovalError::AlreadyDecided, None))
                }
            } else if inner.in_flight.contains(&envelope.approval_id) {
                Err((RemoteApprovalError::AlreadyDecided, None))
            } else if inner.consumed_nonces.contains_key(&envelope_nonce) {
                Err((RemoteApprovalError::NonceReplayed, None))
            } else if let Some(entry) = inner.pending.get(&envelope.approval_id) {
                let kind = entry.offer.kind;
                if now >= entry.expires_at {
                    let removed = inner.pending.remove(&envelope.approval_id);
                    if let Some(PendingEntry {
                        kind: PendingBackend::Browser { reply, .. },
                        ..
                    }) = removed
                    {
                        let _ = reply.send(RemoteBrowserApprovalDecision::Denied {
                            code: APPROVAL_EXPIRED.to_owned(),
                            message: "remote browser approval request expired".to_owned(),
                        });
                    }
                    Err((RemoteApprovalError::Expired, Some(kind)))
                } else if !ct_eq_bytes(&envelope_nonce, &entry.nonce) {
                    Err((
                        RemoteApprovalError::InvalidRequest(
                            "nonce does not match target-issued nonce".to_owned(),
                        ),
                        Some(kind),
                    ))
                } else if !ct_eq_bytes(&envelope_digest, &entry.request_digest) {
                    Err((RemoteApprovalError::DigestMismatch, Some(kind)))
                } else if is_local_only_action(&entry.offer.operation) {
                    Err((
                        RemoteApprovalError::ActionLocalOnly(entry.offer.operation.clone()),
                        Some(kind),
                    ))
                } else {
                    Ok((kind, entry.request_digest))
                }
            } else {
                Err((RemoteApprovalError::NotFound, None))
            }
        };

        let (approval_kind, stored_digest) = match precheck {
            Ok(pair) => pair,
            Err((err, kind)) => {
                if err == RemoteApprovalError::Expired {
                    self.publish_resolved(envelope.approval_id, target_device_id.clone());
                }
                self.audit_refusal(
                    Some(envelope.approval_id),
                    kind,
                    err.code(),
                    Some(&envelope.signer_device_id),
                    Some(&target_device_id),
                )
                .await;
                return Err(err);
            }
        };

        // 8. Verify inner vault attestation metadata if this is an Approve on a vault request.
        if approval_kind == RemoteApprovalKind::Vault
            && envelope.decision == RemoteApprovalDecisionKind::Approve
        {
            let Some(att) = envelope.vault_attestation.as_ref() else {
                let err = RemoteApprovalError::InvalidRequest(
                    "vault approval requires inner RemoteAttestation".to_owned(),
                );
                self.audit_refusal(
                    Some(envelope.approval_id),
                    Some(approval_kind),
                    err.code(),
                    Some(&envelope.signer_device_id),
                    Some(&target_device_id),
                )
                .await;
                return Err(err);
            };
            if !ct_eq_bytes(&att.request_digest, &stored_digest) {
                let err = RemoteApprovalError::DigestMismatch;
                self.audit_refusal(
                    Some(envelope.approval_id),
                    Some(approval_kind),
                    err.code(),
                    Some(&envelope.signer_device_id),
                    Some(&target_device_id),
                )
                .await;
                return Err(err);
            }
            if att.approval_id != envelope.approval_id
                || att.signer_device_id != envelope.signer_device_id
                || att.interpreter_approved != envelope.interpreter_approved
                || att.ttl != envelope.ttl
            {
                let err = RemoteApprovalError::InvalidRequest(
                    "inner RemoteAttestation fields do not match signed envelope".to_owned(),
                );
                self.audit_refusal(
                    Some(envelope.approval_id),
                    Some(approval_kind),
                    err.code(),
                    Some(&envelope.signer_device_id),
                    Some(&target_device_id),
                )
                .await;
                return Err(err);
            }
        }

        // 9. Strict Ed25519 signature verification over canonical envelope preimage.
        let verifying_key = match VerifyingKey::from_bytes(&signer_pub) {
            Ok(key) => key,
            Err(_) => {
                let err = RemoteApprovalError::SignatureInvalid;
                self.audit_refusal(
                    Some(envelope.approval_id),
                    Some(approval_kind),
                    err.code(),
                    Some(&envelope.signer_device_id),
                    Some(&target_device_id),
                )
                .await;
                return Err(err);
            }
        };
        let preimage = envelope.preimage()?;
        if verifying_key.verify_strict(&preimage, &signature).is_err() {
            let err = RemoteApprovalError::SignatureInvalid;
            self.audit_refusal(
                Some(envelope.approval_id),
                Some(approval_kind),
                err.code(),
                Some(&envelope.signer_device_id),
                Some(&target_device_id),
            )
            .await;
            return Err(err);
        }

        // 10. Atomically claim the pending entry as in-flight (first valid decision wins without
        //     permanently poisoning `decided` if the broker rejects with a recoverable error such
        //     as `InvalidTtl` or `InterpreterRefused`).
        let claimed = {
            let mut inner = self.inner.lock();
            if inner.decided.contains_key(&envelope.approval_id)
                || inner.in_flight.contains(&envelope.approval_id)
            {
                Err(RemoteApprovalError::AlreadyDecided)
            } else if inner.consumed_nonces.contains_key(&envelope_nonce) {
                Err(RemoteApprovalError::NonceReplayed)
            } else {
                match inner.pending.remove(&envelope.approval_id) {
                    Some(entry) => {
                        inner
                            .consumed_nonces
                            .insert(envelope_nonce, entry.expires_at);
                        inner.in_flight.insert(envelope.approval_id);
                        Ok(entry)
                    }
                    None => Err(RemoteApprovalError::NotFound),
                }
            }
        };

        let entry = match claimed {
            Ok(entry) => entry,
            Err(err) => {
                self.audit_refusal(
                    Some(envelope.approval_id),
                    Some(approval_kind),
                    err.code(),
                    Some(&envelope.signer_device_id),
                    Some(&target_device_id),
                )
                .await;
                return Err(err);
            }
        };

        // 11. Resolve against the underlying broker or browser waiter inside a detached spawned
        //     task so HTTP client disconnect or handler timeout CANNOT cancel the future mid-call
        //     and permanently strand `envelope.approval_id` in `inner.in_flight`.
        let service = self.clone();
        let envelope_owned = envelope.clone();
        let target_device_id_owned = target_device_id.clone();
        let broker_owned = broker.clone();
        let resolution = tokio::spawn(ferryx_foundation::task::boxed(async move {
            let finish_decided = |this: &RemoteApprovalService| {
                let mut inner = this.inner.lock();
                inner.in_flight.remove(&envelope_owned.approval_id);
                inner.decided.insert(
                    envelope_owned.approval_id,
                    DecidedEntry {
                        winner_signer_device_id: envelope_owned.signer_device_id.clone(),
                        winner_nonce: envelope_nonce,
                        decision: envelope_owned.decision,
                        decided_at: now,
                    },
                );
            };
            let restore_pending_with_fresh_nonce =
                |this: &RemoteApprovalService, mut restored: PendingEntry| {
                    let current_now = this.now_secs();
                    let mut inner = this.inner.lock();
                    inner.in_flight.remove(&envelope_owned.approval_id);
                    if current_now < restored.expires_at {
                        let fresh_nonce = random_nonce_32();
                        restored.nonce = fresh_nonce;
                        restored.offer.nonce_b64 = BASE64.encode(fresh_nonce);
                        inner.pending.insert(envelope_owned.approval_id, restored);
                    }
                };

            let presence_method = match &entry.kind {
                PendingBackend::Vault { principal, item_id } => {
                    let principal = principal.clone();
                    let item_id = item_id.clone();
                    let Some(live_broker) = broker_owned.clone() else {
                        restore_pending_with_fresh_nonce(&service, entry);
                        let err = RemoteApprovalError::BrokerUnavailable;
                        service
                            .audit_refusal(
                                Some(envelope_owned.approval_id),
                                Some(RemoteApprovalKind::Vault),
                                err.code(),
                                Some(&envelope_owned.signer_device_id),
                                Some(&target_device_id_owned),
                            )
                            .await;
                        return Err(err);
                    };
                    match envelope_owned.decision {
                        RemoteApprovalDecisionKind::Approve => {
                            let att = envelope_owned
                                .vault_attestation
                                .clone()
                                .expect("vault_attestation verified above");
                            let approval_id = envelope_owned.approval_id;
                            let broker_call = Arc::clone(&live_broker);
                            let runtime = tokio::runtime::Handle::current();
                            let join_res = ferryx_foundation::task::spawn_blocking(move || {
                                runtime.block_on(async move {
                                    broker_call
                                        .owner_decide_attested(approval_id, stored_digest, &att)
                                        .await
                                })
                            })
                            .await;
                            let res = match join_res {
                                Ok(inner_res) => inner_res,
                                Err(_) => {
                                    restore_pending_with_fresh_nonce(&service, entry);
                                    return Err(RemoteApprovalError::BrokerUnavailable);
                                }
                            };
                            if let Err(broker_err) = res {
                                let mapped = map_broker_decide_error(&broker_err);
                                if matches!(
                                    mapped,
                                    RemoteApprovalError::InvalidTtl
                                        | RemoteApprovalError::InterpreterRefused
                                        | RemoteApprovalError::BrokerUnavailable
                                ) {
                                    restore_pending_with_fresh_nonce(&service, entry);
                                } else {
                                    finish_decided(&service);
                                }
                                service
                                    .audit_refusal(
                                        Some(envelope_owned.approval_id),
                                        Some(RemoteApprovalKind::Vault),
                                        mapped.code(),
                                        Some(&envelope_owned.signer_device_id),
                                        Some(&target_device_id_owned),
                                    )
                                    .await;
                                return Err(mapped);
                            }
                            finish_decided(&service);
                            service
                                .audit_resolution(
                                    Some(live_broker),
                                    envelope_owned.approval_id,
                                    RemoteApprovalKind::Vault,
                                    RemoteApprovalDecisionKind::Approve,
                                    principal,
                                    item_id,
                                    "remote_approval".to_owned(),
                                    envelope_owned.signer_device_id.clone(),
                                    target_device_id_owned.clone(),
                                )
                                .await;
                            Some("remote_attested".to_owned())
                        }
                        RemoteApprovalDecisionKind::Deny => {
                            // Deny requires NO local OS presence. `Broker::owner_decide(..., false, ...)`
                            // returns `Err(BrokerError::Rejected { timeout: false })` on a successful deny.
                            let approval_id = envelope_owned.approval_id;
                            let broker_call = Arc::clone(&live_broker);
                            let runtime = tokio::runtime::Handle::current();
                            let join_res = ferryx_foundation::task::spawn_blocking(move || {
                                runtime.block_on(async move {
                                    broker_call
                                        .owner_decide(approval_id, false, None, false)
                                        .await
                                })
                            })
                            .await;
                            let res = match join_res {
                                Ok(inner_res) => inner_res,
                                Err(_) => {
                                    restore_pending_with_fresh_nonce(&service, entry);
                                    return Err(RemoteApprovalError::BrokerUnavailable);
                                }
                            };
                            match res {
                                Ok(()) | Err(BrokerError::Rejected { timeout: false }) => {
                                    finish_decided(&service);
                                }
                                Err(other) => {
                                    let mapped = map_broker_decide_error(&other);
                                    if matches!(mapped, RemoteApprovalError::BrokerUnavailable) {
                                        restore_pending_with_fresh_nonce(&service, entry);
                                    } else {
                                        finish_decided(&service);
                                    }
                                    service
                                        .audit_refusal(
                                            Some(envelope_owned.approval_id),
                                            Some(RemoteApprovalKind::Vault),
                                            mapped.code(),
                                            Some(&envelope_owned.signer_device_id),
                                            Some(&target_device_id_owned),
                                        )
                                        .await;
                                    return Err(mapped);
                                }
                            }
                            service
                                .audit_resolution(
                                    Some(live_broker),
                                    envelope_owned.approval_id,
                                    RemoteApprovalKind::Vault,
                                    RemoteApprovalDecisionKind::Deny,
                                    principal,
                                    item_id,
                                    "remote_approval".to_owned(),
                                    envelope_owned.signer_device_id.clone(),
                                    target_device_id_owned.clone(),
                                )
                                .await;
                            None
                        }
                    }
                }
                PendingBackend::Browser { .. } => {
                    finish_decided(&service);
                    let PendingBackend::Browser {
                        tool,
                        principal,
                        reply,
                    } = entry.kind
                    else {
                        unreachable!("matched PendingBackend::Browser above");
                    };
                    let (browser_decision, presence_method) = match envelope_owned.decision {
                        RemoteApprovalDecisionKind::Approve => (
                            RemoteBrowserApprovalDecision::Approved,
                            Some("remote_attested".to_owned()),
                        ),
                        RemoteApprovalDecisionKind::Deny => (
                            RemoteBrowserApprovalDecision::Denied {
                                code: crate::browser::agent::BROWSER_FORBIDDEN.to_owned(),
                                message: format!("approval request for {tool} was denied remotely"),
                            },
                            None,
                        ),
                    };
                    let _ = reply.send(browser_decision);
                    service
                        .audit_resolution(
                            broker_owned,
                            envelope_owned.approval_id,
                            RemoteApprovalKind::Browser,
                            envelope_owned.decision,
                            principal,
                            None,
                            format!("browser:{tool}"),
                            envelope_owned.signer_device_id.clone(),
                            target_device_id_owned.clone(),
                        )
                        .await;
                    presence_method
                }
            };

            // 12. Close cards on all other machines.
            service.publish_resolved(envelope_owned.approval_id, target_device_id_owned);

            Ok(RemoteApprovalDecisionResponse {
                ok: true,
                approval_id: envelope_owned.approval_id,
                decision: envelope_owned.decision,
                resolved_by_device_id: envelope_owned.signer_device_id,
                presence_method,
            })
        }))
        .await;

        resolution.map_err(|_| RemoteApprovalError::BrokerUnavailable)?
    }

    async fn has_online_app_peers(&self) -> bool {
        if let Some(override_val) = self.inner.lock().online_app_peers_override {
            return override_val;
        }
        if let Some(events) = self.machine_events.read().clone() {
            if *events.subscription_count().borrow() > 0 {
                return true;
            }
        }
        if self.offered_tx.receiver_count() > 0 {
            return true;
        }
        let service = self.paired_hosts.read().clone();
        if let Some(service) = service {
            if let Ok(hosts) = service.list().await {
                if hosts.iter().any(|host| {
                    host.grant_scope == GrantScope::Machine
                        && host.online
                        && host.unavailable_reason.is_none()
                }) {
                    return true;
                }
            }
        }
        false
    }

    // ---- Approving desktop machine side ----

    /// Handles `remoteApprovalOffered` and `remoteApprovalResolved` frames delivered by a paired
    /// host's `/api/v1/events` stream (`PairedFleetWatcher`).
    pub fn handle_peer_event(&self, host_id: &str, event_type: &str, payload: Value) {
        match event_type {
            REMOTE_APPROVAL_OFFERED_EVENT => {
                let Ok(mut offer) = serde_json::from_value::<RemoteApprovalOffer>(payload) else {
                    return;
                };
                if is_local_only_action(&offer.operation) {
                    return;
                }
                let now = self.now_secs();
                if now >= offer.expires_at {
                    return;
                }
                offer.target_host_id = Some(host_id.to_owned());
                let should_emit = {
                    let mut inner = self.inner.lock();
                    if inner.dismissed_remote_ids.contains_key(&offer.approval_id) {
                        false
                    } else {
                        inner
                            .cached_remote_offers
                            .insert(offer.approval_id, offer.clone());
                        true
                    }
                };
                if should_emit {
                    if let Some(sink) = self.desktop_event_sink.read().clone() {
                        if let Ok(val) = serde_json::to_value(&offer) {
                            sink(REMOTE_APPROVAL_OFFERED_EVENT, val);
                        }
                    }
                }
            }
            REMOTE_APPROVAL_RESOLVED_EVENT => {
                let Ok(resolved) = serde_json::from_value::<RemoteApprovalResolvedEvent>(payload)
                else {
                    return;
                };
                {
                    let mut inner = self.inner.lock();
                    inner.cached_remote_offers.remove(&resolved.approval_id);
                    inner
                        .dismissed_remote_ids
                        .insert(resolved.approval_id, self.now_secs());
                }
                if let Some(sink) = self.desktop_event_sink.read().clone() {
                    if let Ok(val) = serde_json::to_value(&resolved) {
                        sink(REMOTE_APPROVAL_RESOLVED_EVENT, val);
                    }
                }
            }
            _ => {}
        }
    }

    /// Aggregates pending remote approval offers across online Machine-scoped paired hosts plus
    /// any live offers received over `/api/v1/events`.
    pub async fn list_remote_offers_from_peers(
        &self,
        paired_hosts: Option<&PairedHostService>,
    ) -> Vec<RemoteApprovalOffer> {
        let now = self.now_secs();
        let mut stale_resolutions = Vec::new();

        if let Some(service) = paired_hosts {
            if let Ok(hosts) = service.list().await {
                for host in hosts.into_iter().filter(|h| {
                    h.grant_scope == GrantScope::Machine
                        && h.online
                        && h.unavailable_reason.is_none()
                }) {
                    let reply = paired_host_client::host_secure_request_with(
                        service,
                        &host.host_id,
                        "GET",
                        "/api/v1/vault/approvals/pending",
                        None,
                        REMOTE_APPROVAL_LIST_MAX_BYTES,
                        paired_host_client::RequestOptions {
                            retry: true,
                            timeout: REMOTE_APPROVAL_LIST_TIMEOUT,
                        },
                    )
                    .await;
                    let Ok(resp) = reply else {
                        continue;
                    };
                    if !(200..300).contains(&resp.status) {
                        continue;
                    }
                    let Ok(fetched) = parse_pending_approvals_reply(&resp.body) else {
                        continue;
                    };
                    let live_ids: HashSet<Uuid> =
                        fetched.iter().map(|offer| offer.approval_id).collect();
                    let mut inner = self.inner.lock();
                    // Close any previously cached offer from this host that is no longer pending.
                    let vanished: Vec<(Uuid, String)> = inner
                        .cached_remote_offers
                        .iter()
                        .filter_map(|(id, cached)| {
                            (cached.target_host_id.as_deref() == Some(host.host_id.as_str())
                                && !live_ids.contains(id))
                            .then_some((*id, cached.target_device_id.clone()))
                        })
                        .collect();
                    for (id, device_id) in vanished {
                        inner.cached_remote_offers.remove(&id);
                        inner.dismissed_remote_ids.insert(id, now);
                        stale_resolutions.push((id, device_id));
                    }
                    for mut offer in fetched {
                        if is_local_only_action(&offer.operation)
                            || now >= offer.expires_at
                            || inner.dismissed_remote_ids.contains_key(&offer.approval_id)
                        {
                            continue;
                        }
                        offer.target_host_id = Some(host.host_id.clone());
                        inner.cached_remote_offers.insert(offer.approval_id, offer);
                    }
                }
            }
        }

        let offers = {
            let mut inner = self.inner.lock();
            inner
                .cached_remote_offers
                .retain(|_, offer| now < offer.expires_at);
            let mut list: Vec<RemoteApprovalOffer> =
                inner.cached_remote_offers.values().cloned().collect();
            list.sort_by_key(|offer| (offer.expires_at, offer.approval_id));
            list
        };

        for (id, device_id) in stale_resolutions {
            if let Some(sink) = self.desktop_event_sink.read().clone() {
                if let Ok(val) = serde_json::to_value(RemoteApprovalResolvedEvent {
                    approval_id: id,
                    target_device_id: device_id,
                }) {
                    sink(REMOTE_APPROVAL_RESOLVED_EVENT, val);
                }
            }
        }
        offers
    }

    /// Approves or denies a remote approval offer on behalf of the user sitting at this desktop
    /// machine.
    ///
    /// - **Approve**: runs local OS presence (`vault.presence().confirm(...)`), signs the
    ///   decision envelope (plus `RemoteAttestation` for vault approvals) with this machine's
    ///   vault Ed25519 key, and delivers it to the target over `paired_host_client::host_secure_request`.
    /// - **Deny**: skips OS presence completely, signs a Deny envelope, and delivers it to the target.
    pub async fn decide_remote_offer(
        &self,
        vault: &VaultBrokerSlot,
        paired_hosts: Option<&PairedHostService>,
        input: DecideRemoteApprovalInput,
    ) -> Result<RemoteApprovalDecisionResponse, RemoteApprovalError> {
        // Never trust a caller-supplied `input.offer` (prevents local OS presence prompt spoofing);
        // always load the authenticated offer from `cached_remote_offers`, refreshing from paired
        // hosts if absent.
        let mut offer = self
            .inner
            .lock()
            .cached_remote_offers
            .get(&input.approval_id)
            .cloned();
        if offer.is_none() && paired_hosts.is_some() {
            let _ = self.list_remote_offers_from_peers(paired_hosts).await;
            offer = self
                .inner
                .lock()
                .cached_remote_offers
                .get(&input.approval_id)
                .cloned();
        }
        let offer = offer.ok_or(RemoteApprovalError::NotFound)?;
        if offer.approval_id != input.approval_id {
            return Err(RemoteApprovalError::InvalidRequest(
                "offer approvalId does not match input approvalId".to_owned(),
            ));
        }
        ensure_remote_eligible_action(&offer.operation)?;
        let now = self.now_secs();
        if now >= offer.expires_at {
            self.dismiss_cached_offer(offer.approval_id, &offer.target_device_id);
            return Err(RemoteApprovalError::Expired);
        }

        if input.approve && offer.interpreter_requested && !input.interpreter_approved {
            return Err(RemoteApprovalError::InterpreterRefused);
        }

        // Load local signing identity off the executor thread.
        let identity = vault
            .load_identity_async()
            .await
            .map_err(|_| RemoteApprovalError::BrokerUnavailable)?;
        if identity.device_id().to_string() == offer.target_device_id {
            return Err(RemoteApprovalError::SelfSigned);
        }
        if input.approve {
            // Approve ALWAYS runs OS presence on the approving machine.
            let presence = vault.presence();
            let prompt_reason = format!(
                "approve remote request on {} for {}",
                offer.target_machine_name, offer.item_title
            );
            let confirmed = ferryx_foundation::task::spawn_blocking(move || {
                presence.confirm(&prompt_reason, DEFAULT_PRESENCE_TIMEOUT)
            })
            .await
            .map_err(|_| {
                RemoteApprovalError::PresenceDenied("presence worker failed".to_owned())
            })?;
            if let Err(err) = confirmed {
                return Err(map_presence_error(err));
            }
        }
        // Deny deliberately skips OS presence!

        let envelope = if input.approve {
            RemoteApprovalDecisionEnvelope::sign_approve(
                &identity,
                &offer,
                input.interpreter_approved,
                input.ttl_secs,
                now,
            )?
        } else {
            RemoteApprovalDecisionEnvelope::sign_deny(&identity, &offer, now)?
        };

        let service = paired_hosts
            .ok_or_else(|| RemoteApprovalError::Transport("paired hosts unavailable".to_owned()))?;
        let target_host_id = offer
            .target_host_id
            .as_deref()
            .unwrap_or(&input.target_host_id);
        let body = serde_json::to_vec(&envelope)
            .map_err(|error| RemoteApprovalError::InvalidRequest(error.to_string()))?;
        let path = format!("/api/v1/vault/approvals/{}/decide", offer.approval_id);
        let response = paired_host_client::host_secure_request_with(
            service,
            target_host_id,
            "POST",
            &path,
            Some(&body),
            REMOTE_APPROVAL_BODY_MAX_BYTES,
            paired_host_client::RequestOptions {
                retry: false,
                timeout: REMOTE_APPROVAL_DECIDE_TIMEOUT,
            },
        )
        .await
        .map_err(|err| RemoteApprovalError::Transport(err.code))?;

        if (200..300).contains(&response.status) {
            let parsed: RemoteApprovalDecisionResponse = serde_json::from_slice(&response.body)
                .map_err(|error| RemoteApprovalError::InvalidRequest(error.to_string()))?;
            self.dismiss_cached_offer(offer.approval_id, &offer.target_device_id);
            return Ok(parsed);
        }

        let error_code = serde_json::from_slice::<Value>(&response.body)
            .ok()
            .and_then(|v| {
                v.get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| format!("HTTP_{}", response.status));
        if matches!(
            error_code.as_str(),
            APPROVAL_ALREADY_DECIDED | APPROVAL_EXPIRED | APPROVAL_NOT_FOUND
        ) {
            self.dismiss_cached_offer(offer.approval_id, &offer.target_device_id);
        } else if matches!(
            error_code.as_str(),
            APPROVAL_INVALID_TTL | APPROVAL_INTERPRETER_REFUSED | APPROVAL_NONCE_REPLAYED
        ) {
            // The target consumed the previous nonce and rotated a fresh one; evict the stale
            // cached offer without marking it dismissed so a retry fetches the fresh nonce.
            self.inner
                .lock()
                .cached_remote_offers
                .remove(&offer.approval_id);
        }
        Err(remote_error_from_code(&error_code))
    }

    fn dismiss_cached_offer(&self, approval_id: Uuid, target_device_id: &str) {
        let now = self.now_secs();
        {
            let mut inner = self.inner.lock();
            inner.cached_remote_offers.remove(&approval_id);
            inner.dismissed_remote_ids.insert(approval_id, now);
        }
        if let Some(sink) = self.desktop_event_sink.read().clone() {
            if let Ok(val) = serde_json::to_value(RemoteApprovalResolvedEvent {
                approval_id,
                target_device_id: target_device_id.to_owned(),
            }) {
                sink(REMOTE_APPROVAL_RESOLVED_EVENT, val);
            }
        }
    }
}

impl RemoteBrowserApprovalHook for RemoteApprovalService {
    fn authorize<'a>(
        &'a self,
        request: RemoteBrowserApprovalRequest,
    ) -> Pin<Box<dyn Future<Output = RemoteBrowserApprovalDecision> + Send + 'a>> {
        Box::pin(async move {
            if is_local_only_action(&request.tool) {
                self.audit_refusal(
                    None,
                    Some(RemoteApprovalKind::Browser),
                    APPROVAL_ACTION_LOCAL_ONLY,
                    None,
                    self.resolve_target_device_id().await.as_deref(),
                )
                .await;
                return RemoteBrowserApprovalDecision::Denied {
                    code: APPROVAL_ACTION_LOCAL_ONLY.to_owned(),
                    message: format!("{} stays local-only", request.tool),
                };
            }

            if !self.has_online_app_peers().await {
                return RemoteBrowserApprovalDecision::NeedsApp {
                    message: format!(
                        "{} requires interactive user approval and no online same-account Ferryx app is available",
                        request.tool
                    ),
                };
            }

            let Some(target_device_id) = self.resolve_target_device_id().await else {
                return RemoteBrowserApprovalDecision::NeedsApp {
                    message: format!(
                        "{} requires an initialized vault identity to verify remote approval",
                        request.tool
                    ),
                };
            };
            let target_machine_name = self.resolve_target_machine_name().await;
            let approval_id = Uuid::new_v4();
            let digest = browser_approval_request_digest(approval_id, &request);
            let nonce = random_nonce_32();
            let now = self.now_secs();
            let expires_at = now.saturating_add(REMOTE_APPROVAL_TTL_SECS);
            let offer = build_browser_offer(
                approval_id,
                &request,
                &target_device_id,
                &target_machine_name,
                &digest,
                &nonce,
                expires_at,
            );
            let (tx, rx) = oneshot::channel();
            let timeout = self.inner.lock().approval_timeout;
            let principal = request
                .controller
                .as_ref()
                .map(|c| c.controller_id.clone())
                .unwrap_or_else(|| format!("device:{}", request.device_id));

            {
                let mut inner = self.inner.lock();
                inner.pending.insert(
                    approval_id,
                    PendingEntry {
                        offer: offer.clone(),
                        request_digest: digest,
                        nonce,
                        expires_at,
                        kind: PendingBackend::Browser {
                            tool: request.tool.clone(),
                            principal,
                            reply: tx,
                        },
                    },
                );
            }

            self.publish_offered(&offer);

            match tokio::time::timeout(timeout, rx).await {
                Ok(Ok(decision)) => decision,
                Ok(Err(_)) => {
                    self.inner.lock().pending.remove(&approval_id);
                    self.publish_resolved(approval_id, target_device_id);
                    RemoteBrowserApprovalDecision::Denied {
                        code: crate::browser::agent::BROWSER_FORBIDDEN.to_owned(),
                        message: format!("approval request for {} was cancelled", request.tool),
                    }
                }
                Err(_) => {
                    self.inner.lock().pending.remove(&approval_id);
                    self.publish_resolved(approval_id, target_device_id.clone());
                    self.audit_refusal(
                        Some(approval_id),
                        Some(RemoteApprovalKind::Browser),
                        APPROVAL_EXPIRED,
                        None,
                        Some(&target_device_id),
                    )
                    .await;
                    RemoteBrowserApprovalDecision::Denied {
                        code: APPROVAL_EXPIRED.to_owned(),
                        message: format!("approval request for {} expired", request.tool),
                    }
                }
            }
        })
    }
}

impl ferryx_vault::broker_host::RemoteApprovalBrokerHook for RemoteApprovalService {
    fn sync_broker_approvals<'a>(
        &'a self,
        broker: &'a Arc<Broker>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(RemoteApprovalService::sync_broker_approvals(self, broker))
    }

    fn clear_vault_approvals(&self) {
        RemoteApprovalService::clear_vault_approvals(self);
    }
}

/// Dispatches `remote_approvals.list` and `remote_approvals.decide` from `VaultOwnerV1` on the
/// approving desktop machine. Returns `None` for every other method.
pub async fn try_dispatch_owner_op(
    service: &RemoteApprovalService,
    vault: &VaultBrokerSlot,
    op: &Value,
    paired_hosts: Option<&PairedHostService>,
) -> Option<OwnerResult> {
    let method = op.get("method").and_then(Value::as_str)?;
    let params = op.get("params").cloned().unwrap_or_else(|| json!({}));
    match method {
        "remote_approvals.list" => {
            let offers = service.list_remote_offers_from_peers(paired_hosts).await;
            Some(serde_json::to_value(offers).map_err(|error| {
                OwnerError::Ipc(IpcError::internal(format!(
                    "failed to serialize remote approvals: {error}"
                )))
            }))
        }
        "remote_approvals.decide" => {
            let input: DecideRemoteApprovalInput = match serde_json::from_value(params) {
                Ok(input) => input,
                Err(error) => {
                    return Some(Err(OwnerError::Ipc(IpcError::new(
                        IpcErrorCode::from_code_str(APPROVAL_INVALID_REQUEST),
                        format!("invalid remote_approvals.decide params: {error}"),
                    ))));
                }
            };
            let outcome = service
                .decide_remote_offer(vault, paired_hosts, input)
                .await
                .map_err(OwnerError::from);
            Some(outcome.and_then(|resp| {
                serde_json::to_value(resp).map_err(|error| {
                    OwnerError::Ipc(IpcError::internal(format!(
                        "failed to serialize remote approval response: {error}"
                    )))
                })
            }))
        }
        _ => None,
    }
}

fn build_vault_offer(
    info: &ApprovalInfo,
    item_titles: &HashMap<String, String>,
    target_device_id: &str,
    target_machine_name: &str,
    digest: &[u8; 32],
    nonce: &[u8; 32],
    expires_at: u64,
) -> RemoteApprovalOffer {
    let mut interpreter_requested = false;
    let mut origin = None;
    let mut reason = None;
    let mut program_path = None;
    let mut program_sha256 = None;
    let mut argv = None;

    let (item_title, operation, use_summary) = match &info.kind {
        ApprovalKind::RegisterAgent { name } => (
            format!("Agent: {name}"),
            "vault.register_agent".to_owned(),
            format!("Register agent {name} with this vault."),
        ),
        ApprovalKind::ListItems => (
            "Vault items".to_owned(),
            "vault.list_items".to_owned(),
            "List the items in this vault.".to_owned(),
        ),
        ApprovalKind::Lease {
            item_id,
            purpose,
            reason: req_reason,
        } => {
            reason = (!req_reason.is_empty()).then(|| req_reason.clone());
            let title = item_titles
                .get(&item_id.to_string())
                .cloned()
                .unwrap_or_else(|| item_id.to_string());
            let (op, summary) = match purpose {
                WirePurpose::Exec {
                    program_path: path,
                    interpreter,
                    argv_template,
                    ..
                } => {
                    interpreter_requested = *interpreter
                        || info
                            .exec_details
                            .as_ref()
                            .is_some_and(|details| details.interpreter_warning);
                    program_path = Some(path.clone());
                    program_sha256 = info
                        .exec_details
                        .as_ref()
                        .map(|details| details.program_sha256.clone());
                    let slots = info
                        .exec_details
                        .as_ref()
                        .map(|details| &details.argv_template)
                        .unwrap_or(argv_template);
                    if !slots.is_empty() {
                        argv = Some(
                            slots
                                .iter()
                                .map(|slot| match slot {
                                    ArgSlot::Literal(lit) => lit.clone(),
                                    ArgSlot::Param { name, .. } => format!("{{{name}}}"),
                                    _ => "{arg}".to_owned(),
                                })
                                .collect(),
                        );
                    }
                    (
                        "vault.exec".to_owned(),
                        format!("Run pinned program {path}."),
                    )
                }
                WirePurpose::Http {
                    host_allow,
                    header_name,
                } => (
                    "vault.http".to_owned(),
                    format!(
                        "Send secret in {header_name} header to {}.",
                        if host_allow.is_empty() {
                            "allowed host".to_owned()
                        } else {
                            host_allow.join(", ")
                        }
                    ),
                ),
                WirePurpose::BrowserFill { origin: fill_orig } => {
                    origin = Some(fill_orig.clone());
                    (
                        "vault.browser_fill".to_owned(),
                        format!("Fill saved login on {fill_orig}."),
                    )
                }
                WirePurpose::SshAskpass { host } => (
                    "vault.ssh_askpass".to_owned(),
                    format!("Answer SSH password prompt for {host}."),
                ),
            };
            (title, op, summary)
        }
        ApprovalKind::Need(need) => {
            if !need.reason.is_empty() {
                reason = Some(need.reason.clone());
            }
            if let Some(need_origin) = &need.origin {
                origin = Some(need_origin.clone());
            }
            (
                need.title.clone(),
                "vault.need".to_owned(),
                format!("Register needed secret `{}`.", need.title),
            )
        }
    };

    RemoteApprovalOffer {
        approval_id: info.id,
        kind: RemoteApprovalKind::Vault,
        target_device_id: target_device_id.to_owned(),
        target_machine_name: target_machine_name.to_owned(),
        target_host_id: None,
        agent_label: info.principal.clone(),
        item_title,
        operation,
        use_summary,
        request_digest_b64: BASE64.encode(digest),
        nonce_b64: BASE64.encode(nonce),
        expires_at,
        interpreter_requested,
        requested_ttl: (info.requested_ttl > 0).then_some(info.requested_ttl),
        origin,
        reason,
        program_path,
        program_sha256,
        argv,
    }
}

fn build_browser_offer(
    approval_id: Uuid,
    request: &RemoteBrowserApprovalRequest,
    target_device_id: &str,
    target_machine_name: &str,
    digest: &[u8; 32],
    nonce: &[u8; 32],
    expires_at: u64,
) -> RemoteApprovalOffer {
    let agent_label = request
        .controller
        .as_ref()
        .map(|c| c.label.trim())
        .filter(|label| !label.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("device:{}", request.device_id));
    let origin = request.target_origin.clone();
    let item_title = match origin.as_deref() {
        Some(orig) if !orig.is_empty() => format!("{} on {orig}", request.tool),
        _ => request.tool.clone(),
    };
    let use_summary = describe_browser_use(&request.tool, origin.as_deref());
    RemoteApprovalOffer {
        approval_id,
        kind: RemoteApprovalKind::Browser,
        target_device_id: target_device_id.to_owned(),
        target_machine_name: target_machine_name.to_owned(),
        target_host_id: None,
        agent_label,
        item_title,
        operation: format!("browser.{}", request.tool),
        use_summary,
        request_digest_b64: BASE64.encode(digest),
        nonce_b64: BASE64.encode(nonce),
        expires_at,
        interpreter_requested: false,
        requested_ttl: None,
        origin,
        reason: None,
        program_path: None,
        program_sha256: None,
        argv: None,
    }
}

fn describe_browser_use(tool: &str, origin: Option<&str>) -> String {
    let target = origin.filter(|o| !o.is_empty()).unwrap_or("the active tab");
    match tool {
        "cookies" | "browser_cookies" => format!("Access browser cookies on {target}."),
        "storage" | "browser_storage" => format!("Access browser storage on {target}."),
        "state_export" | "browser_state_export" => {
            format!("Export browser session state from {target}.")
        }
        "state_import" | "browser_state_import" => {
            format!("Import browser session state into {target}.")
        }
        "upload" | "browser_upload" => format!("Upload a file to {target}."),
        "vault" | "browser_vault" => format!("Use a vault credential on {target}."),
        other => format!("Perform browser operation `{other}` on {target}."),
    }
}

fn parse_pending_approvals_reply(bytes: &[u8]) -> Result<Vec<RemoteApprovalOffer>, ()> {
    #[derive(Deserialize)]
    struct Envelope {
        approvals: Vec<RemoteApprovalOffer>,
    }
    if let Ok(env) = serde_json::from_slice::<Envelope>(bytes) {
        return Ok(env.approvals);
    }
    serde_json::from_slice::<Vec<RemoteApprovalOffer>>(bytes).map_err(|_| ())
}

fn map_broker_decide_error(error: &BrokerError) -> RemoteApprovalError {
    match error {
        BrokerError::BadRequest(_) => RemoteApprovalError::AlreadyDecided,
        BrokerError::Denied => RemoteApprovalError::DigestMismatch,
        BrokerError::Unauthorized => RemoteApprovalError::SignerRevoked,
        BrokerError::InterpreterRefused => RemoteApprovalError::InterpreterRefused,
        BrokerError::Lease(_) => RemoteApprovalError::InvalidTtl,
        BrokerError::Stopped | BrokerError::Busy => RemoteApprovalError::BrokerUnavailable,
        other => RemoteApprovalError::InvalidRequest(other.to_string()),
    }
}

fn map_presence_error(error: PresenceError) -> RemoteApprovalError {
    RemoteApprovalError::PresenceDenied(error.to_string())
}

fn remote_error_from_code(code: &str) -> RemoteApprovalError {
    match code {
        APPROVAL_NONCE_REPLAYED => RemoteApprovalError::NonceReplayed,
        APPROVAL_WRONG_TARGET => RemoteApprovalError::WrongTarget,
        APPROVAL_DIGEST_MISMATCH => RemoteApprovalError::DigestMismatch,
        APPROVAL_SIGNER_REVOKED => RemoteApprovalError::SignerRevoked,
        APPROVAL_EXPIRED => RemoteApprovalError::Expired,
        APPROVAL_SELF_SIGNED => RemoteApprovalError::SelfSigned,
        APPROVAL_ALREADY_DECIDED => RemoteApprovalError::AlreadyDecided,
        APPROVAL_ACTION_LOCAL_ONLY => RemoteApprovalError::ActionLocalOnly("local_only".to_owned()),
        APPROVAL_FORBIDDEN_TRANSPORT => RemoteApprovalError::ForbiddenTransport,
        APPROVAL_SIGNATURE_INVALID => RemoteApprovalError::SignatureInvalid,
        APPROVAL_NOT_FOUND => RemoteApprovalError::NotFound,
        APPROVAL_INTERPRETER_REFUSED => RemoteApprovalError::InterpreterRefused,
        APPROVAL_INVALID_TTL => RemoteApprovalError::InvalidTtl,
        APPROVAL_PRESENCE_DENIED => RemoteApprovalError::PresenceDenied("denied".to_owned()),
        "BROKER_UNAVAILABLE" => RemoteApprovalError::BrokerUnavailable,
        other => RemoteApprovalError::Transport(other.to_owned()),
    }
}

fn random_nonce_32() -> [u8; 32] {
    let mut nonce = [0_u8; 32];
    OsRng.fill_bytes(&mut nonce);
    nonce
}

fn decode_32_b64(encoded: &str, field: &str) -> Result<[u8; 32], RemoteApprovalError> {
    let raw = BASE64
        .decode(encoded)
        .map_err(|_| RemoteApprovalError::InvalidRequest(format!("invalid base64 in {field}")))?;
    <[u8; 32]>::try_from(raw.as_slice()).map_err(|_| {
        RemoteApprovalError::InvalidRequest(format!("{field} must decode to 32 bytes"))
    })
}

fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn prune_old_nonces(inner: &mut ServiceInner, now: u64) {
    // Only prune consumed nonces whose offer expiry passed over an hour ago; expiry alone
    // blocks any replay of those envelopes.
    let cutoff = now.saturating_sub(3600);
    if inner.consumed_nonces.len() > 2048 {
        inner
            .consumed_nonces
            .retain(|_, expires_at| *expires_at >= cutoff);
    }
    if inner.decided.len() > 2048 {
        inner.decided.retain(|_, entry| entry.decided_at >= cutoff);
    }
    if inner.dismissed_remote_ids.len() > 2048 {
        inner
            .dismissed_remote_ids
            .retain(|_, dismissed_at| *dismissed_at >= cutoff);
    }
}

fn system_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
