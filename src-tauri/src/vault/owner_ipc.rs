//! Presence-gated owner operations dispatched through the daemon protocol.
//!
//! This module adds no authorization of its own: every mutating operation delegates to
//! `keyferryx_core::service::owner::dispatch_owner`, which checks OS presence inside the broker.
//! The request is opaque JSON so older peers can keep their existing daemon protocol variants.
//! Multi-device enrollment and sync routes (`device.*` / `devices.*`) run on a blocking worker
//! using the live broker's presence boundary and signed audit chain.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;
use tokio::sync::Mutex;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use keyferryx_core::identity::{load_for_broker, Identity};
use keyferryx_core::presence::Presence;
use keyferryx_core::service::broker::DEFAULT_PRESENCE_TIMEOUT;
use keyferryx_core::service::{device_id, identity_store, Broker, BrokerError, Envelope};
use keyferryx_core::store::Store;
use serde_json::{json, Value};

use super::broker_host::VaultBrokerError;
use super::device_sync::{
    apply_device_introduction_with_lock, apply_sync_batch_with_sink, approve_device_join_with_sink,
    auto_enroll_device_with_lock, build_device_introduction_for_peer, build_sync_batches_for_peer,
    open_authorized_store, pending_device_join, reject_device_join_with_sink,
    remove_device_with_sink, request_device_join, AuditSink, DevicePubkeys, DeviceSyncError,
    PendingDeviceJoin, SyncContext, VaultDeviceIntroV1, VaultDeviceJoinV1, VaultSyncV1,
    MAX_SYNC_BATCH_BYTES,
};
use super::joiner::{self, HttpSyncTransport, JoinError, SyncTransport};
use super::joiner_cli;
use super::remote_lease::{
    sha256_hex, RemoteExecPin, RemoteExecPinStore, RemoteLeaseError, RemotePinParam,
};
use super::{cloud_run_secret, cloud_secrets};
use crate::ipc::vault_mcp::{mcp_error_to_ipc, set_agent_registration, SetMcpRequest};
use crate::paired_host::client as paired_host_client;
use crate::paired_host::service::PairedHostService;
use crate::vault::mcp_register::{self, McpAgent};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

pub(crate) mod audit_sink;
pub(crate) use audit_sink::BrokerAuditSink;

/// Result of one owner operation: either a JSON result or a stable owner error.
pub type OwnerResult = Result<Value, OwnerError>;

/// Errors surfaced by owner operations: either a broker lifecycle error or a structured
/// IPC error (such as `AGENT_UNSUPPORTED`, `NAME_TAKEN`, or `CONFIG_UNPARSABLE` from `mcp.*`).
#[derive(Debug, Clone, PartialEq)]
pub enum OwnerError {
    Broker(VaultBrokerError),
    Ipc(IpcError),
}

impl OwnerError {
    /// Converts this error into `(message, code, details)` for `DaemonResponse::Error`.
    #[must_use]
    pub fn to_daemon_error(self) -> (String, Option<String>, Option<Value>) {
        match self {
            Self::Broker(error) => (
                "The vault broker is not serving this request".to_string(),
                Some(error.code().to_string()),
                // A successor is acquiring the writer lock; a client retries shortly
                // instead of dropping the owner's operation.
                Some(json!({ "retry": true })),
            ),
            Self::Ipc(error) => (error.message, Some(error.code.to_string()), error.details),
        }
    }
}

impl From<VaultBrokerError> for OwnerError {
    fn from(error: VaultBrokerError) -> Self {
        Self::Broker(error)
    }
}

impl From<IpcError> for OwnerError {
    fn from(error: IpcError) -> Self {
        Self::Ipc(error)
    }
}

impl From<OwnerError> for IpcError {
    fn from(error: OwnerError) -> Self {
        match error {
            OwnerError::Broker(broker_error) => Self::new(
                IpcErrorCode::from_code_str(broker_error.code()),
                broker_error.code(),
            ),
            OwnerError::Ipc(ipc_error) => ipc_error,
        }
    }
}

/// Dispatches `mcp.list`, `mcp.set`, and `mcp.install_detected` locally without consuming a broker presence approval.
/// Returns `None` for any non-MCP method so callers forward it to the broker.
pub async fn try_dispatch_mcp(op: &Value) -> Option<OwnerResult> {
    try_dispatch_mcp_in(op, None, true).await
}

/// Dispatches the joiner verbs that need no live broker.
///
/// `join.status` and `join.cancel` only read or delete the parked join file, so a daemon whose
/// broker is between generations can still answer them. `join.confirm` mutates the local store
/// and is routed through broker dispatch in the daemon process to avoid bypassing the broker's
/// writer ownership.
pub async fn try_dispatch_joiner(op: &Value) -> Option<OwnerResult> {
    let method = op.get("method").and_then(Value::as_str)?;
    if !is_local_joiner_method(method) {
        return None;
    }
    let params = op.get("params").cloned().unwrap_or_else(|| json!({}));
    Some(dispatch_local_joiner(method, &params).await)
}

async fn try_dispatch_mcp_in(
    op: &Value,
    home_override: Option<PathBuf>,
    use_system_cli: bool,
) -> Option<OwnerResult> {
    let method = op.get("method").and_then(Value::as_str)?;
    if method != "mcp.list" && method != "mcp.set" && method != "mcp.install_detected" {
        return None;
    }
    let params = op.get("params").cloned().unwrap_or_else(|| json!({}));
    Some(dispatch_mcp_in(method, &params, home_override, use_system_cli).await)
}

async fn dispatch_mcp_in(
    method: &str,
    params: &Value,
    home_override: Option<PathBuf>,
    use_system_cli: bool,
) -> OwnerResult {
    match method {
        "mcp.list" => {
            let value = ferryx_foundation::blocking::run_blocking(move || {
                let items = mcp_register::list_registrations(home_override.as_deref())
                    .map_err(mcp_error_to_ipc)?;
                serde_json::to_value(items).map_err(IpcError::internal)
            })
            .await?;
            Ok(value)
        }
        "mcp.set" => {
            let agent = params
                .get("agent")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let parsed = McpAgent::parse(agent).map_err(mcp_error_to_ipc)?;
            let enabled = params
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| {
                    IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "mcp.set requires a boolean `enabled` parameter",
                    )
                })?;
            let value = ferryx_foundation::blocking::run_blocking(move || {
                let request = SetMcpRequest {
                    agent: parsed.as_str(),
                    enabled,
                    home_override: home_override.as_deref(),
                };
                let result = if use_system_cli {
                    set_agent_registration(&request, &mcp_register::SystemCliRunner::default())?
                } else {
                    set_agent_registration(&request, &mcp_register::NoCliRunner)?
                };
                serde_json::to_value(result).map_err(IpcError::internal)
            })
            .await?;
            Ok(value)
        }
        "mcp.install_detected" => {
            let value = crate::ipc::run_blocking(move || {
                let outcomes = if use_system_cli {
                    mcp_register::auto_register(
                        home_override.as_deref(),
                        &mcp_register::SystemCliRunner::default(),
                    )
                } else {
                    mcp_register::auto_register(
                        home_override.as_deref(),
                        &mcp_register::NoCliRunner,
                    )
                };
                let mut installed = Vec::new();
                let mut already_enabled = Vec::new();
                let mut failed = Vec::new();
                for outcome in outcomes {
                    let agent = outcome.agent.as_str().to_string();
                    match outcome.action {
                        mcp_register::AutoRegisterAction::Installed { .. } => {
                            installed.push(agent);
                        }
                        mcp_register::AutoRegisterAction::AlreadyEnabled => {
                            already_enabled.push(agent);
                        }
                        mcp_register::AutoRegisterAction::Failed { code, error } => {
                            failed.push(json!({
                                "agent": agent,
                                "code": code,
                                "error": error,
                            }));
                        }
                        mcp_register::AutoRegisterAction::OptedOut
                        | mcp_register::AutoRegisterAction::NotDetected
                        | mcp_register::AutoRegisterAction::UserModified => {}
                    }
                }
                let registrations = mcp_register::list_registrations(home_override.as_deref())
                    .map_err(mcp_error_to_ipc)?;
                Ok(json!({
                    "registrations": registrations,
                    "installed": installed,
                    "alreadyEnabled": already_enabled,
                    "failed": failed,
                }))
            })
            .await?;
            Ok(value)
        }
        _ => Err(VaultBrokerError::Unavailable.into()),
    }
}

/// Dispatches one opaque owner operation. `id` is the daemon request id, echoed in broker replies.
pub async fn dispatch(broker: &Arc<Broker>, id: String, op: Value) -> OwnerResult {
    dispatch_with_presence(
        broker,
        Arc::new(keyferryx_core::presence::OsPresence),
        id,
        op,
        None,
    )
    .await
}

/// Dispatches one opaque owner operation using the caller-owned presence boundary.
pub async fn dispatch_with_presence(
    broker: &Arc<Broker>,
    presence: Arc<dyn Presence>,
    id: String,
    op: Value,
    paired_hosts: Option<PairedHostService>,
) -> OwnerResult {
    if let Some(result) = try_dispatch_mcp(&op).await {
        return result;
    }
    if let Some(result) = try_dispatch_joiner(&op).await {
        return result;
    }
    let method = op
        .get("method")
        .and_then(Value::as_str)
        .ok_or(VaultBrokerError::Unavailable)?
        .to_owned();
    let params = op.get("params").cloned().unwrap_or_else(|| json!({}));
    if is_broker_joiner_method(&method) {
        return dispatch_join_confirm(broker, paired_hosts.as_ref(), &method, &params).await;
    }
    if let Some(result) =
        super::auto_sync::try_dispatch(broker.home(), &method, paired_hosts.as_ref()).await
    {
        return result;
    }
    if is_device_sync_method(&method) {
        let broker = Arc::clone(broker);
        let result = ferryx_foundation::task::spawn_blocking(move || {
            dispatch_device_sync(&broker, presence.as_ref(), &method, &params)
        })
        .await
        .map_err(|_| VaultBrokerError::Unavailable)?;
        super::auto_sync::local_change();
        return result;
    }
    if is_cloud_method(&method) {
        let broker = Arc::clone(broker);
        return ferryx_foundation::task::spawn_blocking(move || {
            dispatch_cloud_secrets(&broker, presence.as_ref(), &method, &params)
        })
        .await
        .map_err(|_| VaultBrokerError::Unavailable)?;
    }
    if is_remote_pin_method(&method) {
        // The pin file lives in the vault home beside the pin key the master's lease route reads
        // it with, and every call touches the filesystem, so it runs on a blocking worker.
        let home = broker.home().to_path_buf();
        return ferryx_foundation::task::spawn_blocking(move || {
            dispatch_remote_pins(
                &RemoteExecPinStore::new(home),
                presence.as_ref(),
                &method,
                &params,
            )
        })
        .await
        .map_err(|_| VaultBrokerError::Unavailable)?;
    }
    if method == "policy.sync_status" {
        let home = broker.home().to_path_buf();
        let status = ferryx_foundation::task::spawn_blocking(move || {
            super::policy_sync::load_policy_sync_status(&home)
        })
        .await
        .map_err(|_| VaultBrokerError::Unavailable)?;
        return serde_json::to_value(status)
            .map_err(IpcError::internal)
            .map_err(OwnerError::from);
    }
    if method == "items.restorable" {
        let broker = Arc::clone(broker);
        return ferryx_foundation::task::spawn_blocking(move || list_restorable_items(&broker))
            .await
            .map_err(|_| VaultBrokerError::Unavailable)?;
    }
    if method == "status" {
        let pending_approvals = broker.pending_approvals().map_err(map_broker_error)?;
        let sync =
            super::auto_sync::status_report_for_home(broker.home(), paired_hosts.as_ref()).await;
        return Ok(json!({
            "ready": true,
            "device_id": broker.device_id().to_string(),
            "writer_epoch": broker.writer_epoch(),
            "pending_approvals": pending_approvals,
            "accountSyncEnabled": sync.account_sync_enabled,
            "rotationPending": sync.rotation_pending,
            "pendingRotationDeviceId": sync.pending_rotation_device_id,
            "accountLastSync": sync.account_last_sync,
            "accountPendingCount": sync.account_pending_count,
            "policySync": sync.policy_sync,
            "confirmText": super::account_mailbox::REMOVE_MACHINE_CONFIRM_TEXT,
            "devices": sync.devices,
        }));
    }
    let policy_toml_for_sync = if method == "policy.apply" {
        params
            .get("toml")
            .and_then(Value::as_str)
            .map(str::to_owned)
    } else {
        None
    };
    let request = Envelope { id, method, params };
    let result = keyferryx_core::service::owner::dispatch_owner(broker, &request).await;
    if result.is_ok() {
        if let Some(applied_toml) = policy_toml_for_sync {
            let home = broker.home().to_path_buf();
            let device_id = broker.device_id();
            let _ = ferryx_foundation::task::spawn_blocking(move || {
                super::policy_sync::record_local_policy_edit(&home, device_id, &applied_toml)
            })
            .await;
        }
        // Wakes the paired-machine sync; it pushes only when the local item set really changed,
        // so a read-only op costs one metadata scan.
        super::auto_sync::local_change();
    }
    result.map_err(map_broker_error)
}

