//! Reference chat runtime, authorization, history resolution and prompts.

use super::*;

/// The largest mutation envelope a reference-chat route reads off the wire.
///
/// The file lane's payload is base64 over ATTACHMENT_MAX_FILE_BYTES, so the envelope bound is
/// derived from that frozen limit rather than declared again; every other mutation is far below
/// it. The read is bounded by axum::body::to_bytes, never by an unbounded buffer.
pub const REFERENCE_CHAT_MUTATION_MAX_BYTES: usize =
    (ATTACHMENT_MAX_FILE_BYTES as usize / 3) * 4 + 64 * 1024;

/// How much of the original session file the prompt detectors may read.
///
/// The ask records they match are the tail of a live, appended file; the history reader owns the
/// transcript window itself, and this bound exists only so a prompt read cannot pull a whole
/// multi-megabyte store into memory.
pub const REFERENCE_PROMPT_SESSION_MAX_BYTES: usize = 4 * 1024 * 1024;

/// One staged reference-chat file, as the file routes address it.
pub struct ReferenceStagedFile {
    pub target_key: String,
    pub dir: PathBuf,
    pub preview: Option<Arc<reference_files::ReferencePreviewLease>>,
    pub display_name: String,
    pub receipt: AttachmentReceipt,
    pub staged_at_ms: u64,
    /// A slot reserved under the registry lock while its bytes are still being written, so
    /// concurrent stages for one target count it against the frozen per-turn bounds.
    pub pending: bool,
    /// The `@path` mention the agent receives for this file.
    pub mention_text: String,
    /// An accepted submit already sent this file's mention: it belongs to a finished turn and no
    /// longer counts against the next turn's bounds, though its bytes stay on disk for the TTL.
    pub referenced: bool,
    pub submitting: usize,
}

/// Process-local state every reference-chat route shares.
///
/// There is deliberately ONE input queue: submit, Stop and prompt answers only serialize against
/// each other while they take the same per-target step, and a second queue instance would
/// silently not order against the first. The answer ledger lives beside it for the same reason.
#[derive(Default)]
pub struct ReferenceChatRuntime {
    pub input: reference_input::ReferenceInputQueue,
    pub answers: reference_prompts::ReferencePromptAnswers,
    pub staged: parking_lot::Mutex<std::collections::HashMap<String, ReferenceStagedFile>>,
    pub staging_sweep: tokio::sync::RwLock<()>,
    #[cfg(any(test, feature = "test-support"))]
    pub submit_staging_entered: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    pub preview_budget: std::sync::OnceLock<Arc<tokio::sync::Semaphore>>,
    pub composer: reference_control::ComposerHost,
}

impl ReferenceChatRuntime {
    #[cfg(any(test, feature = "test-support"))]
    pub async fn hold_staging_sweep(&self) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.staging_sweep.write().await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn await_preview_capacity(&self) -> tokio::sync::OwnedSemaphorePermit {
        Arc::clone(self.preview_budget.get().expect("budget initialized"))
            .acquire_many_owned(reference_files::REFERENCE_PREVIEW_HANDLE_LIMIT as u32)
            .await
            .expect("budget remains open")
    }

    pub fn reserve_preview(&self) -> Result<tokio::sync::OwnedSemaphorePermit, ScopeErrorCode> {
        Arc::clone(self.preview_budget.get_or_init(|| {
            Arc::new(tokio::sync::Semaphore::new(
                reference_files::REFERENCE_PREVIEW_HANDLE_LIMIT,
            ))
        }))
        .try_acquire_owned()
        .map_err(|_| ScopeErrorCode::ControlConflict)
    }
}

pub fn reference_chat_runtime() -> &'static ReferenceChatRuntime {
    static RUNTIME: std::sync::OnceLock<ReferenceChatRuntime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(ReferenceChatRuntime::default)
}

/// The query a reference-chat read binds its target with.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceChatReadQuery {
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub owner_id: Option<String>,
    #[serde(default)]
    pub epoch: Option<String>,
    #[serde(default)]
    pub backend_session_id: Option<String>,
    #[serde(default)]
    pub provider_session_id: Option<String>,
    /// The registry entry the pane runs, as the inventory publishes it.
    #[serde(default)]
    pub registry_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub cursor: Option<u64>,
    #[serde(default)]
    pub cursor_stream: Option<String>,
    /// Rev3 replacement anchor, JSON object text. Absent keeps the rev2 page.
    #[serde(default)]
    pub after: Option<String>,
    /// Opaque payload or image ref. Only the payload and image routes read it.
    #[serde(default, rename = "ref")]
    pub payload_ref: Option<String>,
    /// Asks the image route for a small preview instead of the original picture.
    #[serde(default)]
    pub thumbnail: Option<bool>,
    /// Case-insensitive substring query for workspace-files search.
    #[serde(default)]
    pub q: Option<String>,
}

/// The frozen mutation envelope plus the identity fields the contract adds where identified.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceChatMutation<P> {
    pub request_id: String,
    #[serde(default)]
    pub target: Option<crate::scoped_contracts::TargetRef>,
    #[serde(default)]
    pub provider_session_id: Option<String>,
    #[serde(default)]
    pub registry_id: Option<String>,
    #[serde(alias = "payload")]
    pub params: P,
}

/// The authenticated context one reference-chat read runs in.
pub struct ReferenceChatRead {
    pub device: DeviceInfo,
    pub target: reference_types::ReferenceTargetRef,
    pub identity: reference_history::ReferenceHistoryIdentity,
}

/// The original session's own record, as the prompt detectors need it.
///
/// OmO's folded widget is matched against the calls the session file recorded, so the route
/// reads that file — the same store the history reader resolves — and hands it in. A pane with
/// no resolvable store gets an empty session, which makes the folded forms refuse rather than
/// guess.
pub struct ReferenceChatPromptSession {
    pub jsonl: Option<String>,
    pub agent_status: Option<String>,
    pub permissions: Vec<reference_types::PendingPermission>,
}

impl ReferenceChatPromptSession {
    pub fn borrow(&self) -> reference_prompts::ReferencePromptSession<'_> {
        reference_prompts::ReferencePromptSession {
            session_jsonl: self.jsonl.as_deref(),
            agent_status: self.agent_status.as_deref(),
            permissions: &self.permissions,
        }
    }
}

