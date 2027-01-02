//! A standby's link to the machine holding the supervisor lease. Supervisor requests from the
//! owner's CLI/MCP and observations of this machine's own panes are forwarded to the holder
//! over the paired-host channel. Forwarding needs an agent-control grant on the holder: when
//! this machine has none, it redeems one through the account (same account machines only).
//! Without an account session the state is "not paired to holder" and nothing is forwarded.
use std::sync::RwLock;
use std::time::Duration;

use async_trait::async_trait;
use ferryx_hub::supervisor::request::RequestFailure;
use serde_json::Value;

use crate::paired_host::client::{
    ClientError, MachineClient, Operation, OperationRequest, OperationResult,
};
use crate::paired_host::inventory::{AuthStatus, GrantScope, HostView};
use crate::paired_host::service::{
    PairedHostService, RedeemGrantRequest, Secret, ACCOUNT_SESSION_ENDED,
};
pub use ferryx_daemon_client::hub_runtime::holder_link::holder_writes;

/// How long a failed pairing attempt is not repeated.
pub const PAIRING_RETRY: Duration = Duration::from_secs(300);

/// The lease holder as a standby knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub machine_id: Option<String>,
    pub label: Option<String>,
}

/// This machine's pairing to the holder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pairing {
    NoHolder,
    Paired,
    NotPaired,
}

/// This machine's paired hosts: the daemon's inventory in production, a fake in tests.
#[async_trait]
pub trait PairedHosts: Send + Sync {
    async fn list(&self) -> Result<Vec<HostView>, String>;
    async fn redeem(&self, grant: AccountGrant) -> Result<HostView, String>;
    async fn send(&self, host: &HostView, operation: Operation) -> Result<Value, ClientError>;
}

/// A grant on the holder issued by the account, before it is redeemed.
pub struct AccountGrant {
    pub request: RedeemGrantRequest,
    /// The grant was issued for the account session saved on this machine, so signing out ends
    /// it. A session the environment names is the owner's own setting and outlives a sign-out.
    pub saved_session: bool,
}

/// Issues an account grant on the holder for this machine.
#[async_trait]
pub trait AccountGrants: Send + Sync {
    async fn grant_on(&self, holder_machine_id: &str) -> Result<AccountGrant, String>;
}

pub struct HolderLink {
    state: RwLock<Pairing>,
    last_attempt: std::sync::Mutex<Option<tokio::time::Instant>>,
    /// The holder's machine id as this daemon's role or a pairing attempt last named it.
    holder_id: std::sync::Mutex<Option<String>>,
    /// One pairing attempt at a time: a concurrent caller waits and then finds the host the
    /// first one redeemed, instead of reading that attempt as a failure inside the backoff.
    attempt: tokio::sync::Mutex<()>,
    /// The paired holder host whose grant the holder refused (403 FORBIDDEN on a machine-peer
    /// route): a grant redeemed before the account vouched for machines, e.g. one the desktop
    /// paired. It is not used for supervisor peer calls until a fresh grant replaces it (a
    /// re-pair keeps the host id and moves its generation).
    refused_host: std::sync::Mutex<Option<(String, crate::scoped_contracts::Epoch)>>,
    /// The last pairing attempt failed for want of an account session.
    needs_login: std::sync::atomic::AtomicBool,
    /// What this machine last read from the holder's supervisor, for the holder it read it
    /// from; dropped when the holder changes.
    seen: std::sync::Mutex<Option<HolderSeen>>,
}

/// The holder's last snapshot read as this machine kept it.
#[derive(Debug, Clone, PartialEq)]
pub struct HolderSeen {
    /// The holder machine the read came from.
    pub holder: Option<String>,
    pub names: super::holder_refs::HolderNames,
    /// The localized snapshot answer.
    pub snapshot: Value,
    pub reached_at_ms: i64,
}

/// The daemon's one link.
pub static LINK: HolderLink = HolderLink::new();

fn usable(host: &HostView) -> bool {
    host.grant_scope == GrantScope::Machine
        && host.auth_status == AuthStatus::Paired
        && host.unavailable_reason.is_none()
}

/// A paired host is the holder only by machine id: a display label is the owner's free text
/// and two machines may share one.
fn is_holder(host: &HostView, holder: &Holder) -> bool {
    holder
        .machine_id
        .as_deref()
        .is_some_and(|id| host.machine_id == id)
}

impl HolderLink {
    pub const fn new() -> Self {
        Self {
            state: RwLock::new(Pairing::NoHolder),
            last_attempt: std::sync::Mutex::new(None),
            holder_id: std::sync::Mutex::new(None),
            attempt: tokio::sync::Mutex::const_new(()),
            refused_host: std::sync::Mutex::new(None),
            needs_login: std::sync::atomic::AtomicBool::new(false),
            seen: std::sync::Mutex::new(None),
        }
    }