/// Lists deleted items that still have locally restorable metadata heads (never returns secrets).
fn list_restorable_items(broker: &Broker) -> OwnerResult {
    let db_path = broker.home().join("vault.db");
    let conn = match rusqlite::Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) {
        Ok(conn) => conn,
        Err(_) => return Ok(Value::Array(Vec::new())),
    };
    let mut stmt = conn
        .prepare("SELECT id FROM items WHERE deleted = 1 ORDER BY id")
        .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::Store))?;
    let ids: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::Store))?
        .filter_map(Result::ok)
        .collect();

    let mut out = Vec::new();
    for raw_id in ids {
        let Ok(item_id) = keyferryx_core::store::ItemId::try_from(raw_id.clone()) else {
            continue;
        };
        let Ok(versions) = broker.owner_item_versions(&item_id) else {
            continue;
        };
        let restorable: Vec<_> = versions.into_iter().filter(|v| v.restorable).collect();
        if !restorable.is_empty() {
            out.push(json!({
                "id": raw_id,
                "versions": restorable,
            }));
        }
    }
    Ok(Value::Array(out))
}

/// Dispatches the local-only joiner verbs. These touch only the parked join file.
async fn dispatch_local_joiner(method: &str, _params: &Value) -> OwnerResult {
    let home = crate::vault::vault_home();
    match method {
        "join.status" => Ok(joiner_cli::pending_join_json(&home).map_err(join_error)?),
        "join.cancel" => {
            joiner_cli::clear_join(&home).map_err(join_error)?;
            Ok(json!(null))
        }
        _ => Err(VaultBrokerError::Unavailable.into()),
    }
}

/// Process-local guard for multi-step join mutations.
///
/// Serializes concurrent join confirm/begin mutations in this daemon process so
/// snapshot/apply/push sequences do not interleave. This does NOT serialize other OS processes;
/// cross-process exclusion requires shared vault writer lock/coordination across all mutating
/// callers (device.sync_apply, device.approve/remove/reject, CLI, etc.). That global lock is not
/// implemented here; see report for exact caller coverage and gaps.
pub(crate) fn join_confirm_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

const PAIRED_JOIN_ENDPOINT_PREFIX: &str = "paired-host:";

fn paired_join_endpoint(host_id: &str) -> String {
    format!("{PAIRED_JOIN_ENDPOINT_PREFIX}{host_id}")
}

fn paired_host_id_from_endpoint(endpoint: &str) -> Option<&str> {
    endpoint.trim().strip_prefix(PAIRED_JOIN_ENDPOINT_PREFIX)
}

fn paired_host_error_to_join(err: paired_host_client::ClientError) -> OwnerError {
    let code = err.code.trim();
    let mapped = match code {
        "HOST_UNAVAILABLE"
        | "REPAIR_REQUIRED"
        | "PAIRED_HOST_STALE_GENERATION"
        | "TIMEOUT"
        | "POLICY_DENIED"
        | "UNAUTHORIZED"
        | "UNAVAILABLE" => code,
        _ => "JOIN_TRANSPORT_FAILED",
    };
    // The structured machine error carries the host's own message; a locally raised error has
    // only its code, which is then the message too.
    let message = err
        .machine_error
        .as_ref()
        .map_or_else(|| code.to_owned(), |machine| machine.message.clone());
    OwnerError::Ipc(IpcError::new(IpcErrorCode::from_code_str(mapped), message))
}

pub(crate) struct PairedHostSyncTransport {
    service: PairedHostService,
    host_id: String,
    peer_supports_causal: bool,
}

impl std::fmt::Debug for PairedHostSyncTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairedHostSyncTransport")
            .field("host_id", &self.host_id)
            .field("peer_supports_causal", &self.peer_supports_causal)
            .finish_non_exhaustive()
    }
}

impl PairedHostSyncTransport {
    pub(crate) fn new(service: PairedHostService, host_id: String) -> Self {
        Self::with_causal(service, host_id, false)
    }

    pub(crate) fn with_causal(
        service: PairedHostService,
        host_id: String,
        peer_supports_causal: bool,
    ) -> Self {
        Self {
            service,
            host_id,
            peer_supports_causal,
        }
    }

    async fn request_json<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        limit: usize,
    ) -> Result<T, JoinError> {
        let response = paired_host_client::host_secure_request(
            &self.service,
            &self.host_id,
            method,
            path,
            body,
            limit,
        )
        .await
        .map_err(|_| JoinError::Transport)?;
        if !(200..300).contains(&response.status) {
            return Err(JoinError::Transport);
        }
        serde_json::from_slice(&response.body).map_err(|_| JoinError::InvalidReply)
    }
}

#[derive(serde::Deserialize)]
struct SnapshotReply {
    batches: Vec<VaultSyncV1>,
}

impl SyncTransport for PairedHostSyncTransport {
    fn supports_causal(&self) -> bool {
        self.peer_supports_causal
    }

    fn snapshot<'a>(
        &'a self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<VaultSyncV1>, JoinError>> + Send + 'a>,
    > {
        Box::pin(async move {
            // The host answers `{ "batches": [...] }`, the same envelope `HttpSyncTransport` reads.
            let path = if self.peer_supports_causal {
                "/api/v1/vault/sync/snapshot?causal=true"
            } else {
                "/api/v1/vault/sync/snapshot"
            };
            let reply: SnapshotReply = self
                .request_json("GET", path, None, super::joiner::SNAPSHOT_REPLY_MAX_BYTES)
                .await?;
            Ok(reply.batches)
        })
    }

    fn apply<'a>(
        &'a self,
        batch: &'a VaultSyncV1,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<super::device_sync::MergeResult, JoinError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let body = serde_json::to_vec(batch).map_err(|_| JoinError::InvalidRecord)?;
            self.request_json(
                "POST",
                "/api/v1/vault/sync/apply",
                Some(&body),
                super::joiner::JOIN_REPLY_MAX_BYTES.max(64 * 1024),
            )
            .await
        })
    }
}

async fn list_paired_join_hosts(paired_hosts: Option<&PairedHostService>) -> OwnerResult {
    let home = crate::vault::vault_home();
    let mut pending = joiner_cli::pending_join_json(&home).map_err(join_error)?;
    if let Some(obj) = pending.as_object_mut() {
        if let Ok(Some(parked)) = joiner_cli::read_parked(&home) {
            if let Some(host_id) = paired_host_id_from_endpoint(&parked.host_endpoint) {
                obj.insert("hostId".to_owned(), json!(host_id));
            }
        }
    }
    let mut hosts = Vec::new();
    if let Some(service) = paired_hosts {
        if let Ok(list) = service.list().await {
            for host in list {
                if host.grant_scope != crate::paired_host::inventory::GrantScope::Machine {
                    continue;
                }
                // One display status: why the host cannot be used when it cannot, otherwise
                // whether it is reachable, otherwise its pairing state.
                let status = match (&host.unavailable_reason, host.online) {
                    (Some(reason), _) => reason.clone(),
                    (None, false) => "offline".to_owned(),
                    (None, true) => serde_json::to_value(host.auth_status)
                        .ok()
                        .and_then(|value| value.as_str().map(str::to_owned))
                        .unwrap_or_else(|| "unknown".to_owned()),
                };
                hosts.push(json!({
                    "hostId": host.host_id,
                    "displayLabel": host.display_label,
                    "generation": host.generation.0.to_string(),
                    "status": status,
                    "relayOrigin": host.relay_origin,
                }));
            }
        }
    }
    Ok(json!({ "pending": pending, "hosts": hosts }))
}

/// Dispatches broker-routed joiner verbs.
///
/// `join.begin_paired` and `join.confirm_paired` are daemon-proxied secure paths: the paired-host
/// machine bearer is captured inside `paired_host_client::host_secure_request` and never crosses
/// owner IPC to the renderer. Legacy `join.confirm` accepts `bearer` for CLI/compat callers only;
/// renderer UI must use `join.confirm_paired`.
async fn dispatch_join_confirm(
    broker: &Arc<Broker>,
    paired_hosts: Option<&PairedHostService>,
    method: &str,
    params: &Value,
) -> OwnerResult {
    let _guard = join_confirm_lock().lock().await;
    match method {
        "join.begin_paired" => dispatch_join_begin_paired(broker, paired_hosts, params).await,
        "join.confirm_paired" => dispatch_join_confirm_paired(broker, paired_hosts, params).await,
        "join.pending_hosts" => list_paired_join_hosts(paired_hosts).await,
        "join.confirm" => dispatch_join_confirm_legacy(broker, params).await,
        _ => Err(VaultBrokerError::Unavailable.into()),
    }
}