/// reference_prompts::ReferenceAnswerScreenReader over the authenticated backend's own
/// segmented history.
///
/// It attaches read-only, rebuilds the pane's screen through the gateway's reconstruction memo
/// and never resizes, scrolls or writes: the only backend methods it calls are describe_session
/// and snapshot_with_sequence. Its reads are never throttled (`ReferenceScreenCache::read`): the
/// answer flow reads before and after its own keystrokes.
pub struct ReferenceGatewayScreenReader {
    pub backend: Arc<dyn RemoteSessionBackend>,
    pub screens: Arc<reference_screen_cache::ReferenceScreenCache>,
}

impl reference_prompts::ReferenceAnswerScreenReader for ReferenceGatewayScreenReader {
    fn read_screen<'a>(
        &'a self,
        target: &'a reference_types::ReferenceTargetRef,
    ) -> BoxFuture<'a, Result<reference_types::ReferenceScreenSnapshot, String>> {
        Box::pin(async move {
            self.screens
                .read(
                    self.backend.as_ref(),
                    target.target.backend_session_id.as_str(),
                )
                .await
                .map_err(reference_screen_cache::ReferenceScreenReadError::into_message)
        })
    }
}

/// The HTTP status a frozen ScopeErrorCode maps to on this gateway.
pub fn reference_chat_status(code: ScopeErrorCode) -> StatusCode {
    match code {
        ScopeErrorCode::InvalidRequest => StatusCode::BAD_REQUEST,
        ScopeErrorCode::Unauthorized => StatusCode::UNAUTHORIZED,
        ScopeErrorCode::Forbidden | ScopeErrorCode::ProviderOwned => StatusCode::FORBIDDEN,
        ScopeErrorCode::NotFound => StatusCode::NOT_FOUND,
        ScopeErrorCode::TargetExpired => StatusCode::GONE,
        ScopeErrorCode::ControlConflict
        | ScopeErrorCode::RequestConflict
        | ScopeErrorCode::OperationOutcomeUnknown => StatusCode::CONFLICT,
        ScopeErrorCode::Unsupported | ScopeErrorCode::CaptureUnsupported => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        ScopeErrorCode::InventoryIncomplete => StatusCode::SERVICE_UNAVAILABLE,
        ScopeErrorCode::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        ScopeErrorCode::Timeout => StatusCode::GATEWAY_TIMEOUT,
    }
}

/// The wire string a frozen ScopeErrorCode carries.
pub fn reference_chat_wire_code(code: ScopeErrorCode) -> &'static str {
    match code {
        ScopeErrorCode::InvalidRequest => "INVALID_REQUEST",
        ScopeErrorCode::Unauthorized => "UNAUTHORIZED",
        ScopeErrorCode::Forbidden => "FORBIDDEN",
        ScopeErrorCode::NotFound => "NOT_FOUND",
        ScopeErrorCode::TargetExpired => "TARGET_EXPIRED",
        ScopeErrorCode::ControlConflict => "CONTROL_CONFLICT",
        ScopeErrorCode::RequestConflict => "REQUEST_CONFLICT",
        ScopeErrorCode::ProviderOwned => "PROVIDER_OWNED",
        ScopeErrorCode::Unsupported => "UNSUPPORTED",
        ScopeErrorCode::Timeout => "TIMEOUT",
        ScopeErrorCode::InventoryIncomplete => "INVENTORY_INCOMPLETE",
        ScopeErrorCode::PayloadTooLarge => "PAYLOAD_TOO_LARGE",
        ScopeErrorCode::CaptureUnsupported => "CAPTURE_UNSUPPORTED",
        // The lane's own constant is the authority for this acronym; the enum's explicit
        // rename attribute carries the same string.
        ScopeErrorCode::OperationOutcomeUnknown => {
            crate::remote::reference_chat::types::REFERENCE_OUTCOME_UNKNOWN_CODE
        }
    }
}

/// A typed scope refusal, before it becomes a response.
pub fn reference_chat_scope(code: ScopeErrorCode, message: impl Into<String>) -> ScopeError {
    ScopeError {
        code,
        message: message.into(),
        retryable: matches!(
            code,
            ScopeErrorCode::Timeout | ScopeErrorCode::InventoryIncomplete
        ),
        details: serde_json::Value::Null,
    }
}

/// The machine error envelope every other route on this gateway answers with.
pub fn reference_chat_error(code: ScopeErrorCode, message: impl Into<String>) -> Response {
    let message = message.into();
    machine_error_with_details(
        reference_chat_status(code),
        reference_chat_wire_code(code),
        &message,
        serde_json::Map::new(),
    )
}

/// The scope error of a device-grant refusal. Its details carry the typed code the terminal
/// socket refuses with (`SESSION_NOT_GRANTED_TO_DEVICE` / `SESSION_OUT_OF_DEVICE_SCOPE`) and
/// the action the client takes on it.
fn reference_chat_grant_refusal(refusal: crate::remote::device_grants::GrantRefusal) -> ScopeError {
    let mut error = reference_chat_scope(
        ScopeErrorCode::Forbidden,
        "this device's grant does not cover that session",
    );
    error.details = serde_json::json!({
        "grantCode": refusal.code(),
        "action": refusal.action().as_str(),
    });
    error
}

/// The wire code of a scope error: a device-grant refusal names its typed code.
fn reference_chat_error_code(error: &ScopeError) -> &str {
    error
        .details
        .get("grantCode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| reference_chat_wire_code(error.code))
}

/// A refusal that carries a frozen ScopeError.
pub fn reference_chat_refusal(error: &ScopeError) -> Response {
    machine_error_with_details(
        reference_chat_status(error.code),
        reference_chat_error_code(error),
        &error.message,
        error.details.as_object().cloned().unwrap_or_default(),
    )
}

/// The same refusal as a chat reply, for a caller that answers the daemon rather than an HTTP peer.
pub fn reference_chat_refusal_reply(
    error: &ScopeError,
) -> crate::daemon::protocol::DesktopReferenceChatReply {
    use crate::remote::machine_protocol::{ErrorEnvelope, MachineError};
    let envelope = ErrorEnvelope {
        error: MachineError {
            code: reference_chat_error_code(error).into(),
            message: error.message.clone(),
            retryable: error.retryable,
            request_id: uuid::Uuid::new_v4().to_string(),
            // A forwarded refusal names the owning host and its cause here.
            details: error.details.as_object().cloned().unwrap_or_default(),
        },
    };
    crate::daemon::protocol::DesktopReferenceChatReply {
        status: reference_chat_status(error.code).as_u16(),
        body: serde_json::to_value(envelope).unwrap_or(serde_json::Value::Null),
    }
}

/// The read query a reference-chat read binds its target with.
///
/// The route binds the extractor's outcome so that a malformed query answers with the same
/// frozen machine envelope every other refusal on this surface uses, rather than axum's own
/// bodyless rejection.
pub fn reference_chat_read_query(
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
) -> Result<ReferenceChatReadQuery, Box<Response>> {
    query.map(|Query(query)| query).map_err(|rejection| {
        Box::new(reference_chat_refusal(&reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            format!("the read query is not readable: {rejection}"),
        )))
    })
}

