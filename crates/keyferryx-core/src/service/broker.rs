//! Broker lifecycle, shared state, and the synchronous core used by both surfaces.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest as _, Sha256};
use tokio::sync::{oneshot, watch};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::audit::{Audit, AuditError, Event, Record, WriterGuard, WriterLock};
use crate::identity::{DeviceId, Identity, IdentityStore};
use crate::import::ImportError;
use crate::lease::{
    issue as issue_lease_token, open_anchored, sync_epoch_anchor, Lease, LeasePurpose,
    LeaseStateStore, LeaseStoreError, Purpose,
};
use crate::policy::{
    load_policy, Policy, PolicyEngine, PolicyError, PolicyIntegrityEvent, PolicyRequest,
};
use crate::presence::{Presence, PresenceError, PresenceMethod};
use crate::store::{ItemId, Store, StoreError};

use super::capability::{self, CapabilityIntegrityEvent, CapabilityMap};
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
    #[error("transport token is missing or invalid")]
    Unauthorized,
    #[error("method is reserved for a later wave")]
    NotImplemented,
    #[error("method is unsupported by this broker")]
    Unsupported,
    #[error("access denied by policy")]
    Denied,
    #[error("approval rejected")]
    Rejected { timeout: bool },
    #[error("interpreter execution was not approved")]
    InterpreterRefused,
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
    #[error(transparent)]
    Capability(CapabilityIntegrityEvent),
    #[error("audit failure")]
    Audit(AuditError),
    #[error("transport failure: {0}")]
    Transport(String),
    #[error("internal serialization failure")]
    Json(serde_json::Error),
    #[error("{0}")]
    Exec(super::exec::ExecError),
    #[error(transparent)]
    Http(super::http_error::HttpError),
    #[error(transparent)]
    Provider(crate::provider::ProviderError),
    #[error(transparent)]
    Use(#[from] super::use_layer::UseError),
    #[error(transparent)]
    Holder(super::holder::HolderError),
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
impl From<CapabilityIntegrityEvent> for BrokerError {
    fn from(event: CapabilityIntegrityEvent) -> Self {
        Self::Capability(event)
    }
}
impl From<serde_json::Error> for BrokerError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}
impl From<super::http_error::HttpError> for BrokerError {
    fn from(error: super::http_error::HttpError) -> Self {
        Self::Http(error)
    }
}
impl From<crate::provider::ProviderError> for BrokerError {
    fn from(error: crate::provider::ProviderError) -> Self {
        Self::Provider(error)
    }
}
impl From<ImportError> for BrokerError {
    fn from(error: ImportError) -> Self {
        Self::BadRequest(error.to_string())
    }
}

/// One brokered browser credential fill, bound to a live tab origin.
///
/// The secret is moved in only after policy, approval, presence and lease checks
/// have succeeded inside the broker, and it is wiped when this request drops.
pub struct BrowserFillRequest {
    /// Broker-assigned principal that requested the fill.
    pub principal: String,
    /// Item whose secret is being filled.
    pub item_id: ItemId,
    /// Display title for the fill prompt.
    pub title: String,
    /// Optional username filled alongside the secret.
    pub username: Option<String>,
    /// Decrypted secret; never logged and never returned to the agent.
    pub secret: Zeroizing<String>,
    /// Live origin resolved for `tab`.
    pub origin: String,
    /// Browser tab identifier supplied by the agent.
    pub tab: String,
    /// Lease that authorized this fill.
    pub lease_id: Uuid,
}

impl std::fmt::Debug for BrowserFillRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserFillRequest")
            .field("principal", &self.principal)
            .field("item_id", &self.item_id)
            .field("title", &self.title)
            .field("username", &self.username)
            .field("secret", &"[REDACTED]")
            .field("origin", &self.origin)
            .field("tab", &self.tab)
            .field("lease_id", &self.lease_id)
            .finish()
    }
}

/// Boxed future returned by a [`BrowserFillHandler`] method.
pub type BrowserFillFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, BrokerError>> + Send + 'a>>;