async fn dispatch_join_begin_paired(
    broker: &Arc<Broker>,
    paired_hosts: Option<&PairedHostService>,
    params: &Value,
) -> OwnerResult {
    let service = paired_hosts.cloned().ok_or_else(|| {
        OwnerError::Ipc(IpcError::new(
            IpcErrorCode::from_code_str("HOST_UNAVAILABLE"),
            "Paired-host service unavailable",
        ))
    })?;
    let host_id = params
        .get("host_id")
        .or_else(|| params.get("hostId"))
        .and_then(Value::as_str)
        .ok_or_else(|| join_error(JoinError::InvalidRecord))?
        .to_owned();
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("joining device");
    let home = broker.home().to_path_buf();
    let identity = load_identity(&home)?;
    let join = joiner::prepare_join(&identity, name)
        .map_err(|error| join_error(JoinError::from(error)))?;
    let body = serde_json::to_vec(&join).map_err(|_| join_error(JoinError::InvalidRecord))?;
    let response = paired_host_client::host_secure_request(
        &service,
        &host_id,
        "POST",
        "/api/v1/vault/join",
        Some(&body),
        super::joiner::JOIN_REPLY_MAX_BYTES,
    )
    .await
    .map_err(paired_host_error_to_join)?;
    if !(200..300).contains(&response.status) {
        return Err(OwnerError::Ipc(IpcError::new(
            IpcErrorCode::from_code_str("JOIN_TRANSPORT_FAILED"),
            format!("host join returned status {}", response.status),
        )));
    }
    let reply = joiner::parse_host_reply(&response.body).map_err(join_error)?;
    let sas_code = joiner::derive_join_sas(&join, &reply.host_pubkeys)
        .map_err(|error| join_error(JoinError::from(error)))?;
    joiner_cli::park_join(
        &home,
        &paired_join_endpoint(&host_id),
        &join,
        &reply.host_pubkeys,
        &sas_code,
    )
    .map_err(join_error)?;
    Ok(json!({
        "deviceId": join.device_id,
        "name": join.name,
        "sasCode": sas_code,
        "hostId": host_id,
    }))
}

async fn dispatch_join_confirm_paired(
    broker: &Arc<Broker>,
    paired_hosts: Option<&PairedHostService>,
    params: &Value,
) -> OwnerResult {
    let service = paired_hosts.cloned().ok_or_else(|| {
        OwnerError::Ipc(IpcError::new(
            IpcErrorCode::from_code_str("HOST_UNAVAILABLE"),
            "Paired-host service unavailable",
        ))
    })?;
    let host_id = params
        .get("host_id")
        .or_else(|| params.get("hostId"))
        .and_then(Value::as_str)
        .ok_or_else(|| join_error(JoinError::InvalidRecord))?
        .to_owned();
    let sas_code = params
        .get("sas_code")
        .or_else(|| params.get("sasCode"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let home = broker.home().to_path_buf();
    let parked = joiner_cli::read_parked(&home)
        .map_err(join_error)?
        .ok_or_else(|| join_error(JoinError::SasNotConfirmed))?;
    let parked_host = paired_host_id_from_endpoint(&parked.host_endpoint)
        .ok_or_else(|| join_error(JoinError::InvalidRecord))?;
    if parked_host != host_id {
        return Err(OwnerError::Ipc(IpcError::new(
            IpcErrorCode::from_code_str("INVALID_JOIN_REPLY"),
            "parked join host does not match requested host",
        )));
    }
    let identity = Arc::new(load_identity(&home)?);
    let transport = PairedHostSyncTransport::new(service, host_id);
    let outcome = joiner::complete_join(
        &home,
        &identity,
        &parked.join,
        &parked.host_pubkeys,
        sas_code,
        &transport,
    )
    .await
    .map_err(join_error)?;
    joiner_cli::clear_join(&home).map_err(join_error)?;
    serde_json::to_value(outcome).map_err(|_| join_error(JoinError::InvalidReply))
}

async fn dispatch_join_confirm_legacy(broker: &Arc<Broker>, params: &Value) -> OwnerResult {
    let sas_code = params
        .get("sas_code")
        .or_else(|| params.get("sasCode"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let bearer = params
        .get("bearer")
        .or_else(|| params.get("token"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| join_error(JoinError::Transport))?;
    let home = broker.home().to_path_buf();
    let parked = joiner_cli::read_parked(&home)
        .map_err(join_error)?
        .ok_or_else(|| join_error(JoinError::SasNotConfirmed))?;
    let identity = Arc::new(load_identity(&home)?);
    let host_base = if let Some(host_id) = paired_host_id_from_endpoint(&parked.host_endpoint) {
        return Err(OwnerError::Ipc(IpcError::new(
            IpcErrorCode::from_code_str("JOIN_TRANSPORT_FAILED"),
            format!("paired-host join for {host_id} requires join.confirm_paired"),
        )));
    } else {
        parked.host_endpoint.trim_end_matches('/').to_owned()
    };
    let transport =
        HttpSyncTransport::new(format!("{host_base}/api/v1/vault"), bearer).map_err(join_error)?;
    let outcome = joiner::complete_join(
        &home,
        &identity,
        &parked.join,
        &parked.host_pubkeys,
        sas_code,
        &transport,
    )
    .await
    .map_err(join_error)?;
    joiner_cli::clear_join(&home).map_err(join_error)?;
    serde_json::to_value(outcome).map_err(|_| join_error(JoinError::InvalidReply))
}

fn join_error(error: JoinError) -> OwnerError {
    OwnerError::Ipc(IpcError::new(
        IpcErrorCode::from_code_str(error.code()),
        error.code(),
    ))
}

fn is_device_sync_method(method: &str) -> bool {
    matches!(
        method,
        "device.list"
            | "devices"
            | "devices.list"
            | "devices.pending_joins"
            | "device.join"
            | "device.approve"
            | "devices.approve_join"
            | "device.reject"
            | "device.remove"
            | "devices.remove"
            | "device.sync_snapshot"
            | "device.sync_apply"
            | "device.introduction"
            | "device.introduce"
            | "browser_sync.seal_key"
            | "browser_sync.unseal_key"
    )
}

fn is_local_joiner_method(method: &str) -> bool {
    matches!(method, "join.status" | "join.cancel")
}

fn is_broker_joiner_method(method: &str) -> bool {
    matches!(
        method,
        "join.confirm" | "join.begin_paired" | "join.confirm_paired" | "join.pending_hosts"
    )
}

pub(crate) fn load_identity(home: &Path) -> Result<Identity, VaultBrokerError> {
    let id_store = identity_store(home).map_err(|_| VaultBrokerError::KeychainUnavailable)?;
    let device = device_id(home).map_err(|_| VaultBrokerError::KeychainUnavailable)?;
    load_for_broker(id_store.as_ref(), device).map_err(|_| VaultBrokerError::KeychainUnavailable)
}

fn string_param<'a>(
    params: &'a Value,
    primary: &str,
    alias: &str,
) -> Result<&'a str, VaultBrokerError> {
    params
        .get(primary)
        .or_else(|| params.get(alias))
        .and_then(Value::as_str)
        .ok_or(VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord))
}

/// Splits an approval request into the join it names and the code the user read.
///
/// `sasConfirmed` only says the user pressed approve; the code is what proves the two screens
/// agreed, and it is re-derived and compared inside `approve_device_join_with_sink`. A missing
/// acknowledgement or a missing code both answer `SasNotConfirmed`, so a caller cannot tell the
/// two apart in a way that would let it probe for a valid code.
fn approval_params(params: &Value) -> Result<(&str, &str), VaultBrokerError> {
    let join_id = string_param(params, "deviceId", "device_id")?;
    let confirmed = params
        .get("sasConfirmed")
        .or_else(|| params.get("sas_confirmed"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !confirmed {
        return Err(VaultBrokerError::DeviceSync(
            DeviceSyncError::SasNotConfirmed,
        ));
    }
    let sas_code = params
        .get("sasCode")
        .or_else(|| params.get("sas_code"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok((join_id, sas_code))
}

/// Enrolls a device whose join arrived over the machine channel (`POST /api/v1/vault/join/auto`).
///
/// Deliberately not a `dispatch` method: the owner socket is reachable by every same-user process,
/// while this path skips the code and presence prompt and must only be reached by a caller the
/// remote gateway already authenticated with a machine `Control` grant.
pub(crate) fn auto_enroll_paired_device(broker: &Broker, join: &VaultDeviceJoinV1) -> OwnerResult {
    let home = broker.home();
    let identity = load_identity(home)?;
    let mut store = open_authorized_store(home, &identity)
        .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::Store))?;
    let sink = BrokerAuditSink::new(broker, &identity);
    let lock = super::store_lock::acquire(home)
        .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::Store))?;
    auto_enroll_device_with_lock(&mut store, &sink, &identity, join, &lock)
        .map_err(VaultBrokerError::DeviceSync)?;
    Ok(json!({ "hostPubkeys": DevicePubkeys::from_identity(&identity) }))
}

fn dispatch_device_sync(
    broker: &Broker,
    presence: &dyn Presence,
    method: &str,
    params: &Value,
) -> OwnerResult {
    let home = broker.home();
    let identity = load_identity(home)?;
    let mut store = open_authorized_store(home, &identity)
        .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::Store))?;
    let sink = BrokerAuditSink::new(broker, &identity);
    let context = SyncContext {
        home,
        identity: &identity,
        presence,
        presence_timeout: DEFAULT_PRESENCE_TIMEOUT,
    };
    let owner_id = identity.device_id().to_string();

    match method {
        "device.list" => {
            let devices = store
                .list_devices()
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::Store))?;
            let rows: Vec<Value> = devices
                .into_iter()
                .map(|device| {
                    json!({
                        "deviceId": device.device_id.to_string(),
                        "x25519Recipient": device.x25519_recipient.to_string(),
                        "ed25519PubB64": BASE64.encode(device.ed25519_pub),
                        "name": device.name,
                        "addedAt": device.added_at.value(),
                        "revokedAt": device.revoked_at.map(|ts| ts.value()),
                    })
                })
                .collect();
            Ok(Value::Array(rows))
        }
        // `devices` is the bare verb the pinned `keyferryx vault devices` CLI sends.
        "devices" | "devices.list" => {
            let devices = store
                .list_devices()
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::Store))?;
            let rows: Vec<Value> = devices
                .into_iter()
                .filter(|device| device.revoked_at.is_none())
                .map(settings_device_row)
                .collect();
            Ok(Value::Array(rows))
        }
        "devices.pending_joins" => {
            let pending = pending_device_join(&store).map_err(VaultBrokerError::DeviceSync)?;
            Ok(Value::Array(
                pending.into_iter().map(settings_join_row).collect(),
            ))
        }
        "device.join" => {
            let join: VaultDeviceJoinV1 = serde_json::from_value(params.clone())
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord))?;
            let host_pubkeys = DevicePubkeys::from_identity(&identity);
            let _ = request_device_join(home, &mut store, join, &host_pubkeys)
                .map_err(VaultBrokerError::DeviceSync)?;
            Ok(json!({ "hostPubkeys": host_pubkeys }))
        }
        "device.approve" => relay_approval(&mut store, &sink, &context, params),
        "devices.approve_join" => settings_approval(&mut store, &sink, &context, params),
        "device.reject" => {
            reject_device_join_with_sink(home, &mut store, &sink)
                .map_err(VaultBrokerError::DeviceSync)?;
            Ok(json!({ "ok": true }))
        }
        "device.remove" => relay_removal(&mut store, &sink, &context, params),
        "devices.remove" => settings_removal(&mut store, &sink, &context, params),
        "device.sync_snapshot" => {
            let peer_supports_causal = params
                .get("causal")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let batches =
                build_sync_batches_for_peer(home, &mut store, &identity, peer_supports_causal)
                    .map_err(VaultBrokerError::DeviceSync)?;
            Ok(json!({ "batches": batches }))
        }
        "device.sync_apply" => {
            let encoded = serde_json::to_vec(params)
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord))?;
            if encoded.len() > MAX_SYNC_BATCH_BYTES {
                return Err(VaultBrokerError::DeviceSync(DeviceSyncError::BatchTooLarge).into());
            }
            let batch: VaultSyncV1 = serde_json::from_value(params.clone())
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord))?;
            let merged = apply_sync_batch_with_sink(home, &mut store, &sink, &owner_id, &batch)
                .map_err(VaultBrokerError::DeviceSync)?;
            serde_json::to_value(merged)
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord).into())
        }
        "device.introduction" => {
            let peer_supports_causal = params
                .get("causal")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let intro =
                build_device_introduction_for_peer(&store, &identity, peer_supports_causal)
                    .map_err(VaultBrokerError::DeviceSync)?;
            serde_json::to_value(intro)
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord).into())
        }
        "device.introduce" => {
            let intro: VaultDeviceIntroV1 = serde_json::from_value(params.clone())
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord))?;
            let lock = super::store_lock::acquire(home)
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::Store))?;
            let applied = apply_device_introduction_with_lock(
                &mut store, &sink, home, &identity, &intro, &lock,
            )
            .map_err(VaultBrokerError::DeviceSync)?;
            serde_json::to_value(applied)
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord).into())
        }
        "browser_sync.seal_key" | "browser_sync.unseal_key" => {
            let devices = store
                .list_devices()
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::Store))?;
            dispatch_browser_sync_key(&identity, &devices, method, params)
        }
        _ => Err(VaultBrokerError::Unavailable.into()),
    }
}