    /// The last holder read, when it came from `holder`.
    pub fn seen_from(&self, holder: &Holder) -> Option<HolderSeen> {
        self.seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|seen| seen.holder == holder.machine_id)
    }

    pub fn set_seen(&self, seen: HolderSeen) {
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(seen);
    }

    fn refused_host(&self) -> Option<(String, crate::scoped_contracts::Epoch)> {
        self.refused_host
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_refused_host(&self, host: Option<&HostView>) {
        *self.refused_host.lock().unwrap_or_else(|e| e.into_inner()) =
            host.map(|host| (host.host_id.clone(), host.generation));
    }

    pub fn pairing(&self) -> Pairing {
        self.state.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set(&self, pairing: Pairing) {
        *self.state.write().unwrap_or_else(|e| e.into_inner()) = pairing;
    }

    /// Records `id` as the holder; true when it differs from the one known, whose pairing
    /// backoff then no longer applies.
    fn follow(&self, id: Option<String>) -> bool {
        let mut known = self.holder_id.lock().unwrap_or_else(|e| e.into_inner());
        if *known == id {
            return false;
        }
        *known = id;
        *self.last_attempt.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.set_refused_host(None);
        self.needs_login
            .store(false, std::sync::atomic::Ordering::Relaxed);
        true
    }

    /// Follows this daemon's role: without a known holder machine the state is "no holder";
    /// a newly named holder is "not paired to holder" until a pairing attempt says otherwise,
    /// and is attempted at once. The holder a pairing attempt already followed keeps its state.
    pub fn note_holder(&self, holder: Option<&Holder>) {
        let id = holder.and_then(|holder| holder.machine_id.clone());
        let known = id.is_some();
        if self.follow(id) && known {
            self.set(Pairing::NotPaired);
        } else if !known {
            self.set(Pairing::NoHolder);
        }
    }

    /// True when this machine holds a usable grant on the holder.
    pub fn holder_paired(&self) -> bool {
        self.pairing() == Pairing::Paired
    }

    /// True while the holder refuses the grant this machine has on it and no newer pairing, from
    /// this link or made elsewhere, replaced it.
    pub fn grant_refused(&self) -> bool {
        self.refused_host().is_some() && !self.holder_paired()
    }

    /// Why this machine is not paired to the holder, when the fix is the owner's: no account
    /// session ([`NEEDS_LOGIN_REASON`]). `None` otherwise.
    pub fn pairing_reason(&self) -> Option<&'static str> {
        (self.pairing() == Pairing::NotPaired
            && self.needs_login.load(std::sync::atomic::Ordering::Relaxed))
        .then_some(NEEDS_LOGIN_REASON)
    }

    /// `"paired"`, `"not paired to holder"` or `"no holder"`, for status.
    pub fn pairing_state(&self) -> &'static str {
        match self.pairing() {
            Pairing::Paired => "paired",
            Pairing::NotPaired => "not paired to holder",
            Pairing::NoHolder => "no holder",
        }
    }

    /// The holder's paired host, redeeming an account grant first when this machine has none.
    /// A failed attempt is not repeated within [`PAIRING_RETRY`].
    pub async fn holder_host(
        &self,
        holder: &Holder,
        hosts: &dyn PairedHosts,
        account: &dyn AccountGrants,
    ) -> Option<HostView> {
        let _serial = self.attempt.lock().await;
        // A label-only holder (machine unknown) leaves the followed holder as it is.
        if holder.machine_id.is_some() {
            self.follow(holder.machine_id.clone());
        }
        let listed = hosts.list().await.unwrap_or_default();
        let refused = self.refused_host();
        if let Some(host) = listed.into_iter().find(|host| {
            usable(host)
                && is_holder(host, holder)
                && refused.as_ref().is_none_or(|(id, generation)| {
                    (id, generation) != (&host.host_id, &host.generation)
                })
        }) {
            self.set(Pairing::Paired);
            return Some(host);
        }
        {
            let mut last = self.last_attempt.lock().unwrap_or_else(|e| e.into_inner());
            let now = tokio::time::Instant::now();
            // A refused grant is re-redeemed at most once per backoff, so a holder that keeps
            // refusing never makes this machine loop on account grants.
            if (self.pairing() == Pairing::NotPaired || refused.is_some())
                && last.is_some_and(|at| now.duration_since(at) < PAIRING_RETRY)
            {
                if refused.is_some() {
                    self.set(Pairing::NotPaired);
                }
                return None;
            }
            *last = Some(now);
        }
        let Some(machine_id) = holder.machine_id.as_deref() else {
            tracing::warn!("not paired to the supervisor holder: its machine is unknown");
            self.set(Pairing::NotPaired);
            return None;
        };
        let redeemed = match account.grant_on(machine_id).await {
            Ok(grant) => hosts.redeem(grant).await,
            Err(reason) => Err(reason),
        };
        let needs_login = redeemed
            .as_ref()
            .is_err_and(|reason| reason.starts_with(crate::cli::billing::ACCOUNT_SESSION_REQUIRED));
        // The account is signed out, or signed out meanwhile, which says nothing about the
        // holder: the session of a new sign-in is tried at once instead of after the backoff.
        // Without a session an attempt ends before any network call.
        if needs_login
            || redeemed
                .as_ref()
                .is_err_and(|reason| reason.starts_with(ACCOUNT_SESSION_ENDED))
        {
            *self.last_attempt.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        let needed_login = self
            .needs_login
            .swap(needs_login, std::sync::atomic::Ordering::Relaxed);
        match redeemed {
            Ok(host) if usable(&host) => {
                tracing::info!(host_id = %host.host_id, "paired to the supervisor holder through the account");
                self.set_refused_host(None);
                self.set(Pairing::Paired);
                Some(host)
            }
            Ok(_) => {
                tracing::warn!(
                    "not paired to the supervisor holder: the grant is not machine control"
                );
                self.set(Pairing::NotPaired);
                None
            }
            Err(reason) => {
                // While signed out every forwarded call gets here: warn once.
                if needs_login && needed_login {
                    tracing::debug!(%reason, "not paired to the supervisor holder");
                } else {
                    tracing::warn!(%reason, "not paired to the supervisor holder");
                }
                self.set(Pairing::NotPaired);
                None
            }
        }
    }

    /// The holder refused `refused`'s grant on a machine-peer route with the agent-control
    /// refusal (403 marked `details.refusal = agentControl`): a grant
    /// without the account's same-machine marker. Sets it aside and redeems a fresh account
    /// grant, which carries this machine's proof; `None` when that is not possible now (no
    /// session, refused, or already tried within [`PAIRING_RETRY`]).
    pub async fn repair_refused(
        &self,
        holder: &Holder,
        hosts: &dyn PairedHosts,
        account: &dyn AccountGrants,
        refused: &HostView,
    ) -> Option<HostView> {
        tracing::info!(host_id = %refused.host_id, "the holder refused this machine's grant; redeeming a fresh one");
        self.set_refused_host(Some(refused));
        self.holder_host(holder, hosts, account).await
    }

    /// Sends `operation` to the paired holder; SUPERVISOR_STANDBY naming the holder when this
    /// machine is not paired to it. The agent-control refusal (403 marked
    /// `details.refusal = agentControl`) is answered by one fresh grant and one retry
    /// ([`Self::repair_refused`]); any other refusal is reported as it is.
    pub async fn forward(
        &self,
        holder: &Holder,
        hosts: &dyn PairedHosts,
        account: &dyn AccountGrants,
        operation: Operation,
    ) -> Result<Value, RequestFailure> {
        let Some(host) = self.holder_host(holder, hosts, account).await else {
            return Err(ferryx_hub::holder::standby_failure(
                holder.machine_id.as_deref(),
                holder.label.as_deref(),
            ));
        };
        let peer = is_peer_operation(&operation);
        let writes = holder_writes(&operation);
        let failure = |error| failure_of(error, holder, peer);
        let answer = match hosts.send(&host, operation.clone()).await {
            Err(error) if is_forbidden(&error) => {
                match self.repair_refused(holder, hosts, account, &host).await {
                    Some(repaired) => hosts.send(&repaired, operation).await.map_err(failure),
                    None => Err(failure(error)),
                }
            }
            sent => sent.map_err(failure),
        }?;
        // A lane-lifecycle write the holder refused comes back as its HTTP status.
        if writes && answer["status"].as_u64().is_none_or(|status| status == 200) {
            super::mark_changed(&answer);
        }
        Ok(answer)
    }
}

/// The pairing reason a standby reports when it cannot pair for want of an account session.
pub const NEEDS_LOGIN_REASON: &str =
    "no account session on this machine: run `ferryx account login` once";

/// The holder refused this machine's device with the agent-control access refusal (403
/// FORBIDDEN marked by [`ferryx_agent_control_proto::policy::is_agent_control_refusal`]): its grant
/// lacks the account's same-machine mark. Any other FORBIDDEN, such as a goal of another owner,
/// is the supervisor's answer and is reported as it is.
fn is_forbidden(error: &ClientError) -> bool {
    error.machine_error.as_ref().is_some_and(|machine| {
        machine.code == "FORBIDDEN"
            && ferryx_agent_control_proto::policy::is_agent_control_refusal(&machine.details)
    })
}