/// Metadata-only outcome of one browser fill.
///
/// The host cannot hand free-form text back to the agent: a fill result leaves
/// the broker as this constant shape, so no host-controlled string, and no
/// encodable derivative of the secret, can cross the agent boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BrowserFillOutcome {
    /// Whether the host reported that the credential was entered into the tab.
    pub filled: bool,
}

/// Host hook that resolves browser tabs and performs one credential fill.
///
/// The broker runs every authorization check itself and only then hands the
/// secret to [`BrowserFillHandler::execute_fill`]. A broker with no handler
/// keeps `browser_fill` unsupported and never advertises `browserFill`.
pub trait BrowserFillHandler: Send + Sync {
    /// Whether the host consumes the lease through the owner redemption operation.
    /// Such hosts receive an empty secret and must redeem before filling. Token
    /// admission is read-only here; redemption consumes and audits the use.
    fn redeems_browser_fill_lease(&self) -> bool {
        false
    }

    /// Resolves the live origin of `tab`, or refuses the fill.
    ///
    /// # Errors
    /// Returns a transport-level refusal when the tab cannot be resolved.
    fn resolve_tab_origin<'a>(&'a self, tab: &'a str) -> BrowserFillFuture<'a, String>;

    /// Performs the fill and reports whether the credential was entered.
    ///
    /// # Errors
    /// Returns a transport-level refusal when the fill fails. The broker maps
    /// every failure to one constant error and never echoes handler text.
    fn execute_fill<'a>(
        &'a self,
        request: BrowserFillRequest,
    ) -> BrowserFillFuture<'a, BrowserFillOutcome>;
}

/// Configuration supplied by the host; timeouts are injectable for tests.
pub struct BrokerConfig {
    home: PathBuf,
    device_id: DeviceId,
    identity_store: Arc<dyn IdentityStore + Send + Sync>,
    approval_timeout: Duration,
    pub(crate) presence_timeout: Duration,
    machine_id: String,
    browser_fill_handler: Option<Arc<dyn BrowserFillHandler>>,
    acl_degraded: Option<bool>,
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
            browser_fill_handler: None,
            acl_degraded: None,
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

    /// Returns the machine id bound into leases.
    #[must_use]
    pub(crate) fn bound_machine_id(&self) -> &str {
        &self.machine_id
    }

    /// Overrides the machine id bound into leases.
    #[must_use]
    pub fn machine_id(mut self, machine_id: String) -> Self {
        self.machine_id = machine_id;
        self
    }

    /// Enables `browser_fill` on the agent surface with a host-provided handler.
    #[must_use]
    pub fn with_browser_fill_handler(mut self, handler: Arc<dyn BrowserFillHandler>) -> Self {
        self.browser_fill_handler = Some(handler);
        self
    }

    /// Reports that the identity keystore ACL could not be binary-scoped.
    #[must_use]
    pub const fn acl_degraded(mut self, degraded: bool) -> Self {
        self.acl_degraded = Some(degraded);
        self
    }

