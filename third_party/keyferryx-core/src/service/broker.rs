//! Broker lifecycle, shared state, and the synchronous core used by both surfaces.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest as _, Sha256};
use tokio::sync::{oneshot, watch};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::audit::{Audit, AuditError, Event, Record, WriterGuard, WriterLock};
use crate::identity::{DeviceId, Identity, IdentityStore};
use crate::lease::{
    issue as issue_lease_token, open_anchored, sync_epoch_anchor, Lease, LeasePurpose,
    LeaseStateStore, LeaseStoreError, Purpose,
};
use crate::policy::{
    load_policy, Policy, PolicyEngine, PolicyError, PolicyIntegrityEvent, PolicyRequest,
};
use crate::presence::{Presence, PresenceError, PresenceMethod};
use crate::store::{ItemId, SecretString, Store, StoreError};

use super::protocol::{ApprovalInfo, ApprovalKind, ApprovalOutcome, LeaseGrant, WirePurpose};

/// Maximum time shutdown waits for in-flight requests.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// Default approval wait, overridden by [`BrokerConfig::approval_timeout`].
pub const DEFAULT_APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);
/// Default presence prompt timeout.
pub const DEFAULT_PRESENCE_TIMEOUT: Duration = Duration::from_secs(120);

/// Broker startup and ownership failures.
#[derive(Debug, thiserror::Error)]
pub enum BrokerError {
    #[error("another broker owns the writer lock")]
    Busy,
    #[error("broker has been shut down")]
    Stopped,
    #[error("bad agent request: {0}")]
    BadRequest(String),
    #[error("method is not available on this surface")]
    MethodNotAvailable,
    #[error("method is reserved for a later wave")]
    NotImplemented,
    #[error("method is unsupported by this broker")]
    Unsupported,
    #[error("access denied by policy")]
    Denied,
    #[error("approval rejected")]
    Rejected { timeout: bool },
    #[error("user presence failed: {0}")]
    Presence(PresenceError),
    #[error("identity failure: {0}")]
    Identity(crate::identity::IdentityError),
    #[error("store failure")]
    Store(StoreError),
    #[error("lease failure")]
    Lease(crate::lease::LeaseError),
    #[error("lease state failure: {0}")]
    LeaseState(LeaseStoreError),
    #[error("policy failure")]
    Policy(PolicyError),
    #[error("audit failure")]
    Audit(AuditError),
    #[error("transport failure: {0}")]
    Transport(String),
    #[error("internal serialization failure")]
    Json(serde_json::Error),
}

impl From<AuditError> for BrokerError {
    fn from(error: AuditError) -> Self {
        match error {
            AuditError::Busy => Self::Busy,
            other => Self::Audit(other),
        }
    }
}
impl From<crate::identity::IdentityError> for BrokerError {
    fn from(error: crate::identity::IdentityError) -> Self {
        Self::Identity(error)
    }
}
impl From<std::io::Error> for BrokerError {
    fn from(error: std::io::Error) -> Self {
        Self::Transport(error.to_string())
    }
}
impl From<StoreError> for BrokerError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}
impl From<LeaseStoreError> for BrokerError {
    fn from(error: LeaseStoreError) -> Self {
        Self::LeaseState(error)
    }
}
impl From<crate::lease::LeaseError> for BrokerError {
    fn from(error: crate::lease::LeaseError) -> Self {
        Self::Lease(error)
    }
}
impl From<PolicyError> for BrokerError {
    fn from(error: PolicyError) -> Self {
        Self::Policy(error)
    }
}
impl From<serde_json::Error> for BrokerError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

/// Configuration supplied by the host; timeouts are injectable for tests.
pub struct BrokerConfig {
    home: PathBuf,
    device_id: DeviceId,
    identity_store: Arc<dyn IdentityStore + Send + Sync>,
    approval_timeout: Duration,
    pub(crate) presence_timeout: Duration,
    machine_id: String,
}