/// The frozen ScopeResult success shape a mutation answers with.
pub fn reference_chat_result_ok(request_id: &str, data: serde_json::Value) -> Response {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({ "ok": true, "data": data, "requestId": request_id })),
    )
        .into_response()
}

/// The frozen ScopeResult failure shape a mutation answers with.
///
/// The mutation's own state travels here — including the accept-then-unknown
/// OPERATION_OUTCOME_UNKNOWN, which is never retryable and never replayed automatically.
pub fn reference_chat_result_failure(request_id: &str, error: &ScopeError) -> Response {
    let status = reference_chat_status(error.code);
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "ok": false,
            "error": {
                "code": reference_chat_error_code(error),
                "message": error.message,
                "retryable": error.retryable,
                "details": error.details,
            },
            "requestId": request_id,
        })),
    )
        .into_response()
}

/// The owning target a reference-chat request binds.
///
/// The fences this gateway can verify are enforced here: the session must be live on this host,
/// the daemon incarnation must be the one the caller names, and a caller-named host must be this
/// host. ownerId is carried as part of the identity tuple the caller fences its own view with;
/// the gateway refuses an empty one rather than inventing a second owner concept it cannot
/// verify.
pub fn reference_chat_target(
    session_id: &str,
    host_id: Option<&str>,
    owner_id: Option<&str>,
    epoch: Option<&str>,
    provider_session_id: Option<&str>,
    daemon_owner: &str,
    daemon_epoch: u64,
) -> Result<reference_types::ReferenceTargetRef, ScopeError> {
    if session_id.trim().is_empty() {
        return Err(reference_chat_scope(
            ScopeErrorCode::Unauthorized,
            "a reference-chat target names no backend session",
        ));
    }
    let host = match host_id.map(str::trim).filter(|value| !value.is_empty()) {
        Some(named) => {
            let own = reference_files::reference_host_id();
            if named != own {
                return Err(reference_chat_scope(
                    ScopeErrorCode::Forbidden,
                    format!("that host id is not this host's reference-chat host id: {named}"),
                ));
            }
            named.to_string()
        }
        None => reference_files::reference_host_id(),
    };
    let owner = match owner_id.map(str::trim).filter(|value| !value.is_empty()) {
        Some(named) => named.to_string(),
        None => {
            return Err(reference_chat_scope(
                ScopeErrorCode::InvalidRequest,
                "a reference-chat target names no owner id",
            ))
        }
    };
    // The owner is this gateway incarnation's own identity, not a label the caller supplies: a
    // target naming any other value is refused exactly as a foreign incarnation is, so no route
    // can be served for an owner the gateway did not publish.
    if owner != daemon_owner {
        return Err(reference_chat_scope(
            ScopeErrorCode::TargetExpired,
            format!("the request names owner {owner}; this gateway serves owner {daemon_owner}"),
        ));
    }
    let epoch_value = match epoch.map(str::trim).filter(|value| !value.is_empty()) {
        Some(text) => match text.parse::<u64>() {
            Ok(value) if value.to_string() == text => value,
            _ => {
                return Err(reference_chat_scope(
                    ScopeErrorCode::InvalidRequest,
                    "epoch must be a canonical decimal u64",
                ))
            }
        },
        None => {
            return Err(reference_chat_scope(
                ScopeErrorCode::InvalidRequest,
                "a reference-chat target names no daemon incarnation",
            ))
        }
    };
    if epoch_value != daemon_epoch {
        return Err(reference_chat_scope(
            ScopeErrorCode::TargetExpired,
            format!(
                "the request names daemon incarnation {epoch_value}; this gateway is at {daemon_epoch}"
            ),
        ));
    }
    let target = crate::scoped_contracts::TargetRef {
        host_id: host,
        owner_id: owner,
        epoch: crate::scoped_contracts::Epoch(epoch_value),
        backend_session_id: session_id.to_string(),
    };
    Ok(
        match provider_session_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(provider) => {
                reference_types::ReferenceTargetRef::with_provider_session(target, provider)
            }
            None => reference_types::ReferenceTargetRef::without_provider_session(target),
        },
    )
}

/// The target's owning identity, from this gateway's own daemon records.
pub async fn reference_chat_identity(
    state: &Arc<RemoteGatewayState>,
    target: &reference_types::ReferenceTargetRef,
    registry_id: Option<&str>,
) -> reference_history::ReferenceHistoryIdentity {
    let session_id = target.target.backend_session_id.as_str();
    let mut identity = reference_history::ReferenceHistoryIdentity::new(
        target.clone(),
        registry_id.unwrap_or("").to_string(),
    );
    if let Ok(details) = state.session_backend.describe_session(session_id).await {
        // The history route already required this session id to be live. `running` is the
        // same describe the handler just read: the agent process is still up. A miss stays false.
        identity = identity.with_agent_running(details.running);
        if let Some(path) = details.worktree_path {
            identity = identity.with_cwd(path.to_string_lossy());
        }
    }
    if let Some(services) = state.machine_services.as_ref() {
        let sessions = &services.sessions;
        let named = target.provider_session_id.as_deref();
        // An id read only from the launch arguments may be a conversation the agent has left, so
        // it picks what to read only when the request names no other.
        let provider = sessions.session_provider_session(session_id).or_else(|| {
            sessions
                .session_launch_provider_session(session_id)
                .filter(|launched| named.is_none_or(|named| named == launched.id))
        });
        if let Some(provider) = provider {
            if let Some(path) = provider.transcript_path {
                identity = identity.with_provider_transcript_path(path);
            }
            identity = identity.with_agent_session_id(provider.id);
        }
    }
    identity
}

/// Refuse a target that is not a live session of this gateway.
pub async fn reference_chat_ensure_live(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> Result<(), ScopeError> {
    if !crate::agent_transcript::is_valid_session_id(session_id) {
        return Err(reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            "the session id is not a session id",
        ));
    }
    if !state
        .session_backend
        .list_sessions()
        .await
        .iter()
        .any(|id| id == session_id)
    {
        return Err(reference_chat_unknown_session());
    }
    Ok(())
}