    /// Machine id bound into leases verified by this broker.
    #[must_use]
    pub(crate) fn machine_id_ref(&self) -> &str {
        &self.machine_id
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
    approvals_seq: watch::Sender<u64>,
    browser_redemption: Mutex<()>,
    providers: Mutex<crate::provider::Providers>,
    grants: Mutex<()>,
    holder: Mutex<Option<Arc<dyn super::holder::Holder>>>,
    acl_degraded: bool,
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
        if let Some(strength) = config.identity_store.applied_acl() {
            crate::identity::record_acl_strength(&config.home, &identity, strength)?;
        }
        let mut store = Self::open_store(&config.home, &identity)?;
        let leases = open_anchored(&config.home, &identity, &store)?;
        sync_epoch_anchor(&mut store, leases.state_epoch())?;
        let (policy, integrity) = load_policy(&store, identity.verifying_key());
        let capability_integrity = capability::load(&store, &identity).err();
        let providers = super::provider_admin::load(&store, &identity);
        let providers_damaged = providers.is_none();
        let audit = Audit::open(&config.home, &identity, audit_rotation_bytes())?;
        let policy_integrity = integrity;
        let acl_degraded = config
            .acl_degraded
            .unwrap_or_else(|| crate::identity::acl_strength(&config.home, &identity));
        let mut token = [0_u8; 32];
        random_fill(&mut token)?;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (approvals_seq, _approvals_rx) = watch::channel(0_u64);
        let broker = Arc::new(Self {
            browser_redemption: Mutex::new(()),
            providers: Mutex::new(providers.unwrap_or_default()),
            grants: Mutex::new(()),
            holder: Mutex::new(None),
            writer: Mutex::new(Some(writer)),
            home: config.home.clone(),
            identity,
            config,
            presence,
            audit: Mutex::new(audit),
            writer_epoch,
            policy: Mutex::new(policy),
            policy_integrity,
            approvals: Mutex::new(BTreeMap::new()),
            approvals_seq,
            acl_degraded,
            transport_token: hex::encode(token),
            inflight: AtomicUsize::new(0),
            shutdown_tx,
            shutdown_rx,
        });
        if let Some(event) = policy_integrity {
            broker.record(
                Event::PolicyIntegrity,
                "broker",
                None,
                None,
                Some(event.to_string()),
                None,
            )?;
        }
        if providers_damaged {
            broker.record(
                Event::PolicyIntegrity,
                "broker",
                None,
                None,
                Some("provider_programs_untrusted".to_owned()),
                None,
            )?;
        }
        if let Some(event) = capability_integrity {
            broker.record(
                Event::CapabilityIntegrity,
                "broker",
                None,
                None,
                Some(event.to_string()),
                None,
            )?;
        }
        if acl_degraded {
            broker.record(
                Event::AclDegraded,
                "broker",
                None,
                None,
                Some("acl_default_fallback".to_owned()),
                None,
            )?;
        }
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

    /// Watch receiver that changes whenever an approval is added or resolved.
    ///
    /// The value is a monotonically advancing sequence number; callers only need
    /// to notice that it changed.
    #[must_use]
    pub fn subscribe_approvals(&self) -> watch::Receiver<u64> {
        self.approvals_seq.subscribe()
    }

    /// Device id of the loaded broker identity.
    #[must_use]
    pub fn device_id(&self) -> DeviceId {
        self.identity.device_id()
    }

    /// Whether the host reported a fallback from the binary-scoped identity ACL.
    #[must_use]
    pub const fn acl_degraded(&self) -> bool {
        self.acl_degraded
    }

    /// Host handler for `browser_fill`, when the host provided one.
    #[must_use]
    pub fn browser_fill_handler(&self) -> Option<Arc<dyn BrowserFillHandler>> {
        self.config.browser_fill_handler.clone()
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
        let probe = Store::open(home, identity, &[identity.recipient()])?;
        let mut recipients = vec![identity.recipient()];
        let mut seen = vec![identity.recipient().to_string()];
        for device in probe.list_devices()? {
            if device.revoked_at.is_some() {
                continue;
            }
            let key = device.x25519_recipient.to_string();
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            recipients.push(device.x25519_recipient);
        }
        Ok(Store::open(home, identity, &recipients)?)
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

    /// Test seam for revoking a lease through the same signed state file.
    ///
    /// # Errors
    /// Returns a store or lease-state failure.
    pub fn store_for_test(&self) -> Result<Store<'_>, BrokerError> {
        self.store()
    }

    /// Test seam for opening the broker's signed lease state.
    ///
    /// # Errors
    /// Returns a store or lease-state failure.
    pub fn lease_state_for_test(
        &self,
        store: &Store<'_>,
    ) -> Result<LeaseStateStore<'_>, BrokerError> {
        self.lease_state(store)
    }

