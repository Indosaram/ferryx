//! The desktop chat lens over one pane. The daemon owns the panes and the reference-chat input
//! queue. Reads reuse its connection; mutations use an independent one and need no network listener.

use std::sync::Arc;

use ferryx_daemon_client::daemon::client::{
    delivery_outcome_unknown, local_daemon_too_old_for_chat, DaemonClient, DaemonLifecycle,
};
use ferryx_daemon_client::daemon::protocol::{
    DaemonRequest, DaemonResponse, DaemonSessionDetails, DesktopReferenceChatIdentity,
    DesktopReferenceChatKind, DesktopReferenceChatReply, DesktopReferenceChatRequest,
    ReferenceChatFileOp, DESKTOP_REFERENCE_CHAT_V2_CAPABILITY,
};
use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_foundation::scoped_contracts::ScopeErrorCode;
use ferryx_remote_core::auth::canonical_identity_dir;
use ferryx_terminal_runtime::paired_runtime::Runtime as PairedRuntime;

use crate::reference_chat::files as reference_files;
use crate::reference_chat::types::{
    ReferenceFileReceipt, ReferenceFileStagePayload, REFERENCE_SEND_QUEUE_V1,
};

pub use ferryx_daemon_client::daemon::protocol::DesktopChatFileReply;

pub fn daemon_failure(response: DaemonResponse) -> IpcError {
    match response {
        DaemonResponse::Error {
            message,
            code: Some(code),
            details,
        } => {
            let error = IpcError::new(IpcErrorCode::from_code_str(&code), message);
            match details {
                Some(details) => error.with_details(details),
                None => error,
            }
        }
        DaemonResponse::Error { message, .. } => IpcError::internal(message),
        _ => IpcError::internal("Unexpected daemon reference-chat response"),
    }
}

pub fn identity_from(response: DaemonResponse) -> Result<DesktopReferenceChatIdentity, IpcError> {
    match response {
        DaemonResponse::ReferenceChatIdentityOk { identity } => Ok(identity),
        other => Err(daemon_failure(other)),
    }
}

pub fn reply_from(response: DaemonResponse) -> Result<DesktopReferenceChatReply, IpcError> {
    match response {
        DaemonResponse::ReferenceChatOk { reply } => Ok(reply),
        other => Err(daemon_failure(other)),
    }
}

pub async fn desktop_reference_chat_identity<L: DaemonLifecycle>(
    daemon: &DaemonClient<L>,
) -> Result<DesktopReferenceChatIdentity, IpcError> {
    identity_from(
        daemon
            .send_request_one_shot(DaemonRequest::ReferenceChatIdentity)
            .await?,
    )
}

pub fn desktop_reference_chat_requires_v2(kind: DesktopReferenceChatKind) -> bool {
    matches!(
        kind,
        DesktopReferenceChatKind::Control
            | DesktopReferenceChatKind::ResolvePrompt
            | DesktopReferenceChatKind::Payload
            | DesktopReferenceChatKind::Image
            | DesktopReferenceChatKind::WorkspaceFiles
    )
}

/// Refuses a V2 request on a daemon that says it does not serve V2. A daemon that could not be
/// asked is an outage, so its own error is returned instead.
pub async fn require_daemon_support<L: DaemonLifecycle>(
    daemon: &DaemonClient<L>,
    kind: DesktopReferenceChatKind,
) -> Result<(), IpcError> {
    if desktop_reference_chat_requires_v2(kind)
        && !daemon
            .supports_capability(DESKTOP_REFERENCE_CHAT_V2_CAPABILITY)
            .await?
    {
        return Err(local_daemon_too_old_for_chat());
    }
    // A daemon an earlier build left running has no queue route.
    if kind == DesktopReferenceChatKind::Queue
        && !daemon.supports_capability(REFERENCE_SEND_QUEUE_V1).await?
    {
        return Err(local_daemon_too_old_for_chat());
    }
    Ok(())
}

pub async fn desktop_reference_chat<L: DaemonLifecycle>(
    daemon: &DaemonClient<L>,
    request: DesktopReferenceChatRequest,
) -> Result<DesktopReferenceChatReply, IpcError> {
    let is_read = request.kind.is_read();
    let paired = PairedRuntime::owns(request.target.target.backend_session_id.as_str());
    require_daemon_support(daemon, request.kind).await?;
    let daemon_request = DaemonRequest::ReferenceChat { request };
    let response = if paired {
        daemon.send_pane_chat_forward(daemon_request).await?
    } else if is_read {
        daemon.send_request(daemon_request).await?
    } else {
        daemon.send_request_one_shot(daemon_request).await?
    };
    reply_from(response)
}