impl BrokerConfig {
    /// Creates the minimum configuration required to start a broker.
    #[must_use]
    pub fn new(
        home: PathBuf,
        device_id: DeviceId,
        identity_store: Arc<dyn IdentityStore + Send + Sync>,
    ) -> Self {
        Self {
            home,
            device_id,
            identity_store,
            approval_timeout: DEFAULT_APPROVAL_TIMEOUT,
            presence_timeout: DEFAULT_PRESENCE_TIMEOUT,
            machine_id: machine_id(),
        }
    }

    /// Overrides how long an agent waits for an owner decision.
    #[must_use]
    pub const fn approval_timeout(mut self, timeout: Duration) -> Self {
        self.approval_timeout = timeout;
        self
    }

    /// Overrides how long an owner presence prompt may take.
    #[must_use]
    pub const fn presence_timeout(mut self, timeout: Duration) -> Self {
        self.presence_timeout = timeout;
        self
    }

    /// Overrides the machine id bound into leases.
    #[must_use]
    pub fn machine_id(mut self, machine_id: String) -> Self {
        self.machine_id = machine_id;
        self
    }
}

/// Machine identifier bound into every lease.
#[must_use]
pub fn machine_id() -> String {
    std::env::var("KEYFERRYX_MACHINE_ID").unwrap_or_else(|_| {
        std::fs::read_to_string("/etc/hostname")
            .map(|text| text.trim().to_owned())
            .unwrap_or_else(|_| "keyferryx-local".to_owned())
    })
}

pub(crate) struct PendingApproval {
    pub(crate) info: ApprovalInfo,
    pub(crate) context: Option<LeaseContext>,
    pub(crate) reply: oneshot::Sender<Result<ApprovalOutcome, BrokerError>>,
}

#[derive(Clone, Debug)]
pub(crate) struct LeaseContext {
    pub(crate) item_id: ItemId,
    pub(crate) principal: String,
    pub(crate) purpose: Purpose,
    pub(crate) max_uses: u32,
    pub(crate) ttl: Duration,
}

/// The live broker. One instance owns `broker.lock` for its whole lifetime.
pub struct Broker {
    writer: Mutex<Option<WriterGuard>>,
    pub(crate) home: PathBuf,
    pub(crate) identity: Identity,
    pub(crate) config: BrokerConfig,
    pub(crate) presence: Arc<dyn Presence>,
    audit: Mutex<Audit>,
    writer_epoch: u64,
    pub(crate) policy: Mutex<Policy>,
    pub(crate) policy_integrity: Option<PolicyIntegrityEvent>,
    pub(crate) approvals: Mutex<BTreeMap<Uuid, PendingApproval>>,
    transport_token: String,
    inflight: AtomicUsize,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
}

impl std::fmt::Debug for Broker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Broker")
            .field("home", &self.home)
            .field("writer_epoch", &self.writer_epoch)
            .finish_non_exhaustive()
    }
}

impl Broker {
    /// Acquires ownership, loads keys, policy, leases and audit, and starts serving.
    ///
    /// # Errors
    /// Returns [`BrokerError::Busy`] when another broker holds `broker.lock`.
    pub fn start(
        config: BrokerConfig,
        presence: Arc<dyn Presence>,
    ) -> Result<Arc<Self>, BrokerError> {
        let writer = WriterLock::acquire(&config.home)?;
        let writer_epoch = writer.epoch();
        let identity =
            crate::identity::load_for_broker(config.identity_store.as_ref(), config.device_id)?;
        let mut store = Self::open_store(&config.home, &identity)?;
        let leases = open_anchored(&config.home, &identity, &store)?;
        sync_epoch_anchor(&mut store, leases.state_epoch())?;
        let (policy, integrity) = load_policy(&store, identity.verifying_key());
        let audit = Audit::open(&config.home, &identity, audit_rotation_bytes())?;
        let mut token = [0_u8; 32];
        random_fill(&mut token)?;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let broker = Arc::new(Self {
            writer: Mutex::new(Some(writer)),
            home: config.home.clone(),
            identity,
            config,
            presence,
            audit: Mutex::new(audit),
            writer_epoch,
            policy: Mutex::new(policy),
            policy_integrity: integrity,
            approvals: Mutex::new(BTreeMap::new()),
            transport_token: hex::encode(token),
            inflight: AtomicUsize::new(0),
            shutdown_tx,
            shutdown_rx,
        });
        broker.record(Event::BrokerStarted, "broker", None, None, None, None)?;
        Ok(broker)
    }