    /// Merges an authenticated sync record into the broker's store, writing an audit entry
    /// whenever more than 16 concurrent heads were trimmed to the newest 16.
    ///
    /// # Errors
    /// Returns store authentication/integrity failures and audit failures.
    pub fn merge_apply(
        &self,
        incoming: &crate::store::SyncRecord,
    ) -> Result<crate::store::MergeApplyOutcome, BrokerError> {
        let mut store = self.store()?;
        let report = store.merge_apply_detailed(incoming)?;
        if report.heads_dropped > 0 {
            self.record(
                Event::ItemHeadsCapped,
                "sync",
                Some(incoming.id.clone()),
                None,
                Some(format!("dropped:{}", report.heads_dropped)),
                None,
            )?;
        }
        Ok(report.outcome)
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
        self.append_audit_record(Record {
            event,
            principal: principal.to_owned(),
            item_id: item_id.map(String::from),
            lease_id: lease_id.map(|id| id.to_string()),
            purpose_kind,
            approver,
            denial_reason: None,
        })
    }

    pub(crate) fn record_denied(
        &self,
        event: Event,
        principal: &str,
        item_id: Option<ItemId>,
        lease_id: Option<Uuid>,
        denial_reason: &str,
    ) -> Result<(), BrokerError> {
        self.append_audit_record(Record {
            event,
            principal: principal.to_owned(),
            item_id: item_id.map(String::from),
            lease_id: lease_id.map(|id| id.to_string()),
            purpose_kind: None,
            approver: None,
            denial_reason: Some(denial_reason.to_owned()),
        })
    }

    /// Records a denial that names the purpose kind, so a refusal is as specific as
    /// the issuance it replaces.
    pub(crate) fn record_denied_with_purpose(
        &self,
        event: Event,
        principal: &str,
        item_id: &ItemId,
        purpose: &Purpose,
        denial_reason: &str,
    ) -> Result<(), BrokerError> {
        self.append_audit_record(Record {
            event,
            principal: principal.to_owned(),
            item_id: Some(item_id.to_string()),
            lease_id: None,
            purpose_kind: Some(purpose_kind(purpose).to_owned()),
            approver: None,
            denial_reason: Some(denial_reason.to_owned()),
        })
    }

    /// Appends one audit record while holding this broker's writer lock.
    ///
    /// # Errors
    /// Returns an audit or writer-lock failure.
    pub fn append_audit_record(&self, record: Record) -> Result<(), BrokerError> {
        let guard = self
            .writer
            .lock()
            .map_err(|_| BrokerError::Transport("writer mutex poisoned".to_owned()))?;
        let guard = guard
            .as_ref()
            .ok_or_else(|| BrokerError::Transport("writer lock released".to_owned()))?;
        self.audit()?.append(guard, &record)?;
        Ok(())
    }

    /// Resolves an item's value without holding a lock while the provider answers.
    pub(crate) async fn resolve_secret(
        &self,
        item: crate::store::Item,
    ) -> Result<Zeroizing<String>, BrokerError> {
        let providers = self.providers()?.clone();
        Ok(providers.resolve(item).await?)
    }

    /// Sets or clears the machine that answers one-request operations instead of this vault.
    pub fn set_holder(&self, holder: Option<Arc<dyn super::holder::Holder>>) {
        *self
            .holder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = holder;
    }

    pub(super) fn holder(&self) -> Option<Arc<dyn super::holder::Holder>> {
        self.holder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(super) fn grants_lock(&self) -> Result<MutexGuard<'_, ()>, BrokerError> {
        self.grants
            .lock()
            .map_err(|_| BrokerError::Transport("grant mutex poisoned".to_owned()))
    }