/// A refusal in the file routes' own `{ error: { code, message, retryable, details } }` shape.
///
/// `details` is carried when the refusal has them (a daemon's structured error, a forwarded
/// owner's cause), so a local refusal and a forwarded one reach the GUI in one wire shape.
fn file_failure(
    status: u16,
    code: &str,
    message: impl Into<String>,
    details: Option<serde_json::Value>,
) -> DesktopChatFileReply {
    let message: String = message.into();
    let mut error = serde_json::json!({ "code": code, "message": message, "retryable": false });
    if let Some(details) = details {
        error["details"] = details;
    }
    DesktopChatFileReply {
        status,
        body: serde_json::json!({ "error": error }),
    }
}

/// A daemon answer that is not the one a file command asked for, with its code and details.
fn daemon_file_refusal(response: DaemonResponse) -> DesktopChatFileReply {
    match response {
        DaemonResponse::Error {
            message,
            code,
            details,
        } => file_failure(
            409,
            code.as_deref().unwrap_or("UNSUPPORTED"),
            message,
            details,
        ),
        other => file_failure(
            500,
            "INTERNAL_ERROR",
            format!("unexpected daemon response: {other:?}"),
            None,
        ),
    }
}

/// The daemon was not reached, or its answer was lost.
///
/// A forwarded file that may already have been delivered is an unknown outcome and is never sent
/// again: the owner may hold the staged bytes. Anything else is an outage of this computer's
/// daemon.
fn daemon_transport_refusal(error: IpcError) -> DesktopChatFileReply {
    // This computer's daemon predates the forward and was never sent it: a named refusal the
    // pane words from `details.cause`, not an outage.
    if error.code == IpcErrorCode::DaemonUpgradeRequired {
        return file_failure(409, "UNSUPPORTED", error.message, error.details);
    }
    let ambiguous = delivery_outcome_unknown(&error);
    let message = format!("the daemon that owns this pane did not answer: {error}");
    match ambiguous {
        true => file_failure(409, "OPERATION_OUTCOME_UNKNOWN", message, error.details),
        false => file_failure(503, "HOST_UNAVAILABLE", message, error.details),
    }
}

/// Routes one chat file operation through the daemon.
///
/// A `daemon-session:` proxy pane always goes through `send_pane_chat_forward` (`paneChatForwardV1`)
/// so its bytes are staged on the paired host that owns the session and never fall back locally.
/// A local pane goes through `DaemonRequest::ReferenceChatFile` whenever the daemon advertises
/// `desktopReferenceChatV2`, populating/removing the daemon's own `reference_chat_runtime().staged`
/// map so subsequent submits find the staged mention; an older daemon without that capability
/// returns `None` to fall back gracefully to local disk handling. A daemon that could not be asked
/// is refused as an outage: a file staged here would be missing from its map at submit.
async fn forwarded_file<L: DaemonLifecycle>(
    daemon: &Arc<DaemonClient<L>>,
    session_id: &str,
    op: ReferenceChatFileOp,
) -> Option<DesktopChatFileReply> {
    let request = DaemonRequest::ReferenceChatFile {
        session_id: session_id.to_string(),
        op,
    };
    if PairedRuntime::owns(session_id) {
        return forwarded_reply(daemon.send_pane_chat_forward(request).await);
    }
    match daemon
        .supports_capability(DESKTOP_REFERENCE_CHAT_V2_CAPABILITY)
        .await
    {
        Ok(true) => forwarded_reply(daemon.send_request_one_shot(request).await),
        Ok(false) => None,
        Err(error) => Some(daemon_transport_refusal(error)),
    }
}

fn forwarded_reply(response: Result<DaemonResponse, IpcError>) -> Option<DesktopChatFileReply> {
    match response {
        Ok(DaemonResponse::ReferenceChatFileOk { reply }) => reply,
        Ok(other) => Some(daemon_file_refusal(other)),
        Err(error) => Some(daemon_transport_refusal(error)),
    }
}