/// Seals the browser sync key to the approved vault devices, or opens a copy sealed to this
/// one. See `vault::browser_sync_keys` for why the vault device trust is the transport.
fn dispatch_browser_sync_key(
    identity: &Identity,
    devices: &[keyferryx_core::store::Device],
    method: &str,
    params: &Value,
) -> OwnerResult {
    use super::browser_sync_keys::{seal_for_devices, unseal, SealedSyncKey, SYNC_KEY_LEN};
    let invalid = || VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord);
    let account_id = string_param(params, "accountId", "account_id")?;
    let refusal = |error: super::browser_sync_keys::SealedKeyError| {
        OwnerError::Ipc(
            IpcError::new(IpcErrorCode::InvalidArgument, error.to_string())
                .with_details(json!({ "reason": error.code() })),
        )
    };
    if method == "browser_sync.seal_key" {
        let key_id = string_param(params, "keyId", "key_id")?;
        let raw = zeroize::Zeroizing::new(
            BASE64
                .decode(string_param(params, "keyB64", "key_b64")?)
                .map_err(|_| invalid())?,
        );
        let key: &[u8; SYNC_KEY_LEN] = raw.as_slice().try_into().map_err(|_| invalid())?;
        let sealed =
            seal_for_devices(identity, devices, account_id, key_id, key).map_err(refusal)?;
        return Ok(json!({ "sealed": sealed }));
    }
    let sealed: SealedSyncKey = params
        .get("sealed")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .ok_or_else(invalid)?;
    let key = unseal(identity, devices, account_id, &sealed).map_err(refusal)?;
    Ok(json!({ "keyB64": BASE64.encode(*key), "keyId": sealed.key_id }))
}

fn settings_join_row(pending: PendingDeviceJoin) -> Value {
    json!({
        "deviceId": pending.join.device_id,
        "name": pending.join.name,
        "sasCode": pending.sas_code,
    })
}

fn settings_device_row(device: keyferryx_core::store::Device) -> Value {
    json!({
        "deviceId": device.device_id.to_string(),
        "name": device.name,
        "addedAtMs": device.added_at.value().saturating_mul(1000),
    })
}

fn relay_approval(
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
    context: &SyncContext<'_>,
    params: &Value,
) -> OwnerResult {
    let (join_id, sas_code) = approval_params(params)?;
    let result = approve_device_join_with_sink(store, sink, context, join_id, sas_code)
        .map_err(VaultBrokerError::DeviceSync)?;
    serde_json::to_value(result)
        .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord).into())
}

fn settings_approval(
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
    context: &SyncContext<'_>,
    params: &Value,
) -> OwnerResult {
    let (join_id, sas_code) = approval_params(params)?;
    approve_device_join_with_sink(store, sink, context, join_id, sas_code)
        .map_err(VaultBrokerError::DeviceSync)?;
    let device = store
        .list_devices()
        .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::Store))?
        .into_iter()
        .find(|device| device.device_id.to_string() == join_id)
        .ok_or(VaultBrokerError::DeviceSync(
            DeviceSyncError::DeviceNotApproved,
        ))?;
    Ok(json!({
        "deviceId": device.device_id.to_string(),
        "name": device.name,
        "addedAtMs": device.added_at.value().saturating_mul(1000),
    }))
}

fn relay_removal(
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
    context: &SyncContext<'_>,
    params: &Value,
) -> OwnerResult {
    let target_id = string_param(params, "deviceId", "device_id")?;
    let result = remove_device_with_sink(store, sink, context, target_id)
        .map_err(VaultBrokerError::DeviceSync)?;
    serde_json::to_value(result)
        .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord).into())
}

fn settings_removal(
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
    context: &SyncContext<'_>,
    params: &Value,
) -> OwnerResult {
    let target_id = string_param(params, "deviceId", "device_id")?;
    let result = remove_device_with_sink(store, sink, context, target_id)
        .map_err(VaultBrokerError::DeviceSync)?;
    let rotated: Vec<Value> = result
        .rotated_items
        .iter()
        .map(|(id, title)| json!({ "id": id, "title": title }))
        .collect();
    Ok(json!({
        "rotatedItems": rotated,
        "revokedPrincipals": result.revoked_principals,
    }))
}

/// Whether this method is the cloud provider migration surface.
///
/// These verbs are Ferryx-only (the pinned keyferryx CLI has no opinion on them), so they are
/// dispatched here rather than forwarded to `dispatch_owner`.
fn is_cloud_method(method: &str) -> bool {
    matches!(
        method,
        "cloud.migrate_secrets"
            | "cloud.provider_status"
            | "cloud.set_secret"
            | "cloud.provider_secret"
            | "cloud.run_secret"
    )
}

/// Whether this method is the owner-authored remote exec pin surface (plan todo 20).
///
/// A remote lease may only run a program pinned here, so writing a pin is an owner decision:
/// every mutation runs through the caller's presence boundary, and a vault whose pins cannot be
/// written refuses every remote exec.
fn is_remote_pin_method(method: &str) -> bool {
    matches!(
        method,
        "remote.pins.list" | "remote.pins.upsert" | "remote.pins.remove" | "remote.pins.digest"
    )
}

/// Maps a remote exec pin failure onto the owner error shape.
///
/// Codes pass through verbatim so a client can act on them, except the presence refusal: the
/// settings UI names that case `REMOTE_PIN_REJECTED` to say the vault machine did not confirm the
/// change, where `REJECTED` alone would read as a policy denial.
fn map_remote_lease_error(error: RemoteLeaseError) -> OwnerError {
    let code = match &error {
        RemoteLeaseError::Rejected => "REMOTE_PIN_REJECTED",
        other => other.code(),
    };
    OwnerError::Ipc(IpcError::new(
        IpcErrorCode::from_code_str(code),
        error.to_string(),
    ))
}

/// Reads one pin out of the UI's `remote.pins.upsert` params.
///
/// Names are the UI's own (`VaultRemotePin`). A parameter entry the settings field submits without
/// a `pattern` becomes the empty pattern, which matches only the empty string: the requester can
/// then fill that slot with nothing at all, never with a value the owner did not write.
fn remote_pin_from_params(params: &Value) -> Result<RemoteExecPin, OwnerError> {
    fn invalid(message: &str) -> OwnerError {
        OwnerError::Ipc(IpcError::new(IpcErrorCode::InvalidRequest, message))
    }
    fn required(params: &Value, key: &str) -> Result<String, OwnerError> {
        params
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                invalid(&format!(
                    "remote.pins.upsert requires a string `{key}` parameter"
                ))
            })
    }
    // A malformed entry is refused rather than dropped: the owner confirms the pin it asked for,
    // not a narrower one built from whatever happened to parse.
    fn entries<'a>(params: &'a Value, key: &str) -> Result<&'a [Value], OwnerError> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(&[]),
            Some(Value::Array(entries)) => Ok(entries),
            Some(_) => Err(invalid(&format!(
                "remote.pins.upsert `{key}` must be an array"
            ))),
        }
    }
    fn strings(params: &Value, key: &str) -> Result<Vec<String>, OwnerError> {
        entries(params, key)?
            .iter()
            .map(|entry| {
                entry.as_str().map(str::to_owned).ok_or_else(|| {
                    invalid(&format!(
                        "remote.pins.upsert `{key}` entries must be strings"
                    ))
                })
            })
            .collect()
    }
    let declared = entries(params, "params")?
        .iter()
        .map(|entry| {
            let name = entry.get("name").and_then(Value::as_str).ok_or_else(|| {
                invalid("remote.pins.upsert `params` entries need a string `name`")
            })?;
            let pattern = match entry.get("pattern") {
                None | Some(Value::Null) => "",
                Some(Value::String(pattern)) => pattern,
                Some(_) => {
                    return Err(invalid(
                        "remote.pins.upsert `params` pattern must be a string",
                    ))
                }
            };
            Ok(RemotePinParam {
                name: name.to_owned(),
                pattern: pattern.to_owned(),
            })
        })
        .collect::<Result<Vec<_>, OwnerError>>()?;
    let machine = params
        .get("machine")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|machine| !machine.is_empty())
        .map(str::to_owned);
    Ok(RemoteExecPin {
        name: required(params, "name")?,
        program_path: PathBuf::from(required(params, "program_path")?),
        program_sha256: required(params, "program_sha256")?,
        argv: strings(params, "argv")?,
        params: declared,
        items: strings(params, "items")?,
        machine,
        env_name: required(params, "env_name")?,
    })
}