    pub(super) fn providers(
        &self,
    ) -> Result<MutexGuard<'_, crate::provider::Providers>, BrokerError> {
        self.providers
            .lock()
            .map_err(|_| BrokerError::Transport("provider mutex poisoned".to_owned()))
    }

    pub(crate) fn policy_snapshot(&self) -> Result<Policy, BrokerError> {
        self.policy
            .lock()
            .map(|policy| policy.clone())
            .map_err(|_| BrokerError::Transport("policy mutex poisoned".to_owned()))
    }

    pub(crate) fn capabilities(&self) -> Result<CapabilityMap, BrokerError> {
        let store = self.store()?;
        Ok(capability::load(&store, &self.identity)?)
    }

    /// Reads the map for an owner mutation that is about to rewrite it.
    ///
    /// A damaged row reads as an empty map so minting and revocation still work,
    /// and the damage is audited: without this, one corrupted byte would leave no
    /// way to restore capability state except editing `vault.db` by hand. The map
    /// is only ever rewritten from here, so the result is a smaller token set.
    pub(crate) fn capabilities_for_repair(&self) -> Result<CapabilityMap, BrokerError> {
        let store = self.store()?;
        let (map, event) = capability::load_for_owner_repair(&store, &self.identity);
        if let Some(event) = event {
            self.record(
                Event::CapabilityIntegrity,
                "owner",
                None,
                None,
                Some(event.to_string()),
                None,
            )?;
        }
        Ok(map)
    }

    pub(crate) fn save_capabilities(
        &self,
        capabilities: &CapabilityMap,
    ) -> Result<(), BrokerError> {
        let mut store = self.store()?;
        Ok(capability::save(&mut store, &self.identity, capabilities)?)
    }

    /// Resolves a capability token to its bound principal.
    ///
    /// # Errors
    /// Returns a capability integrity failure when the stored map was damaged or
    /// replayed, so a tampered map never resolves a token to a principal.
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
        approver: Option<&str>,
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
            "max_uses": max_uses,
            "purpose": serde_json::to_value(WirePurpose::from_lease(&context.purpose))?,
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
            approver.map(str::to_owned),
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

    /// Redeems one live browser-fill lease by id and returns the bound item's secret.
    ///
    /// This is the owner channel's answer to the double prompt: a fill the user already approved
    /// with presence is authorized by its lease, so the GUI must not prompt again to read the
    /// value. No token and no secret crosses the GUI bridge, and the check is not an oracle: it
    /// refuses unless every scope a token redemption enforces also holds here. The lease must be
    /// a registered, unrevoked, unexpired `browser_fill` lease whose item and origin match the
    /// request exactly, and one use is consumed on success, so a single approval cannot be
    /// replayed into repeated reads.
    ///
    /// # Errors
    /// Returns [`BrokerError::Denied`] for any scope mismatch, expiry, exhaustion, revocation or
    /// store failure; every refusal is the same code.
    pub fn owner_redeem_browser_fill(
        &self,
        lease_id: Uuid,
        item_id: &ItemId,
        origin: &str,
    ) -> Result<Zeroizing<String>, BrokerError> {
        let item = self.redeem_browser_fill_item(lease_id, item_id, origin)?;
        Ok(crate::provider::built_in_secret(item)?)
    }

    /// [`Self::owner_redeem_browser_fill`] before the value is resolved, for linked items.
    pub(super) fn redeem_browser_fill_item(
        &self,
        lease_id: Uuid,
        item_id: &ItemId,
        origin: &str,
    ) -> Result<crate::store::Item, BrokerError> {
        let mut principal = "owner".to_owned();
        let mut reason = "redeem_unavailable";
        let result = (|| {
            // Concurrent owner requests must not load the same pre-consumption state.
            let _guard = self
                .browser_redemption
                .lock()
                .map_err(|_| BrokerError::Denied)?;
            let item_text = String::from(item_id.clone());
            let meta = self.lease_meta(lease_id)?.ok_or(BrokerError::Denied)?;
            principal.clone_from(&meta.principal);
            reason = "redeem_scope_mismatch";
            let scoped = meta.item_id == item_text
                && matches!(
                    &meta.purpose,
                    Some(WirePurpose::BrowserFill { origin: leased }) if leased.as_str() == origin
                );
            if !scoped {
                return Err(BrokerError::Denied);
            }
            reason = "redeem_legacy_metadata";
            let max_uses = meta.max_uses.ok_or(BrokerError::Denied)?;
            reason = "redeem_unavailable";
            let mut store = self.store()?;
            let mut leases = self.lease_state(&store)?;
            let consumed = leases.consume_by_id(
                &lease_id,
                &item_text,
                &meta.principal,
                max_uses,
                meta.expires_at,
                now_secs(),
            );
            if let Err(error) = consumed {
                reason = match error {
                    crate::lease::LeaseError::Expired => "redeem_lease_expired",
                    crate::lease::LeaseError::MaxUsesExceeded => "redeem_lease_exhausted",
                    _ => "redeem_lease_revoked",
                };
                return Err(BrokerError::Denied);
            }
            let epoch = leases.state_epoch();
            sync_epoch_anchor(&mut store, epoch)?;
            drop(leases);
            let item = store.get(item_id)?;
            if item.item.origin.as_deref() != Some(origin) {
                reason = "redeem_scope_mismatch";
                return Err(BrokerError::Denied);
            }
            self.record(
                Event::LeaseUsed,
                &meta.principal,
                Some(item_id.clone()),
                Some(lease_id),
                Some("browser".to_owned()),
                None,
            )?;
            Ok(item.item)
        })();
        result.map_err(|_: BrokerError| {
            if let Err(error) = self.record_denied(
                Event::LeaseDenied,
                &principal,
                Some(item_id.clone()),
                Some(lease_id),
                reason,
            ) {
                eprintln!("could not audit browser lease refusal: {error}");
            }
            BrokerError::Denied
        })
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
        drop(approvals);
        self.approvals_seq
            .send_modify(|seq| *seq = seq.wrapping_add(1));
        Ok(())
    }

    pub(crate) fn take_pending(&self, id: Uuid) -> Result<Option<PendingApproval>, BrokerError> {
        let taken = self
            .approvals
            .lock()
            .map(|mut approvals| approvals.remove(&id))
            .map_err(|_| BrokerError::Transport("approval mutex poisoned".to_owned()))?;
        if taken.is_some() {
            self.approvals_seq
                .send_modify(|seq| *seq = seq.wrapping_add(1));
        }
        Ok(taken)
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

#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub(crate) struct LeaseMeta {
    pub(crate) principal: String,
    pub(crate) expires_at: i64,
    pub(crate) item_id: String,
    /// Absent on rows written before the owner redemption op existed.
    #[serde(default)]
    pub(crate) max_uses: Option<u32>,
    /// The purpose as issued, so an owner redemption re-checks it without a token.
    #[serde(default)]
    pub(crate) purpose: Option<WirePurpose>,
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
        PresenceMethod::RemoteAttested => "remote_attested",
    }
}