/// The HTTP status and wire code a staging refusal reports, in the route's own vocabulary.
fn file_refusal(code: ScopeErrorCode) -> (u16, &'static str) {
    use ScopeErrorCode as Code;
    match code {
        Code::InvalidRequest => (400, "INVALID_REQUEST"),
        Code::Unauthorized => (401, "UNAUTHORIZED"),
        Code::Forbidden => (403, "FORBIDDEN"),
        Code::NotFound => (404, "NOT_FOUND"),
        Code::TargetExpired => (410, "TARGET_EXPIRED"),
        Code::PayloadTooLarge => (413, "PAYLOAD_TOO_LARGE"),
        Code::ControlConflict | Code::RequestConflict | Code::OperationOutcomeUnknown => {
            (409, "CONTROL_CONFLICT")
        }
        Code::InventoryIncomplete => (503, "INVENTORY_INCOMPLETE"),
        Code::Timeout => (504, "TIMEOUT"),
        Code::CaptureUnsupported => (422, "CAPTURE_UNSUPPORTED"),
        Code::Unsupported | Code::ProviderOwned => (422, "UNSUPPORTED"),
    }
}

/// The directory a described pane stages into, or the refusal that pane earns.
///
/// Pure so the paired-host rule is testable without a live daemon: it is the one decision here
/// that can put bytes on the wrong computer. A proxy pane's file is forwarded to the host that
/// owns its session before this runs (`forwarded_file`), so this refusal is the safety net for a
/// pane the daemon could not forward: its `cwd` names a directory that exists on THAT machine,
/// and writing here would stage the bytes on the wrong computer under a mention the pane's agent
/// could never open.
fn pane_directory(
    session: &DaemonSessionDetails,
) -> Result<std::path::PathBuf, DesktopChatFileReply> {
    let paired = session.is_paired_proxy_actor()
        || session
            .workspace_id
            .as_deref()
            .is_some_and(|workspace| workspace.starts_with("daemon:"));
    if paired {
        return Err(file_failure(
            422,
            "UNSUPPORTED",
            "this pane lives on a paired host; its files are staged by that host's daemon",
            None,
        ));
    }
    session
        .cwd
        .as_deref()
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_dir())
        .ok_or_else(|| {
            file_failure(
                409,
                "UNSUPPORTED",
                "this pane has no working directory a staged file could be opened from",
                None,
            )
        })
}

/// The working directory a staged file must resolve from: the pane's live cwd, as the daemon
/// that owns the pane reports it. There is deliberately no fallback to the worktree the pane
/// was spawned in — the mention this produces has to resolve from the directory the agent
/// actually runs in, and a worktree identity carries no path to fall back to.
///
/// The HTTP route prefers the foreground process group's cwd; the desktop bridge asks the
/// daemon instead of reading another process's kernel state, which is the same directory in
/// every case the route can read and never requires the daemon and GUI to share a machine.
async fn pane_worktree<L: DaemonLifecycle>(
    daemon: &Arc<DaemonClient<L>>,
    session_id: &str,
) -> Result<std::path::PathBuf, DesktopChatFileReply> {
    let described = daemon
        .send_request(DaemonRequest::DescribeSession {
            session_id: session_id.to_string(),
        })
        .await
        .map_err(daemon_transport_refusal)?;
    match described {
        DaemonResponse::DescribeSessionOk { session, .. } => pane_directory(&session),
        other => Err(daemon_file_refusal(other)),
    }
}