/// The code a standby reports when its grant on the holder predates end-to-end attach, so an
/// end-to-end-only supervisor route was refused before anything was sent: the owner re-pairs.
pub const SUPERVISOR_HOLDER_REPAIR_REQUIRED: &str =
    ferryx_hub::holder::SUPERVISOR_HOLDER_REPAIR_REQUIRED;

/// A standby desktop's read, converse, control or lane-lifecycle operation forwarded to the holder.
fn is_peer_operation(operation: &Operation) -> bool {
    matches!(
        operation,
        Operation::SupervisorRead { .. }
            | Operation::SupervisorConverse { .. }
            | Operation::SupervisorControl { .. }
            | Operation::SupervisorPeerChat { .. }
            | Operation::SupervisorPeerMemorySync { .. }
            | Operation::LaneLifecycle { .. }
    )
}

/// The holder runs a release without the peer routes: its capabilities lack `supervisorPeerV1`
/// (refused here before anything is sent), or, from a holder that advertised them, a route
/// answered 404/405 without a typed error body (the client marks such an answer with its
/// `contentTypeClass`); a typed refusal such as a goal NOT_FOUND is the holder's own answer.
fn is_outdated_holder(error: &ClientError) -> bool {
    let Some(machine) = &error.machine_error else {
        return error.code == "PAIRED_HOST_CAPABILITY_UNAVAILABLE";
    };
    let status = machine.details.get("httpStatus").and_then(Value::as_u64);
    matches!(status, Some(404 | 405)) && machine.details.contains_key("contentTypeClass")
}

/// The holder's refusal as this machine reports it; a transport failure is unavailable. A
/// holder that cannot serve a peer operation (`peer`) is reported outdated, naming it.
pub fn failure_of(error: ClientError, holder: &Holder, peer: bool) -> RequestFailure {
    let named = |code: &str, message: &str| {
        let mut failure = RequestFailure::new(code, message);
        failure.holder = Some((holder.machine_id.clone(), holder.label.clone()));
        failure
    };
    if peer && is_outdated_holder(&error) {
        return named(
            ferryx_hub::holder::SUPERVISOR_HOLDER_OUTDATED,
            "the supervisor holder runs an older Ferryx without standby desktop support; update it",
        );
    }
    let Some(machine) = error.machine_error else {
        if error.code == crate::paired_host::client::CHAT_TURN_TOO_LARGE {
            use ferryx_hub::supervisor_chat::{MAX_TURN_IMAGES, MAX_TURN_IMAGE_BYTES};
            let mut failure = RequestFailure::new(
                "PAYLOAD_TOO_LARGE",
                format!(
                    "this message is too large to send; a message takes up to {MAX_TURN_IMAGES} images of {} MB each: send fewer or smaller images, or shorter text",
                    MAX_TURN_IMAGE_BYTES / (1024 * 1024)
                ),
            );
            failure.status = 413;
            return failure;
        }
        if error.code == "REPAIR_REQUIRED" {
            return named(
                SUPERVISOR_HOLDER_REPAIR_REQUIRED,
                "this machine's pairing with the supervisor holder has no end-to-end key; pair it again",
            );
        }
        return RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            format!("the supervisor holder could not be reached: {}", error.code),
        );
    };
    let mut failure = RequestFailure::new(&machine.code, machine.message.clone());
    if machine.details.contains_key("holderMachineId")
        || machine.details.contains_key("holderLabel")
    {
        let text = |key: &str| {
            machine
                .details
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        failure.holder = Some((text("holderMachineId"), text("holderLabel")));
    }
    if let Some(user_message) = machine
        .details
        .get("userMessage")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        failure.user_message = Some(user_message);
    }
    if let Some(action) = machine.details.get("action").and_then(|value| {
        serde_json::from_value::<ferryx_hub::supervisor::request::ErrorAction>(value.clone()).ok()
    }) {
        failure.action = Some(action);
    }
    failure
}

/// The daemon's own paired-host inventory, over its control socket.
pub struct DaemonPairedHosts(pub crate::daemon::client::DaemonClient);

#[async_trait]
impl PairedHosts for DaemonPairedHosts {
    async fn list(&self) -> Result<Vec<HostView>, String> {
        self.0
            .paired_host_list()
            .await
            .map_err(|error| error.message)
    }

    async fn redeem(&self, grant: AccountGrant) -> Result<HostView, String> {
        let redeemed = if grant.saved_session {
            self.0
                .paired_host_redeem_saved_session_grant(grant.request)
                .await
        } else {
            self.0.paired_host_redeem_grant(grant.request).await
        };
        redeemed.map_err(|error| format!("{}: {}", error.code, error.message))
    }

    async fn send(&self, host: &HostView, operation: Operation) -> Result<Value, ClientError> {
        let request = OperationRequest {
            host_id: host.host_id.clone(),
            generation: host.generation,
            operation,
        };
        match self.0.paired_host_operation(request).await?.result {
            OperationResult::Supervisor(value) => Ok(value),
            _ => Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE")),
        }
    }
}

/// The daemon's paired-host inventory in process (the daemon's own service, as its control
/// socket serves it to [`DaemonPairedHosts`]).
pub struct ServicePairedHosts(pub PairedHostService);

#[async_trait]
impl PairedHosts for ServicePairedHosts {
    async fn list(&self) -> Result<Vec<HostView>, String> {
        self.0.list().await.map_err(|error| error.message)
    }

    async fn redeem(&self, grant: AccountGrant) -> Result<HostView, String> {
        let redeemed = if grant.saved_session {
            self.0.redeem_saved_session_grant(grant.request).await
        } else {
            self.0.redeem_grant(grant.request).await
        };
        redeemed.map_err(|error| format!("{}: {}", error.code, error.message))
    }

    async fn send(&self, host: &HostView, operation: Operation) -> Result<Value, ClientError> {
        let request = OperationRequest {
            host_id: host.host_id.clone(),
            generation: host.generation,
            operation,
        };
        match MachineClient::new().execute(&self.0, request).await?.result {
            OperationResult::Supervisor(value) => Ok(value),
            _ => Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE")),
        }
    }
}

/// The paired hosts a chat call goes through: in process where the inventory is installed, since a
/// turn with its images is larger than a request line to the daemon's own socket may be.
pub fn chat_hosts() -> Box<dyn PairedHosts> {
    match crate::supervisor_move::installed_hosts() {
        Some(hosts) => Box::new(ServicePairedHosts(hosts)),
        None => Box::new(DaemonPairedHosts(crate::daemon::client::DaemonClient::new())),
    }
}

/// Grants on the holder from the owner's account, with the account session the existing
/// redeem flow takes: `FERRYX_ACCOUNT_SESSION_TOKEN` for this machine's account origin when
/// set, else the session saved at `ferryx account login` / desktop link
/// ([`crate::cli::billing::resolve_session_token_or_stored`]). No session: not paired to the
/// holder. The request carries this machine's enrolled-key proof, so the account vouches for
/// it as a same-account machine in the grant the holder applies. A grant for the saved session
/// is redeemed only while that session lasts ([`AccountGrant::saved_session`]).
pub struct AccountService;

