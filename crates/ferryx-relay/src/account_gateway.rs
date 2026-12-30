//! The boundary between the relay server and the account service.
//!
//! Every relay-to-account operation goes through [`AccountGateway`] with plain serializable
//! inputs and outputs, so `relay_server.rs` never reads or writes the account store or billing
//! itself. [`LocalAccountGateway`] answers from the in-process [`AccountState`].
//!
//! [`AccountGatewayError::Refused`] is an answer from the account service;
//! [`AccountGatewayError::Unavailable`] means no usable answer was produced. Callers fail closed
//! on either one.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::http::{header::AUTHORIZATION, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::relay_server::{ForwardKey, MACHINE_REVOKED_REASON};
use ferryx_account::service::{AccountState, ApiError, MachineLivenessProbe, MachineRevokedHook};
use ferryx_account::store::{token_hash, MachineRecord, SupervisorLeaseRecord};
use ferryx_account::supervisor_bots::{self as bots, BotError};
use ferryx_account::supervisor_lease as lease;
use ferryx_foundation::util::now_secs;
use ferryx_remote_core::relay_protocol::{
    SupervisorBotAck, SupervisorBotOutcome, SupervisorBotRequest, SupervisorLeaseAck,
    SupervisorLeaseOutcome, SupervisorLeaseRequest, SUPERVISOR_LEASE_CAPABILITY,
    SUPERVISOR_LEASE_V2_CAPABILITY, SUPERVISOR_LEASE_V3_CAPABILITY,
};
use ferryx_remote_core::supervisor_lease::{self as lease_core, LeaseError};

pub const ACCOUNT_UNAVAILABLE_CODE: &str = "ACCOUNT_UNAVAILABLE";
pub const ACCOUNT_ENTITLEMENT_UNAVAILABLE_CODE: &str = "ACCOUNT_ENTITLEMENT_UNAVAILABLE";
pub(crate) const LEASE_UNSUPPORTED: &str = lease_core::LEASE_UNSUPPORTED;
pub const MACHINE_TOUCH_INTERVAL: std::time::Duration =
    ferryx_account::service::MACHINE_TOUCH_INTERVAL;

/// End of the startup lease quarantine for a relay started at `started_at`: the longest a
/// holder can keep running on a renew another relay answered before this one started.
pub fn lease_quarantine_end(started_at: u64) -> u64 {
    started_at + lease_core::TTL_SECS + lease_core::GRACE_SECS
}

/// Advances the supervisor lease epoch of the account store in `dir` and returns the new epoch.
///
/// A standby promotion runs this (`ferryx-relay bump-lease-epoch`) after the relay is stopped
/// and the read-only marker is gone, before the relay starts writable, so every fence the old
/// primary issued is below every fence the promoted relay grants. Refused while the marker is
/// still present.
pub fn bump_supervisor_lease_epoch(dir: &std::path::Path) -> Result<u64, String> {
    lease::lease_transaction(dir, |tx| lease::bump_relay_epoch(tx))
        .map_err(|error: LeaseError| error.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AccountRole {
    Primary,
    Standby,
    Relay,
    /// A data node: it asks its control relay.
    Node,
}

impl AccountRole {
    pub fn as_str(self) -> &'static str {
        match self {
            AccountRole::Primary => "primary",
            AccountRole::Standby => "standby",
            AccountRole::Relay => "relay",
            AccountRole::Node => "node",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountRefusal {
    pub status: u16,
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Box<serde_json::Value>>,
}

impl AccountRefusal {
    pub fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status: status.as_u16(),
            code: code.into(),
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(Box::new(details));
        self
    }
}

impl From<ApiError> for AccountRefusal {
    fn from(error: ApiError) -> Self {
        Self {
            status: error.status.as_u16(),
            code: error.code.to_string(),
            message: error.message,
            details: error.details.map(Box::new),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ErrorBody<'a> {
    code: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: &'a Option<Box<serde_json::Value>>,
}

impl IntoResponse for AccountRefusal {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (
            status,
            Json(ErrorBody {
                code: &self.code,
                message: &self.message,
                details: &self.details,
            }),
        )
            .into_response()
    }
}

/// Why an [`AccountGateway`] operation did not succeed.
///
/// `Refused` carries the account service's own status and body. `Unavailable` renders as `503`
/// (`unavailable` on control-socket acks) and never authorizes anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum AccountGatewayError {
    Refused(AccountRefusal),
    Unavailable { code: String, message: String },
}

impl AccountGatewayError {
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::Unavailable {
            code: ACCOUNT_UNAVAILABLE_CODE.to_string(),
            message: message.into(),
        }
    }

    pub fn code(&self) -> &str {
        match self {
            AccountGatewayError::Refused(refusal) => &refusal.code,
            AccountGatewayError::Unavailable { code, .. } => code,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            AccountGatewayError::Refused(refusal) => &refusal.message,
            AccountGatewayError::Unavailable { message, .. } => message,
        }
    }
}

impl std::fmt::Display for AccountGatewayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AccountGatewayError::Refused(refusal) => {
                write!(
                    f,
                    "{} ({}): {}",
                    refusal.code, refusal.status, refusal.message
                )
            }
            AccountGatewayError::Unavailable { code, message } => {
                write!(f, "{code}: {message}")
            }
        }
    }
}