/// The refusal an unknown session gets. A machine-only session hidden from Mirror uses the same
/// refusal, so the answer does not reveal that the session exists.
pub fn reference_chat_unknown_session() -> ScopeError {
    reference_chat_scope(
        ScopeErrorCode::NotFound,
        "no live session has that id on this host",
    )
}

/// What a Mirror device may address by session id: only what its grant covers, and never a
/// machine-only session (the predicate the mirror events socket uses).
///
/// A Machine-scope device is unaffected. With no machine services there is nothing to hide. An
/// ownership lookup that fails is hidden, matching the events socket.
pub async fn reference_chat_ensure_visible(
    state: &Arc<RemoteGatewayState>,
    device: &DeviceInfo,
    session_id: &str,
) -> Result<(), ScopeError> {
    if device.access_scope == DeviceAccessScope::Machine {
        return Ok(());
    }
    // The grant first: a device it refuses learns nothing about whether the session exists.
    reference_chat_ensure_granted(state, device, session_id).await?;
    if let Some(services) = state.machine_services.as_ref() {
        if !matches!(
            mirror_session_exposed(&services.sessions, session_id).await,
            Ok(true)
        ) {
            return Err(reference_chat_unknown_session());
        }
    }
    Ok(())
}

/// The terminal socket's admission rule for one session: a device outside Machine scope reaches
/// it only through its grant, whatever the desktop views.
pub async fn reference_chat_ensure_granted(
    state: &Arc<RemoteGatewayState>,
    device: &DeviceInfo,
    session_id: &str,
) -> Result<(), ScopeError> {
    if device.access_scope == DeviceAccessScope::Machine {
        return Ok(());
    }
    let workspace_id = session_workspace(state, session_id).await;
    reference_chat_admit(state, &device.id, workspace_id, session_id)
}

/// [`reference_chat_ensure_granted`] for a caller that already resolved the session's workspace
/// and cannot await.
pub fn reference_chat_admit(
    state: &RemoteGatewayState,
    device_id: &str,
    workspace_id: String,
    session_id: &str,
) -> Result<(), ScopeError> {
    let requested = RemoteActiveDesktopSelection {
        workspace_id: Some(workspace_id),
        session_id: Some(session_id.to_string()),
        ..Default::default()
    };
    state
        .admit_device_selection(device_id, Some(&requested))
        .map_err(reference_chat_grant_refusal)
}

/// Authenticate, fence the target, and resolve the owning identity for one read.
///
/// Authentication precedes every path/query rejection, exactly as the other adapters in this
/// module do.
pub async fn reference_chat_read_context(
    state: &Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    session_id: &str,
    query: &ReferenceChatReadQuery,
    registry_required: bool,
) -> Result<ReferenceChatRead, Refusal> {
    reference_chat_read_context_with(state, headers, session_id, query, registry_required, true)
        .await
}

/// [reference_chat_read_context], optionally without requiring the session to still be live: a
/// staged file of an exited session must stay releasable, and its registry key already ties it
/// to its own target.
pub async fn reference_chat_read_context_with(
    state: &Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    session_id: &str,
    query: &ReferenceChatReadQuery,
    registry_required: bool,
    require_live: bool,
) -> Result<ReferenceChatRead, Refusal> {
    let device = authenticate_machine_request_async(state, headers)
        .await
        .map_err(|response| *response)?;
    if let Some(named) = query
        .backend_session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if named != session_id {
            return Err(reference_chat_error(
                ScopeErrorCode::Forbidden,
                "the query names a different backend session than the route",
            )
            .into());
        }
    }
    let target = reference_chat_target(
        session_id,
        query.host_id.as_deref(),
        query.owner_id.as_deref(),
        query.epoch.as_deref(),
        query.provider_session_id.as_deref(),
        state.reference_owner_id.as_str(),
        state
            .daemon_epoch
            .load(std::sync::atomic::Ordering::Acquire),
    )
    .map_err(|error| reference_chat_refusal(&error))?;
    reference_chat_ensure_visible(state, &device, session_id)
        .await
        .map_err(|error| reference_chat_refusal(&error))?;
    if require_live {
        reference_chat_ensure_live(state, session_id)
            .await
            .map_err(|error| reference_chat_refusal(&error))?;
    } else if !crate::agent_transcript::is_valid_session_id(session_id) {
        return Err(reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the session id is not a session id",
        )
        .into());
    }
    let registry_id = query
        .registry_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if registry_required && registry_id.is_none() {
        return Err(reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the request names no registry id for this pane",
        )
        .into());
    }
    let identity = reference_chat_identity(state, &target, registry_id).await;
    Ok(ReferenceChatRead {
        device,
        target,
        identity,
    })
}

/// The authenticated target of one mutation, from the frozen envelope.
pub async fn reference_chat_mutation_context<P>(
    state: &Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    session_id: &str,
    body: &ReferenceChatMutation<P>,
) -> Result<(DeviceInfo, reference_types::ReferenceTargetRef), Refusal> {
    let (device, target) =
        reference_chat_mutation_identity(state, headers, session_id, body).await?;
    reference_chat_ensure_live(state, session_id)
        .await
        .map_err(|error| reference_chat_refusal(&error))?;
    reference_chat_ensure_provider(state, &target)
        .map_err(|error| reference_chat_refusal(&error))?;
    Ok((device, target))
}

/// [`reference_chat_mutation_context`] without the checks that need a running pane, for what a
/// person may still do with a pane that has exited: read and discard its queued messages.
pub async fn reference_chat_mutation_identity<P>(
    state: &Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    session_id: &str,
    body: &ReferenceChatMutation<P>,
) -> Result<(DeviceInfo, reference_types::ReferenceTargetRef), Refusal> {
    let device = authenticate_machine_request_async(state, headers)
        .await
        .map_err(|response| *response)?;
    if body.request_id.trim().is_empty() {
        return Err(reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "a mutation names no request id",
        )
        .into());
    }
    let named = body.target.as_ref().ok_or_else(|| {
        reference_chat_error(ScopeErrorCode::InvalidRequest, "a mutation names no target")
    })?;
    if named.backend_session_id != session_id {
        return Err(reference_chat_error(
            ScopeErrorCode::Forbidden,
            "the mutation target names a different backend session than the route",
        )
        .into());
    }
    let named_epoch = named.epoch.0.to_string();
    let target = reference_chat_target(
        session_id,
        Some(named.host_id.as_str()),
        Some(named.owner_id.as_str()),
        Some(named_epoch.as_str()),
        body.provider_session_id.as_deref(),
        state.reference_owner_id.as_str(),
        state
            .daemon_epoch
            .load(std::sync::atomic::Ordering::Acquire),
    )
    .map_err(|error| reference_chat_refusal(&error))?;
    reference_chat_ensure_visible(state, &device, session_id)
        .await
        .map_err(|error| reference_chat_refusal(&error))?;
    Ok((device, target))
}