/// Stage one file for a pane from the desktop lens.
///
/// A pane this computer's daemon proxies for a paired host is staged by THAT host: the daemon
/// forwards the payload to the owner's own file route and the owner's receipt comes back as is.
/// Every other pane is staged here.
///
/// `params` is the frozen `ReferenceFileStagePayload` (`{name, mediaType, sizeBytes,
/// contentBase64}`), parsed here so the wire shape stays the one the route and the web client
/// already use. The write and its bounds checks are the route's own
/// (`reference_files::stage_reference_file_in`), so a file the route would refuse is refused
/// here with the same code.
///
/// Two of the route's rules are about the TURN rather than the one file, and the desktop lens
/// applies them here because it has no in-memory staged registry to fold: the staged set already
/// on disk under this pane's staging base is counted against `reference_file_bounds_check`, and
/// the base is recorded in the gateway's ledger so the 24 h sweep reaches files staged from the
/// desktop even when no route ever touches this pane (`server.rs` stage route, `files.rs`).
pub async fn desktop_reference_chat_file_stage<L: DaemonLifecycle>(
    daemon: &Arc<DaemonClient<L>>,
    session_id: String,
    params: serde_json::Value,
) -> Result<DesktopChatFileReply, IpcError> {
    let payload = match serde_json::from_value::<ReferenceFileStagePayload>(params.clone()) {
        Ok(payload) => payload,
        Err(error) => {
            return Ok(file_failure(
                400,
                "INVALID_REQUEST",
                format!("the stage params are not readable: {error}"),
                None,
            ))
        }
    };
    let forward = ReferenceChatFileOp::Stage { params };
    if let Some(reply) = forwarded_file(daemon, &session_id, forward).await {
        return Ok(reply);
    }
    let worktree = match pane_worktree(daemon, &session_id).await {
        Ok(worktree) => worktree,
        Err(reply) => return Ok(reply),
    };
    let ledger = reference_staging_ledger();
    let host_id = reference_files::reference_host_id();
    let staged = run_blocking(move || {
        Ok::<_, IpcError>(stage_with_turn_bounds(
            &host_id,
            &worktree,
            &payload,
            ledger.as_deref(),
        ))
    })
    .await;
    match staged {
        Ok(Ok(receipt)) => Ok(DesktopChatFileReply {
            status: 200,
            body: serde_json::json!({
                "receipt": receipt.receipt,
                "displayName": receipt.display_name,
                "mentionText": receipt.mention_text,
            }),
        }),
        Ok(Err(code)) => {
            let (status, wire) = file_refusal(code);
            Ok(file_failure(
                status,
                wire,
                format!("the file could not be staged on this host: {code:?}"),
                None,
            ))
        }
        Err(error) => Ok(file_failure(
            500,
            "INTERNAL_ERROR",
            format!("the staging thread did not finish: {error}"),
            None,
        )),
    }
}

/// The gateway's staging-base ledger, in the same owner-private data directory the remote
/// gateway records into, so one sweep reaches files staged by either surface. `None` when this
/// machine keeps no remote state on disk; the stage then proceeds unrecorded, as the route does.
fn reference_staging_ledger() -> Option<std::path::PathBuf> {
    canonical_identity_dir()
        .ok()
        .map(|dir| dir.join(reference_files::REFERENCE_STAGING_LEDGER_NAME))
}

/// Stage one payload under the turn's bounds, then record its base for the sweep.
///
/// The per-turn bounds are the frozen scoped ones the route applies (`4` files / `20 MB` per
/// turn); the set they are applied against is what this pane's staging base holds right now,
/// minus the directories already older than the unreferenced TTL (those are swept, and counting
/// them would let a stale file block a live one).
fn stage_with_turn_bounds(
    host_id: &str,
    worktree: &std::path::Path,
    payload: &ReferenceFileStagePayload,
    ledger: Option<&std::path::Path>,
) -> Result<ReferenceFileReceipt, ScopeErrorCode> {
    let ttl_ms = reference_files::reference_unreferenced_ttl_ms();
    let base = reference_files::reference_staging_base_dir(worktree);
    let (existing_files, existing_turn_bytes) = staged_turn_usage(&base, ttl_ms);
    reference_files::reference_file_bounds_check(
        payload.size_bytes,
        existing_files,
        existing_turn_bytes,
    )?;
    let receipt = reference_files::stage_reference_file_in(host_id, worktree, payload)?;
    if let Some(ledger) = ledger {
        if let Err(error) = reference_files::reference_record_staging_base(ledger, &base) {
            // A stage that succeeded must not fail because its sweep record could not be written.
            tracing::warn!(
                "desktop reference chat: staging base not recorded for the sweep: {error}"
            );
        }
    }
    Ok(receipt)
}

/// The live staged set one staging base holds: its attachment directories (canonical UUID names,
/// never a planted entry) that are not yet older than the TTL, and the bytes they carry.
fn staged_turn_usage(base: &std::path::Path, ttl_ms: u64) -> (usize, u64) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return (0, 0);
    };
    let mut files = 0usize;
    let mut bytes = 0u64;
    for entry in entries.flatten() {
        let is_attachment = entry
            .file_name()
            .to_str()
            .is_some_and(|name| uuid::Uuid::parse_str(name).is_ok());
        let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !is_attachment || !metadata.is_dir() {
            continue;
        }
        let age_ms = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .map(|age| age.as_millis() as u64);
        if age_ms.is_some_and(|age| age > ttl_ms) {
            continue;
        }
        let size = std::fs::read_dir(entry.path())
            .map(|inner| {
                inner
                    .flatten()
                    .filter_map(|file| file.metadata().ok())
                    .filter(|file| file.is_file())
                    .map(|file| file.len())
                    .sum::<u64>()
            })
            .unwrap_or(0);
        files += 1;
        bytes = bytes.saturating_add(size);
    }
    (files, bytes)
}