#[async_trait]
impl AccountGrants for AccountService {
    async fn grant_on(&self, holder_machine_id: &str) -> Result<AccountGrant, String> {
        use crate::remote::account_protocol::{
            AccountGrantRequest, AccountGrantResponse, AccountGrantScope,
        };
        // Reads the enrollment record and the saved session: off the async threads.
        let GrantBearer {
            origin,
            token,
            saved_session,
        } = ferryx_foundation::blocking::run_blocking(|| {
            Ok(crate::remote::auth::canonical_remote_dir()
                .ok_or_else(|| "cannot resolve the identity directory".to_owned())
                .and_then(|dir| grant_bearer_in(&dir, |key| std::env::var(key).ok())))
        })
        .await
        .map_err(|error| error.to_string())??;
        // Both read (or create) files: off the async threads.
        let (identity, attach_public_key) = ferryx_foundation::blocking::run_blocking(|| {
            Ok((
                crate::remote::auth::canonical_identity_dir()
                    .and_then(|dir| crate::remote::auth::load_or_generate_machine_identity(&dir)),
                crate::paired_host::secure_http::client_attach_public_key(),
            ))
        })
        .await
        .map_err(|error| error.to_string())?;
        let identity = identity?;
        let attach_public_key = attach_public_key.map_err(|error| error.code)?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|error| error.to_string())?;
        let machines: Vec<Value> = client
            .get(format!("{origin}/api/account/v1/machines"))
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|error| error.to_string())?
            .json()
            .await
            .map_err(|error| error.to_string())?;
        let holder = machines
            .iter()
            .find(|machine| machine["machineId"].as_str() == Some(holder_machine_id))
            .ok_or("the supervisor holder is not a machine of this account")?;
        let text = |value: &Value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        let record_id = text(&holder["machineRecordId"]);
        let enrollment_epoch = text(&holder["enrollmentEpoch"]);
        let request = AccountGrantRequest {
            machine_record_id: record_id.clone(),
            enrollment_epoch: enrollment_epoch.clone(),
            device_label: identity.display_name.clone(),
            installation_id: identity.machine_id.clone(),
            grant_scope: AccountGrantScope::Machine,
            requester_machine: Some(requester_proof(
                &identity,
                &record_id,
                &attach_public_key,
                ferryx_foundation::util::now_secs(),
            )?),
            attach_public_key,
        };
        let response = client
            .post(format!(
                "{origin}/api/account/v1/machines/{record_id}/grants"
            ))
            .bearer_auth(&token)
            .json(&request)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!(
                "the account refused a grant on the holder: {}",
                response.status()
            ));
        }
        let grant: AccountGrantResponse =
            response.json().await.map_err(|error| error.to_string())?;
        Ok(AccountGrant {
            request: RedeemGrantRequest {
                relay_origin: grant.relay_origin,
                machine_id: grant.machine_id,
                display_label: text(&holder["displayName"]),
                pairing_token: Secret(grant.pairing_token),
                machine_attach_public_key: grant.machine_attach_public_key,
                enrollment_epoch,
                account_session_token: Secret(token),
            },
            saved_session,
        })
    }
}

/// What [`grant_bearer_in`] resolves.
#[derive(Debug, PartialEq, Eq)]
pub struct GrantBearer {
    pub origin: String,
    pub token: String,
    /// `token` is the session saved on this machine, also when the environment repeats it.
    pub saved_session: bool,
}