/// An explicit conversation identity cannot address a newer conversation in the same pane.
pub fn reference_chat_ensure_provider(
    state: &RemoteGatewayState,
    target: &reference_types::ReferenceTargetRef,
) -> Result<(), ScopeError> {
    if let (Some(named), Some(current)) = (
        target.provider_session_id.as_deref(),
        state.machine_services.as_ref().and_then(|services| {
            services
                .sessions
                .session_provider_session(&target.target.backend_session_id)
        }),
    ) {
        if named != current.id {
            return Err(reference_chat_scope(
                ScopeErrorCode::TargetExpired,
                "the pane's provider session changed; re-read its session rows",
            ));
        }
    }
    Ok(())
}

/// The reauthorization a mutation re-runs before every write it dispatches.
///
/// A token revoked mid-flight must stop the transaction; this authorizer is what input.rs asks
/// before the first byte and again before the Enter, validating asynchronously so Tokio workers
/// never block on auth persistence metadata.
pub fn reference_chat_authorize(
    state: &Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    target: &reference_types::ReferenceTargetRef,
) -> Arc<dyn reference_input::ReferenceAuthorizer> {
    let token = extract_token(headers);
    let auth = Arc::clone(&state.auth_manager);
    let state = Arc::clone(state);
    let target = target.clone();
    // Captured now: the submit and answer transactions run on spawned tasks the scope does not reach.
    let desktop_trusted = DESKTOP_REFERENCE_TRUST.try_with(|_| ()).is_ok();
    Arc::new(reference_input::AsyncReferenceAuthorizer(move || {
        let token = token.clone();
        let auth = Arc::clone(&auth);
        let state = Arc::clone(&state);
        let target = target.clone();
        async move {
            if desktop_trusted {
                return reference_chat_ensure_provider(&state, &target);
            }
            let token = token.ok_or_else(|| {
                reference_chat_scope(ScopeErrorCode::Unauthorized, "the caller's token is gone")
            })?;
            let device = auth.validate_token_async(&token).await.map_err(|_| {
                reference_chat_scope(
                    ScopeErrorCode::Unauthorized,
                    "the caller's device is no longer authorized",
                )
            })?;
            if device.permission != DevicePermission::Control {
                return Err(reference_chat_scope(
                    ScopeErrorCode::Forbidden,
                    "the caller's device may no longer control this machine",
                ));
            }
            reference_chat_ensure_granted(&state, &device, &target.target.backend_session_id)
                .await?;
            reference_chat_ensure_provider(&state, &target)
        }
    }))
}

/// This host's transcript root, as the history reader resolves stores against.
pub fn reference_chat_history_home(state: &Arc<RemoteGatewayState>) -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(home) = state.agent_history_home.read().clone() {
        return Some(home);
    }
    let _ = state;
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// The other live sessions that may share this pane's cwd.
pub async fn reference_chat_siblings(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> Vec<reference_history::ReferenceHistorySibling> {
    let others: Vec<String> = state
        .session_backend
        .list_sessions()
        .await
        .into_iter()
        .filter(|other| other != session_id)
        .collect();
    futures_util::stream::iter(others)
        .map(|other| async move {
            let cwd = state
                .session_backend
                .describe_session(&other)
                .await
                .ok()
                .and_then(|details| details.worktree_path)
                .map(|path| path.to_string_lossy().into_owned());
            reference_history::ReferenceHistorySibling {
                session_id: other,
                cwd,
            }
        })
        .buffered(8)
        .collect()
        .await
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RemoteSessionsStoreStamp {
    len: u64,
    mtime: Option<std::time::SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl RemoteSessionsStoreStamp {
    fn of(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            len: meta.len(),
            mtime: meta.modified().ok(),
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
        }
    }
}

struct CachedRemoteSessionsStore {
    stamp: Option<RemoteSessionsStoreStamp>,
    session_ids: Arc<std::collections::HashSet<String>>,
}

const REMOTE_SESSIONS_STORE_CACHE_MAX_PATHS: usize = 64;

fn parse_remote_session_ids(store_json: &str) -> std::collections::HashSet<String> {
    serde_json::from_str::<serde_json::Value>(store_json)
        .ok()
        .and_then(|parsed| {
            parsed.get("remoteSessions")?.as_array().map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        row.pointer("/descriptor/backendSessionId")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned)
                    })
                    .collect()
            })
        })
        .unwrap_or_default()
}

pub(crate) fn remote_sessions_store_ids_cached(
    store: &Path,
) -> Arc<std::collections::HashSet<String>> {
    static CACHE: std::sync::OnceLock<
        parking_lot::Mutex<std::collections::HashMap<PathBuf, CachedRemoteSessionsStore>>,
    > = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| parking_lot::Mutex::new(std::collections::HashMap::new()));
    let stamp = std::fs::metadata(store)
        .ok()
        .map(|meta| RemoteSessionsStoreStamp::of(&meta));
    {
        let guard = cache.lock();
        if let Some(entry) = guard.get(store) {
            if entry.stamp == stamp {
                return Arc::clone(&entry.session_ids);
            }
        }
    }
    let ids = if stamp.is_some() {
        match std::fs::read_to_string(store) {
            Ok(raw) => Arc::new(parse_remote_session_ids(&raw)),
            Err(_) => Arc::new(std::collections::HashSet::new()),
        }
    } else {
        Arc::new(std::collections::HashSet::new())
    };
    let mut guard = cache.lock();
    if guard.len() >= REMOTE_SESSIONS_STORE_CACHE_MAX_PATHS && !guard.contains_key(store) {
        guard.clear();
    }
    guard.insert(
        store.to_path_buf(),
        CachedRemoteSessionsStore {
            stamp,
            session_ids: Arc::clone(&ids),
        },
    );
    ids
}