    /// Drains in-flight requests, flushes state and releases the writer lock.
    ///
    /// # Errors
    /// Returns audit or lease-state failures encountered during the flush.
    pub async fn shutdown(self: &Arc<Self>) -> Result<(), BrokerError> {
        self.shutdown_tx.send_replace(true);
        let started = Instant::now();
        while self.inflight.load(Ordering::Acquire) > 0 && started.elapsed() < DRAIN_TIMEOUT {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.record(Event::BrokerStopped, "broker", None, None, None, None)?;
        {
            let mut store = Self::open_store(&self.home, &self.identity)?;
            let leases = open_anchored(&self.home, &self.identity, &store)?;
            sync_epoch_anchor(&mut store, leases.state_epoch())?;
        }
        let mut guard = self
            .writer
            .lock()
            .map_err(|_| BrokerError::Transport("writer lock mutex poisoned".to_owned()))?;
        drop(guard.take());
        Ok(())
    }

    /// True when shutdown has been signalled.
    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        *self.shutdown_rx.borrow()
    }

    /// Watch receiver used by the socket loops to stop accepting.
    #[must_use]
    pub fn shutdown_signal(&self) -> watch::Receiver<bool> {
        self.shutdown_rx.clone()
    }

    /// Epoch of this broker's writer lock acquisition.
    #[must_use]
    pub const fn writer_epoch(&self) -> u64 {
        self.writer_epoch
    }

    /// Broker home directory.
    #[must_use]
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Transport token clients present in `hello` on non-Unix hosts.
    #[must_use]
    pub fn transport_token(&self) -> &str {
        &self.transport_token
    }

    /// Number of approvals waiting for the owner.
    ///
    /// # Errors
    /// Returns an error if the approval map mutex is poisoned.
    pub fn pending_approvals(&self) -> Result<usize, BrokerError> {
        self.approvals
            .lock()
            .map(|approvals| approvals.len())
            .map_err(|_| BrokerError::Transport("approval mutex poisoned".to_owned()))
    }

    /// Device id of the loaded broker identity.
    #[must_use]
    pub fn device_id(&self) -> DeviceId {
        self.identity.device_id()
    }