/// Remove one file this lens staged, by the attachment id its receipt named.
///
/// Deletion is explicit and never implicit: a failed send deletes nothing, so this command is
/// only ever reached from the user's own remove control (or the composer's cancelled upload).
pub async fn desktop_reference_chat_file_remove<L: DaemonLifecycle>(
    daemon: &Arc<DaemonClient<L>>,
    session_id: String,
    attachment_id: String,
) -> Result<DesktopChatFileReply, IpcError> {
    if let Some(refusal) = attachment_id_refusal(&attachment_id) {
        return Ok(refusal);
    }
    let forward = ReferenceChatFileOp::Remove {
        attachment_id: attachment_id.clone(),
    };
    if let Some(reply) = forwarded_file(daemon, &session_id, forward).await {
        return Ok(reply);
    }
    let worktree = match pane_worktree(daemon, &session_id).await {
        Ok(worktree) => worktree,
        Err(reply) => return Ok(reply),
    };
    let dir = reference_files::reference_staging_base_dir(&worktree).join(&attachment_id);
    let removed = run_blocking(move || {
        Ok::<_, IpcError>(reference_files::reference_cancel_staged_file(&dir))
    })
    .await;
    match removed {
        Ok(true) => Ok(DesktopChatFileReply {
            status: 200,
            body: serde_json::json!({ "ok": true }),
        }),
        Ok(false) => Ok(file_failure(
            500,
            "INTERNAL_ERROR",
            "the staged file could not be removed from this host",
            None,
        )),
        Err(error) => Ok(file_failure(
            500,
            "INTERNAL_ERROR",
            format!("the removal thread did not finish: {error}"),
            None,
        )),
    }
}