/// Does this session run on another host?
///
/// A remote session's store entry carries its own host; this gateway must not read, guess or
/// substitute a local file for it. Membership in the store is the answer: whether a transcript
/// location can be derived from the record (it cannot for a Windows host's project path) is a
/// separate question, and answering "local" for such a record staged its files on this disk.
pub async fn reference_chat_session_is_remote(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> bool {
    let Some(services) = state.machine_services.clone() else {
        return false;
    };
    let store = services.sessions.remote_sessions_store_path().to_path_buf();
    let Ok(ids) = ferryx_foundation::blocking::run_blocking(move || {
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(remote_sessions_store_ids_cached(&store))
    })
    .await
    else {
        return false;
    };
    ids.contains(session_id)
}

/// The cursor a read names, or the refusal that keeps a cursor from being re-anchored.
pub fn reference_chat_cursor(
    query: &ReferenceChatReadQuery,
) -> Result<Option<reference_types::ReferenceHistoryCursor>, ScopeError> {
    let Some(offset) = query.cursor else {
        return Ok(None);
    };
    let stream_id = query
        .cursor_stream
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            reference_chat_scope(
                ScopeErrorCode::InvalidRequest,
                "a cursor must name the stream it was minted against",
            )
        })?;
    Ok(Some(reference_types::ReferenceHistoryCursor {
        stream_id: stream_id.to_string(),
        offset,
    }))
}

/// The pane's screen, rebuilt from the authenticated backend's own segmented history.
///
/// Never throttled: every read that follows a keystroke this gateway typed, or decides whether
/// to type, goes through here. Only the polling routes use [`reference_chat_poll_screen`].
pub async fn reference_chat_snapshot_screen(
    state: &Arc<RemoteGatewayState>,
    target: &reference_types::ReferenceTargetRef,
) -> Result<reference_types::ReferenceScreenSnapshot, ScopeError> {
    let backend = state.session_backend.as_ref();
    let session_id = target.target.backend_session_id.as_str();
    reference_chat_screen_result(state.reference_screens.read(backend, session_id).await)
}

/// [`reference_chat_snapshot_screen`] for a route that only polls the screen (GET screen, GET
/// prompt, the agent-control List and Read ops). For a legacy-owned session it may return the
/// memo for up to `WHOLE_HISTORY_THROTTLE`; nothing that writes input may read through it.
pub async fn reference_chat_poll_screen(
    state: &Arc<RemoteGatewayState>,
    target: &reference_types::ReferenceTargetRef,
) -> Result<reference_types::ReferenceScreenSnapshot, ScopeError> {
    let backend = state.session_backend.as_ref();
    let session_id = target.target.backend_session_id.as_str();
    reference_chat_screen_result(
        state
            .reference_screens
            .read_passive(backend, session_id)
            .await,
    )
}

pub fn reference_chat_screen_result(
    read: Result<
        reference_types::ReferenceScreenSnapshot,
        reference_screen_cache::ReferenceScreenReadError,
    >,
) -> Result<reference_types::ReferenceScreenSnapshot, ScopeError> {
    use reference_screen_cache::ReferenceScreenReadError;
    read.map_err(|error| match error {
        ReferenceScreenReadError::Describe(message) => {
            reference_chat_scope(ScopeErrorCode::NotFound, message)
        }
        ReferenceScreenReadError::Attach(message) => {
            reference_chat_scope(ScopeErrorCode::Timeout, message)
        }
        ReferenceScreenReadError::Replay(message) => {
            reference_chat_scope(ScopeErrorCode::Unsupported, message)
        }
    })
}

/// The original session's own record for the prompt detectors.
pub async fn reference_chat_prompt_session(
    state: &Arc<RemoteGatewayState>,
    identity: &reference_history::ReferenceHistoryIdentity,
) -> ReferenceChatPromptSession {
    let agent_status =
        reference_chat_agent_status(state, &identity.target.target.backend_session_id);
    ReferenceChatPromptSession {
        jsonl: reference_chat_session_jsonl(state, identity).await,
        agent_status,
        permissions: state
            .agent_events
            .permissions(&identity.target.target.backend_session_id),
    }
}