    /// Counts one in-flight request; the guard decrements on drop.
    pub(crate) fn enter_request(&self) -> RequestGuard<'_> {
        self.inflight.fetch_add(1, Ordering::AcqRel);
        RequestGuard(self)
    }

    pub(crate) fn open_store<'a>(
        home: &'a Path,
        identity: &'a Identity,
    ) -> Result<Store<'a>, BrokerError> {
        Ok(Store::open(home, identity, &[identity.recipient()])?)
    }

    pub(crate) fn store(&self) -> Result<Store<'_>, BrokerError> {
        Self::open_store(&self.home, &self.identity)
    }

    pub(crate) fn lease_state(
        &self,
        store: &Store<'_>,
    ) -> Result<LeaseStateStore<'_>, BrokerError> {
        Ok(open_anchored(&self.home, &self.identity, store)?)
    }

    pub(crate) fn audit(&self) -> Result<MutexGuard<'_, Audit>, BrokerError> {
        self.audit
            .lock()
            .map_err(|_| BrokerError::Transport("audit mutex poisoned".to_owned()))
    }

    pub(crate) fn record(
        &self,
        event: Event,
        principal: &str,
        item_id: Option<ItemId>,
        lease_id: Option<Uuid>,
        purpose_kind: Option<String>,
        approver: Option<String>,
    ) -> Result<(), BrokerError> {
        let guard = self
            .writer
            .lock()
            .map_err(|_| BrokerError::Transport("writer mutex poisoned".to_owned()))?;
        let guard = guard
            .as_ref()
            .ok_or_else(|| BrokerError::Transport("writer lock released".to_owned()))?;
        self.audit()?.append(
            guard,
            &Record {
                event,
                principal: principal.to_owned(),
                item_id: item_id.map(String::from),
                lease_id: lease_id.map(|id| id.to_string()),
                purpose_kind,
                approver,
            },
        )?;
        Ok(())
    }

    fn policy_snapshot(&self) -> Result<Policy, BrokerError> {
        self.policy
            .lock()
            .map(|policy| policy.clone())
            .map_err(|_| BrokerError::Transport("policy mutex poisoned".to_owned()))
    }

    pub(crate) fn capabilities(&self) -> Result<CapabilityMap, BrokerError> {
        let store = self.store()?;
        let bytes = store
            .get_meta(crate::service::CAPABILITY_KEY)
            .map_err(BrokerError::Store)?;
        match bytes {
            Some(bytes) => Ok(serde_json::from_slice(&bytes)?),
            None => Ok(CapabilityMap::default()),
        }
    }

    pub(crate) fn save_capabilities(
        &self,
        capabilities: &CapabilityMap,
    ) -> Result<(), BrokerError> {
        let mut store = self.store()?;
        let bytes = serde_json::to_vec(capabilities)?;
        store.set_meta(crate::service::CAPABILITY_KEY, &bytes)?;
        Ok(())
    }

    /// Resolves a capability token to its bound principal.
    ///
    /// # Errors
    /// Returns store, serialization or audit failures.
    pub fn principal_for_capability(&self, capability: &str) -> Result<String, BrokerError> {
        let digest = hex::encode(Sha256::digest(capability.as_bytes()));
        Ok(self
            .capabilities()?
            .entries
            .get(&digest)
            .cloned()
            .unwrap_or_else(|| "anonymous".to_owned()))
    }

    pub(crate) fn issue_lease(
        &self,
        context: &LeaseContext,
        ttl: Duration,
        max_uses: u32,
    ) -> Result<LeaseGrant, BrokerError> {
        let issued_at = now_secs();
        let ttl_secs = i64::try_from(ttl.as_secs())
            .map_err(|_| BrokerError::BadRequest("TTL is too large".to_owned()))?;
        Lease::validate_ttl(ttl_secs)?;
        if max_uses == 0 {
            return Err(BrokerError::BadRequest(
                "max_uses must be positive".to_owned(),
            ));
        }
        let expires_at = issued_at
            .checked_add(ttl_secs)
            .ok_or_else(|| BrokerError::BadRequest("TTL overflow".to_owned()))?;
        let item_uuid = Uuid::parse_str(&String::from(context.item_id.clone()))
            .map_err(|_| BrokerError::BadRequest("invalid item id".to_owned()))?;
        let mut nonce = [0_u8; 16];
        random_fill(&mut nonce)?;
        let lease = Lease::new(crate::lease::LeaseInput {
            lease_id: Uuid::new_v4(),
            item_id: item_uuid,
            principal: context.principal.clone(),
            machine_id: self.config.machine_id.clone(),
            purpose: context.purpose.clone(),
            issued_at,
            expires_at,
            max_uses,
            nonce,
        })?;
        let mut store = self.store()?;
        let mut leases = self.lease_state(&store)?;
        let token = issue_lease_token(&self.identity, &lease, &mut leases)?;
        let epoch = leases.state_epoch();
        sync_epoch_anchor(&mut store, epoch)?;
        let meta = serde_json::json!({
            "principal": context.principal,
            "expires_at": expires_at,
            "item_id": context.item_id.to_string(),
        });
        store.set_meta(
            &format!("lease_meta:{}", lease.lease_id),
            &serde_json::to_vec(&meta)?,
        )?;
        self.record(
            Event::LeaseIssued,
            &context.principal,
            Some(context.item_id.clone()),
            Some(lease.lease_id),
            Some(purpose_kind(&context.purpose).to_owned()),
            None,
        )?;
        Ok(LeaseGrant {
            lease_id: lease.lease_id,
            token,
            expires_at,
        })
    }

    pub(crate) fn lease_meta(&self, lease_id: Uuid) -> Result<Option<LeaseMeta>, BrokerError> {
        let store = self.store()?;
        match store.get_meta(&format!("lease_meta:{lease_id}"))? {
            Some(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            None => Ok(None),
        }
    }

    pub(crate) fn evaluate(
        &self,
        principal: &str,
        item_id: &ItemId,
        purpose: &Purpose,
    ) -> Result<crate::policy::PolicyDecision, BrokerError> {
        let store = self.store()?;
        let item = store.get(item_id)?;
        let policy = self.policy_snapshot()?;
        let engine = PolicyEngine::new(&policy);
        let is_interpreter = matches!(
            purpose,
            Purpose::Exec {
                interpreter_approved: false,
                ..
            }
        ) && match purpose {
            Purpose::Exec { program_path, .. } => crate::lease::is_interpreter(program_path),
            _ => false,
        };
        Ok(engine.evaluate(&PolicyRequest {
            principal: principal.to_owned(),
            machine: self.config.machine_id.clone(),
            item_id: Uuid::parse_str(&String::from(item_id.clone()))
                .map_err(|_| BrokerError::BadRequest("invalid item id".to_owned()))?,
            item_tags: item.item.tags,
            purpose_kind: policy_purpose_kind(purpose),
            is_interpreter_exec: is_interpreter,
        }))
    }

    fn add_pending(
        &self,
        info: ApprovalInfo,
        context: Option<LeaseContext>,
        reply: oneshot::Sender<Result<ApprovalOutcome, BrokerError>>,
    ) -> Result<(), BrokerError> {
        let mut approvals = self
            .approvals
            .lock()
            .map_err(|_| BrokerError::Transport("approval mutex poisoned".to_owned()))?;
        approvals.insert(
            info.id,
            PendingApproval {
                info,
                context,
                reply,
            },
        );
        Ok(())
    }

    pub(crate) fn take_pending(&self, id: Uuid) -> Result<Option<PendingApproval>, BrokerError> {
        self.approvals
            .lock()
            .map(|mut approvals| approvals.remove(&id))
            .map_err(|_| BrokerError::Transport("approval mutex poisoned".to_owned()))
    }

    pub(crate) async fn await_approval(
        &self,
        info: ApprovalInfo,
        context: Option<LeaseContext>,
    ) -> Result<ApprovalOutcome, BrokerError> {
        let (tx, rx) = oneshot::channel();
        self.add_pending(info, context, tx)?;
        match tokio::time::timeout(self.config.approval_timeout, rx).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => Err(BrokerError::Transport("approval sender dropped".to_owned())),
            Err(_) => Ok(ApprovalOutcome::Rejected { timeout: true }),
        }
    }
}