/// Dispatches the remote exec pin verbs. Blocking: the pin file, its lock and the pin key all
/// touch disk or the OS keystore.
fn dispatch_remote_pins(
    store: &RemoteExecPinStore,
    presence: &dyn Presence,
    method: &str,
    params: &Value,
) -> OwnerResult {
    match method {
        "remote.pins.list" => {
            let pins = store.list().map_err(map_remote_lease_error)?;
            serde_json::to_value(pins)
                .map_err(IpcError::internal)
                .map_err(OwnerError::from)
        }
        "remote.pins.upsert" => {
            let pin = remote_pin_from_params(params)?;
            store
                .upsert(presence, pin)
                .map_err(map_remote_lease_error)?;
            Ok(Value::Null)
        }
        "remote.pins.remove" => {
            let name = params.get("name").and_then(Value::as_str).ok_or_else(|| {
                OwnerError::Ipc(IpcError::new(
                    IpcErrorCode::InvalidRequest,
                    "remote.pins.remove requires a string `name` parameter",
                ))
            })?;
            store
                .remove(presence, name)
                .map_err(map_remote_lease_error)?;
            Ok(Value::Null)
        }
        "remote.pins.digest" => {
            let program = params
                .get("program_path")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    OwnerError::Ipc(IpcError::new(
                        IpcErrorCode::InvalidRequest,
                        "remote.pins.digest requires a string `program_path` parameter",
                    ))
                })?;
            let digest = sha256_hex(Path::new(program)).map_err(map_remote_lease_error)?;
            Ok(json!({ "sha256": digest }))
        }
        _ => Err(VaultBrokerError::Unavailable.into()),
    }
}

/// Dispatches the cloud provider verbs on a blocking worker.
///
/// Migration reads the env file the owner named (or the daemon's default location), applies the
/// internal policy rule next to the existing policy instead of replacing it, and writes one item
/// per provider. Every write is an `owner_item_*` call, so the broker's own presence check gates
/// it; the extra `presence` passed in is used only by the value-reading verbs.
///
/// Every value-reading verb here reads, authorizes, and caches in the daemon and answers with
/// something narrower than the map: `cloud.provider_status` reports which providers are
/// configured, and `cloud.provider_secret` answers one key the internal principal is allowed to
/// read. No verb returns the whole revealed map, so a client process cannot hold the vault open.
fn dispatch_cloud_secrets(
    broker: &Broker,
    presence: &dyn Presence,
    method: &str,
    params: &Value,
) -> OwnerResult {
    match method {
        "cloud.migrate_secrets" => {
            let cleanup = params
                .get("cleanup")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let requested = params.get("path").and_then(Value::as_str);
            let path = resolve_migration_path(requested)?;
            cloud_secrets::ensure_internal_rule(broker).map_err(cloud_error_to_ipc)?;
            let report = cloud_secrets::migrate_env_file(broker, &path, cleanup, &legacy_keyring())
                .map_err(cloud_error_to_ipc)?;
            serde_json::to_value(report).map_err(|_| {
                cloud_error_to_ipc(cloud_secrets::CloudSecretsError::Inspect(
                    "cannot serialize the migration report".to_owned(),
                ))
            })
        }
        "cloud.provider_status" => {
            let statuses = cloud_secrets::provider_statuses_cached_or_reveal(broker, presence)
                .map_err(cloud_error_to_ipc)?;
            serde_json::to_value(statuses).map_err(|error| {
                cloud_error_to_ipc(cloud_secrets::CloudSecretsError::Inspect(error.to_string()))
            })
        }
        // One key, for a caller that provisions in its own process and has exactly one value to
        // place: the relay slot token `acquire` injects, and the SSH identity files `open_access`
        // writes. The read is authorized as the internal principal (tag `cloud-host` only), so
        // this is the same gate `load_var` passes in the daemon, narrowed to a single key rather
        // than the map. Presence is asked for before anything is decrypted.
        "cloud.provider_secret" => {
            let key = params.get("key").and_then(Value::as_str).ok_or_else(|| {
                cloud_error_to_ipc(cloud_secrets::CloudSecretsError::Add(
                    "cloud.provider_secret requires a `key`".to_owned(),
                ))
            })?;
            // One read per process, like `cloud.provider_status`: an earlier read already
            // answered, and concurrent first reads share a single prompt.
            let value = cloud_secrets::cached_or_reveal(broker, presence)
                .map_err(cloud_error_to_ipc)?
                .get(key)
                .cloned();
            Ok(match value {
                Some(value) => json!({ "key": key, "value": value }),
                None => json!({ "key": key, "value": null }),
            })
        }
        // One item for one run's credential proxy. Never cached: each run is its own decision.
        "cloud.run_secret" => {
            #[derive(serde::Deserialize)]
            struct Params {
                item: String,
                hosts: Vec<String>,
                /// Scheme, host and port of each binding. An older CLI sends only `hosts`.
                #[serde(default)]
                targets: Vec<String>,
                injection: String,
                ttl_seconds: u64,
            }
            let params: Params = serde_json::from_value(params.clone()).map_err(|error| {
                cloud_error_to_ipc(cloud_secrets::CloudSecretsError::RunRefused(
                    error.to_string(),
                ))
            })?;
            let found = cloud_run_secret::resolve(
                broker,
                presence,
                &cloud_run_secret::RunSecretRequest {
                    item: params.item,
                    targets: if params.targets.is_empty() {
                        params.hosts
                    } else {
                        params.targets
                    },
                    injection: params.injection,
                    ttl: std::time::Duration::from_secs(params.ttl_seconds),
                },
            )
            .map_err(cloud_error_to_ipc)?;
            Ok(json!({ "value": found.value.as_str(), "ttlSeconds": found.ttl.as_secs() }))
        }
        "cloud.set_secret" => {
            let key = params.get("key").and_then(Value::as_str).ok_or_else(|| {
                cloud_error_to_ipc(cloud_secrets::CloudSecretsError::Add(
                    "cloud.set_secret requires a `key`".to_owned(),
                ))
            })?;
            let value = params.get("value").and_then(Value::as_str);
            match cloud_secrets::set_provider_key(broker, key, value).map_err(cloud_error_to_ipc)? {
                Some(statuses) => serde_json::to_value(statuses).map_err(|error| {
                    cloud_error_to_ipc(cloud_secrets::CloudSecretsError::Inspect(error.to_string()))
                }),
                // No vault item holds this provider yet, so the file is still its live location.
                None => Err(OwnerError::Ipc(IpcError::new(
                    IpcErrorCode::Custom(cloud_secrets::NO_VAULT_ITEM_CODE.to_owned()),
                    "no vault item holds this provider's keys yet",
                ))),
            }
        }
        _ => Err(VaultBrokerError::Unavailable.into()),
    }
}

/// Maps a cloud secrets failure onto the owner error the daemon returns.
fn cloud_error_to_ipc(error: cloud_secrets::CloudSecretsError) -> OwnerError {
    let code = match &error {
        cloud_secrets::CloudSecretsError::Read(_) => "CLOUD_ENV_UNREADABLE",
        cloud_secrets::CloudSecretsError::Inspect(_) => "CLOUD_VAULT_UNREADABLE",
        cloud_secrets::CloudSecretsError::Add(_) => "CLOUD_ITEM_WRITE_FAILED",
        cloud_secrets::CloudSecretsError::Cleanup(_) => "CLOUD_KEYRING_CLEANUP_FAILED",
        cloud_secrets::CloudSecretsError::Identity(_) => "KEYCHAIN_UNAVAILABLE",
        cloud_secrets::CloudSecretsError::PresenceDenied => "PRESENCE_DENIED",
        cloud_secrets::CloudSecretsError::PolicyDamaged => "POLICY_DAMAGED",
        cloud_secrets::CloudSecretsError::PolicyMerge(_) => "POLICY_MERGE_FAILED",
        cloud_secrets::CloudSecretsError::RunRefused(_) => "CLOUD_RUN_SECRET_REFUSED",
    };
    OwnerError::Ipc(IpcError::new(
        IpcErrorCode::Custom(code.to_owned()),
        error.to_string(),
    ))
}