/// The pane's status in herdr's vocabulary, read from the agent's own report.
///
/// herdr reads an OmO form on a pane it names `claude`, or names nothing at all, only while the
/// pane is `blocked` (`omo_form_is_trusted`); the form's own text is never enough. The session
/// service's activity word is a different vocabulary - it reports a provider `blocked` or `waiting`
/// as `waiting` - so handing that word to the detector leaves a pane the program itself says is
/// waiting on the user looking exactly like one that is not, and the phone's first answer to a real
/// form is refused as unrecorded with nothing typed.
///
/// Only the program's own report is evidence. `agent_control_report` carries the state beside the
/// origin that produced it, so a frame this host raised itself - a process release, a sighting, a
/// manual reset - is never turned into a wait, however it spells its state. A pane with no provider
/// report says nothing, and the detector then needs the session's own ask to read the form.
pub fn reference_chat_agent_status(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> Option<String> {
    let report = state
        .machine_services
        .as_ref()?
        .sessions
        .agent_control_report(session_id)?;
    if !report.self_reported {
        return None;
    }
    ferryx_core::protocol_kernels::AgentStateWord::parse(&report.state)
        .map(|word| word.as_str().to_string())
}

/// [reference_chat_prompt_session] for a detector about to read `screen` for `agent`.
///
/// Only the OmO arm reads the session file, and only when the screen carries its form marker
/// (`omo_card`), so the tail is read under that same condition and skipped otherwise.
pub async fn reference_chat_prompt_session_for_screen(
    state: &Arc<RemoteGatewayState>,
    identity: &reference_history::ReferenceHistoryIdentity,
    agent: &str,
    screen: &str,
) -> ReferenceChatPromptSession {
    use crate::remote::reference_chat::prompt_omo::{omo_form_on_screen, omo_reads_forms};
    if omo_reads_forms(agent) && omo_form_on_screen(screen) {
        return reference_chat_prompt_session(state, identity).await;
    }
    let agent_status =
        reference_chat_agent_status(state, &identity.target.target.backend_session_id);
    ReferenceChatPromptSession {
        jsonl: None,
        agent_status,
        permissions: state
            .agent_events
            .permissions(&identity.target.target.backend_session_id),
    }
}

/// The tail of the original session file, when this host holds one for the target.
pub async fn reference_chat_session_jsonl(
    state: &Arc<RemoteGatewayState>,
    identity: &reference_history::ReferenceHistoryIdentity,
) -> Option<String> {
    reference_chat_session_jsonl_with_resolver(
        state,
        identity,
        reference_history::resolve_reference_history_stream,
    )
    .await
}

pub async fn reference_chat_session_jsonl_with_resolver<F>(
    state: &Arc<RemoteGatewayState>,
    identity: &reference_history::ReferenceHistoryIdentity,
    resolver: F,
) -> Option<String>
where
    F: FnOnce(
            &Path,
            &reference_history::ReferenceHistoryIdentity,
            &[reference_history::ReferenceHistorySibling],
        ) -> Result<reference_history::ReferenceHistoryStream, ScopeError>
        + Send
        + 'static,
{
    // A remote session's store is on its own host: no local cwd or backend-id fallback may stand
    // in for it, or the prompt detectors plan from an unrelated session's records.
    if reference_chat_session_is_remote(state, &identity.target.target.backend_session_id).await {
        return None;
    }
    let home = reference_chat_history_home(state)?;
    let siblings = reference_chat_siblings(state, &identity.target.target.backend_session_id).await;
    let stream = reference_chat_resolve_history(home, identity.clone(), siblings, resolver)
        .await
        .ok()?;
    let path = stream.file_path()?.to_path_buf();
    // Only the tail is read: the store has no size bound, and the prompt detectors need its end.
    let bounded = ferryx_foundation::blocking::run_blocking(move || {
        reference_history::read_reference_history_tail_file(
            &path,
            REFERENCE_PROMPT_SESSION_MAX_BYTES,
        )
        .map_err(|error| ferryx_foundation::ipc_error::IpcError::internal(error.to_string()))
    })
    .await
    .ok()?;
    // Lossy on purpose: the window may start mid-character, and the partial first record is not
    // a record the detectors may match anyway.
    Some(String::from_utf8_lossy(&bounded).into_owned())
}

pub async fn reference_chat_resolve_history<F>(
    home: PathBuf,
    identity: reference_history::ReferenceHistoryIdentity,
    siblings: Vec<reference_history::ReferenceHistorySibling>,
    resolver: F,
) -> Result<reference_history::ReferenceHistoryStream, ScopeError>
where
    F: FnOnce(
            &Path,
            &reference_history::ReferenceHistoryIdentity,
            &[reference_history::ReferenceHistorySibling],
        ) -> Result<reference_history::ReferenceHistoryStream, ScopeError>
        + Send
        + 'static,
{
    // Keep resolver refusals as data: only a failed blocking task becomes an internal error.
    ferryx_foundation::blocking::run_blocking(move || Ok(resolver(&home, &identity, &siblings)))
        .await
        .map_err(|error| {
            reference_chat_scope(ScopeErrorCode::InventoryIncomplete, error.to_string())
        })?
}

/// What this route's own screen read says about a prompt the pane may be holding.
///
/// A request that names no registry id has no detector to run (the mobile client omits it when
/// the pane's agent is unknown), so the stale-prompt guard does not apply and the read is
/// [Clear]. Otherwise a screen read that failed, and a screen that is gapped, truncated or empty,
/// are [Unknown], so the submit guard refuses rather than typing into a menu it could not rule
/// out.
///
/// [Clear]: reference_input::ReferencePromptProbe::Clear
/// [Unknown]: reference_input::ReferencePromptProbe::Unknown
pub async fn reference_chat_blocked_prompt(
    state: &Arc<RemoteGatewayState>,
    target: &reference_types::ReferenceTargetRef,
    registry_id: Option<&str>,
) -> reference_input::ReferencePromptProbe {
    use reference_input::ReferencePromptProbe;
    let Some(agent) = registry_id.map(str::trim).filter(|value| !value.is_empty()) else {
        return ReferencePromptProbe::Clear;
    };
    // No detector runs for this agent, so no screen could ever hold a prompt this guard detects.
    if reference_prompts::ReferencePromptFamily::of_agent(agent).is_none() {
        return ReferencePromptProbe::Clear;
    }
    let snapshot = match reference_chat_snapshot_screen(state, target).await {
        Ok(snapshot) => snapshot,
        Err(error) => return ReferencePromptProbe::Unknown(error.message),
    };
    if !snapshot.is_answerable() {
        return ReferencePromptProbe::Unknown(format!(
            "the screen is not readable whole (gap {}, truncated {}, empty {})",
            snapshot.gap,
            snapshot.truncated,
            snapshot.text.is_empty()
        ));
    }
    let identity = reference_chat_identity(state, target, Some(agent)).await;
    let session =
        reference_chat_prompt_session_for_screen(state, &identity, agent, &snapshot.text).await;
    match reference_prompts::reference_open_prompt(agent, &snapshot.text, &session.borrow()) {
        Some(reference_prompts::ReferenceOpenPrompt::Card(prompt)) => {
            ReferencePromptProbe::Blocked(prompt.id)
        }
        Some(reference_prompts::ReferenceOpenPrompt::Unreadable(_)) => {
            ReferencePromptProbe::Unknown(
                "a dialog is open that only the terminal can answer".to_string(),
            )
        }
        None => ReferencePromptProbe::Clear,
    }
}

/// The response one ordered input transaction produces.
///
/// The result envelope is the frozen ScopeResult: an accepted write is Accepted (the writer took
/// the bytes — never providerRead), a refusal that typed nothing is a typed failure, and an
/// undetermined outcome is OPERATION_OUTCOME_UNKNOWN, held rather than replayed.
pub fn reference_chat_input_response(
    request_id: &str,
    outcome: reference_input::ReferenceInputOutcome,
) -> Response {
    match outcome {
        reference_input::ReferenceInputOutcome::Accepted { receipt } => {
            reference_chat_result_ok(request_id, serde_json::json!({ "receipt": receipt }))
        }
        reference_input::ReferenceInputOutcome::NotTyped { error } => {
            reference_chat_result_failure(request_id, &error)
        }
        reference_input::ReferenceInputOutcome::OutcomeUnknown { message, .. } => {
            reference_chat_result_failure(
                request_id,
                &ScopeError {
                    code: ScopeErrorCode::OperationOutcomeUnknown,
                    message,
                    retryable: false,
                    details: serde_json::Value::Null,
                },
            )
        }
    }
}

/// The response for an input transaction run on its own task.
///
/// A task that did not finish (it panicked) may have typed part of its input, so its outcome is
/// unknown, never a refusal that typed nothing.
pub fn reference_chat_transaction_response(
    request_id: &str,
    joined: Result<reference_input::ReferenceInputOutcome, tokio::task::JoinError>,
) -> Response {
    match joined {
        Ok(outcome) => reference_chat_input_response(request_id, outcome),
        Err(error) => reference_chat_result_failure(
            request_id,
            &reference_chat_scope(
                ScopeErrorCode::OperationOutcomeUnknown,
                format!("the input transaction did not finish; its outcome is unknown: {error}"),
            ),
        ),
    }
}

/// The staged-file registry key: this target's own file, never another pane's.
pub fn reference_chat_staged_key(
    target: &reference_types::ReferenceTargetRef,
    attachment_id: &str,
) -> String {
    format!(
        "{}\u{1f}{attachment_id}",
        reference_types::reference_draft_key(target)
    )
}

/// Drop the staged files nothing has referenced for the frozen TTL, and their directories.
///
/// The registry is process-local, so the pane's own staging root is swept by mtime as well:
/// directories a previous gateway process staged are removed once they outlive the TTL.
/// Every staging base recorded in the gateway's ledger is swept too, so a directory the pane has
/// left (or that only a previous process staged into) is not kept forever.
pub async fn reference_chat_prune_staged(
    runtime: &ReferenceChatRuntime,
    worktree: &Path,
    ledger: Option<PathBuf>,
) {
    let _sweep = runtime.staging_sweep.write().await;
    let now = reference_input::SystemReferenceClock.now_ms();
    let ttl = reference_files::reference_unreferenced_ttl_ms();
    let mut expired = Vec::new();
    {
        let mut staged = runtime.staged.lock();
        staged.retain(|_, entry| {
            let stale = now.saturating_sub(entry.staged_at_ms) > ttl;
            if stale && !entry.pending {
                expired.push(entry.dir.clone());
            }
            !stale
        });
    }
    let base = reference_files::reference_staging_base_dir(worktree);
    let _ = ferryx_foundation::blocking::run_blocking(move || {
        for dir in expired {
            if !dir
                .join(reference_files::REFERENCE_STAGING_HELD_MARKER)
                .exists()
            {
                let _ = reference_files::reference_cancel_staged_file(&dir);
            }
        }
        reference_files::reference_prune_staging_root(&base, ttl);
        if let Some(ledger) = ledger {
            reference_files::reference_prune_recorded_staging_bases(&ledger, ttl);
        }
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(())
    })
    .await;
}

/// The gateway's staging-base ledger, in its owner-private data directory (none when the gateway
/// keeps no state on disk).
pub fn reference_chat_staging_ledger(state: &RemoteGatewayState) -> Option<PathBuf> {
    state
        .identity_dir
        .as_ref()
        .map(|dir| dir.join(reference_files::REFERENCE_STAGING_LEDGER_NAME))
}

/// Sweep every recorded staging base once, off the async runtime: run when a gateway starts, so
/// the leftovers of an earlier process are removed even if nothing is ever staged again.
pub fn reference_chat_sweep_recorded_staging(state: &RemoteGatewayState) {
    let Some(ledger) = reference_chat_staging_ledger(state) else {
        return;
    };
    ferryx_foundation::task::spawn(ferryx_foundation::blocking::run_blocking(move || {
        reference_files::reference_prune_recorded_staging_bases(
            &ledger,
            reference_files::reference_unreferenced_ttl_ms(),
        );
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(())
    }));
}

/// Read one bounded mutation envelope off the wire, after authentication.
pub async fn reference_chat_mutation_body<P: serde::de::DeserializeOwned>(
    request: axum::extract::Request,
    state: &Arc<RemoteGatewayState>,
) -> Result<(HeaderMap, P), Refusal> {
    let (parts, body) = request.into_parts();
    let headers = parts.headers;
    authenticate_machine_request_async(state, &headers)
        .await
        .map_err(|response| *response)?;
    let bytes = axum::body::to_bytes(body, REFERENCE_CHAT_MUTATION_MAX_BYTES)
        .await
        .map_err(|_| {
            reference_chat_error(
                ScopeErrorCode::PayloadTooLarge,
                "the mutation envelope is larger than one mutation may carry",
            )
        })?;
    let parsed = serde_json::from_slice::<P>(&bytes).map_err(|error| {
        reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            format!("the mutation envelope is not readable: {error}"),
        )
    })?;
    Ok((headers, parsed))
}