pub(crate) struct RequestGuard<'a>(&'a Broker);
impl Drop for RequestGuard<'_> {
    fn drop(&mut self) {
        self.0.inflight.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Default, serde::Deserialize, serde::Serialize)]
pub struct CapabilityMap {
    #[serde(default)]
    pub entries: BTreeMap<String, String>,
}

#[derive(serde::Deserialize, serde::Serialize)]
pub(crate) struct LeaseMeta {
    pub principal: String,
    pub expires_at: i64,
    pub item_id: String,
}

fn purpose_kind(purpose: &Purpose) -> &'static str {
    match purpose {
        Purpose::Exec { .. } => "exec",
        Purpose::Http { .. } => "http",
        Purpose::BrowserFill { .. } => "browser",
        Purpose::SshAskpass { .. } => "ssh",
    }
}

fn policy_purpose_kind(purpose: &Purpose) -> crate::policy::PolicyPurposeKind {
    match purpose {
        Purpose::Exec { .. } => crate::policy::PolicyPurposeKind::Exec,
        Purpose::Http { .. } => crate::policy::PolicyPurposeKind::Http,
        Purpose::BrowserFill { .. } => crate::policy::PolicyPurposeKind::Browser,
        Purpose::SshAskpass { .. } => crate::policy::PolicyPurposeKind::Ssh,
    }
}

pub(crate) fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

fn random_fill(bytes: &mut [u8]) -> Result<(), BrokerError> {
    getrandom::fill(bytes).map_err(|error| BrokerError::Transport(error.to_string()))
}

fn audit_rotation_bytes() -> std::num::NonZeroU64 {
    std::num::NonZeroU64::new(1024 * 1024).unwrap_or(std::num::NonZeroU64::MIN)
}