pub(crate) fn presence_denial_reason(error: &PresenceError) -> &'static str {
    match error {
        PresenceError::Denied => "presence_denied",
        PresenceError::Timeout => "presence_timeout",
        PresenceError::Unavailable(_) | PresenceError::Failed(_) => "presence_denied",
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
            | "item.patch"
            | "item.settings"
            | "provider.connect"
            | "provider.disconnect"
            | "provider.unlock"
            | "provider.lock"
            | "provider.list"
            | "need.fulfill"
            | "grant.create"
            | "grant.list"
            | "grant.revoke"
            | "approver.add"
            | "approver.list"
            | "approver.remove"
            | "item.versions"
            | "item.resolve"
            | "item.restore"
            | "device.add"
            | "device.remove"
            | "revoke"
            | "lease.issue"
            | "lease.redeem_browser_fill"
            | "owner_reveal"
            | "owner_decide"
            | "owner_decide_attested"
            | "approvals.decide_attested"
            | "owner_approvals_list"
            | "owner_policy_apply"
            | "policy.apply_synced"
            | "apply_synced_policy"
            | "session.mint"
            | "session.revoke"
            | "audit.stats"
            | "audit.tail"
            | "audit.verify"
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
            argv_template,
            env_name,
        } => {
            let path = PathBuf::from(program_path);
            let canonical = std::fs::canonicalize(&path)
                .map_err(|_| crate::lease::LeaseError::NonCanonicalPath)?;
            // The wire flag only helps validate the purpose; it is cleared so
            // only owner_decide can set the signed interpreter approval.
            let mut purpose = crate::lease::LeasePurpose::exec(crate::lease::ExecLeaseInput {
                program_path: canonical,
                argv_template: argv_template.clone(),
                env_name: env_name.clone(),
                interpreter_approved: *interpreter,
            })?;
            if let Purpose::Exec {
                interpreter_approved,
                ..
            } = &mut purpose
            {
                *interpreter_approved = false;
            }
            purpose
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
        ApprovalKind::RegisterAgent { .. } | ApprovalKind::Need(_) | ApprovalKind::ListItems => {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbidden_methods_are_denied() {
        assert!(is_forbidden_agent_method("approvals.decide"));
        assert!(is_forbidden_agent_method("reveal"));
        assert!(is_forbidden_agent_method("lease.issue"));
        assert!(is_forbidden_agent_method("lease.redeem_browser_fill"));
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

    #[test]
    fn browser_fill_request_debug_redacts_the_secret() {
        // Given
        let request = BrowserFillRequest {
            principal: "agent:test".to_owned(),
            item_id: ItemId::try_from("11111111-1111-4111-8111-111111111111".to_owned())
                .expect("item id"),
            title: "mail".to_owned(),
            username: Some("alice".to_owned()),
            secret: Zeroizing::new("CANARY-secret-value".to_owned()),
            origin: "https://mail.example".to_owned(),
            tab: "tab-1".to_owned(),
            lease_id: Uuid::nil(),
        };
        // When
        let rendered = format!("{request:?}");
        // Then
        assert!(!rendered.contains("CANARY-secret-value"));
        assert!(rendered.contains("[REDACTED]"));
        assert!(rendered.contains("https://mail.example"));
    }

    #[test]
    fn open_store_includes_only_active_device_recipients() {
        // Given a broker identity with one enrolled and one revoked device.
        let home = tempfile::tempdir().expect("temp home");
        let identity = crate::identity::load_for_broker(
            &crate::identity::MemoryStore::default(),
            DeviceId::new(),
        )
        .expect("identity");
        let active = crate::identity::load_for_broker(
            &crate::identity::MemoryStore::default(),
            DeviceId::new(),
        )
        .expect("active device");
        let revoked = crate::identity::load_for_broker(
            &crate::identity::MemoryStore::default(),
            DeviceId::new(),
        )
        .expect("revoked device");
        let mut probe =
            Store::open(home.path(), &identity, &[identity.recipient()]).expect("store");
        probe
            .add_device(&device_row(&active, "active", None))
            .expect("enroll active");
        probe
            .add_device(&device_row(
                &revoked,
                "revoked",
                Some(crate::store::UnixSeconds::new(1)),
            ))
            .expect("enroll revoked");
        drop(probe);
        // When the broker opens its store and writes a new item.
        let store = Broker::open_store(home.path(), &identity).expect("broker store");
        let id = crate::store::ItemId::new();
        let item = crate::store::Item {
            id: id.clone(),
            kind: crate::store::ItemKind::Login,
            title: "shared".to_owned(),
            username: None,
            secret: crate::store::SecretString::new("canary".to_owned()),
            origin: None,
            fields: std::collections::BTreeMap::new(),
            tags: Vec::new(),
            totp: None,
        };
        let mut store = store;
        store.add(&item).expect("add shared item");
        drop(store);
        // Then the active device decrypts it and the revoked device cannot.
        let active_store =
            Store::open(home.path(), &active, &[active.recipient()]).expect("active store");
        assert_eq!(
            active_store.get(&id).expect("active decrypts").item.title,
            "shared"
        );
        let revoked_store =
            Store::open(home.path(), &revoked, &[revoked.recipient()]).expect("revoked store");
        assert!(matches!(revoked_store.get(&id), Err(StoreError::Integrity)));
    }

    fn device_row(
        identity: &Identity,
        name: &str,
        revoked_at: Option<crate::store::UnixSeconds>,
    ) -> crate::store::Device {
        crate::store::Device {
            device_id: identity.device_id(),
            x25519_recipient: identity.recipient(),
            ed25519_pub: identity.verifying_key().to_bytes(),
            name: name.to_owned(),
            added_at: crate::store::UnixSeconds::new(0),
            revoked_at,
        }
    }
}