/// The account origin and bearer [`AccountService::grant_on`] uses, from the identity directory
/// `dir`: this machine's enrollment record names the origin; the bearer is the environment's
/// session (`lookup`), else the session saved in `dir`. `Err` ("not paired to holder") without
/// an enrollment or without either session. Blocking: reads files.
pub fn grant_bearer_in<F>(dir: &std::path::Path, lookup: F) -> Result<GrantBearer, String>
where
    F: Fn(&str) -> Option<String>,
{
    let record: crate::account::enroll_client::AccountEnrollmentRecord =
        std::fs::read(dir.join(crate::account::enroll_client::ACCOUNT_ENROLLMENT_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or("this machine is not enrolled in an account")?;
    let origin = record.account_origin.trim_end_matches('/').to_owned();
    let stored = crate::account::enroll_client::load_account_session_at(
        &dir.join(crate::account::enroll_client::ACCOUNT_SESSION_FILE),
    );
    let token = session_bearer(&origin, lookup, stored.as_ref())?;
    let saved_session = stored.is_some_and(|stored| stored.session_token.trim() == token.trim());
    Ok(GrantBearer {
        origin,
        token,
        saved_session,
    })
}

/// The bearer [`grant_bearer_in`] picks: the environment's session, else the saved one.
/// `Err` ("not paired to holder") with neither.
pub fn session_bearer<F>(
    origin: &str,
    lookup: F,
    stored: Option<&crate::account::enroll_client::StoredAccountSession>,
) -> Result<String, String>
where
    F: Fn(&str) -> Option<String>,
{
    crate::cli::billing::resolve_session_token_or_stored(origin, lookup, stored)
        .map_err(|error| error.to_string())
}

pub use ferryx_remote_core::account_protocol::requester_proof;

#[cfg(any(test, feature = "test-support"))]
pub mod tests {
    use super::*;
    use crate::scoped_contracts::Epoch;

    /// The holder's agent-control access refusal as the paired-host client reports it.
    pub fn forbidden_error() -> ClientError {
        let mut details = serde_json::Map::new();
        details.insert(
            ferryx_agent_control_proto::policy::REFUSAL_DETAIL.into(),
            ferryx_agent_control_proto::policy::AGENT_CONTROL_REFUSAL.into(),
        );
        service_forbidden(details)
    }

    /// A 403 FORBIDDEN with `details`; without the marker it is the supervisor's own answer.
    pub fn service_forbidden(details: serde_json::Map<String, Value>) -> ClientError {
        ClientError {
            code: "FORBIDDEN".into(),
            machine_error: Some(Box::new(crate::remote::machine_protocol::MachineError {
                code: "FORBIDDEN".into(),
                message: "The paired host could not complete the request.".into(),
                retryable: false,
                request_id: "r1".into(),
                details,
            })),
            request_id: None,
            ambiguous: false,
        }
    }

    pub fn host(machine_id: &str, status: AuthStatus) -> HostView {
        HostView {
            host_id: format!("host-{machine_id}"),
            relay_origin: "https://relay.test".into(),
            machine_id: machine_id.into(),
            display_label: "Laptop B".into(),
            grant_scope: GrantScope::Machine,
            generation: Epoch(1),
            auth_status: status,
            online: true,
            ssh_host_id: None,
            device_id: None,
            unavailable_reason: None,
            published_origins: Vec::new(),
        }
    }

    pub fn holder() -> Holder {
        Holder {
            machine_id: Some("mach-b".into()),
            label: Some("Laptop B".into()),
        }
    }

    /// Paired hosts that start empty; a redeem adds the holder, or re-pairs it in the next
    /// generation as the inventory does. Sends are recorded.
    /// With `refuse_redeem` every redeem is recorded and then refused.
    #[derive(Default)]
    pub struct FakeHosts {
        pub hosts: parking_lot::Mutex<Vec<HostView>>,
        pub redeemed: parking_lot::Mutex<Vec<String>>,
        pub sent: parking_lot::Mutex<Vec<(String, Value)>>,
        pub refuse_redeem: bool,
        /// How many next redeems are refused because the account signed out meanwhile.
        pub end_sessions: std::sync::atomic::AtomicUsize,
        /// How many next sends the holder answers 403 FORBIDDEN (an unmarked grant).
        pub forbid_sends: std::sync::atomic::AtomicUsize,
        /// How many next sends the holder's supervisor refuses with an ordinary FORBIDDEN.
        pub refuse_sends: std::sync::atomic::AtomicUsize,
        /// The holder's next answers, in order, once the refusals above are spent; a plain
        /// `{ok: true}` after them.
        pub replies: parking_lot::Mutex<std::collections::VecDeque<Result<Value, ClientError>>>,
        /// What the inventory reads once anything was sent (the inventory changing under a call).
        pub list_after_send: parking_lot::Mutex<Option<Result<Vec<HostView>, String>>>,
    }

    #[async_trait]
    impl PairedHosts for FakeHosts {
        async fn list(&self) -> Result<Vec<HostView>, String> {
            if !self.sent.lock().is_empty() {
                if let Some(listing) = self.list_after_send.lock().clone() {
                    return listing;
                }
            }
            Ok(self.hosts.lock().clone())
        }
        async fn redeem(&self, grant: AccountGrant) -> Result<HostView, String> {
            let request = grant.request;
            self.redeemed.lock().push(request.machine_id.clone());
            if self.refuse_redeem {
                return Err("PAIRING_REFUSED: the relay refused the grant".into());
            }
            let ended = &self.end_sessions;
            if ended.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                ended.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                return Err(format!("{ACCOUNT_SESSION_ENDED}: the account signed out"));
            }
            let mut paired = host(&request.machine_id, AuthStatus::Paired);
            let mut listed = self.hosts.lock();
            if let Some(previous) = listed
                .iter()
                .position(|known| known.host_id == paired.host_id)
            {
                paired.generation =
                    crate::scoped_contracts::Epoch(listed[previous].generation.0 + 1);
                listed.remove(previous);
            }
            listed.push(paired.clone());
            Ok(paired)
        }
        async fn send(&self, host: &HostView, operation: Operation) -> Result<Value, ClientError> {
            let forbid = &self.forbid_sends;
            if forbid.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                forbid.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                return Err(forbidden_error());
            }
            let refuse = &self.refuse_sends;
            if refuse.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                refuse.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                return Err(service_forbidden(Default::default()));
            }
            let body = match operation {
                Operation::SupervisorObserve { observation } => observation,
                Operation::SupervisorRequest { envelope } => envelope,
                Operation::SupervisorRead { request, .. } => serde_json::json!({ "read": request }),
                Operation::SupervisorConverse { input, .. } => {
                    serde_json::json!({ "converse": input })
                }
                Operation::SupervisorControl { action, .. } => {
                    serde_json::json!({ "control": action })
                }
                Operation::LaneLifecycle {
                    operation,
                    body,
                    ..
                } => {
                    serde_json::json!({ "lifecycle": operation, "body": body })
                }
                _ => Value::Null,
            };
            self.sent.lock().push((host.host_id.clone(), body));
            self.replies
                .lock()
                .pop_front()
                .unwrap_or_else(|| Ok(serde_json::json!({"ok": true})))
        }
    }

    /// The account service stand-in: grants on any holder, or has no session.
    pub struct FakeAccount {
        pub session: bool,
        pub grants: parking_lot::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl AccountGrants for FakeAccount {
        async fn grant_on(&self, holder_machine_id: &str) -> Result<AccountGrant, String> {
            if !self.session {
                return Err("ACCOUNT_SESSION_REQUIRED".into());
            }
            self.grants.lock().push(holder_machine_id.to_owned());
            Ok(AccountGrant {
                request: RedeemGrantRequest {
                    relay_origin: "https://relay.test".into(),
                    machine_id: holder_machine_id.into(),
                    display_label: "Laptop B".into(),
                    pairing_token: Secret("pt".into()),
                    machine_attach_public_key: "k".into(),
                    enrollment_epoch: "1".into(),
                    account_session_token: Secret("s".into()),
                },
                saved_session: true,
            })
        }
    }

    #[tokio::test]
    async fn a_standby_without_a_grant_on_the_holder_redeems_one_and_reports_paired() {
        let link = HolderLink::new();
        let hosts = FakeHosts::default();
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        assert_eq!(link.pairing_state(), "no holder");
        let observation =
            serde_json::json!({"kind": "keystrokes", "sessionId": "pane-1", "nowMs": 1});
        let answer = link
            .forward(
                &holder(),
                &hosts,
                &account,
                Operation::SupervisorObserve {
                    observation: observation.clone(),
                },
            )
            .await
            .unwrap();
        assert_eq!(answer["ok"], true);
        assert_eq!(
            *account.grants.lock(),
            vec!["mach-b".to_owned()],
            "one account grant on the holder"
        );
        assert_eq!(*hosts.redeemed.lock(), vec!["mach-b".to_owned()]);
        assert_eq!(
            *hosts.sent.lock(),
            vec![("host-mach-b".to_owned(), observation)]
        );
        assert!(link.holder_paired());
        assert_eq!(link.pairing_state(), "paired");
        // Already paired: no second grant.
        link.forward(
            &holder(),
            &hosts,
            &account,
            Operation::SupervisorObserve {
                observation: Value::Null,
            },
        )
        .await
        .unwrap();
        assert_eq!(account.grants.lock().len(), 1);
    }

    /// A paired host is the holder by machine id only: another machine that shares the
    /// holder's display label is never forwarded to.
    #[tokio::test]
    async fn a_host_sharing_the_holders_label_is_not_the_holder() {
        let link = HolderLink::new();
        let hosts = FakeHosts::default();
        hosts.hosts.lock().push(host("mach-x", AuthStatus::Paired));
        assert_eq!(hosts.hosts.lock()[0].display_label, holder().label.unwrap());
        let account = FakeAccount {
            session: false,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        let refused = link
            .forward(
                &holder(),
                &hosts,
                &account,
                Operation::SupervisorObserve {
                    observation: Value::Null,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code, ferryx_hub::holder::SUPERVISOR_STANDBY);
        assert!(
            hosts.sent.lock().is_empty(),
            "nothing went to the look-alike host"
        );
        assert_eq!(link.pairing_state(), "not paired to holder");
    }

    #[tokio::test]
    async fn without_an_account_session_the_standby_is_not_paired_and_refuses_with_the_holder() {
        let link = HolderLink::new();
        let hosts = FakeHosts::default();
        let account = FakeAccount {
            session: false,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        let refused = link
            .forward(
                &holder(),
                &hosts,
                &account,
                Operation::SupervisorRequest {
                    envelope: Value::Null,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code, ferryx_hub::holder::SUPERVISOR_STANDBY);
        assert_eq!(
            refused.holder,
            Some((Some("mach-b".into()), Some("Laptop B".into())))
        );
        assert!(!link.holder_paired());
        assert_eq!(link.pairing_state(), "not paired to holder");
        assert!(hosts.sent.lock().is_empty(), "nothing forwarded");
    }

    /// Status follows the role: a known holder is "not paired to holder" before any attempt,
    /// stays "paired" while the same holder is named, and a new holder starts over.
    #[tokio::test]
    async fn the_pairing_state_follows_the_holder_the_role_names() {
        let link = HolderLink::new();
        link.note_holder(Some(&holder()));
        assert_eq!(link.pairing_state(), "not paired to holder");
        let hosts = FakeHosts::default();
        hosts.hosts.lock().push(host("mach-b", AuthStatus::Paired));
        let account = FakeAccount {
            session: false,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        assert!(link
            .holder_host(&holder(), &hosts, &account)
            .await
            .is_some());
        link.note_holder(Some(&holder()));
        assert_eq!(
            link.pairing_state(),
            "paired",
            "the same holder keeps its pairing"
        );
        let other = Holder {
            machine_id: Some("mach-c".into()),
            label: None,
        };
        link.note_holder(Some(&other));
        assert_eq!(link.pairing_state(), "not paired to holder");
        link.note_holder(None);
        assert_eq!(link.pairing_state(), "no holder");
    }

    const ORIGIN: &str = "https://account.test";

    /// The daemon carries no account env: the session saved owner-only at login is the grant's
    /// bearer. The saved file is mode 0600 on Unix.
    #[test]
    fn with_the_env_unset_the_grant_uses_the_saved_session_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join(crate::account::enroll_client::ACCOUNT_SESSION_FILE);
        crate::account::enroll_client::save_account_session_at(&path, ORIGIN, "file-session")
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let stored = crate::account::enroll_client::load_account_session_at(&path);
        assert_eq!(
            session_bearer(ORIGIN, |_| None, stored.as_ref()).unwrap(),
            "file-session"
        );
    }

    /// The environment still wins over the saved session, and the saved one is never sent to
    /// another account origin.
    #[test]
    fn the_env_session_wins_over_the_saved_file_and_the_file_stays_with_its_origin() {
        let stored = crate::account::enroll_client::StoredAccountSession {
            account_origin: ORIGIN.into(),
            session_token: "file-session".into(),
        };
        let env = |key: &str| match key {
            crate::cli::billing::SESSION_TOKEN_ENV => Some("env-session".to_string()),
            crate::cli::billing::SESSION_ORIGIN_ENV => Some(ORIGIN.to_string()),
            _ => None,
        };
        assert_eq!(
            session_bearer(ORIGIN, env, Some(&stored)).unwrap(),
            "env-session"
        );
        assert!(session_bearer("https://other.test", |_| None, Some(&stored)).is_err());
    }

    /// The bearer `AccountService::grant_on` resolves from an identity directory: the
    /// enrollment names the origin; with neither env nor saved session it fails with
    /// ACCOUNT_SESSION_REQUIRED (the standby's "run ferryx account login" reason); the session
    /// saved there is used once written; the environment still wins over it.
    #[test]
    fn the_grant_bearer_comes_from_the_saved_session_in_the_identity_dir_unless_the_env_names_one()
    {
        let dir = tempfile::tempdir().unwrap();
        assert!(grant_bearer_in(dir.path(), |_| None)
            .unwrap_err()
            .contains("not enrolled"));
        let record = crate::account::enroll_client::AccountEnrollmentRecord {
            account_id: "acct-1".into(),
            machine_record_id: "rec-1".into(),
            account_origin: format!("{ORIGIN}/"),
            relay_origin: "https://relay.test".into(),
            enrollment_epoch: "1".into(),
            enrolled_at: 1,
            device_key_omitted: false,
        };
        crate::remote::auth::write_private_json(
            &dir.path()
                .join(crate::account::enroll_client::ACCOUNT_ENROLLMENT_FILE),
            &record,
        )
        .unwrap();

        let missing = grant_bearer_in(dir.path(), |_| None).unwrap_err();
        assert!(
            missing.starts_with(crate::cli::billing::ACCOUNT_SESSION_REQUIRED),
            "{missing}"
        );

        crate::account::enroll_client::save_account_session_at(
            &dir.path()
                .join(crate::account::enroll_client::ACCOUNT_SESSION_FILE),
            ORIGIN,
            "file-session",
        )
        .unwrap();
        assert_eq!(
            grant_bearer_in(dir.path(), |_| None).unwrap(),
            GrantBearer {
                origin: ORIGIN.into(),
                token: "file-session".into(),
                saved_session: true,
            }
        );

        // Only the saved session ends with a sign-out, also when the environment repeats it.
        for (token, saved_session) in [("env-session", false), ("file-session", true)] {
            let env = |key: &str| match key {
                crate::cli::billing::SESSION_TOKEN_ENV => Some(token.to_string()),
                crate::cli::billing::SESSION_ORIGIN_ENV => Some(ORIGIN.to_string()),
                _ => None,
            };
            let bearer = grant_bearer_in(dir.path(), env).unwrap();
            assert_eq!(
                (bearer.token.as_str(), bearer.saved_session),
                (token, saved_session)
            );
        }
    }

    /// Signing out while the holder is being paired says nothing about the holder: a new sign-in
    /// is tried at once, also when something was forwarded while signed out, while a refused grant
    /// waits out the backoff.
    #[tokio::test(start_paused = true)]
    async fn a_sign_out_during_the_pairing_does_not_hold_the_next_attempt() {
        let link = HolderLink::new();
        let hosts = FakeHosts {
            end_sessions: std::sync::atomic::AtomicUsize::new(1),
            ..FakeHosts::default()
        };
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        assert!(link
            .holder_host(&holder(), &hosts, &account)
            .await
            .is_none());
        assert_eq!(link.pairing_state(), "not paired to holder");
        let signed_out = FakeAccount {
            session: false,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        assert!(link
            .holder_host(&holder(), &hosts, &signed_out)
            .await
            .is_none());
        assert_eq!(link.pairing_reason(), Some(NEEDS_LOGIN_REASON));
        assert!(link
            .holder_host(&holder(), &hosts, &account)
            .await
            .is_some());
        assert_eq!(link.pairing_state(), "paired");
    }

    /// MAJOR-A: a standby paired before the account vouched for machines (e.g. by the desktop)
    /// holds a grant the holder refuses with 403 when agent control is off. The first 403
    /// redeems exactly one fresh account grant and the forward is retried once on it.
    #[tokio::test]
    async fn a_forbidden_holder_grant_is_replaced_by_one_account_grant_and_the_forward_retried() {
        let link = HolderLink::new();
        let hosts = FakeHosts {
            forbid_sends: std::sync::atomic::AtomicUsize::new(1),
            ..FakeHosts::default()
        };
        hosts.hosts.lock().push(host("mach-b", AuthStatus::Paired));
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };

        let sent = link
            .forward(
                &holder(),
                &hosts,
                &account,
                Operation::SupervisorObserve {
                    observation: serde_json::json!({"n": 1}),
                },
            )
            .await
            .unwrap();

        assert_eq!(sent["ok"], true);
        assert_eq!(
            *account.grants.lock(),
            vec!["mach-b".to_owned()],
            "exactly one account grant"
        );
        assert_eq!(
            *hosts.redeemed.lock(),
            vec!["mach-b".to_owned()],
            "exactly one redeem"
        );
        let listed = hosts.hosts.lock().clone();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].generation,
            crate::scoped_contracts::Epoch(2),
            "the grant was re-paired"
        );
        assert_eq!(
            *hosts.sent.lock(),
            vec![("host-mach-b".to_owned(), serde_json::json!({"n": 1}))]
        );
        assert_eq!(link.pairing_state(), "paired");
    }

    /// A holder that keeps answering 403 after the fresh grant does not make the standby loop:
    /// one redeem, the refusal is reported, and the next forward inside the pairing backoff
    /// redeems nothing more.
    #[tokio::test(start_paused = true)]
    async fn a_second_forbidden_answer_does_not_redeem_again_inside_the_backoff() {
        let link = HolderLink::new();
        let hosts = FakeHosts {
            forbid_sends: std::sync::atomic::AtomicUsize::new(usize::MAX),
            ..FakeHosts::default()
        };
        hosts.hosts.lock().push(host("mach-b", AuthStatus::Paired));
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        let request = || Operation::SupervisorRequest {
            envelope: Value::Null,
        };

        let refused = link
            .forward(&holder(), &hosts, &account, request())
            .await
            .unwrap_err();
        assert_eq!(refused.code, "FORBIDDEN");
        assert_eq!(account.grants.lock().len(), 1);
        assert_eq!(hosts.redeemed.lock().len(), 1);

        tokio::time::advance(PAIRING_RETRY - Duration::from_secs(1)).await;
        let refused = link
            .forward(&holder(), &hosts, &account, request())
            .await
            .unwrap_err();
        assert_eq!(refused.code, "FORBIDDEN");
        assert_eq!(
            account.grants.lock().len(),
            1,
            "no second grant inside the backoff"
        );
        assert_eq!(
            hosts.redeemed.lock().len(),
            1,
            "no second redeem inside the backoff"
        );
        assert_eq!(link.pairing_state(), "not paired to holder");

        // Still inside the backoff the refused grant is not used at all.
        let standby = link
            .forward(&holder(), &hosts, &account, request())
            .await
            .unwrap_err();
        assert_eq!(standby.code, ferryx_hub::holder::SUPERVISOR_STANDBY);
        assert_eq!(hosts.redeemed.lock().len(), 1);
        assert!(hosts.sent.lock().is_empty());
    }

    /// A pairing made elsewhere (the owner's own re-pair) ends the refusal: a later transport
    /// failure is an unreachable holder, not a refused grant.
    #[tokio::test]
    async fn a_holder_paired_again_elsewhere_is_no_longer_reported_as_refusing() {
        let link = HolderLink::new();
        let hosts = FakeHosts {
            forbid_sends: std::sync::atomic::AtomicUsize::new(1),
            ..FakeHosts::default()
        };
        hosts.hosts.lock().push(host("mach-b", AuthStatus::Paired));
        let account = FakeAccount {
            session: false,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        let request = || Operation::SupervisorRequest {
            envelope: Value::Null,
        };
        let refused = link
            .forward(&holder(), &hosts, &account, request())
            .await
            .unwrap_err();
        assert_eq!(refused.code, "FORBIDDEN");
        assert!(link.grant_refused());

        hosts.hosts.lock()[0].generation = Epoch(2);
        hosts
            .replies
            .lock()
            .push_back(Err(ClientError::local("TIMEOUT")));
        let unreachable = link
            .forward(&holder(), &hosts, &account, request())
            .await
            .unwrap_err();
        assert_eq!(unreachable.code, "SUPERVISOR_UNAVAILABLE");
        assert!(!link.grant_refused());
    }

    /// A write the holder accepted keeps its answer when this machine's bot is switched away
    /// meanwhile; a read of the holder does not.
    #[tokio::test]
    async fn only_a_forwarded_write_survives_a_switch_of_the_bot() {
        use crate::hub_runtime as hub;
        let _guard = hub::HOSTED_TEST_LOCK.lock().await;
        let bot = |id| ferryx_hub::supervisor_home::SupervisorId::parse(id).unwrap();
        let prev = hub::set_hosted_state_for_test(None);
        let link = HolderLink::new();
        let hosts = FakeHosts::default();
        hosts.hosts.lock().push(host("mach-b", AuthStatus::Paired));
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };

        for (action, replaced) in [("pause", false), ("lessons_list", true)] {
            hub::set_hosted_state_for_test(Some(hub::HostedBot::Bot(bot("work"))));
            let (hosted, refusal) = hub::with_admitted(Some(bot("work")), async {
                link.forward(
                    &holder(),
                    &hosts,
                    &account,
                    Operation::SupervisorRequest {
                        envelope: serde_json::json!({ "action": action }),
                    },
                )
                .await
                .unwrap();
                hub::set_hosted_state_for_test(Some(hub::HostedBot::Bot(bot("ops"))));
                hub::admitted_is_hosted()
            })
            .await;
            assert!(!hosted, "{action}");
            assert_eq!(refusal.is_some(), replaced, "{action}");
        }
        hub::set_hosted_state_for_test(prev);
    }

    /// F4 MINOR-1: an ordinary FORBIDDEN from the holder's supervisor (a goal of another owner)
    /// is reported as it is: no grant is redeemed and the grant is not set aside.
    #[tokio::test]
    async fn an_ordinary_forbidden_is_reported_without_redeeming_a_grant() {
        let link = HolderLink::new();
        let hosts = FakeHosts {
            refuse_sends: std::sync::atomic::AtomicUsize::new(2),
            ..FakeHosts::default()
        };
        hosts.hosts.lock().push(host("mach-b", AuthStatus::Paired));
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        for _ in 0..2 {
            let refused = link
                .forward(
                    &holder(),
                    &hosts,
                    &account,
                    Operation::SupervisorRequest {
                        envelope: Value::Null,
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(refused.code, "FORBIDDEN");
        }
        assert!(account.grants.lock().is_empty(), "no account grant");
        assert!(hosts.redeemed.lock().is_empty(), "no redeem");
        assert_eq!(link.pairing_state(), "paired", "the grant stays in use");
        link.forward(
            &holder(),
            &hosts,
            &account,
            Operation::SupervisorRequest {
                envelope: Value::Null,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            hosts.sent.lock().len(),
            1,
            "the next request goes out on the same grant"
        );
    }

    /// A turn past the holder's limit is reported as too large, not as an unreachable holder.
    #[test]
    fn a_turn_that_is_too_large_says_so() {
        let error = ClientError::local(crate::paired_host::client::CHAT_TURN_TOO_LARGE);
        let failure = failure_of(error, &holder(), true);
        assert_eq!(failure.code, "PAYLOAD_TOO_LARGE");
        assert_eq!(failure.status, 413);
        assert!(failure.message.contains("too large"), "{}", failure.message);
        assert!(!failure.message.contains("reached"), "{}", failure.message);
    }

    /// Without the holder's end-to-end attach key a peer route is refused locally; the standby
    /// reports a re-pair naming the holder, not an unreachable supervisor.
    #[test]
    fn a_local_repair_refusal_is_reported_as_holder_repair_required() {
        let failure = failure_of(ClientError::local("REPAIR_REQUIRED"), &holder(), true);
        assert_eq!(failure.code, SUPERVISOR_HOLDER_REPAIR_REQUIRED);
        assert_eq!(failure.status, 409);
        assert_eq!(
            failure.holder,
            Some((Some("mach-b".into()), Some("Laptop B".into())))
        );
        assert_eq!(failure.to_json()["holderLabel"], "Laptop B");
        assert_eq!(
            failure_of(ClientError::local("TIMEOUT"), &holder(), true).code,
            "SUPERVISOR_UNAVAILABLE"
        );
    }

    /// A holder whose capabilities lack `supervisorPeerV1` (refused before sending), or whose
    /// peer route answers an untyped 404/405, is outdated and named; a typed NOT_FOUND from the
    /// holder's supervisor is its own answer, and an older holder refusing a non-peer operation
    /// stays what it was.
    #[test]
    fn a_holder_without_the_peer_routes_is_reported_outdated() {
        let untyped = |status: u16| {
            crate::paired_host::client::map_operation_http_error(
                reqwest::StatusCode::from_u16(status).unwrap(),
                None,
                None,
                b"",
            )
        };
        for error in [
            ClientError::local("PAIRED_HOST_CAPABILITY_UNAVAILABLE"),
            untyped(404),
            untyped(405),
        ] {
            let failure = failure_of(error.clone(), &holder(), true);
            assert_eq!(
                failure.code,
                ferryx_hub::holder::SUPERVISOR_HOLDER_OUTDATED,
                "{error:?}"
            );
            assert_eq!(failure.status, 409);
            assert_eq!(
                failure.holder,
                Some((Some("mach-b".into()), Some("Laptop B".into())))
            );
        }
        let typed = crate::paired_host::client::map_operation_http_error(
            reqwest::StatusCode::NOT_FOUND,
            Some(&reqwest::header::HeaderValue::from_static("application/json")),
            None,
            br#"{"error":{"code":"NOT_FOUND","message":"no such goal","retryable":false,"requestId":"3941b9de-b16d-4d9a-ae0a-118f90fd91f4","details":{}}}"#,
        );
        assert_eq!(failure_of(typed, &holder(), true).code, "NOT_FOUND");
        assert_eq!(
            failure_of(
                ClientError::local("PAIRED_HOST_CAPABILITY_UNAVAILABLE"),
                &holder(),
                false
            )
            .code,
            "SUPERVISOR_UNAVAILABLE"
        );
    }

    /// The capability refusal reaches the caller through `forward` as the outdated holder: one
    /// attempt, nothing redeemed, the call not repeated.
    #[tokio::test]
    async fn a_forwarded_peer_call_to_an_outdated_holder_is_refused_once() {
        let link = HolderLink::new();
        let hosts = FakeHosts::default();
        hosts.hosts.lock().push(host("mach-b", AuthStatus::Paired));
        hosts.replies.lock().push_back(Err(ClientError::local(
            "PAIRED_HOST_CAPABILITY_UNAVAILABLE",
        )));
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        let refused = link
            .forward(
                &holder(),
                &hosts,
                &account,
                Operation::SupervisorControl {
                    action: serde_json::json!({"action": "globalPause", "paused": true}),
                    supervisor_id: None,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code, ferryx_hub::holder::SUPERVISOR_HOLDER_OUTDATED);
        assert_eq!(hosts.sent.lock().len(), 1);
        assert!(account.grants.lock().is_empty());
    }

    /// Without an account session the not-paired state carries the fix: `ferryx account login`.
    #[tokio::test]
    async fn without_a_session_the_pairing_reason_names_account_login() {
        let link = HolderLink::new();
        let hosts = FakeHosts::default();
        let account = FakeAccount {
            session: false,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        assert_eq!(link.pairing_reason(), None);
        assert!(link
            .holder_host(&holder(), &hosts, &account)
            .await
            .is_none());
        assert_eq!(link.pairing_state(), "not paired to holder");
        assert_eq!(link.pairing_reason(), Some(NEEDS_LOGIN_REASON));

        let link = HolderLink::new();
        let refusing = FakeHosts {
            refuse_redeem: true,
            ..FakeHosts::default()
        };
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        assert!(link
            .holder_host(&holder(), &refusing, &account)
            .await
            .is_none());
        assert_eq!(
            link.pairing_reason(),
            None,
            "a refused redeem is not a missing session"
        );
    }

    #[test]
    fn failure_of_propagates_user_message_and_error_action_from_holder_details() {
        use ferryx_hub::supervisor::request::ErrorAction;

        let mut details = serde_json::Map::new();
        details.insert("holderMachineId".into(), serde_json::json!("mach-b"));
        details.insert("holderLabel".into(), serde_json::json!("Laptop B"));
        details.insert(
            "userMessage".into(),
            serde_json::json!("Reconnect to Laptop B to continue."),
        );
        details.insert(
            "action".into(),
            serde_json::json!({
                "kind": "reconnect",
                "target": "mach-b",
                "label": "Reconnect now"
            }),
        );
        let err = ClientError {
            code: "SUPERVISOR_UNAVAILABLE".into(),
            machine_error: Some(Box::new(crate::remote::machine_protocol::MachineError {
                code: "SUPERVISOR_UNAVAILABLE".into(),
                message: "holder unreachable".into(),
                retryable: true,
                request_id: "req-act-1".into(),
                details,
            })),
            request_id: None,
            ambiguous: false,
        };

        let failure = failure_of(err, &holder(), true);
        assert_eq!(
            failure.user_message.as_deref(),
            Some("Reconnect to Laptop B to continue.")
        );
        assert_eq!(
            failure.action,
            Some(ErrorAction::Reconnect {
                target: "mach-b".into(),
                label: "Reconnect now".into(),
            })
        );
        assert_eq!(
            failure.holder,
            Some((Some("mach-b".into()), Some("Laptop B".into())))
        );
    }

    #[tokio::test]
    async fn a_forwarded_lane_lifecycle_call_to_an_outdated_holder_maps_to_holder_outdated() {
        let link = HolderLink::new();
        let hosts = FakeHosts::default();
        hosts.hosts.lock().push(host("mach-b", AuthStatus::Paired));
        hosts.replies.lock().push_back(Err(ClientError::local(
            "PAIRED_HOST_CAPABILITY_UNAVAILABLE",
        )));
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        let refused = link
            .forward(
                &holder(),
                &hosts,
                &account,
                Operation::LaneLifecycle {
                    operation: "order".into(),
                    body: serde_json::json!({ "workspaceId": "ferryx", "identifiers": [] }),
                    supervisor_id: None,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code, ferryx_hub::holder::SUPERVISOR_HOLDER_OUTDATED);
        assert_eq!(hosts.sent.lock().len(), 1);
    }
}