/// The refusal a removal request earns before it touches the filesystem, if any.
///
/// The id becomes a directory name under the staging root, so it must be one: the canonical
/// hyphenated lowercase UUID is the only shape this host mints, and anything else (a relative
/// segment, a braced or URN form) could name a directory that is not this host's.
fn attachment_id_refusal(attachment_id: &str) -> Option<DesktopChatFileReply> {
    let trimmed = attachment_id.trim();
    if trimmed.is_empty() {
        return Some(file_failure(
            400,
            "INVALID_REQUEST",
            "a removal names no attachment id",
            None,
        ));
    }
    let canonical = uuid::Uuid::parse_str(trimmed)
        .ok()
        .is_some_and(|parsed| parsed.hyphenated().to_string() == trimmed);
    if !canonical {
        return Some(file_failure(
            400,
            "INVALID_REQUEST",
            "an attachment id is a UUID",
            None,
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_daemon_client::daemon::client::{ConnectOnlyLifecycle, LOCAL_DAEMON_TOO_OLD_CAUSE};
    use ferryx_daemon_client::daemon::protocol::DaemonSessionDetailsParams;
    use ferryx_foundation::scoped_contracts::{
        AttachmentMediaType, ATTACHMENT_MAX_FILES_PER_TURN, ATTACHMENT_MAX_FILE_BYTES,
    };

    #[test]
    fn replies_map_and_untyped_errors_preserve_the_daemon_failure() {
        let reply = DesktopReferenceChatReply {
            status: 200,
            body: serde_json::json!({"ok": true}),
        };
        assert_eq!(
            reply_from(DaemonResponse::ReferenceChatOk {
                reply: reply.clone()
            })
            .unwrap(),
            reply
        );
        let old = reply_from(DaemonResponse::Error {
            message: "Malformed request: unknown variant".into(),
            code: None,
            details: None,
        })
        .unwrap_err();
        assert_eq!(old.code, IpcErrorCode::InternalError);
        assert_eq!(old.message, "Malformed request: unknown variant");
        let identity = DesktopReferenceChatIdentity {
            host_id: "local".into(),
            owner_id: "o".into(),
            epoch: "7".into(),
        };
        assert_eq!(
            identity_from(DaemonResponse::ReferenceChatIdentityOk {
                identity: identity.clone()
            })
            .unwrap(),
            identity
        );
    }

    fn wire_code(reply: &DesktopChatFileReply) -> String {
        reply.body["error"]["code"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn every_scope_error_maps_to_one_wire_code_and_status() {
        use ScopeErrorCode as Code;
        let all = [
            (Code::InvalidRequest, 400, "INVALID_REQUEST"),
            (Code::Unauthorized, 401, "UNAUTHORIZED"),
            (Code::Forbidden, 403, "FORBIDDEN"),
            (Code::NotFound, 404, "NOT_FOUND"),
            (Code::TargetExpired, 410, "TARGET_EXPIRED"),
            (Code::PayloadTooLarge, 413, "PAYLOAD_TOO_LARGE"),
            (Code::ControlConflict, 409, "CONTROL_CONFLICT"),
            (Code::RequestConflict, 409, "CONTROL_CONFLICT"),
            (Code::OperationOutcomeUnknown, 409, "CONTROL_CONFLICT"),
            (Code::InventoryIncomplete, 503, "INVENTORY_INCOMPLETE"),
            (Code::Timeout, 504, "TIMEOUT"),
            (Code::CaptureUnsupported, 422, "CAPTURE_UNSUPPORTED"),
            (Code::Unsupported, 422, "UNSUPPORTED"),
            (Code::ProviderOwned, 422, "UNSUPPORTED"),
        ];
        for (code, status, wire) in all {
            assert_eq!(file_refusal(code), (status, wire), "{code:?}");
        }
    }

    fn pane(id: &str, workspace: Option<&str>, cwd: Option<&str>) -> DaemonSessionDetails {
        let mut details = DaemonSessionDetails::new(DaemonSessionDetailsParams {
            session_id: id.to_string(),
            workspace_id: workspace.map(str::to_string),
            worktree: None,
            cwd: cwd.map(str::to_string),
            cols: 80,
            rows: 24,
            running: true,
            start_sequence: None,
            end_sequence: None,
            last_output_age_ms: None,
            suspended: false,
        });
        details.is_paired_proxy = None;
        details
    }

    #[test]
    fn a_pane_on_a_paired_host_is_refused_instead_of_staging_here() {
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let proxied = pane("s", Some("daemon:other"), Some(&cwd));
        let refused = pane_directory(&proxied).unwrap_err();
        assert_eq!(refused.status, 422);
        assert_eq!(wire_code(&refused), "UNSUPPORTED");
        assert!(refused.body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("paired host"));

        let mut flagged = pane("s", Some("local"), Some(&cwd));
        flagged.is_paired_proxy = Some(true);
        assert_eq!(pane_directory(&flagged).unwrap_err().status, 422);

        // A local pane whose cwd is a real directory still stages here.
        assert_eq!(
            pane_directory(&pane("s", Some("local"), Some(&cwd))).unwrap(),
            std::path::PathBuf::from(&cwd)
        );
        // A pane whose directory is already gone (or never set) names no place to open from.
        let missing = std::env::temp_dir().join("ferryx-g5-absent-directory");
        let gone = pane_directory(&pane("s", Some("local"), Some(&missing.to_string_lossy())))
            .unwrap_err();
        assert_eq!(gone.status, 409);
        assert_eq!(
            pane_directory(&pane("s", Some("local"), None))
                .unwrap_err()
                .status,
            409
        );
    }

    /// The desktop stage path applies the same per-turn bounds the HTTP route does: eight files
    /// and twenty megabytes for the turn, counted against what this pane's staging base already
    /// holds. Without this, a desktop pane could stage an unbounded set that the web client would
    /// have been refused.
    #[test]
    fn desktop_staging_applies_the_routes_per_turn_bounds() {
        use base64::Engine as _;

        let root = tempfile::tempdir().expect("tempdir");
        let worktree = root.path();
        let payload = |name: &str, bytes: usize| ReferenceFileStagePayload {
            name: name.to_string(),
            media_type: AttachmentMediaType::Text,
            size_bytes: bytes as u64,
            content_base64: base64::engine::general_purpose::STANDARD.encode(vec![b'a'; bytes]),
        };

        // The first eight files of a turn fit; the ninth is refused with the route's own code.
        for index in 0..ATTACHMENT_MAX_FILES_PER_TURN {
            let staged = stage_with_turn_bounds(
                "host",
                worktree,
                &payload(&format!("f{index}.txt"), 8),
                None,
            );
            assert!(
                staged.is_ok(),
                "file {index} of the turn must stage: {staged:?}"
            );
        }
        let refused =
            stage_with_turn_bounds("host", worktree, &payload("ninth.txt", 8), None).unwrap_err();
        assert_eq!(refused, ScopeErrorCode::PayloadTooLarge);

        // A file larger than the per-file cap is refused before anything is written.
        let oversized = stage_with_turn_bounds(
            "host",
            worktree,
            &payload("huge.txt", ATTACHMENT_MAX_FILE_BYTES as usize + 1),
            None,
        );
        assert_eq!(oversized.unwrap_err(), ScopeErrorCode::PayloadTooLarge);
    }

    /// A file staged from the desktop is recorded for the sweep, so the 24 h TTL reaches it even
    /// though no HTTP route ever touched this pane (the route records the same base in
    /// `server.rs`).
    #[test]
    fn desktop_staging_records_its_base_for_the_ttl_sweep() {
        use base64::Engine as _;

        let root = tempfile::tempdir().expect("tempdir");
        let worktree = root.path();
        let ledger = root
            .path()
            .join(reference_files::REFERENCE_STAGING_LEDGER_NAME);
        let payload = ReferenceFileStagePayload {
            name: "notes.txt".to_string(),
            media_type: AttachmentMediaType::Text,
            size_bytes: 4,
            content_base64: base64::engine::general_purpose::STANDARD.encode(b"note"),
        };

        stage_with_turn_bounds("host", worktree, &payload, Some(&ledger)).expect("stage succeeds");

        let recorded = std::fs::read_to_string(&ledger).expect("the ledger is written");
        let base = reference_files::reference_staging_base_dir(worktree);
        assert_eq!(
            recorded.lines().collect::<Vec<_>>(),
            vec![base.to_str().expect("utf-8 tempdir path")],
            "the stage records exactly the base it wrote into"
        );
        // The sweep reaches it: the base is under the staging directory name the sweep accepts.
        assert_eq!(
            base.file_name().and_then(|name| name.to_str()),
            Some(reference_files::REFERENCE_STAGING_DIR_NAME)
        );
    }

    #[test]
    fn a_removal_only_accepts_the_uuid_shape_this_host_mints() {
        for refused in ["", "   ", "..", "../escape", "att-notes", "a/b"] {
            let reply = attachment_id_refusal(refused).expect("must be refused");
            assert_eq!(reply.status, 400, "{refused:?}");
            assert_eq!(wire_code(&reply), "INVALID_REQUEST", "{refused:?}");
        }
        // Other spellings of a real id are not directory names this host created.
        let minted = uuid::Uuid::new_v4();
        let canonical = minted.to_string();
        assert!(attachment_id_refusal(&canonical).is_none());
        for refused in [
            minted.simple().to_string(),
            minted.braced().to_string(),
            minted.urn().to_string(),
            canonical.to_uppercase(),
        ] {
            let reply = attachment_id_refusal(&refused).expect("must be refused");
            assert_eq!(reply.status, 400, "{refused:?}");
        }
    }

    #[test]
    fn a_refusal_carries_its_details_only_when_it_has_them() {
        let bare = file_failure(422, "UNSUPPORTED", "no", None);
        assert_eq!(wire_code(&bare), "UNSUPPORTED");
        let details = bare.body["error"].get("details");
        assert!(details.is_none(), "{:?}", bare.body);
        let detailed = file_failure(
            422,
            "UNSUPPORTED",
            "no",
            Some(serde_json::json!({ "hostId": "host-1" })),
        );
        assert_eq!(detailed.body["error"]["details"]["hostId"], "host-1");
        assert_eq!(detailed.body["error"]["retryable"], false);
    }

    /// A proxy pane's file is answered by the daemon's forward, never by staging here: the only
    /// answer that hands the pane back to the local path is the daemon saying it holds no proxy.
    #[test]
    fn a_forwarded_file_answer_is_final_unless_the_daemon_holds_no_proxy() {
        assert!(forwarded_reply(Ok(DaemonResponse::ReferenceChatFileOk { reply: None })).is_none());

        let owner = DesktopChatFileReply {
            status: 204,
            body: serde_json::Value::Null,
        };
        let passed = forwarded_reply(Ok(DaemonResponse::ReferenceChatFileOk {
            reply: Some(owner.clone()),
        }));
        assert_eq!(passed, Some(owner));

        // A daemon that refuses the forward refuses it; the pane is not staged here.
        let refused = forwarded_reply(Ok(DaemonResponse::Error {
            message: "refused".into(),
            code: None,
            details: None,
        }))
        .expect("a refusal is final");
        assert_eq!(refused.status, 409);
        assert_eq!(wire_code(&refused), "UNSUPPORTED");

        // A daemon older than the forward is never sent it: the refusal names that cause.
        let older = forwarded_reply(Err(local_daemon_too_old_for_chat()))
            .expect("an older daemon is final");
        assert_eq!(older.status, 409);
        assert_eq!(wire_code(&older), "UNSUPPORTED");
        assert_eq!(
            older.body["error"]["details"]["cause"],
            LOCAL_DAEMON_TOO_OLD_CAUSE
        );

        // A forward whose reply was lost may have staged the file on the owner: never resent.
        let lost = IpcError::new(IpcErrorCode::IoError, "connection reset")
            .with_details(serde_json::json!({ "type": "ambiguousDelivery" }));
        let unknown = forwarded_reply(Err(lost)).expect("a lost reply is final");
        assert_eq!(unknown.status, 409);
        assert_eq!(wire_code(&unknown), "OPERATION_OUTCOME_UNKNOWN");
        let details = &unknown.body["error"]["details"];
        assert_eq!(details["type"], "ambiguousDelivery");

        let down = forwarded_reply(Err(IpcError::new(
            IpcErrorCode::HostUnavailable,
            "no daemon",
        )))
        .expect("an outage is final");
        assert_eq!(down.status, 503);
        assert_eq!(wire_code(&down), "HOST_UNAVAILABLE");
    }

    /// A daemon that could not be asked is an outage, not an older daemon: staging locally would
    /// leave the file out of the daemon's staged map and the submit would refuse its mention.
    #[tokio::test]
    async fn an_unreachable_daemon_refuses_a_file_instead_of_staging_it_here() {
        let dir = tempfile::tempdir().expect("tempdir");
        let daemon = Arc::new(DaemonClient::<ConnectOnlyLifecycle>::existing_only_at(
            dir.path().join("daemon.sock"),
            std::time::Duration::ZERO,
        ));
        let forward = ReferenceChatFileOp::Stage {
            params: serde_json::json!({}),
        };
        let refusal = forwarded_file(&daemon, "local-pane", forward)
            .await
            .expect("an unanswered capability check is final");
        assert_eq!(refusal.status, 503);
        assert_eq!(wire_code(&refusal), "HOST_UNAVAILABLE");
    }

    #[tokio::test]
    async fn an_unreachable_daemon_is_an_outage_for_a_v2_request_not_too_old() {
        let dir = tempfile::tempdir().expect("tempdir");
        let daemon = DaemonClient::<ConnectOnlyLifecycle>::existing_only_at(
            dir.path().join("daemon.sock"),
            std::time::Duration::ZERO,
        );
        let error = require_daemon_support(&daemon, DesktopReferenceChatKind::WorkspaceFiles)
            .await
            .expect_err("support is unknown while the daemon is unreachable");
        assert_eq!(error.code, IpcErrorCode::HostUnavailable);
        require_daemon_support(&daemon, DesktopReferenceChatKind::History)
            .await
            .expect("a V1 request needs no capability check");
    }

    #[test]
    fn desktop_reference_chat_v2_kinds_require_the_v2_capability() {
        for v1 in [
            DesktopReferenceChatKind::History,
            DesktopReferenceChatKind::Prompt,
            DesktopReferenceChatKind::Submit,
            DesktopReferenceChatKind::Stop,
            DesktopReferenceChatKind::Answer,
        ] {
            assert!(!desktop_reference_chat_requires_v2(v1), "{v1:?}");
        }
        for v2 in [
            DesktopReferenceChatKind::Control,
            DesktopReferenceChatKind::ResolvePrompt,
            DesktopReferenceChatKind::Payload,
            DesktopReferenceChatKind::Image,
            DesktopReferenceChatKind::WorkspaceFiles,
        ] {
            assert!(desktop_reference_chat_requires_v2(v2), "{v2:?}");
        }
    }
}