// ---------------------------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------------------------

/// A session whose live owner is a paired daemon. That owner emits its own history frame.
pub fn reference_chat_session_has_paired_owner(
    state: &RemoteGatewayState,
    session_id: &str,
) -> bool {
    state
        .machine_services
        .as_ref()
        .is_some_and(|services| services.sessions.has_legacy_peer_for_session(session_id))
}

/// Register or refresh the owning-host watch for a resolved stream.
///
/// Called from the route after resolve, not from the history reader. A later delta read on this
/// same function refreshes the TTL too. A sibling route that resolves its own stream should call
/// this helper after that resolve; the reader does not need a hook.
pub async fn reference_chat_note_history_watch(
    state: &Arc<RemoteGatewayState>,
    target: &reference_types::ReferenceTargetRef,
    stream: &reference_history::ReferenceHistoryStream,
) {
    let paired = reference_chat_session_has_paired_owner(state, &target.target.backend_session_id);
    let admit = reference_watch::admit_reference_history_watch(
        target,
        &reference_files::reference_host_id(),
        &state.reference_owner_id,
        paired,
    );
    let paths = if admit == reference_watch::HistoryWatchAdmit::Local {
        reference_watch::reference_history_watch_paths(stream)
    } else {
        Vec::new()
    };
    state
        .history_watch
        .note_read(admit, target.clone(), paths)
        .await;
}

#[cfg(test)]
mod remote_sessions_store_cache_tests {
    use super::*;

    #[test]
    fn remote_sessions_store_ids_cached_tracks_missing_create_update_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("remote-sessions.json");

        // Missing store returns an empty set and caches the missing stamp.
        let missing = remote_sessions_store_ids_cached(&store);
        assert!(missing.is_empty());

        // Creating the store invalidates the missing stamp and parses session IDs.
        std::fs::write(
            &store,
            r#"{"remoteSessions":[{"descriptor":{"backendSessionId":"rem-1"}}]}"#,
        )
        .unwrap();
        let first = remote_sessions_store_ids_cached(&store);
        assert!(first.contains("rem-1"));
        assert!(!first.contains("rem-2"));

        // Second read with unchanged file returns the exact same cached Arc.
        let cached = remote_sessions_store_ids_cached(&store);
        assert!(Arc::ptr_eq(&first, &cached));

        // Updating the file invalidates the cache (length and/or mtime changes).
        std::fs::write(
            &store,
            r#"{"remoteSessions":[{"descriptor":{"backendSessionId":"rem-1"}},{"descriptor":{"backendSessionId":"rem-2"}}]}"#,
        )
        .unwrap();
        let updated = remote_sessions_store_ids_cached(&store);
        assert!(!Arc::ptr_eq(&first, &updated));
        assert!(updated.contains("rem-1"));
        assert!(updated.contains("rem-2"));

        // Deleting the file invalidates the cache back to empty.
        std::fs::remove_file(&store).unwrap();
        let deleted = remote_sessions_store_ids_cached(&store);
        assert!(deleted.is_empty());
    }
}