impl IntoResponse for AccountGatewayError {
    fn into_response(self) -> Response {
        match self {
            AccountGatewayError::Refused(refusal) => refusal.into_response(),
            AccountGatewayError::Unavailable { code, message } => {
                AccountRefusal::new(StatusCode::SERVICE_UNAVAILABLE, code, message).into_response()
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthorizeCallerRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer: Option<String>,
    pub machine_id: String,
}

impl std::fmt::Debug for AuthorizeCallerRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorizeCallerRequest")
            .field("bearer", &self.bearer.as_ref().map(|_| "[REDACTED]"))
            .field("machine_id", &self.machine_id)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthorizedCaller {
    pub user_id: String,
}

/// Who the bearer of an [`AuthorizeCallerRequest`] is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum CallerAuthorization {
    /// A session of the account that owns the machine, allowed to use it remotely.
    Session(AuthorizedCaller),
    /// Not resolved to an account session, with the account service's own answer (a store read
    /// error included). The bearer may still be a device token of the machine.
    NotASession(AccountRefusal),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineEntitlementRequest {
    pub machine_id: String,
    /// The machine's control channel was admitted for its account enrollment, so without one the
    /// machine was revoked.
    #[serde(default)]
    pub account_enrolled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlAdmissionRequest {
    pub machine_id: String,
    pub public_key: String,
    /// The route epoch the daemon came with. Only a data node asks for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_epoch: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlAdmissionOutcome {
    pub account_enrolled: bool,
    /// Names that enrollment. Only the in-process account service gives it: a data node hears from
    /// control when an enrollment ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrollment_id: Option<String>,
    /// Control has bound the machine to this key, so the relay keeps no binding of its own.
    #[serde(default)]
    pub binds_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backfill_owner_user_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TouchMachineRequest {
    pub machine_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackfillDeviceKeyRequest {
    pub machine_id: String,
    pub owner_user_id: String,
    pub public_key: String,
    pub device_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuspensionTargetsRequest {
    pub machine_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuspensionTargets {
    pub owners: HashSet<String>,
    pub machines: HashSet<String>,
}

/// What a relay serves: machines, and the token hashes of the account sessions behind its sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldAccessRequest {
    pub machine_ids: HashSet<String>,
    pub account_sessions: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldAccess {
    /// The current enrollment id of each of the machines that is enrolled.
    pub enrollments: HashMap<String, String>,
    /// The account sessions that signed out or expired.
    pub ended_sessions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorLeaseCall {
    pub machine_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key: Option<String>,
    pub request: SupervisorLeaseRequest,
    pub now: u64,
    pub quarantine_until: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorBotCall {
    pub machine_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key: Option<String>,
    pub request: SupervisorBotRequest,
    pub now: u64,
}

#[async_trait::async_trait]
pub trait AccountGateway: Send + Sync {
    async fn role(&self) -> Result<AccountRole, AccountGatewayError>;

    /// Authorizes an account session for a machine of its account, billing included.
    async fn authorize_caller_for_machine(
        &self,
        request: AuthorizeCallerRequest,
    ) -> Result<CallerAuthorization, AccountGatewayError>;

    /// The billing gate for a caller that is not an account session but holds a device token: it
    /// applies to the machine's enrolled owner, and a machine that never enrolled with this
    /// account is outside billing. One whose enrollment is gone gets 403 `MACHINE_REVOKED`.
    async fn check_machine_entitlement(
        &self,
        request: MachineEntitlementRequest,
    ) -> Result<(), AccountGatewayError>;

    async fn authorize_control_admission(
        &self,
        request: ControlAdmissionRequest,
    ) -> Result<ControlAdmissionOutcome, AccountGatewayError>;

    async fn touch_machine_last_seen(
        &self,
        request: TouchMachineRequest,
    ) -> Result<(), AccountGatewayError>;

    async fn backfill_machine_device_key(
        &self,
        request: BackfillDeviceKeyRequest,
    ) -> Result<(), AccountGatewayError>;

    /// The machines, of those given, whose owner is stopped, with the owners behind them.
    async fn suspension_targets(
        &self,
        request: SuspensionTargetsRequest,
    ) -> Result<SuspensionTargets, AccountGatewayError>;

    /// What the account says today about the machines and account sessions a relay serves.
    async fn held_access(
        &self,
        request: HeldAccessRequest,
    ) -> Result<HeldAccess, AccountGatewayError>;

    async fn supervisor_lease_capabilities(&self) -> Result<Vec<String>, AccountGatewayError>;

    async fn supervisor_lease(
        &self,
        request: SupervisorLeaseCall,
    ) -> Result<SupervisorLeaseAck, AccountGatewayError>;

    async fn supervisor_bot(
        &self,
        request: SupervisorBotCall,
    ) -> Result<SupervisorBotAck, AccountGatewayError>;

    /// True on a data node, whose daemons have to name the route epoch they come with.
    fn is_data_node(&self) -> bool {
        false
    }

    /// On a data node, what proves that control forwarded a request.
    fn forward_key(&self) -> Option<ForwardKey> {
        None
    }

    /// Identifies an in-process account service, so that setting a new gateway over the same one
    /// keeps its live probe.
    fn liveness_target_id(&self) -> Option<usize> {
        None
    }

    /// Lets an in-process account service ask the relay whether a machine is connected. An
    /// account service in another process has no use for it.
    fn set_liveness_probe(&self, _probe: Option<MachineLivenessProbe>) {}

    /// Lets an in-process account service tell the relay that it has just revoked a machine. A
    /// data node hears it from control.
    fn set_revoked_hook(&self, _hook: Option<MachineRevokedHook>) {}
}

/// The billing gate both attach authorizations share: an owner whose remote access is
/// suspended gets 402 `REMOTE_SUSPENDED` with the entitlement details clients branch on. An
/// allowed owner gets the end of the running grace period, when there is one.
fn remote_entitlement_gate(
    account: &ferryx_account::service::AccountState,
    owner_user_id: &str,
) -> Result<Option<u64>, AccountGatewayError> {
    let now = ferryx_account::billing::routes::billing_now();
    let entitlement =
        ferryx_account::billing::routes::entitlement_for_user(account, owner_user_id, now)
            .map_err(refused)?;
    remote_access(&entitlement, || {
        ferryx_account::service::owner_stopped_at(account, owner_user_id)
    })
    .map_err(AccountGatewayError::Refused)
}

/// [`remote_entitlement_gate`] for an evaluated owner.
fn remote_access(
    entitlement: &ferryx_account::billing::entitlement::Entitlement,
    stopped_at: impl FnOnce() -> Option<u64>,
) -> Result<Option<u64>, AccountRefusal> {
    if entitlement.remote_allowed {
        return Ok(entitlement.grace_ends_at);
    }
    let refusal = ApiError::new(
        StatusCode::PAYMENT_REQUIRED,
        "REMOTE_SUSPENDED",
        "remote access is suspended for this account",
    )
    .with_details(serde_json::json!({
        "plan": match entitlement.effective_plan {
            ferryx_remote_core::billing::entitlement::PlanKey::Free => "free",
            ferryx_remote_core::billing::entitlement::PlanKey::ProMonthly => "pro_monthly",
            ferryx_remote_core::billing::entitlement::PlanKey::ProAnnual => "pro_annual",
            ferryx_remote_core::billing::entitlement::PlanKey::TeamMonthly => "team_monthly",
            ferryx_remote_core::billing::entitlement::PlanKey::TeamAnnual => "team_annual",
        },
        "status": match entitlement.status {
            ferryx_remote_core::billing::entitlement::EntitlementStatus::Ok => "ok",
            ferryx_remote_core::billing::entitlement::EntitlementStatus::OverLimit => "over_limit",
            ferryx_remote_core::billing::entitlement::EntitlementStatus::PastDue => "past_due",
            ferryx_remote_core::billing::entitlement::EntitlementStatus::Stopped => "stopped",
        },
        "graceEndsAt": entitlement.grace_ends_at,
        "stoppedAt": stopped_at(),
    }));
    Err(refusal.into())
}

fn machine_not_found_on_account() -> AccountGatewayError {
    refused(ApiError::new(
        StatusCode::NOT_FOUND,
        "MACHINE_NOT_FOUND",
        "no such machine on this account",
    ))
}

/// `lookup_failed` words a store error, which is not the same as "no such machine".
fn owned_machine(
    account: &AccountState,
    user_id: &str,
    machine_id: &str,
    lookup_failed: impl FnOnce(ApiError) -> AccountGatewayError,
) -> Result<MachineRecord, AccountGatewayError> {
    ferryx_account::service::try_machine_for_owner(account, user_id, machine_id)
        .map_err(lookup_failed)?
        .ok_or_else(machine_not_found_on_account)
}

/// Authorizes a caller for a machine, with the end of the owner's running grace period.
/// `lookup_failed` words a store error of the machine lookup.
fn authorize_caller(
    account: &AccountState,
    request: &AuthorizeCallerRequest,
    lookup_failed: impl FnOnce(ApiError) -> AccountGatewayError,
) -> Result<(CallerAuthorization, Option<u64>), AccountGatewayError> {
    let headers = headers_from_bearer(request.bearer.as_deref());
    let user = match ferryx_account::service::authenticate_user(account, &headers) {
        Ok(user) => user,
        Err(error) => return Ok((CallerAuthorization::NotASession(error.into()), None)),
    };
    owned_machine(account, &user.user_id, &request.machine_id, lookup_failed)?;
    let grace_ends_at = if account.deployment_mode.is_billing_enabled() {
        remote_entitlement_gate(account, &user.user_id)?
    } else {
        None
    };
    let caller = AuthorizedCaller {
        user_id: user.user_id,
    };
    Ok((CallerAuthorization::Session(caller), grace_ends_at))
}

/// The billing gate of the machine's owner, with the end of the running grace period. Refuses a
/// machine that was admitted for an enrollment and has none any more, with or without billing.
fn machine_entitlement(
    account: &AccountState,
    request: &MachineEntitlementRequest,
) -> Result<Option<u64>, AccountGatewayError> {
    let is_billing_enabled = account.deployment_mode.is_billing_enabled();
    if !is_billing_enabled && !request.account_enrolled {
        return Ok(None);
    }
    // A store read error refuses with 503 instead of passing as "not enrolled".
    match ferryx_account::service::try_enrolled_machine_by_id(account, &request.machine_id) {
        Ok(Some(record)) if is_billing_enabled => {
            remote_entitlement_gate(account, &record.owner_user_id)
        }
        Ok(None) if request.account_enrolled => Err(refused(ApiError::new(
            StatusCode::FORBIDDEN,
            MACHINE_REVOKED_REASON,
            "machine enrollment was revoked",
        ))),
        Ok(_) => Ok(None),
        Err(error) => Err(entitlement_unavailable(error)),
    }
}

/// A machine admitted under the key it enrolled with its account.
struct EnrolledAdmission {
    record: MachineRecord,
    grace_ends_at: Option<u64>,
}

impl EnrolledAdmission {
    fn enrollment_id(&self) -> String {
        let record = &self.record;
        enrollment_id(&record.machine_record_id, &record.public_key)
    }
}

/// Admits a control channel for the account that enrolled `record`; `None` when it enrolled no
/// machine, or not with this key.
fn authorize_admission(
    account: &AccountState,
    record: Option<MachineRecord>,
    public_key: &str,
) -> Result<Option<EnrolledAdmission>, AccountGatewayError> {
    let Some(record) = record.filter(|record| record.public_key == public_key) else {
        return Ok(None);
    };
    let mut grace_ends_at = None;
    if account.deployment_mode.is_billing_enabled() {
        let now = ferryx_account::billing::routes::billing_now();
        let entitlement = ferryx_account::billing::routes::entitlement_for_user(
            account,
            &record.owner_user_id,
            now,
        )
        .map_err(entitlement_unavailable)?;
        if entitlement.status
            == ferryx_remote_core::billing::entitlement::EntitlementStatus::Stopped
        {
            return Err(refused(ApiError::new(
                StatusCode::FORBIDDEN,
                "REMOTE_SUSPENDED",
                "remote access is suspended for this account",
            )));
        }
        grace_ends_at = entitlement.grace_ends_at;
    }
    Ok(Some(EnrolledAdmission {
        record,
        grace_ends_at,
    }))
}

/// In-process [`AccountGateway`] backed directly by [`AccountState`].
pub struct LocalAccountGateway {
    account: Arc<AccountState>,
    lease_contacts: Arc<LeaseContacts>,
}

impl LocalAccountGateway {
    pub fn new(account: Arc<AccountState>) -> Self {
        Self {
            account,
            lease_contacts: Arc::new(LeaseContacts::default()),
        }
    }
}

/// The account's own record of a machine, as a data node holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Enrollment {
    /// Names this enrollment with this key: it changes when the machine is revoked and enrolled
    /// again or gets another key.
    pub(crate) enrollment_id: String,
    pub(crate) owner_user_id: String,
}

fn enrollment_id(machine_record_id: &str, public_key: &str) -> String {
    token_hash(&format!("{machine_record_id}\n{public_key}"))
}

impl Enrollment {
    /// Reads `machine_id`'s row alone instead of loading the whole store.
    fn read(conn: &rusqlite::Connection, machine_id: &str) -> Result<Option<Self>, String> {
        use rusqlite::OptionalExtension as _;
        conn.prepare_cached(
            "SELECT machine_record_id, public_key, user_id FROM machines WHERE machine_id = ?1",
        )
        .and_then(|mut statement| {
            statement
                .query_row(rusqlite::params![machine_id], |row| {
                    let (record_id, public_key): (String, String) = (row.get(0)?, row.get(1)?);
                    Ok(Self {
                        enrollment_id: enrollment_id(&record_id, &public_key),
                        owner_user_id: row.get(2)?,
                    })
                })
                .optional()
        })
        .map_err(|error| format!("Failed to read machine enrollment: {error}"))
    }
}

/// When the account session with this token hash expires; `None` when it no longer exists.
fn session_expires_at(
    conn: &rusqlite::Connection,
    session_hash: &str,
) -> Result<Option<u64>, String> {
    use rusqlite::OptionalExtension as _;
    conn.prepare_cached("SELECT expires_at FROM sessions WHERE token_hash = ?1")
        .and_then(|mut statement| {
            statement
                .query_row(rusqlite::params![session_hash], |row| row.get::<_, i64>(0))
                .optional()
        })
        .map(|expires_at| expires_at.map(|at| at.max(0) as u64))
        .map_err(|error| format!("Failed to read account session: {error}"))
}

/// The enrollment of each of these machines that has one, and those of the account sessions with
/// these token hashes that signed out or expired.
pub(crate) fn read_held_access(
    conn: &rusqlite::Connection,
    machine_ids: impl IntoIterator<Item = String>,
    account_sessions: impl IntoIterator<Item = String>,
) -> Result<(HashMap<String, Enrollment>, Vec<String>), String> {
    let mut enrollments = HashMap::new();
    for machine_id in machine_ids {
        if let Some(enrollment) = Enrollment::read(conn, &machine_id)? {
            enrollments.insert(machine_id, enrollment);
        }
    }
    let now = now_secs();
    let mut ended_sessions = Vec::new();
    for session in account_sessions {
        if session_expires_at(conn, &session)?.is_none_or(|at| at <= now) {
            ended_sessions.push(session);
        }
    }
    Ok((enrollments, ended_sessions))
}

/// An admission for a data node: the account enrollment behind it, when there is one.
pub(crate) struct NodeAdmission {
    pub(crate) enrollment_id: Option<String>,
    pub(crate) ends_in_secs: Option<u64>,
}

/// What an owner's billing says about remote access: the seconds until it ends, or the refusal.
pub(crate) type OwnerAccess = Result<Option<u64>, AccountRefusal>;

/// Seconds from the billing clock to the end of a grace period.
fn grace_left(grace_ends_at: Option<u64>) -> Option<u64> {
    grace_ends_at.map(|end| end.saturating_sub(ferryx_account::billing::routes::billing_now()))
}

fn lookup_unavailable(error: ApiError) -> AccountGatewayError {
    AccountGatewayError::unavailable(format!("{}: {}", error.code, error.message))
}

/// The operations a data node is served with (`relay_node::control`). They apply the rules of the
/// trait operations and also say when a grant ends. A store that cannot be read is never worded
/// as "no session", "no such machine" or "not enrolled" here: the node would act on it.
impl LocalAccountGateway {
    pub(crate) async fn authorize_node_caller(
        &self,
        request: AuthorizeCallerRequest,
    ) -> Result<(CallerAuthorization, Option<u64>), AccountGatewayError> {
        let account = Arc::clone(&self.account);
        store_task(move || {
            let (caller, grace_ends_at) = authorize_caller(&account, &request, lookup_unavailable)?;
            match &caller {
                CallerAuthorization::Session(_) => {}
                CallerAuthorization::NotASession(refusal)
                    if refusal.status == StatusCode::UNAUTHORIZED.as_u16() =>
                {
                    return Ok((caller, None));
                }
                CallerAuthorization::NotASession(refusal) => {
                    return Err(AccountGatewayError::unavailable(format!(
                        "{}: {}",
                        refusal.code, refusal.message
                    )));
                }
            }
            let session = token_hash(request.bearer.as_deref().unwrap_or_default().trim());
            let expires_at =
                lease::lease_read(&account.data_dir, |conn| session_expires_at(conn, &session))
                    .map_err(AccountGatewayError::unavailable)?;
            // A session signed out since the check above has nothing left to grant.
            let session_left = expires_at.map_or(0, |at| at.saturating_sub(now_secs()));
            let ends_in_secs = grace_left(grace_ends_at)
                .map_or(session_left, |grace_left| grace_left.min(session_left));
            Ok((caller, Some(ends_in_secs)))
        })
        .await
    }

    pub(crate) async fn check_node_machine(
        &self,
        request: MachineEntitlementRequest,
    ) -> Result<Option<u64>, AccountGatewayError> {
        let account = Arc::clone(&self.account);
        store_task(move || machine_entitlement(&account, &request).map(grace_left)).await
    }

    pub(crate) async fn admit_node_machine(
        &self,
        request: ControlAdmissionRequest,
    ) -> Result<NodeAdmission, AccountGatewayError> {
        let account = Arc::clone(&self.account);
        store_task(move || {
            let record =
                ferryx_account::service::try_enrolled_machine_by_id(&account, &request.machine_id)
                    .map_err(entitlement_unavailable)?;
            let enrolled = authorize_admission(&account, record, &request.public_key)?;
            Ok(NodeAdmission {
                ends_in_secs: grace_left(enrolled.as_ref().and_then(|e| e.grace_ends_at)),
                enrollment_id: enrolled.as_ref().map(EnrolledAdmission::enrollment_id),
            })
        })
        .await
    }

    /// The billing gate of each owner in `owner_user_ids`, evaluated once per owner.
    pub(crate) async fn owner_access(
        &self,
        owner_user_ids: HashSet<String>,
    ) -> Result<HashMap<String, OwnerAccess>, AccountGatewayError> {
        if owner_user_ids.is_empty() || !self.account.deployment_mode.is_billing_enabled() {
            return Ok(owner_user_ids
                .into_iter()
                .map(|owner| (owner, Ok(None)))
                .collect());
        }
        let account = Arc::clone(&self.account);
        store_task(move || {
            let now = ferryx_account::billing::routes::billing_now();
            ferryx_account::billing::routes::evaluate_in_store_if_dirty(&account, |store| {
                let index = ferryx_account::billing::routes::BillingIndex::build(store);
                let mut dirty = Vec::new();
                let mut dirty_owners = HashSet::new();
                let map = owner_user_ids
                    .into_iter()
                    .map(|owner| {
                        let (entitlement, transition) =
                            index.evaluate_user_transition(store, &owner, now);
                        let stopped_at = transition
                            .as_ref()
                            .and_then(|t| t.stopped_at)
                            .or_else(|| index.owner_stopped_at(store, &owner));
                        if let Some(record) = transition {
                            if dirty_owners.insert(record.owner_key.clone()) {
                                dirty.push(record);
                            }
                        }
                        let access = remote_access(&entitlement, || stopped_at);
                        (owner, access.map(grace_left))
                    })
                    .collect();
                (map, dirty)
            })
            .map_err(refused)
        })
        .await
    }
}

/// Runs account store work off the async runtime. A task that died answers the account
/// service's internal error (500).
async fn store_task<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, AccountGatewayError> + Send + 'static,
) -> Result<T, AccountGatewayError> {
    ferryx_foundation::blocking::run_blocking(move || Ok(operation()))
        .await
        .map_err(|error| refused(ApiError::internal(error.to_string())))?
}

fn refused(error: ApiError) -> AccountGatewayError {
    AccountGatewayError::Refused(error.into())
}

fn entitlement_unavailable(error: ApiError) -> AccountGatewayError {
    AccountGatewayError::Unavailable {
        code: ACCOUNT_ENTITLEMENT_UNAVAILABLE_CODE.to_string(),
        message: format!("{}: {}", error.code, error.message),
    }
}

fn headers_from_bearer(bearer: Option<&str>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Some(token) = bearer.map(str::trim).filter(|token| !token.is_empty()) {
        if let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}")) {
            headers.insert(AUTHORIZATION, value);
        }
    }
    headers
}

#[async_trait::async_trait]
impl AccountGateway for LocalAccountGateway {
    async fn role(&self) -> Result<AccountRole, AccountGatewayError> {
        // `is_read_only` touches the filesystem.
        let account = Arc::clone(&self.account);
        store_task(move || {
            Ok(if account.is_read_only() {
                AccountRole::Standby
            } else {
                AccountRole::Primary
            })
        })
        .await
    }

    async fn authorize_caller_for_machine(
        &self,
        request: AuthorizeCallerRequest,
    ) -> Result<CallerAuthorization, AccountGatewayError> {
        let account = Arc::clone(&self.account);
        store_task(move || {
            // A failed machine lookup keeps the relay's earlier answer: no such machine.
            let (caller, _) =
                authorize_caller(&account, &request, |_| machine_not_found_on_account())?;
            Ok(caller)
        })
        .await
    }

    async fn check_machine_entitlement(
        &self,
        request: MachineEntitlementRequest,
    ) -> Result<(), AccountGatewayError> {
        let account = Arc::clone(&self.account);
        store_task(move || machine_entitlement(&account, &request).map(|_| ())).await
    }

    async fn authorize_control_admission(
        &self,
        request: ControlAdmissionRequest,
    ) -> Result<ControlAdmissionOutcome, AccountGatewayError> {
        let account = Arc::clone(&self.account);
        store_task(move || {
            let billing_enabled = account.deployment_mode.is_billing_enabled();
            let record = if billing_enabled {
                ferryx_account::service::try_enrolled_machine_by_id(&account, &request.machine_id)
                    .map_err(entitlement_unavailable)?
            } else {
                ferryx_account::service::enrolled_machine_by_id(&account, &request.machine_id)
            };
            let enrolled = authorize_admission(&account, record, &request.public_key)?;
            Ok(ControlAdmissionOutcome {
                account_enrolled: enrolled.is_some(),
                enrollment_id: enrolled.as_ref().map(EnrolledAdmission::enrollment_id),
                binds_key: false,
                backfill_owner_user_id: enrolled
                    .map(|enrolled| enrolled.record)
                    .filter(|record| record.device_key.is_none())
                    .map(|record| record.owner_user_id),
            })
        })
        .await
    }

    async fn touch_machine_last_seen(
        &self,
        request: TouchMachineRequest,
    ) -> Result<(), AccountGatewayError> {
        let account = Arc::clone(&self.account);
        store_task(move || {
            let now = ferryx_foundation::util::now_secs();
            match ferryx_account::service::touch_enrolled_machine(
                &account,
                &request.machine_id,
                now,
            ) {
                Ok(_) => Ok(()),
                Err(error) if error.starts_with(LEASE_READ_ONLY) => {
                    tracing::debug!(%error, "relay left last_seen_at to the primary on a standby");
                    Ok(())
                }
                Err(error) => Err(AccountGatewayError::unavailable(error)),
            }
        })
        .await
    }

    async fn backfill_machine_device_key(
        &self,
        request: BackfillDeviceKeyRequest,
    ) -> Result<(), AccountGatewayError> {
        let account = Arc::clone(&self.account);
        store_task(move || {
            match ferryx_account::service::backfill_enrolled_machine_device_key(
                &account,
                &request.machine_id,
                &request.owner_user_id,
                &request.public_key,
                &request.device_key,
            ) {
                Ok(_) => Ok(()),
                Err(error) if error.starts_with(LEASE_READ_ONLY) => {
                    tracing::debug!(
                        %error,
                        "relay left device_key backfill to the primary on a standby"
                    );
                    Ok(())
                }
                Err(error) => Err(AccountGatewayError::unavailable(error)),
            }
        })
        .await
    }

    async fn suspension_targets(
        &self,
        request: SuspensionTargetsRequest,
    ) -> Result<SuspensionTargets, AccountGatewayError> {
        if !self.account.deployment_mode.is_billing_enabled() {
            return Ok(SuspensionTargets::default());
        }
        let account = Arc::clone(&self.account);
        let now = request
            .now
            .unwrap_or_else(ferryx_account::billing::routes::billing_now);
        store_task(move || suspension_targets(&account, &request.machine_ids, now).map_err(refused))
            .await
    }

    async fn held_access(
        &self,
        request: HeldAccessRequest,
    ) -> Result<HeldAccess, AccountGatewayError> {
        let account = Arc::clone(&self.account);
        store_task(move || {
            let (enrollments, ended_sessions) = lease::lease_read(&account.data_dir, |conn| {
                read_held_access(conn, request.machine_ids, request.account_sessions)
            })
            .map_err(AccountGatewayError::unavailable)?;
            Ok(HeldAccess {
                enrollments: enrollments
                    .into_iter()
                    .map(|(machine_id, enrollment)| (machine_id, enrollment.enrollment_id))
                    .collect(),
                ended_sessions,
            })
        })
        .await
    }

    async fn supervisor_lease_capabilities(&self) -> Result<Vec<String>, AccountGatewayError> {
        let dir = self.account.data_dir.clone();
        store_task(move || Ok(supervisor_lease_capabilities(&dir))).await
    }

    async fn supervisor_lease(
        &self,
        request: SupervisorLeaseCall,
    ) -> Result<SupervisorLeaseAck, AccountGatewayError> {
        let account = Arc::clone(&self.account);
        let contacts = Arc::clone(&self.lease_contacts);
        let request_id = request.request.request_id().to_string();
        let answer =
            store_task(move || Ok(answer_supervisor_lease(&account, &contacts, &request))).await;
        Ok(answer.unwrap_or_else(|error| {
            tracing::warn!(%error, "supervisor lease request failed");
            lease_reason(
                lease_ack(request_id, SupervisorLeaseOutcome::Unavailable),
                LeaseError::Store(String::new()).code(),
            )
        }))
    }

    async fn supervisor_bot(
        &self,
        request: SupervisorBotCall,
    ) -> Result<SupervisorBotAck, AccountGatewayError> {
        let account = Arc::clone(&self.account);
        let contacts = Arc::clone(&self.lease_contacts);
        let request_id = request.request.request_id().to_string();
        let answer =
            store_task(move || Ok(answer_supervisor_bot(&account, &contacts, &request))).await;
        Ok(answer.unwrap_or_else(|error| {
            tracing::warn!(%error, "supervisor bot request failed");
            bot_error_ack(request_id, &BotError::Store(String::new()))
        }))
    }

    fn liveness_target_id(&self) -> Option<usize> {
        Some(Arc::as_ptr(&self.account) as usize)
    }

    fn set_liveness_probe(&self, probe: Option<MachineLivenessProbe>) {
        self.account.set_liveness_probe(probe);
    }

    fn set_revoked_hook(&self, hook: Option<MachineRevokedHook>) {
        self.account.set_revoked_hook(hook);
    }
}

/// How long a machine's last lease request keeps it in `leaseCapableMachines`. Long enough
/// that a standby whose owner stopped its hub (it sends nothing) or a laptop asleep for a few
/// days still counts; a relay restart forgets every contact until each machine speaks again.
pub const LEASE_CONTACT_WINDOW_SECS: u64 = 7 * 24 * 60 * 60;

/// Interval between amortized full-table sweeps of [`LeaseContacts`].
const LEASE_CONTACT_SWEEP_INTERVAL_SECS: u64 = 60;

#[derive(Default)]
struct BotContactsState {
    by_bot: HashMap<(String, String), HashMap<String, u64>>,
    last_sweep: u64,
}

#[derive(Default)]
struct MachineContactsState {
    by_user: HashMap<String, HashMap<String, u64>>,
    last_sweep: u64,
}

/// Machines that spoke the lease protocol to this relay. In memory only.
#[derive(Default)]
struct LeaseContacts {
    /// Keyed by `(account, supervisor bot)` -> `relay machine id -> last_seen_at`: the
    /// relay-clock time of the machine's last enrolled lease request for that bot.
    bots: Mutex<BotContactsState>,
    /// Keyed by `account` -> `relay machine id -> last_seen_at`: the machine's last enrolled
    /// lease or bot registry request. Speaking the protocol is about the machine, which may run
    /// any bot or none; every daemon with bots reports what it hosts when its relay session opens.
    machines: Mutex<MachineContactsState>,
}

impl LeaseContacts {
    /// Records `machine_id`'s lease request for bot `supervisor_id` at `now` and returns the
    /// machines seen for that bot of the account within [`LEASE_CONTACT_WINDOW_SECS`], sorted;
    /// contacts past the window are dropped.
    fn note(&self, user_id: &str, supervisor_id: &str, machine_id: &str, now: u64) -> Vec<String> {
        let mut state = self.bots.lock();
        if state.last_sweep == 0
            || now < state.last_sweep
            || now.saturating_sub(state.last_sweep) >= LEASE_CONTACT_SWEEP_INTERVAL_SECS
        {
            state.by_bot.retain(|_, inner| {
                inner.retain(|_, seen| now.saturating_sub(*seen) <= LEASE_CONTACT_WINDOW_SECS);
                !inner.is_empty()
            });
            state.last_sweep = now;
        }
        let inner = state
            .by_bot
            .entry((user_id.to_owned(), supervisor_id.to_owned()))
            .or_default();
        inner.retain(|_, seen| now.saturating_sub(*seen) <= LEASE_CONTACT_WINDOW_SECS);
        let seen = inner.entry(machine_id.to_owned()).or_insert(now);
        *seen = (*seen).max(now);
        let mut machines: Vec<String> = inner.keys().cloned().collect();
        machines.sort();
        machines
    }

    /// Records that `machine_id` spoke at `now` and returns the account's machines that did
    /// within [`LEASE_CONTACT_WINDOW_SECS`], sorted; contacts past the window are dropped.
    fn note_machine(&self, user_id: &str, machine_id: &str, now: u64) -> Vec<String> {
        let mut state = self.machines.lock();
        if state.last_sweep == 0
            || now < state.last_sweep
            || now.saturating_sub(state.last_sweep) >= LEASE_CONTACT_SWEEP_INTERVAL_SECS
        {
            state.by_user.retain(|_, inner| {
                inner.retain(|_, seen| now.saturating_sub(*seen) <= LEASE_CONTACT_WINDOW_SECS);
                !inner.is_empty()
            });
            state.last_sweep = now;
        }
        let inner = state.by_user.entry(user_id.to_owned()).or_default();
        inner.retain(|_, seen| now.saturating_sub(*seen) <= LEASE_CONTACT_WINDOW_SECS);
        let seen = inner.entry(machine_id.to_owned()).or_insert(now);
        *seen = (*seen).max(now);
        let mut machines: Vec<String> = inner.keys().cloned().collect();
        machines.sort();
        machines
    }
}

/// Refusal code when `reservedFor` names a machine outside the releasing machine's account.
pub const LEASE_RESERVED_FOR_FOREIGN_MACHINE: &str = "LEASE_RESERVED_FOR_FOREIGN_MACHINE";

/// Reason a read-only standby gives for acquire and release.
pub(crate) const LEASE_READ_ONLY: &str = ferryx_account::store::store_sqlite::READ_ONLY_ERROR_CODE;

pub(crate) fn lease_ack(request_id: String, outcome: SupervisorLeaseOutcome) -> SupervisorLeaseAck {
    SupervisorLeaseAck {
        request_id,
        outcome,
        fence: None,
        holder_machine_id: None,
        holder_label: None,
        expires_in_secs: None,
        previous_expires_in_secs: None,
        checkpoint_id: None,
        account_machine_count: None,
        reason_code: None,
        lease_capable_machines: None,
        account_lease_machines: None,
        released: None,
        no_holder: None,
    }
}

pub(crate) fn lease_reason(ack: SupervisorLeaseAck, code: &str) -> SupervisorLeaseAck {
    SupervisorLeaseAck {
        reason_code: Some(code.to_string()),
        ..ack
    }
}

fn lease_error_ack(request_id: String, error: &LeaseError) -> SupervisorLeaseAck {
    let (outcome, code) = match error {
        LeaseError::Unsupported => (
            SupervisorLeaseOutcome::Unavailable,
            lease_core::LEASE_UNSUPPORTED,
        ),
        // The standby marker appeared between the read-only check and the write.
        LeaseError::Store(message) if message.starts_with(LEASE_READ_ONLY) => {
            (SupervisorLeaseOutcome::Unavailable, LEASE_READ_ONLY)
        }
        LeaseError::Store(_) => {
            tracing::warn!(%error, "supervisor lease store error");
            (SupervisorLeaseOutcome::Unavailable, error.code())
        }
        _ => (SupervisorLeaseOutcome::Refused, error.code()),
    };
    lease_reason(lease_ack(request_id, outcome), code)
}

/// One `machines` row, read inside the lease connection instead of loading the whole store.
struct LeaseMachine {
    user_id: String,
    public_key: String,
    display_name: String,
}

fn lease_machine(
    conn: &rusqlite::Connection,
    machine_id: &str,
) -> Result<Option<LeaseMachine>, LeaseError> {
    use rusqlite::OptionalExtension as _;
    conn.query_row(
        "SELECT user_id, public_key, display_name FROM machines WHERE machine_id = ?1",
        rusqlite::params![machine_id],
        |row| {
            Ok(LeaseMachine {
                user_id: row.get(0)?,
                public_key: row.get(1)?,
                display_name: row.get(2)?,
            })
        },
    )
    .optional()
    .map_err(|error| LeaseError::Store(format!("Failed to read lease machine: {error}")))
}

/// The account of the socket's machine: its enrolled record must carry the very key the
/// control socket proved, so an operator-token enrollment of a foreign key under an account
/// machine's id never speaks for that account.
fn lease_owner(
    conn: &rusqlite::Connection,
    machine_id: &str,
    public_key: &str,
) -> Result<String, LeaseError> {
    match lease_machine(conn, machine_id)? {
        Some(machine) if machine.public_key == public_key => Ok(machine.user_id),
        _ => Err(LeaseError::NotEnrolled),
    }
}

fn account_machine_count(conn: &rusqlite::Connection, user_id: &str) -> Result<u32, LeaseError> {
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM machines WHERE user_id = ?1",
            rusqlite::params![user_id],
            |row| row.get(0),
        )
        .map_err(|error| LeaseError::Store(format!("Failed to count account machines: {error}")))?;
    Ok(u32::try_from(count).unwrap_or(u32::MAX))
}

/// Fills the holder fields of `ack` from `row`, and for a released row how it was released (a
/// move's reservation target, by id and label, and the time left of it); `expires_at` overrides
/// the row's expiry (the startup quarantine's expiry).
fn describe_lease(
    conn: &rusqlite::Connection,
    user_id: &str,
    ack: SupervisorLeaseAck,
    row: Option<&SupervisorLeaseRecord>,
    expires_at: Option<u64>,
    now: u64,
) -> Result<SupervisorLeaseAck, LeaseError> {
    let Some(row) = row else {
        return Ok(ack);
    };
    let holder_label = lease_machine(conn, &row.holder_machine_id)?
        .filter(|machine| machine.user_id == user_id)
        .map(|machine| machine.display_name);
    let mut released = if row.released {
        lease::release_report(row, lease::relay_epoch(conn)?, now)
    } else {
        None
    };
    if let Some(released) = released.as_mut() {
        if let Some(target) = released.reserved_for.as_deref() {
            released.reserved_for_label = lease_machine(conn, target)?
                .filter(|machine| machine.user_id == user_id)
                .map(|machine| machine.display_name);
        }
    }
    Ok(SupervisorLeaseAck {
        released,
        fence: Some(row.fence),
        holder_machine_id: Some(row.holder_machine_id.clone()),
        holder_label,
        expires_in_secs: Some(expires_at.unwrap_or(row.expires_at).saturating_sub(now)),
        checkpoint_id: row.checkpoint_id.clone(),
        ..ack
    })
}

/// While the startup quarantine runs, the expiry a writable relay reports to `machine_id` for an
/// un-released row held by another machine (in any epoch): late enough that
/// `expires_at + GRACE_SECS` is not before the quarantine end. `None` for the row's own holder,
/// a released row, no row, or once the quarantine passed.
fn quarantined_expiry(
    row: Option<&SupervisorLeaseRecord>,
    machine_id: &str,
    quarantine_until: u64,
    now: u64,
) -> Option<u64> {
    row.filter(|row| !row.released && row.holder_machine_id != machine_id && now < quarantine_until)
        .map(|row| {
            row.expires_at
                .max(quarantine_until.saturating_sub(lease_core::GRACE_SECS))
        })
}

/// A query answers `granted` when the asking machine holds a live lease, `refused` with
/// `LEASE_HELD` when another machine does, and `released` when the lease is free.
fn query_outcome(
    machine_id: &str,
    row: Option<&SupervisorLeaseRecord>,
    expires_at: Option<u64>,
    epoch: u64,
    now: u64,
) -> (SupervisorLeaseOutcome, Option<&'static str>) {
    match row {
        Some(row)
            if !row.released
                && lease_core::fence_epoch(row.fence) == epoch
                && now
                    < expires_at
                        .unwrap_or(row.expires_at)
                        .saturating_add(lease_core::GRACE_SECS) =>
        {
            if row.holder_machine_id == machine_id {
                (SupervisorLeaseOutcome::Granted, None)
            } else {
                (SupervisorLeaseOutcome::Refused, Some("LEASE_HELD"))
            }
        }
        _ => (SupervisorLeaseOutcome::Released, None),
    }
}

/// Answers one lease request on the writable primary, inside one lease transaction.
/// `quarantine_until` is this relay's startup quarantine end (`lease_quarantine_until`).
fn primary_lease_step(
    conn: &rusqlite::Connection,
    contacts: &LeaseContacts,
    machine_id: &str,
    public_key: &str,
    request: &SupervisorLeaseRequest,
    now: u64,
    quarantine_until: u64,
) -> Result<SupervisorLeaseAck, LeaseError> {
    let epoch = lease::relay_epoch(conn)?;
    let user_id = lease_owner(conn, machine_id, public_key)?;
    let supervisor = request.supervisor_id();
    // An unknown or deleted bot is refused before anything is recorded for it.
    if !bots::is_live(conn, &user_id, supervisor)? {
        return Err(LeaseError::UnknownSupervisor);
    }
    let previous = lease::current(conn, &user_id, supervisor)?;
    let base = SupervisorLeaseAck {
        account_machine_count: Some(account_machine_count(conn, &user_id)?),
        lease_capable_machines: Some(contacts.note(&user_id, supervisor, machine_id, now)),
        account_lease_machines: Some(contacts.note_machine(&user_id, machine_id, now)),
        ..lease_ack(
            request.request_id().to_string(),
            SupervisorLeaseOutcome::Refused,
        )
    };
    let refuse = |code: &str| {
        describe_lease(
            conn,
            &user_id,
            lease_reason(base.clone(), code),
            previous.as_ref(),
            None,
            now,
        )
    };
    match request {
        SupervisorLeaseRequest::SupervisorLeaseAcquire(acquire) => {
            // Right after start no other machine may take the row, not even with `force`: a
            // standby may have renewed its holder in a way the recorded expiry does not show.
            if let Some(expires_at) =
                quarantined_expiry(previous.as_ref(), machine_id, quarantine_until, now)
            {
                let ack = lease_reason(base.clone(), "LEASE_HELD");
                return describe_lease(
                    conn,
                    &user_id,
                    ack,
                    previous.as_ref(),
                    Some(expires_at),
                    now,
                );
            }
            match lease::acquire(
                conn,
                &user_id,
                supervisor,
                machine_id,
                now,
                acquire.checkpoint_id.as_deref(),
                acquire.force,
            ) {
                Ok(granted) => {
                    // A new fence displaced the previous row. Its holder may still believe it
                    // holds until its own expiry plus grace; a released row stood down already.
                    // Until the startup quarantine ends, a holder this relay never saw (renewed
                    // through a standby, or newer than a restored replica) may still run. That
                    // holds for the row's own holder re-acquiring too: a replica that missed an
                    // A->B takeover restores A's row, and B may still run for up to a TTL.
                    let previous_expires_in_secs = previous
                        .as_ref()
                        .filter(|row| row.fence != granted.fence)
                        .map(|row| {
                            let row_based = if row.released {
                                0
                            } else {
                                row.expires_at
                                    .saturating_add(lease_core::GRACE_SECS)
                                    .saturating_sub(now)
                            };
                            row_based.max(quarantine_until.saturating_sub(now))
                        });
                    let ack = SupervisorLeaseAck {
                        outcome: SupervisorLeaseOutcome::Granted,
                        previous_expires_in_secs,
                        ..base.clone()
                    };
                    describe_lease(conn, &user_id, ack, Some(&granted), None, now)
                }
                Err(
                    error @ (LeaseError::Held { .. }
                    | LeaseError::Reserved { .. }
                    | LeaseError::CheckpointMismatch { .. }
                    | LeaseError::FenceExhausted),
                ) => refuse(error.code()),
                Err(error) => Err(error),
            }
        }
        SupervisorLeaseRequest::SupervisorLeaseRenew(renew) => {
            match lease::renew(
                conn,
                &user_id,
                supervisor,
                machine_id,
                renew.fence,
                now,
                renew.checkpoint_id.as_deref(),
            ) {
                Ok(renewed) => {
                    let ack = SupervisorLeaseAck {
                        outcome: SupervisorLeaseOutcome::Renewed,
                        ..base.clone()
                    };
                    describe_lease(conn, &user_id, ack, Some(&renewed), None, now)
                }
                Err(error @ LeaseError::NotHolder) => refuse(error.code()),
                Err(error) => Err(error),
            }
        }
        SupervisorLeaseRequest::SupervisorLeaseRelease(release) => {
            if let Some(target) = release.reserved_for.as_deref() {
                // The reservation may only name a machine enrolled to the same account.
                let same_account =
                    lease_machine(conn, target)?.is_some_and(|machine| machine.user_id == user_id);
                if !same_account {
                    return refuse(LEASE_RESERVED_FOR_FOREIGN_MACHINE);
                }
            }
            let checkpoint = release.checkpoint_id.as_deref();
            let released = match release.reserved_for.as_deref() {
                Some(target) => lease::release_to(
                    conn,
                    &user_id,
                    supervisor,
                    machine_id,
                    release.fence,
                    now,
                    checkpoint,
                    target,
                )?,
                None => lease::release(
                    conn,
                    &user_id,
                    supervisor,
                    machine_id,
                    release.fence,
                    now,
                    checkpoint,
                )?,
            };
            if !released {
                return refuse(LeaseError::NotHolder.code());
            }
            let row = lease::current(conn, &user_id, supervisor)?;
            let ack = SupervisorLeaseAck {
                outcome: SupervisorLeaseOutcome::Released,
                ..base.clone()
            };
            describe_lease(conn, &user_id, ack, row.as_ref(), None, now)
        }
        SupervisorLeaseRequest::SupervisorLeaseQuery(query) => {
            let quarantined =
                quarantined_expiry(previous.as_ref(), machine_id, quarantine_until, now);
            let (outcome, code) = match quarantined {
                // Held for everyone but the row's holder until the quarantine ends, in any epoch.
                Some(_) => (SupervisorLeaseOutcome::Refused, Some("LEASE_HELD")),
                None => query_outcome(machine_id, previous.as_ref(), None, epoch, now),
            };
            // A free lease: how long, and who told the owner (the asker, if it just did and
            // nobody did before it).
            let no_holder = (outcome == SupervisorLeaseOutcome::Released)
                .then(|| {
                    lease::no_holder_span(
                        conn,
                        &user_id,
                        supervisor,
                        previous.as_ref(),
                        now,
                        query.no_holder_reported.then_some(machine_id),
                    )
                })
                .transpose()?;
            let ack = SupervisorLeaseAck {
                outcome,
                reason_code: code.map(str::to_string),
                no_holder,
                ..base.clone()
            };
            describe_lease(conn, &user_id, ack, previous.as_ref(), quarantined, now)
        }
    }
}

/// A read-only standby refuses acquire and release, and never extends a lease: the primary
/// never learns of a standby renew, so a lease kept alive past the replicated `expires_at` could
/// overlap a takeover after failback.
///
/// A renew re-reads the replicated row. If the row is released, names another machine or
/// fence, or the fence is not in the current epoch, it is refused with `LEASE_NOT_HOLDER`.
/// Otherwise, on this relay's clock:
/// - `now + TTL_SECS <= expires_at`: `renewed`. A daemon treats `renewed` as valid for
///   `TTL_SECS` (less its margin) from when it sent the renew, so its deadline stays at or
///   before the replicated expiry.
/// - `now < expires_at`: `unavailable` with `ACCOUNT_STORE_READ_ONLY`. The holder keeps the
///   deadline of its last grant (always before `expires_at`) and stands down when it passes.
/// - after `expires_at`: refused with `LEASE_NOT_HOLDER`, so the holder stands down at once.
///
/// Every ack reports the replicated `expires_at`, never a later one; a query reports the
/// replicated row as is. Renews and queries record the machine in `contacts`; acquire and
/// release are refused before the machine is resolved, so they record no contact.
fn answer_standby_lease(
    dir: &std::path::Path,
    contacts: &LeaseContacts,
    machine_id: &str,
    public_key: &str,
    request: &SupervisorLeaseRequest,
    now: u64,
) -> Result<SupervisorLeaseAck, LeaseError> {
    let request_id = request.request_id().to_string();
    if matches!(
        request,
        SupervisorLeaseRequest::SupervisorLeaseAcquire(_)
            | SupervisorLeaseRequest::SupervisorLeaseRelease(_)
    ) {
        return Ok(lease_reason(
            lease_ack(request_id, SupervisorLeaseOutcome::Unavailable),
            LEASE_READ_ONLY,
        ));
    }
    lease::lease_read(dir, |conn| {
        let epoch = lease::relay_epoch(conn)?;
        let user_id = lease_owner(conn, machine_id, public_key)?;
        let supervisor = request.supervisor_id();
        if !bots::is_live(conn, &user_id, supervisor)? {
            return Err(LeaseError::UnknownSupervisor);
        }
        let row = lease::current(conn, &user_id, supervisor)?;
        let base = SupervisorLeaseAck {
            account_machine_count: Some(account_machine_count(conn, &user_id)?),
            lease_capable_machines: Some(contacts.note(&user_id, supervisor, machine_id, now)),
            account_lease_machines: Some(contacts.note_machine(&user_id, machine_id, now)),
            ..lease_ack(request_id, SupervisorLeaseOutcome::Refused)
        };
        match request {
            SupervisorLeaseRequest::SupervisorLeaseRenew(renew) => {
                let held = row.as_ref().filter(|row| {
                    !row.released
                        && row.holder_machine_id == machine_id
                        && row.fence == renew.fence
                        && lease_core::fence_epoch(renew.fence) == epoch
                });
                let ack = match held {
                    Some(row) if now.saturating_add(lease_core::TTL_SECS) <= row.expires_at => {
                        SupervisorLeaseAck {
                            outcome: SupervisorLeaseOutcome::Renewed,
                            ..base
                        }
                    }
                    Some(row) if now < row.expires_at => lease_reason(
                        SupervisorLeaseAck {
                            outcome: SupervisorLeaseOutcome::Unavailable,
                            ..base
                        },
                        LEASE_READ_ONLY,
                    ),
                    _ => lease_reason(base, LeaseError::NotHolder.code()),
                };
                describe_lease(conn, &user_id, ack, row.as_ref(), None, now)
            }
            _ => {
                let (outcome, code) = query_outcome(machine_id, row.as_ref(), None, epoch, now);
                // A read-only replica reports the span as replicated and records no reporter.
                let no_holder = (outcome == SupervisorLeaseOutcome::Released)
                    .then(|| {
                        lease::no_holder_span(conn, &user_id, supervisor, row.as_ref(), now, None)
                    })
                    .transpose()?;
                let ack = SupervisorLeaseAck {
                    outcome,
                    reason_code: code.map(str::to_string),
                    no_holder,
                    ..base
                };
                describe_lease(conn, &user_id, ack, row.as_ref(), None, now)
            }
        }
    })
}

/// The lease capabilities an account-enabled relay advertises for the store in `dir`:
/// `supervisorLeaseV1` always, and `supervisorLeaseV2`/`supervisorLeaseV3` only when the store
/// has the bot registry. A read-only replica that predates schema v9 knows bot `default` only,
/// and a client that believed it served bots would read every other bot as deleted.
pub(crate) fn supervisor_lease_capabilities(dir: &std::path::Path) -> Vec<String> {
    let mut capabilities = vec![SUPERVISOR_LEASE_CAPABILITY.to_string()];
    match lease::lease_read(dir, bots::registry_exists) {
        Ok(true) => {
            capabilities.push(SUPERVISOR_LEASE_V2_CAPABILITY.to_string());
            capabilities.push(SUPERVISOR_LEASE_V3_CAPABILITY.to_string());
        }
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(%error, "supervisor bot registry check failed; not advertising v2/v3")
        }
    }
    capabilities
}

/// Answers one supervisor lease request from the control socket of `call.machine_id`.
///
/// `call.machine_id` is the identity the control socket proved; only an Ed25519-bound socket
/// (one with a key in the machine registry) can act on a lease. `call.now` is the relay's clock.
fn answer_supervisor_lease(
    account: &AccountState,
    contacts: &LeaseContacts,
    call: &SupervisorLeaseCall,
) -> SupervisorLeaseAck {
    let SupervisorLeaseCall {
        machine_id,
        public_key,
        request,
        now,
        quarantine_until,
    } = call;
    let (now, quarantine_until) = (*now, *quarantine_until);
    let request_id = request.request_id().to_string();
    if !lease_core::is_valid_supervisor_id(request.supervisor_id()) {
        return lease_reason(
            lease_ack(request_id, SupervisorLeaseOutcome::Refused),
            BotError::InvalidId.code(),
        );
    }
    let Some(public_key) = public_key.as_deref() else {
        return lease_error_ack(request_id, &LeaseError::NotEnrolled);
    };
    let result = if account.is_read_only() {
        answer_standby_lease(
            &account.data_dir,
            contacts,
            machine_id,
            public_key,
            request,
            now,
        )
    } else {
        lease::lease_transaction(&account.data_dir, |tx| {
            primary_lease_step(
                tx,
                contacts,
                machine_id,
                public_key,
                request,
                now,
                quarantine_until,
            )
        })
    };
    result.unwrap_or_else(|error| lease_error_ack(request_id, &error))
}

pub(crate) fn bot_ack(request_id: String, outcome: SupervisorBotOutcome) -> SupervisorBotAck {
    SupervisorBotAck {
        request_id,
        outcome,
        bots: None,
        bot: None,
        reason_code: None,
        conflict: None,
        claim_revision: None,
    }
}

pub(crate) fn bot_reason(ack: SupervisorBotAck, code: &str) -> SupervisorBotAck {
    SupervisorBotAck {
        reason_code: Some(code.to_string()),
        ..ack
    }
}

fn bot_error_ack(request_id: String, error: &BotError) -> SupervisorBotAck {
    let (outcome, code) = match error {
        BotError::Unsupported => (SupervisorBotOutcome::Unavailable, error.code()),
        // The standby marker appeared between the read-only check and the write.
        BotError::Store(message) if message.starts_with(LEASE_READ_ONLY) => {
            (SupervisorBotOutcome::Unavailable, LEASE_READ_ONLY)
        }
        BotError::Store(_) => {
            tracing::warn!(%error, "supervisor bot store error");
            (SupervisorBotOutcome::Unavailable, error.code())
        }
        _ => (SupervisorBotOutcome::Refused, error.code()),
    };
    let conflict = match error {
        BotError::TokenInUse(conflict) => Some(conflict.clone()),
        _ => None,
    };
    SupervisorBotAck {
        conflict,
        ..bot_reason(bot_ack(request_id, outcome), code)
    }
}

/// Answers one bot registry request for the account of the socket's machine on `conn` (the
/// lease transaction for a change, a plain read connection for a list or holder lookup). Records
/// the machine as one that speaks the protocol, never as one that asked for a bot's lease.
fn supervisor_bot_step(
    conn: &rusqlite::Connection,
    contacts: &LeaseContacts,
    machine_id: &str,
    public_key: &str,
    request: &SupervisorBotRequest,
    read: bool,
    now: u64,
) -> Result<SupervisorBotAck, BotError> {
    let ok = bot_ack(request.request_id().to_string(), SupervisorBotOutcome::Ok);
    let user_id = match lease_owner(conn, machine_id, public_key) {
        Ok(user_id) => user_id,
        Err(error @ LeaseError::NotEnrolled) => {
            return Ok(bot_reason(
                SupervisorBotAck {
                    outcome: SupervisorBotOutcome::Refused,
                    ..ok
                },
                error.code(),
            ))
        }
        Err(error) => return Err(error.into()),
    };
    contacts.note_machine(&user_id, machine_id, now);
    Ok(match request {
        SupervisorBotRequest::SupervisorBotList(list) => {
            if !read {
                if let Some(hosting_bots) = list.hosting_bots.as_deref() {
                    bots::record_hosting_bots(conn, &user_id, machine_id, hosting_bots)?;
                } else if let Some(hosting) = list.hosting.as_deref() {
                    let bot = Some(hosting).filter(|bot| !bot.is_empty());
                    bots::record_hosting(conn, &user_id, machine_id, bot)?;
                }
            }
            SupervisorBotAck {
                bots: Some(bots::list(conn, &user_id, now)?),
                ..ok
            }
        }
        SupervisorBotRequest::SupervisorBotCreate(create) => {
            let created = bots::create(conn, &user_id, &create.name, now)?;
            SupervisorBotAck {
                bot: Some(bots::holder_lookup(
                    conn,
                    &user_id,
                    &created.supervisor_id,
                    now,
                )?),
                ..ok
            }
        }
        SupervisorBotRequest::SupervisorBotRename(rename) => {
            bots::rename(conn, &user_id, &rename.supervisor_id, &rename.name, now)?;
            SupervisorBotAck {
                bot: Some(bots::holder_lookup(
                    conn,
                    &user_id,
                    &rename.supervisor_id,
                    now,
                )?),
                ..ok
            }
        }
        SupervisorBotRequest::SupervisorBotDelete(delete) => {
            bots::delete(conn, &user_id, &delete.supervisor_id, now)?;
            ok
        }
        SupervisorBotRequest::SupervisorHolderLookup(lookup) => SupervisorBotAck {
            bot: Some(bots::holder_lookup(
                conn,
                &user_id,
                &lookup.supervisor_id,
                now,
            )?),
            ..ok
        },
        SupervisorBotRequest::SupervisorTokenClaim(claim) => {
            let revision = bots::claim_tokens(
                conn,
                &user_id,
                &claim.supervisor_id,
                &claim.fingerprints,
                now,
            )?;
            if claim.replace {
                bots::release_other_tokens(
                    conn,
                    &user_id,
                    &claim.supervisor_id,
                    &claim.fingerprints,
                    machine_id,
                    claim.release_before_revision,
                    now,
                )?;
            }
            SupervisorBotAck {
                claim_revision: Some(revision),
                ..ok
            }
        }
    })
}

/// Answers one supervisor bot registry request from the control socket of `call.machine_id`,
/// authenticated like a lease request. A list or holder lookup is a read and works on a
/// read-only standby; every change needs the writable primary.
fn answer_supervisor_bot(
    account: &AccountState,
    contacts: &LeaseContacts,
    call: &SupervisorBotCall,
) -> SupervisorBotAck {
    let SupervisorBotCall {
        machine_id,
        public_key,
        request,
        now,
    } = call;
    let now = *now;
    let request_id = request.request_id().to_string();
    let Some(public_key) = public_key.as_deref() else {
        return bot_reason(
            bot_ack(request_id, SupervisorBotOutcome::Refused),
            LeaseError::NotEnrolled.code(),
        );
    };
    // A read-only relay still lists; the machine reports what it hosts again next session.
    let read = match request {
        SupervisorBotRequest::SupervisorBotList(list) => {
            (list.hosting.is_none() && list.hosting_bots.is_none()) || account.is_read_only()
        }
        SupervisorBotRequest::SupervisorHolderLookup(_) => true,
        _ => false,
    };
    let result = if read {
        lease::lease_read(&account.data_dir, |conn| {
            supervisor_bot_step(conn, contacts, machine_id, public_key, request, true, now)
        })
    } else if account.is_read_only() {
        return bot_reason(
            bot_ack(request_id, SupervisorBotOutcome::Unavailable),
            LEASE_READ_ONLY,
        );
    } else {
        lease::lease_transaction(&account.data_dir, |tx| {
            supervisor_bot_step(tx, contacts, machine_id, public_key, request, false, now)
        })
    };
    result.unwrap_or_else(|error| bot_error_ack(request_id, &error))
}

/// Blocking half of [`AccountGateway::suspension_targets`]: resolves every candidate machine
/// to its account record, evaluates each distinct owner once at `now`, and returns the
/// machines owned by an owner whose grace period has ended. All of it is one store transaction,
/// however many machines this relay and its data nodes hold.
///
/// A store read error is never defaulted to healthy: the next tick retries.
fn suspension_targets(
    account: &ferryx_account::service::AccountState,
    candidates: &[String],
    now: u64,
) -> Result<SuspensionTargets, ferryx_account::service::ApiError> {
    ferryx_account::billing::routes::evaluate_in_store_if_dirty(account, |store| {
        let index = ferryx_account::billing::routes::BillingIndex::build(store);
        let dirty = std::cell::RefCell::new(Vec::new());
        let dirty_owners = std::cell::RefCell::new(HashSet::new());
        let targets = suspension_targets_with(
            candidates,
            |machine_id| {
                Ok(index
                    .machine_owner(machine_id)
                    .map(|(mid, owner)| (mid.to_string(), owner.to_string())))
            },
            |owner_user_id| {
                let (entitlement, transition) =
                    index.evaluate_user_transition(store, owner_user_id, now);
                if let Some(record) = transition {
                    if dirty_owners.borrow_mut().insert(record.owner_key.clone()) {
                        dirty.borrow_mut().push(record);
                    }
                }
                Ok(entitlement.status
                    == ferryx_remote_core::billing::entitlement::EntitlementStatus::Stopped)
            },
        );
        (targets, dirty.into_inner())
    })
}

/// [`suspension_targets`] over injected reads: `machine` resolves a candidate to its
/// `(machine_id, owner_user_id)`, `stopped` evaluates one owner.
pub(crate) fn suspension_targets_with(
    candidates: &[String],
    machine: impl Fn(&str) -> Result<Option<(String, String)>, ferryx_account::service::ApiError>,
    stopped: impl Fn(&str) -> Result<bool, ferryx_account::service::ApiError>,
) -> SuspensionTargets {
    let mut owned: Vec<(String, String)> = Vec::new();
    for machine_id in candidates {
        match machine(machine_id) {
            Ok(Some(record)) => owned.push(record),
            // A machine that never enrolled with this account is outside billing, so the
            // operator-token path stays exactly as it was.
            Ok(None) => continue,
            Err(error) => {
                tracing::error!(
                    %machine_id,
                    code = error.code,
                    message = %error.message,
                    "suspension sweep could not read a machine; the next tick retries it"
                );
                continue;
            }
        }
    }

    let mut evaluated: HashSet<String> = HashSet::new();
    let mut targets = SuspensionTargets::default();
    for (machine_id, owner_user_id) in owned {
        if evaluated.insert(owner_user_id.clone()) {
            match stopped(&owner_user_id) {
                Ok(true) => {
                    targets.owners.insert(owner_user_id.clone());
                }
                Ok(false) => {}
                Err(error) => tracing::error!(
                    %owner_user_id,
                    code = error.code,
                    message = %error.message,
                    "suspension sweep could not evaluate an owner; the next tick retries it"
                ),
            }
        }
        if targets.owners.contains(&owner_user_id) {
            targets.machines.insert(machine_id);
        }
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use ferryx_account::mailer::FileMailer;
    use ferryx_account::store::{MachineRecord, SessionRecord, UserRecord};
    use ferryx_foundation::util::now_secs;

    #[tokio::test]
    async fn unavailable_error_renders_503_with_typed_json_body() {
        let response =
            AccountGatewayError::unavailable("upstream store unreachable").into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["code"], ACCOUNT_UNAVAILABLE_CODE);
        assert_eq!(json["message"], "upstream store unreachable");

        let refused = AccountGatewayError::Refused(AccountRefusal::new(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "bad bearer",
        ))
        .into_response();
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        let refused_bytes = to_bytes(refused.into_body(), 16 * 1024).await.unwrap();
        let refused_json: serde_json::Value = serde_json::from_slice(&refused_bytes).unwrap();
        assert_eq!(refused_json["code"], "UNAUTHORIZED");
    }

    #[test]
    fn gateway_dto_and_error_roundtrip_json() {
        let req = AuthorizeCallerRequest {
            bearer: Some("tok-1".into()),
            machine_id: "m-1".into(),
        };
        let req_back: AuthorizeCallerRequest =
            serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(req_back, req);

        let err = AccountGatewayError::unavailable("timeout");
        let err_back: AccountGatewayError =
            serde_json::from_str(&serde_json::to_string(&err).unwrap()).unwrap();
        assert_eq!(err_back, err);
        assert!(matches!(err_back, AccountGatewayError::Unavailable { .. }));

        let refused = AccountGatewayError::Refused(
            AccountRefusal::new(
                StatusCode::PAYMENT_REQUIRED,
                "REMOTE_SUSPENDED",
                "suspended",
            )
            .with_details(serde_json::json!({ "plan": "free" })),
        );
        let refused_back: AccountGatewayError =
            serde_json::from_str(&serde_json::to_string(&refused).unwrap()).unwrap();
        assert_eq!(refused_back, refused);
        assert!(matches!(refused_back, AccountGatewayError::Refused(_)));
    }

    #[tokio::test]
    async fn local_account_gateway_authorizes_and_refuses_without_falling_through() {
        let tmp = tempfile::tempdir().unwrap();
        let mailer = Arc::new(FileMailer::with_dir(tmp.path().join("mail")));
        let account = Arc::new(AccountState::new(
            tmp.path().join("account"),
            "https://relay.test",
            mailer,
        ));
        let now = now_secs();
        account
            .mutate(|store| {
                store.users.insert(
                    "u-1".into(),
                    UserRecord {
                        user_id: "u-1".into(),
                        email: "u1@example.com".into(),
                        created_at: now,
                    },
                );
                store.sessions.insert(
                    ferryx_account::store::token_hash("good-session"),
                    SessionRecord {
                        user_id: "u-1".into(),
                        expires_at: now + 3600,
                    },
                );
                store.machines.insert(
                    "rec-1".into(),
                    MachineRecord {
                        machine_record_id: "rec-1".into(),
                        owner_user_id: "u-1".into(),
                        machine_id: "owned-m".into(),
                        display_name: "Owned".into(),
                        public_key: "pk-1".into(),
                        attach_public_key: "apk-1".into(),
                        relay_origin: "https://relay.test".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                Ok(())
            })
            .unwrap();

        let gateway = LocalAccountGateway::new(account);
        assert_eq!(gateway.role().await.unwrap(), AccountRole::Primary);

        let ok = gateway
            .authorize_caller_for_machine(AuthorizeCallerRequest {
                bearer: Some("good-session".into()),
                machine_id: "owned-m".into(),
            })
            .await
            .unwrap();
        assert_eq!(
            ok,
            CallerAuthorization::Session(AuthorizedCaller {
                user_id: "u-1".into()
            })
        );

        let foreign = gateway
            .authorize_caller_for_machine(AuthorizeCallerRequest {
                bearer: Some("good-session".into()),
                machine_id: "foreign-m".into(),
            })
            .await
            .unwrap_err();
        assert!(matches!(
            foreign,
            AccountGatewayError::Refused(ref r) if r.status == 404 && r.code == "MACHINE_NOT_FOUND"
        ));

        let unauth = gateway
            .authorize_caller_for_machine(AuthorizeCallerRequest {
                bearer: Some("not-a-session".into()),
                machine_id: "owned-m".into(),
            })
            .await
            .unwrap();
        assert!(matches!(
            unauth,
            CallerAuthorization::NotASession(ref r) if r.status == 401
        ));
    }

    /// An unreadable store keeps the relay's earlier answers: the bearer is not a session (the
    /// store's 500), and the entitlement gate that follows a device token refuses with 503.
    #[tokio::test]
    async fn unreadable_store_authorizes_no_session_and_no_entitlement() {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("account");
        let db_path = store_dir.join(ferryx_account::store::store_sqlite::STORE_SQLITE_FILENAME);
        let mailer = Arc::new(FileMailer::with_dir(tmp.path().join("mail")));
        let account = Arc::new(
            AccountState::new(store_dir.clone(), "https://relay.test", mailer)
                .with_deployment_mode(ferryx_remote_core::origin::DeploymentMode::Commercial),
        );
        account.mutate(|_| Ok(())).unwrap();
        assert!(
            db_path.exists(),
            "store database file must exist at {db_path:?} before corruption"
        );
        for suffix in ["-wal", "-shm"] {
            let sidecar = store_dir.join(format!(
                "{}{suffix}",
                ferryx_account::store::store_sqlite::STORE_SQLITE_FILENAME
            ));
            if sidecar.exists() {
                let _ = std::fs::remove_file(&sidecar);
            }
        }
        std::fs::write(&db_path, b"not a sqlite database").unwrap();

        let gateway = LocalAccountGateway::new(account);
        let caller = gateway
            .authorize_caller_for_machine(AuthorizeCallerRequest {
                bearer: Some("maybe-device-token".into()),
                machine_id: "owned-m".into(),
            })
            .await
            .unwrap();
        assert!(matches!(
            caller,
            CallerAuthorization::NotASession(ref r) if r.status == 500 && r.code == "INTERNAL_ERROR"
        ));

        // Only the relay's own wording hides the outage of a machine lookup; a data node hears it.
        let hidden = owned_machine(&gateway.account, "u-1", "owned-m", |_| {
            machine_not_found_on_account()
        });
        assert_eq!(hidden.unwrap_err().code(), "MACHINE_NOT_FOUND");
        let told = owned_machine(&gateway.account, "u-1", "owned-m", lookup_unavailable);
        assert!(matches!(
            told,
            Err(AccountGatewayError::Unavailable { ref code, .. }) if code == ACCOUNT_UNAVAILABLE_CODE
        ));

        let ent_err = gateway
            .check_machine_entitlement(MachineEntitlementRequest {
                machine_id: "owned-m".into(),
                account_enrolled: false,
            })
            .await
            .expect_err("store error must be Unavailable, never Ok");
        assert!(matches!(
            ent_err,
            AccountGatewayError::Unavailable { ref code, .. }
                if code == ACCOUNT_ENTITLEMENT_UNAVAILABLE_CODE
        ));
    }

    #[test]
    fn lease_contacts_nested_index_tracks_and_expires_entries() {
        let contacts = LeaseContacts::default();
        let base = 1_000_000;
        assert_eq!(
            contacts.note("u1", "bot-a", "m2", base),
            vec!["m2".to_string()]
        );
        assert_eq!(
            contacts.note("u1", "bot-a", "m1", base + 5),
            vec!["m1".to_string(), "m2".to_string()]
        );
        assert_eq!(
            contacts.note("u1", "bot-b", "m3", base + 5),
            vec!["m3".to_string()]
        );
        assert_eq!(
            contacts.note("u2", "bot-a", "m9", base + 5),
            vec!["m9".to_string()]
        );
        // After window elapses, stale contacts for that bot are pruned immediately.
        let later = base + LEASE_CONTACT_WINDOW_SECS + 1;
        assert_eq!(
            contacts.note("u1", "bot-a", "m1", later),
            vec!["m1".to_string()]
        );
        // Machine-level index mirrors the same expiry semantics.
        assert_eq!(
            contacts.note_machine("u1", "m2", base),
            vec!["m2".to_string()]
        );
        assert_eq!(
            contacts.note_machine("u1", "m1", later),
            vec!["m1".to_string()]
        );
        // Clock rewind triggers clean sweep without panic.
        assert_eq!(
            contacts.note("u1", "bot-a", "m1", base + 10),
            vec!["m1".to_string()]
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_lease_contacts_10k_bots() {
        let contacts = LeaseContacts::default();
        let base = 1_700_000_000u64;
        for i in 0..10_000usize {
            let user = format!("u-{}", i / 20);
            let bot = format!("bot-{i}");
            let machine = format!("m-{}", i % 5);
            let _ = contacts.note(&user, &bot, &machine, base);
        }
        let start = std::time::Instant::now();
        for i in 0..1000usize {
            let user = format!("u-{}", i / 20);
            let bot = format!("bot-{i}");
            let machine = format!("m-{}", i % 5);
            let _ = contacts.note(&user, &bot, &machine, base + 10);
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        println!("10WH_BENCH lease_contacts_1k_at_10k_bots ms={elapsed_ms:.3}");
    }
}