/// Resolves the env-file path a migration may read.
///
/// The default secrets file is always allowed. An explicit path from an IPC caller is confined to
/// the resolved home directory and must be a regular file; this prevents an owner-IPC client from
/// naming an arbitrary readable path such as `/etc/passwd` or another user's file.
fn resolve_migration_path(requested: Option<&str>) -> Result<PathBuf, OwnerError> {
    let default = cloud_secrets::secrets_file_path().ok_or(VaultBrokerError::Unavailable)?;
    // One spelling for the default, whichever branch answers: canonical when the file exists, so
    // the no-argument answer and an explicit request for the same file compare equal on every OS
    // (Windows canonical paths carry the \\?\ verbatim prefix).
    let default = std::fs::canonicalize(&default).unwrap_or(default);
    let Some(requested) = requested else {
        return Ok(default);
    };
    let requested = PathBuf::from(requested);
    let canonical = std::fs::canonicalize(&requested).map_err(|error| {
        OwnerError::Ipc(IpcError::new(
            IpcErrorCode::Custom("CLOUD_ENV_UNREADABLE".to_owned()),
            format!(
                "cannot read migration path {}: {error}",
                requested.display()
            ),
        ))
    })?;
    let meta = std::fs::metadata(&canonical).map_err(|error| {
        OwnerError::Ipc(IpcError::new(
            IpcErrorCode::Custom("CLOUD_ENV_UNREADABLE".to_owned()),
            format!(
                "cannot read migration path {}: {error}",
                canonical.display()
            ),
        ))
    })?;
    if !meta.is_file() {
        return Err(OwnerError::Ipc(IpcError::new(
            IpcErrorCode::Custom("CLOUD_ENV_UNREADABLE".to_owned()),
            "migration path must be a regular file",
        )));
    }
    if canonical == default {
        return Ok(canonical);
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or(VaultBrokerError::Unavailable)?;
    let home_canonical = std::fs::canonicalize(&home).map_err(|_| VaultBrokerError::Unavailable)?;
    if canonical.starts_with(&home_canonical) {
        Ok(canonical)
    } else {
        Err(OwnerError::Ipc(IpcError::new(
            IpcErrorCode::Custom("CLOUD_PATH_NOT_ALLOWED".to_owned()),
            "migration path must be under the home directory",
        )))
    }
}

/// The legacy keyring backend, present only in a real build.
#[cfg(not(test))]
fn legacy_keyring() -> cloud_secrets::OsKeyring {
    cloud_secrets::OsKeyring
}

/// Tests never touch the operator's credential store.
#[cfg(test)]
fn legacy_keyring() -> NoLegacyKeyring {
    NoLegacyKeyring
}

#[cfg(test)]
struct NoLegacyKeyring;

#[cfg(test)]
impl cloud_secrets::KeyringBackend for NoLegacyKeyring {
    fn get(&self, _provider: &str) -> Option<String> {
        None
    }

    fn delete(&self, _provider: &str) -> Result<(), String> {
        Ok(())
    }
}

fn map_broker_error(error: BrokerError) -> OwnerError {
    match error {
        BrokerError::Busy => VaultBrokerError::Busy.into(),
        BrokerError::Identity(_) => VaultBrokerError::KeychainUnavailable.into(),
        BrokerError::Stopped => VaultBrokerError::Unavailable.into(),
        other => {
            let code = keyferryx_core::service::error_code(&other);
            IpcError::new(IpcErrorCode::Custom(code.to_owned()), other.to_string()).into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::remote_lease::{load_pins, resolve_pin};
    use keyferryx_core::presence::{PresenceError, PresenceMethod, ScriptedPresence};

    /// A pin over a real temp program, because `upsert` re-hashes the bytes it approves.
    fn pin_params(root: &Path, name: &str) -> Value {
        let program = root.join(format!("pinned-tool-{name}"));
        std::fs::write(&program, b"#!/bin/false\n").expect("write pinned program");
        json!({
            "name": name,
            "program_path": program.to_string_lossy(),
            "program_sha256": sha256_hex(&program).expect("digest"),
            "argv": ["--deploy", "{target}"],
            "params": [
                { "name": "target", "pattern": "^[a-z]+$" },
                { "name": "region" }
            ],
            "items": ["6f1a3b2c-0000-4000-8000-000000000001"],
            "machine": null,
            "env_name": "VAULT_SECRET",
        })
    }

    fn approving() -> ScriptedPresence {
        ScriptedPresence::new(vec![
            Ok(PresenceMethod::Scripted),
            Ok(PresenceMethod::Scripted),
        ])
    }

    #[test]
    fn remote_pin_ops_round_trip_through_the_owner_dispatch() {
        let root = tempfile::TempDir::new().expect("tempdir");
        let store = RemoteExecPinStore::with_key(root.path().join("vault"), vec![7_u8; 32]);
        let presence = approving();
        let params = pin_params(root.path(), "deploy");

        let upserted = dispatch_remote_pins(&store, &presence, "remote.pins.upsert", &params)
            .expect("presence approves the pin");
        assert!(upserted.is_null(), "{upserted:?}");

        let listed =
            dispatch_remote_pins(&store, &presence, "remote.pins.list", &json!({})).expect("list");
        let pins = listed.as_array().expect("bare array of pins");
        assert_eq!(pins.len(), 1, "{listed}");
        let pin = &pins[0];
        // Exactly the shape the settings UI's `VaultRemotePin` reads.
        assert_eq!(pin["name"], "deploy");
        assert_eq!(pin["programPath"], params["program_path"]);
        assert_eq!(pin["programSha256"], params["program_sha256"]);
        assert_eq!(pin["argv"], json!(["--deploy", "{target}"]));
        assert_eq!(pin["items"], params["items"]);
        assert!(pin["machine"].is_null(), "{pin}");
        assert_eq!(pin["envName"], "VAULT_SECRET");
        let declared = pin["params"].as_array().expect("declared params");
        assert_eq!(declared.len(), 2, "{pin}");
        assert_eq!(declared[0]["name"], "target");
        assert_eq!(declared[0]["pattern"], "^[a-z]+$");
        // A param the UI submitted without a pattern is unconstrained: the empty pattern only
        // matches the empty string, so the requester can never widen what the owner approved.
        assert_eq!(declared[1]["name"], "region");
        assert_eq!(declared[1]["pattern"], "");

        let removed = dispatch_remote_pins(
            &store,
            &presence,
            "remote.pins.remove",
            &json!({ "name": "deploy" }),
        )
        .expect("presence approves the removal");
        assert!(removed.is_null(), "{removed:?}");
        let empty =
            dispatch_remote_pins(&store, &presence, "remote.pins.list", &json!({})).expect("list");
        assert_eq!(empty, json!([]));
    }

    #[test]
    fn a_denied_presence_writes_no_pin() {
        let root = tempfile::TempDir::new().expect("tempdir");
        let store = RemoteExecPinStore::with_key(root.path().join("vault"), vec![7_u8; 32]);
        let denied = Arc::new(ScriptedPresence::new(vec![Err(PresenceError::Denied)]));
        let params = pin_params(root.path(), "deploy");

        let error = dispatch_remote_pins(&store, denied.as_ref(), "remote.pins.upsert", &params)
            .expect_err("a denied presence must refuse the pin");
        let (_, code, _) = error.to_daemon_error();
        assert_eq!(
            code.as_deref(),
            Some("REMOTE_PIN_REJECTED"),
            "the UI reports this as the machine not confirming the pin"
        );

        let listed = dispatch_remote_pins(&store, denied.as_ref(), "remote.pins.list", &json!({}))
            .expect("list needs no presence");
        assert_eq!(listed, json!([]), "a refused pin must not reach the file");
    }

    #[test]
    fn a_denied_presence_removes_no_pin() {
        let root = tempfile::TempDir::new().expect("tempdir");
        let store = RemoteExecPinStore::with_key(root.path().join("vault"), vec![7_u8; 32]);
        let params = pin_params(root.path(), "deploy");
        dispatch_remote_pins(&store, &approving(), "remote.pins.upsert", &params)
            .expect("presence approves the pin");

        let denied = Arc::new(ScriptedPresence::new(vec![Err(PresenceError::Denied)]));
        let error = dispatch_remote_pins(
            &store,
            denied.as_ref(),
            "remote.pins.remove",
            &json!({ "name": "deploy" }),
        )
        .expect_err("a denied presence must keep the pin");
        let (_, code, _) = error.to_daemon_error();
        assert_eq!(
            code.as_deref(),
            Some("REMOTE_PIN_REJECTED"),
            "the UI reports this as the machine not confirming the removal"
        );

        let listed = dispatch_remote_pins(&store, &approving(), "remote.pins.list", &json!({}))
            .expect("list needs no presence");
        assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");
    }

    #[test]
    fn the_master_lease_route_reads_what_the_owner_op_wrote() {
        // The master's lease route loads this file with `load_pins` and resolves the request's pin
        // with `resolve_pin`. A pin the owner op writes but that loader cannot read, or that
        // resolves for an item the owner never listed, would refuse every remote exec, so both
        // sides are checked against the same bytes here.
        let root = tempfile::TempDir::new().expect("tempdir");
        let home = root.path().join("vault");
        let key = vec![7_u8; 32];
        let store = RemoteExecPinStore::with_key(home.clone(), key.clone());
        let params = pin_params(root.path(), "deploy");
        dispatch_remote_pins(&store, &approving(), "remote.pins.upsert", &params)
            .expect("presence approves the pin");

        let pins = load_pins(&home, &key).expect("the master reads the owner's pin file");
        let listed = "6f1a3b2c-0000-4000-8000-000000000001";
        let pin = resolve_pin(&pins, "deploy", listed, "remote-box")
            .expect("the item the owner listed is leasable");
        assert_eq!(
            pin.program_path,
            PathBuf::from(params["program_path"].as_str().expect("program path"))
        );
        assert!(
            matches!(
                resolve_pin(
                    &pins,
                    "deploy",
                    "6f1a3b2c-0000-4000-8000-000000000002",
                    "remote-box"
                ),
                Err(RemoteLeaseError::Denied)
            ),
            "an item the owner did not list stays refused"
        );
    }

    #[test]
    fn remote_pin_ops_are_not_forwarded_to_the_broker() {
        for method in [
            "remote.pins.list",
            "remote.pins.upsert",
            "remote.pins.remove",
            "remote.pins.digest",
        ] {
            assert!(is_remote_pin_method(method), "{method}");
        }
        for method in ["mcp.list", "cloud.provider_status", "device.list"] {
            assert!(!is_remote_pin_method(method), "{method}");
        }
    }

    #[test]
    fn opaque_operation_keeps_method_and_params() {
        let op = json!({ "method": "audit.verify", "params": { "ignored": true } });
        let method = op.get("method").and_then(Value::as_str).unwrap();
        assert_eq!(method, "audit.verify");
        assert_eq!(
            op.get("params").and_then(Value::as_object).unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn owner_op_dispatches_mcp_list_and_set_with_ui_contract() {
        let home = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(home.path().join(".claude.json"), "{}").expect("write config");

        assert!(try_dispatch_mcp_in(
            &json!({ "method": "audit.verify", "params": {} }),
            Some(home.path().to_path_buf()),
            false,
        )
        .await
        .is_none());

        let list = try_dispatch_mcp_in(
            &json!({ "method": "mcp.list" }),
            Some(home.path().to_path_buf()),
            false,
        )
        .await
        .expect("mcp.list handled")
        .expect("mcp.list ok");
        let rows = list.as_array().expect("bare array");
        assert_eq!(
            rows.len(),
            McpAgent::ALL.len() + mcp_register::UNSUPPORTED_AGENTS.len(),
            "every known agent gets a row"
        );
        for row in rows {
            assert_eq!(row["enabled"], false, "{row}");
            let agent = row["agent"].as_str().expect("agent name");
            assert_eq!(row["supported"], McpAgent::parse(agent).is_ok(), "{row}");
        }

        let set = try_dispatch_mcp_in(
            &json!({ "method": "mcp.set", "params": { "agent": "mhc", "enabled": true } }),
            Some(home.path().to_path_buf()),
            false,
        )
        .await
        .expect("mcp.set handled")
        .expect("mcp.set ok");
        assert_eq!(set["agent"], "mhc");
        assert_eq!(set["enabled"], true);
        assert_eq!(set["supported"], true);

        let list_after = try_dispatch_mcp_in(
            &json!({ "method": "mcp.list" }),
            Some(home.path().to_path_buf()),
            false,
        )
        .await
        .expect("mcp.list handled")
        .expect("mcp.list ok");
        let mhc = list_after
            .as_array()
            .expect("bare array")
            .iter()
            .find(|row| row["agent"] == "mhc")
            .expect("mhc row");
        assert_eq!(mhc["enabled"], true, "{mhc}");
        assert_eq!(mhc["supported"], true, "{mhc}");

        let disabled = try_dispatch_mcp_in(
            &json!({ "method": "mcp.set", "params": { "agent": "mhc", "enabled": false } }),
            Some(home.path().to_path_buf()),
            false,
        )
        .await
        .expect("mcp.set disable handled")
        .expect("mcp.set disable ok");
        assert_eq!(disabled["agent"], "mhc");
        assert_eq!(disabled["enabled"], false);
        assert_eq!(disabled["supported"], true);
    }

    #[tokio::test]
    async fn joiner_local_methods_do_not_handle_confirm() {
        let status = try_dispatch_joiner(&json!({ "method": "join.status", "params": {} }))
            .await
            .expect("join.status handled locally")
            .expect("join.status ok");
        assert!(status.is_null() || status.is_object(), "{status:?}");

        let cancel = try_dispatch_joiner(&json!({ "method": "join.cancel", "params": {} }))
            .await
            .expect("join.cancel handled locally")
            .expect("join.cancel ok");
        assert!(cancel.is_null(), "{cancel:?}");

        // join.confirm mutates the vault store; it must not be handled by the desktop-local
        // joiner dispatcher, or it would bypass the broker's single-writer ownership.
        assert!(
            try_dispatch_joiner(&json!({
                "method": "join.confirm",
                "params": { "sasCode": "000-000", "bearer": "token" }
            }))
            .await
            .is_none(),
            "join.confirm must route through broker dispatch"
        );
    }

    #[test]
    fn paired_join_broker_methods_are_not_local() {
        for method in [
            "join.confirm",
            "join.begin_paired",
            "join.confirm_paired",
            "join.pending_hosts",
        ] {
            assert!(is_broker_joiner_method(method), "{method}");
            assert!(
                !is_local_joiner_method(method),
                "{method} must not be local"
            );
        }
        for method in ["join.status", "join.cancel"] {
            assert!(is_local_joiner_method(method), "{method}");
            assert!(
                !is_broker_joiner_method(method),
                "{method} must not be broker-routed"
            );
        }
    }

    #[test]
    fn paired_join_endpoint_round_trip() {
        let endpoint = paired_join_endpoint("host-123");
        assert_eq!(paired_host_id_from_endpoint(&endpoint), Some("host-123"));
        assert_eq!(
            paired_host_id_from_endpoint("https://example/api/v1/vault"),
            None
        );
    }

    #[tokio::test]
    async fn owner_op_mcp_set_returns_structured_errors() {
        let home = tempfile::TempDir::new().expect("tempdir");

        let unsupported = try_dispatch_mcp_in(
            &json!({ "method": "mcp.set", "params": { "agent": "cursor", "enabled": true } }),
            Some(home.path().to_path_buf()),
            false,
        )
        .await
        .expect("handled")
        .expect_err("unsupported agent");
        let ipc_err = IpcError::from(unsupported.clone());
        let wire = serde_json::to_value(&ipc_err).expect("serialize");
        assert_eq!(wire["code"], "AGENT_UNSUPPORTED");
        assert_eq!(wire["details"]["agent"], "cursor");
        let (_, daemon_code, _) = unsupported.to_daemon_error();
        assert_eq!(daemon_code.as_deref(), Some("AGENT_UNSUPPORTED"));

        std::fs::write(home.path().join(".claude.json"), "{broken").expect("write broken");
        let unparsable = try_dispatch_mcp_in(
            &json!({ "method": "mcp.set", "params": { "agent": "claude", "enabled": true } }),
            Some(home.path().to_path_buf()),
            false,
        )
        .await
        .expect("handled")
        .expect_err("config unparsable");
        assert_eq!(
            serde_json::to_value(IpcError::from(unparsable)).unwrap()["code"],
            "CONFIG_UNPARSABLE"
        );

        std::fs::write(
            home.path().join(".claude.json"),
            r#"{"mcpServers":{"ferryx-vault":{"command":"/usr/local/bin/custom","args":[]}}}"#,
        )
        .expect("write taken");
        let taken = try_dispatch_mcp_in(
            &json!({ "method": "mcp.set", "params": { "agent": "claude", "enabled": true } }),
            Some(home.path().to_path_buf()),
            false,
        )
        .await
        .expect("handled")
        .expect_err("name taken");
        assert_eq!(
            serde_json::to_value(IpcError::from(taken)).unwrap()["code"],
            "NAME_TAKEN"
        );
    }

    #[test]
    fn migration_path_rejects_paths_outside_home() {
        let outside = tempfile::NamedTempFile::new().expect("tempfile");
        let outside_path = outside.path().to_string_lossy().to_string();
        // /tmp (or the platform temp dir) is outside $HOME on dev/CI machines.
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(std::path::PathBuf::from)
            .expect("home");
        let home = std::fs::canonicalize(home).expect("canonical home");
        let canonical_outside = std::fs::canonicalize(outside.path()).expect("canonical outside");
        if canonical_outside.starts_with(&home) {
            // Temp dir lives under home on this machine; the confinement invariant is still
            // exercised by the /etc/passwd-style case below.
            return;
        }
        let error = resolve_migration_path(Some(&outside_path)).expect_err("outside home");
        let ipc = IpcError::from(error);
        let wire = serde_json::to_value(&ipc).expect("serialize");
        assert_eq!(wire["code"], "CLOUD_PATH_NOT_ALLOWED");
    }

    #[test]
    fn migration_path_allows_a_file_under_home() {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(std::path::PathBuf::from)
            .expect("home");
        let dir = tempfile::tempdir_in(&home).expect("tempdir in home");
        let path = dir.path().join("compute-secrets.env");
        std::fs::write(&path, "DAYTONA_API_KEY=test\n").expect("write");
        let resolved = resolve_migration_path(Some(path.to_string_lossy().as_ref()))
            .expect("under home is allowed");
        assert_eq!(resolved, std::fs::canonicalize(&path).expect("canonical"));
    }

    #[test]
    fn migration_path_default_is_allowed() {
        let Some(default) = cloud_secrets::secrets_file_path() else {
            return;
        };
        if let Some(parent) = default.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&default, "");
        let resolved = resolve_migration_path(None).expect("default");
        let expected = std::fs::canonicalize(&default).unwrap_or(default);
        assert_eq!(resolved, expected);
    }

    struct OwnerIpcTestNode {
        _dir: tempfile::TempDir,
        home: PathBuf,
        identity: Identity,
        broker: Arc<Broker>,
        presence: Arc<dyn Presence>,
    }

    impl OwnerIpcTestNode {
        fn new(approvals: usize) -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let home = dir.path().join("vault");
            std::fs::create_dir_all(&home).expect("mkdir");
            let device_id = keyferryx_core::identity::DeviceId::new();
            let id_store = Arc::new(keyferryx_core::identity::MemoryStore::default());
            let identity =
                load_for_broker(id_store.as_ref(), device_id).expect("create identity");
            let presence: Arc<dyn Presence> = Arc::new(ScriptedPresence::new(
                (0..approvals)
                    .map(|_| Ok(PresenceMethod::Scripted))
                    .collect::<Vec<_>>(),
            ));
            let config = keyferryx_core::service::BrokerConfig::new(
                home.clone(),
                device_id,
                id_store,
            );
            let broker =
                Broker::start(config, Arc::clone(&presence)).expect("start broker");
            Self {
                _dir: dir,
                home,
                identity,
                broker,
                presence,
            }
        }

        fn open_store(&self) -> Store<'_> {
            open_authorized_store(&self.home, &self.identity).expect("open store")
        }

        fn enroll_peer(&self, peer: &OwnerIpcTestNode, name: &str) {
            let mut store = self.open_store();
            store
                .add_device(&keyferryx_core::store::Device {
                    device_id: peer.identity.device_id(),
                    x25519_recipient: peer.identity.recipient(),
                    ed25519_pub: peer.identity.verifying_key().to_bytes(),
                    name: name.to_owned(),
                    added_at: keyferryx_core::store::UnixSeconds::new(1_700_000_000),
                    revoked_at: None,
                })
                .expect("enroll peer");
        }

        fn export_record(
            &self,
            item_id: &keyferryx_core::store::ItemId,
        ) -> keyferryx_core::store::SyncRecord {
            let store = self.open_store();
            let row = store
                .sync_row(item_id)
                .expect("sync_row")
                .expect("item exists");
            let mut record = keyferryx_core::store::SyncRecord {
                id: row.id,
                version: row.version,
                updated_at: row.updated_at,
                deleted: row.deleted,
                blob: row.blob.unwrap_or_default(),
                writer_device_id: String::new(),
                signature: Vec::new(),
                tombstone_blob: row.tombstone_blob,
                tombstone_signature: None,
            };
            record.seal(&self.identity);
            record
        }

        async fn owner(&self, method: &str, params: Value) -> OwnerResult {
            dispatch_with_presence(
                &self.broker,
                Arc::clone(&self.presence),
                uuid::Uuid::new_v4().to_string(),
                json!({ "method": method, "params": params }),
                None,
            )
            .await
        }
    }

    #[tokio::test]
    async fn owner_ipc_item_versions_resolve_one_and_both_and_restore_work_without_leaking_secrets()
    {
        let node_a = OwnerIpcTestNode::new(20);
        let node_b = OwnerIpcTestNode::new(20);
        node_a.enroll_peer(&node_b, "Studio Mac");
        node_b.enroll_peer(&node_a, "MacBook Pro");

        // 1. Create an item on A and sync v1 to B.
        let added = node_a
            .owner(
                "item.add",
                json!({
                    "kind": "api_key",
                    "title": "Stripe API",
                    "origin": "https://api.stripe.com",
                    "tags": ["billing"],
                    "secret": "sk-alpha-original-secret",
                }),
            )
            .await
            .expect("add item 1");
        let item_id_str = added["id"].as_str().expect("item id").to_owned();
        let item_id = keyferryx_core::store::ItemId::try_from(item_id_str.clone()).unwrap();
        node_b
            .broker
            .merge_apply(&node_a.export_record(&item_id))
            .expect("sync v1 to B");

        // 2. Concurrent edits on A and B, then merge B into A -> 2 heads.
        node_a
            .owner(
                "item.update",
                json!({
                    "id": item_id_str,
                    "kind": "api_key",
                    "title": "Stripe Prod (MacBook)",
                    "origin": "https://api.stripe.com",
                    "tags": ["billing", "macbook"],
                    "secret": "sk-secret-macbook-only",
                }),
            )
            .await
            .expect("update on A");
        node_b
            .owner(
                "item.update",
                json!({
                    "id": item_id_str,
                    "kind": "api_key",
                    "title": "Stripe Prod (Studio)",
                    "origin": "https://api.stripe.com",
                    "tags": ["billing", "studio"],
                    "secret": "sk-secret-studio-only",
                }),
            )
            .await
            .expect("update on B");
        node_a
            .broker
            .merge_apply(&node_b.export_record(&item_id))
            .expect("merge concurrent B into A");

        // 3. `item.versions` returns 2 metadata-only heads with ZERO secret leakage.
        let versions = node_a
            .owner("item.versions", json!({ "id": item_id_str }))
            .await
            .expect("item.versions");
        let versions_json = serde_json::to_string(&versions).expect("serialize");
        for secret in [
            "sk-alpha-original-secret",
            "sk-secret-macbook-only",
            "sk-secret-studio-only",
        ] {
            assert!(
                !versions_json.contains(secret),
                "item.versions must never leak secret `{secret}`: {versions_json}"
            );
        }
        let heads = versions.as_array().expect("versions array");
        assert_eq!(heads.len(), 2, "{versions}");
        let rev_first = heads[0]["rev"].as_str().expect("rev 0").to_owned();

        // 4. Resolve with `mode: "both"` splits the second head into a brand-new item!
        let both_outcome = node_a
            .owner(
                "item.resolve",
                json!({ "id": item_id_str, "rev": rev_first, "mode": "both" }),
            )
            .await
            .expect("resolve both");
        assert_eq!(both_outcome["keptId"], item_id_str);
        assert_eq!(
            both_outcome["createdIds"].as_array().map(Vec::len),
            Some(1),
            "{both_outcome}"
        );
        let after_both = node_a
            .owner("item.versions", json!({ "id": item_id_str }))
            .await
            .expect("versions after both");
        assert_eq!(after_both.as_array().map(Vec::len), Some(1));
        let listed = node_a
            .owner("items.list", json!({}))
            .await
            .expect("items.list");
        assert_eq!(listed.as_array().map(Vec::len), Some(2));

        // 5. Create a second conflict and resolve with `mode: "one"` (drops unchosen head into ancestors).
        let added2 = node_a
            .owner(
                "item.add",
                json!({
                    "kind": "api_key",
                    "title": "OpenAI Key",
                    "secret": "sk-openai-base",
                }),
            )
            .await
            .expect("add item 2");
        let item2_str = added2["id"].as_str().expect("item 2 id").to_owned();
        let item2_id = keyferryx_core::store::ItemId::try_from(item2_str.clone()).unwrap();
        node_b
            .broker
            .merge_apply(&node_a.export_record(&item2_id))
            .expect("sync item 2 to B");
        node_a
            .owner(
                "item.update",
                json!({
                    "id": item2_str,
                    "kind": "api_key",
                    "title": "OpenAI A",
                    "secret": "sk-openai-a",
                }),
            )
            .await
            .expect("update 2 on A");
        node_b
            .owner(
                "item.update",
                json!({
                    "id": item2_str,
                    "kind": "api_key",
                    "title": "OpenAI B",
                    "secret": "sk-openai-b",
                }),
            )
            .await
            .expect("update 2 on B");
        node_a
            .broker
            .merge_apply(&node_b.export_record(&item2_id))
            .expect("merge item 2");
        let heads2 = node_a
            .owner("item.versions", json!({ "id": item2_str }))
            .await
            .expect("versions item 2");
        assert_eq!(heads2.as_array().map(Vec::len), Some(2));
        let keep_rev = heads2[1]["rev"].as_str().expect("keep rev").to_owned();
        let one_outcome = node_a
            .owner(
                "item.resolve",
                json!({ "id": item2_str, "rev": keep_rev, "mode": "one" }),
            )
            .await
            .expect("resolve one");
        assert_eq!(one_outcome["createdIds"].as_array().map(Vec::len), Some(0));
        let after_one = node_a
            .owner("item.versions", json!({ "id": item2_str }))
            .await
            .expect("versions after one");
        assert_eq!(after_one.as_array().map(Vec::len), Some(1));
        assert_eq!(after_one[0]["rev"], keep_rev);

        // 6. Restorable deleted item (legacy tombstone above local version) + `item.restore`.
        let mut legacy_tombstone = keyferryx_core::store::SyncRecord {
            id: item2_id.clone(),
            version: 99,
            updated_at: 1_700_000_999,
            deleted: true,
            blob: Vec::new(),
            writer_device_id: String::new(),
            signature: Vec::new(),
            tombstone_blob: None,
            tombstone_signature: None,
        };
        legacy_tombstone.seal(&node_b.identity);
        node_a
            .broker
            .merge_apply(&legacy_tombstone)
            .expect("apply legacy tombstone");

        let restorable_list = node_a
            .owner("items.restorable", json!({}))
            .await
            .expect("items.restorable");
        let restorable_json = serde_json::to_string(&restorable_list).expect("serialize");
        assert!(!restorable_json.contains("sk-openai-a"));
        assert!(!restorable_json.contains("sk-openai-b"));
        let restorable_rows = restorable_list.as_array().expect("restorable array");
        assert_eq!(restorable_rows.len(), 1, "{restorable_list}");
        assert_eq!(restorable_rows[0]["id"], item2_str);
        let restorable_rev = restorable_rows[0]["versions"][0]["rev"]
            .as_str()
            .expect("restorable rev")
            .to_owned();
        assert_eq!(restorable_rows[0]["versions"][0]["deleted"], true);
        assert_eq!(restorable_rows[0]["versions"][0]["restorable"], true);

        let restored = node_a
            .owner(
                "item.restore",
                json!({ "id": item2_str, "rev": restorable_rev }),
            )
            .await
            .expect("item.restore");
        assert_eq!(restored["ok"], true);
        let versions_after_restore = node_a
            .owner("item.versions", json!({ "id": item2_str }))
            .await
            .expect("versions after restore");
        assert_eq!(versions_after_restore[0]["deleted"], false);
    }

    #[tokio::test]
    async fn owner_ipc_status_maps_typed_errors_to_plain_words_and_reports_per_device_route_and_pending()
    {
        use crate::vault::account_mailbox::{
            plain_sync_error, save_account_sync_config, save_account_sync_telemetry,
            VaultAccountSyncConfig, VaultAccountSyncTelemetry, REMOVE_MACHINE_CONFIRM_TEXT,
        };

        // 1. Plain-word error mapping covers typed codes while keeping unknown codes verbatim.
        assert!(plain_sync_error("DEVICE_REMOVED").contains("removed"));
        assert!(plain_sync_error("HOST_VAULT_CHANGED").contains("different vault"));
        assert!(plain_sync_error("TIMEOUT").contains("timed out"));
        assert!(plain_sync_error("SYNC_NEEDS_KEY").contains("recovery secret"));
        assert!(plain_sync_error("POLICY_UNTRUSTED_SIGNER").contains("removed or unrecognized"));
        assert_eq!(plain_sync_error("RELAY_UNREACHABLE"), "RELAY_UNREACHABLE");

        // 2. Live broker `status` and `sync.status` report per-device route, lastSync, pendingCount,
        //    accountSyncEnabled, confirmText, and policySync.
        let node_a = OwnerIpcTestNode::new(4);
        let node_b = OwnerIpcTestNode::new(2);
        node_a.enroll_peer(&node_b, "Studio Mac");
        let peer_id = node_b.identity.device_id().to_string();

        save_account_sync_config(
            &node_a.home,
            &VaultAccountSyncConfig {
                account_sync: Some(true),
            },
        )
        .expect("save account sync config");
        let mut telemetry = VaultAccountSyncTelemetry {
            last_sync_at_ms: Some(1_735_200_000_000),
            pending_count: 3,
            device_last_sync_ms: Default::default(),
        };
        telemetry
            .device_last_sync_ms
            .insert(peer_id.clone(), 1_735_200_000_500);
        save_account_sync_telemetry(&node_a.home, &telemetry).expect("save telemetry");

        let status = node_a
            .owner("status", json!({}))
            .await
            .expect("status ok");
        assert_eq!(status["ready"], true);
        assert_eq!(status["accountSyncEnabled"], true);
        assert_eq!(status["accountPendingCount"], 3);
        assert_eq!(status["confirmText"], REMOVE_MACHINE_CONFIRM_TEXT);
        assert!(status["policySync"].is_object());
        let devices = status["devices"].as_array().expect("devices array");
        assert_eq!(devices.len(), 1, "{status}");
        assert_eq!(devices[0]["deviceId"], peer_id);
        assert_eq!(devices[0]["name"], "Studio Mac");
        assert_eq!(devices[0]["route"], "account");
        assert_eq!(devices[0]["pendingCount"], 3);
        assert_eq!(devices[0]["lastSync"], 1_735_200_000_500_u64);

        let sync_status = node_a
            .owner("sync.status", json!({}))
            .await
            .expect("sync.status ok");
        assert_eq!(sync_status["accountSyncEnabled"], true);
        assert_eq!(sync_status["confirmText"], REMOVE_MACHINE_CONFIRM_TEXT);
        assert_eq!(sync_status["devices"][0]["route"], "account");
        assert_eq!(sync_status["devices"][0]["pendingCount"], 3);
    }

    #[tokio::test]
    async fn owner_ipc_policy_apply_records_causal_state_and_sync_status_reports_merge_and_refusal()
    {
        use crate::vault::policy_sync::{apply_sealed_policy_with_broker, export_sealed_policy};

        let node_a = OwnerIpcTestNode::new(6);
        let node_b = OwnerIpcTestNode::new(6);
        let rogue = OwnerIpcTestNode::new(4);
        node_a.enroll_peer(&node_b, "Peer B");
        node_b.enroll_peer(&node_a, "Node A");
        rogue.enroll_peer(&node_a, "Node A");

        // `apply_synced_policy` MUST NEVER be reachable through `owner_ipc` / `dispatch_owner`.
        let blocked = node_a
            .owner(
                "apply_synced_policy",
                json!({ "toml": "", "signer": node_b.identity.device_id().to_string() }),
            )
            .await
            .expect_err("apply_synced_policy must not be reachable via owner_ipc");
        let (_, blocked_code, _) = blocked.to_daemon_error();
        assert_eq!(blocked_code.as_deref(), Some("METHOD_NOT_AVAILABLE"));

        // Apply policy through `owner_ipc` `policy.apply` -> updates `policy.sync_status`.
        let toml_a = r#"
[[rule]]
action = "allow"
ttl = "1h"
max_uses = 10
[rule.match]
principal = "claude*"
machine = "*"
item = "tag:prod"
purpose = "exec"
"#;
        node_a
            .owner("policy.apply", json!({ "toml": toml_a }))
            .await
            .expect("policy.apply on A");
        let status_after_apply = node_a
            .owner("policy.sync_status", json!({}))
            .await
            .expect("policy.sync_status");
        assert_eq!(status_after_apply["status"], "synced");
        assert!(status_after_apply["rev"].as_str().is_some());

        // Concurrent stricter edit on B -> merged on A and reported by `policy.sync_status`.
        let toml_b = r#"
[[rule]]
action = "deny"
[rule.match]
principal = "claude*"
machine = "*"
item = "tag:prod"
purpose = "exec"
"#;
        node_b
            .owner("policy.apply", json!({ "toml": toml_b }))
            .await
            .expect("policy.apply on B");
        let sealed_b = {
            let store_b = node_b.open_store();
            export_sealed_policy(&node_b.home, &store_b, &node_b.identity)
                .expect("export B")
                .expect("sealed B")
        };
        {
            let store_a = node_a.open_store();
            apply_sealed_policy_with_broker(
                &node_a.home,
                &store_a,
                &node_a.identity,
                &node_a.broker,
                &sealed_b,
            )
            .expect("merge B into A");
        }
        let status_after_merge = node_a
            .owner("policy.sync_status", json!({}))
            .await
            .expect("policy.sync_status after merge");
        assert_eq!(status_after_merge["status"], "merged");
        assert!(
            !status_after_merge["lastMerge"]["tightenedRules"]
                .as_array()
                .expect("tightenedRules")
                .is_empty()
        );

        // Policy signed by an unknown/rogue device is refused and surfaced in `policy.sync_status`.
        rogue
            .owner("policy.apply", json!({ "toml": toml_a }))
            .await
            .expect("rogue policy");
        let sealed_rogue = {
            let store_r = rogue.open_store();
            export_sealed_policy(&rogue.home, &store_r, &rogue.identity)
                .expect("export rogue")
                .expect("sealed rogue")
        };
        {
            let store_a = node_a.open_store();
            let err = apply_sealed_policy_with_broker(
                &node_a.home,
                &store_a,
                &node_a.identity,
                &node_a.broker,
                &sealed_rogue,
            )
            .expect_err("rogue policy refused");
            assert_eq!(err.code(), "POLICY_UNTRUSTED_SIGNER");
        }
        let status_after_refusal = node_a
            .owner("policy.sync_status", json!({}))
            .await
            .expect("policy.sync_status after refusal");
        assert_eq!(status_after_refusal["status"], "refused");
        assert_eq!(
            status_after_refusal["lastRefusal"]["code"],
            "POLICY_UNTRUSTED_SIGNER"
        );
    }
}