pub(crate) fn confirmation_method(method: PresenceMethod) -> &'static str {
    match method {
        PresenceMethod::LocalAuthentication => "local_authentication",
        PresenceMethod::WindowsHello => "windows_hello",
        PresenceMethod::Polkit => "polkit",
        PresenceMethod::Scripted => "scripted",
    }
}

pub(crate) fn presence_error_code(error: &PresenceError) -> &'static str {
    match error {
        PresenceError::Denied => "PRESENCE_DENIED",
        PresenceError::Timeout => "PRESENCE_TIMEOUT",
        PresenceError::Unavailable(_) => "PRESENCE_UNAVAILABLE",
        PresenceError::Failed(_) => "PRESENCE_FAILED",
    }
}

pub(crate) fn secret_from(value: SecretString) -> Zeroizing<String> {
    Zeroizing::new(String::from(value.expose_secret()))
}

pub(crate) fn is_forbidden_agent_method(method: &str) -> bool {
    matches!(
        method,
        "approvals.decide"
            | "approvals.list"
            | "reveal"
            | "policy.apply"
            | "policy.show"
            | "import"
            | "item.add"
            | "item.update"
            | "item.delete"
            | "device.add"
            | "device.remove"
            | "revoke"
            | "owner_reveal"
            | "owner_decide"
            | "owner_approvals_list"
            | "owner_policy_apply"
    )
}

pub fn parse_item_id(value: &serde_json::Value) -> Result<ItemId, BrokerError> {
    let text = value
        .as_str()
        .ok_or_else(|| BrokerError::BadRequest("item must be a string".to_owned()))?;
    ItemId::try_from(text.to_owned())
        .map_err(|_| BrokerError::BadRequest("invalid item id".to_owned()))
}

pub fn parse_purpose(
    value: &serde_json::Value,
) -> Result<(WirePurpose, Purpose, crate::policy::PolicyPurposeKind), BrokerError> {
    let wire: WirePurpose = serde_json::from_value(value.clone())?;
    let purpose = match &wire {
        WirePurpose::Exec {
            program_path,
            interpreter,
        } => {
            let path = PathBuf::from(program_path);
            let program_sha256 = crate::lease::hash_executable(&path)?;
            Purpose::Exec {
                program_path: path,
                program_sha256,
                argv_template: Vec::new(),
                env_name: "KEYFERRYX_SECRET".to_owned(),
                interpreter_approved: *interpreter,
            }
        }
        WirePurpose::Http {
            host_allow,
            header_name,
        } => {
            let http = crate::lease::HttpPurpose::new(host_allow.clone(), header_name, None)?;
            LeasePurpose::http(http)?
        }
        WirePurpose::BrowserFill { origin } => Purpose::BrowserFill {
            origin: origin.clone(),
        },
        WirePurpose::SshAskpass { host } => Purpose::SshAskpass { host: host.clone() },
    };
    let kind = match &wire {
        WirePurpose::Exec { .. } => crate::policy::PolicyPurposeKind::Exec,
        WirePurpose::Http { .. } => crate::policy::PolicyPurposeKind::Http,
        WirePurpose::BrowserFill { .. } => crate::policy::PolicyPurposeKind::Browser,
        WirePurpose::SshAskpass { .. } => crate::policy::PolicyPurposeKind::Ssh,
    };
    Ok((wire, purpose, kind))
}

pub fn from_approval_info(info: &ApprovalInfo) -> Option<ItemId> {
    match &info.kind {
        ApprovalKind::Lease { item_id, .. } => Some(item_id.clone()),
        ApprovalKind::RegisterAgent { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbidden_methods_are_denied() {
        assert!(is_forbidden_agent_method("approvals.decide"));
        assert!(is_forbidden_agent_method("reveal"));
        assert!(!is_forbidden_agent_method("request_lease"));
    }

    #[test]
    fn purpose_kind_is_stable() {
        assert_eq!(
            purpose_kind(&Purpose::BrowserFill {
                origin: "https://x".into()
            }),
            "browser"
        );
    }
}
