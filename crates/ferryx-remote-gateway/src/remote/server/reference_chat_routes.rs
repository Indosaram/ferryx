//! Reference chat HTTP handlers.

use super::*;

// =============================================================================================
// Reference chat (plan task 13) — the authored lanes, registered on the EXISTING gateway
// =============================================================================================
//
// Every route below runs on the same listener as the rest of `create_remote_router`, behind the
// same bearer token and the same per-device permission, and binds its target to the owning host
// + backend session + daemon incarnation the caller names. Nothing here opens a second listener,
// mounts the control router, resizes a pane, signals a process or starts a provider.
//
// Route table (frozen contract section 3; the relay allowlist mirrors it in `relay_server.rs`):
//
//   GET    /api/v1/reference-chat/{sessionId}/history
//   GET    /api/v1/reference-chat/{sessionId}/payload
//   GET    /api/v1/reference-chat/{sessionId}/screen
//   GET    /api/v1/reference-chat/{sessionId}/prompt
//   POST   /api/v1/reference-chat/{sessionId}/submit
//   POST   /api/v1/reference-chat/{sessionId}/stop
//   POST   /api/v1/reference-chat/{sessionId}/answer
//   POST   /api/v1/reference-chat/{sessionId}/files
//   GET    /api/v1/reference-chat/{sessionId}/files
//   GET    /api/v1/reference-chat/{sessionId}/files/{fileId}
//   DELETE /api/v1/reference-chat/{sessionId}/files/{fileId}
//
// A read carries its target in the query (hostId, ownerId, epoch, backendSessionId,
// providerSessionId, registryId, limit, cursor, cursorStream); a mutation carries the frozen
// MutationEnvelope (`{requestId, target, params}`) plus the optional providerSessionId/registryId
// the contract adds "only where identified". `payload` is accepted as an alias for `params` so
// either spelling of the plan's prose round-trips.
//
// Ownership boundary this layer does NOT invent: a session whose transcript lives on a
// paired/SSH host is served by THAT host's own gateway, which is what the relay path forwards
// to. This gateway refuses such a read with a typed UNSUPPORTED rather than substituting a
// local file for another host's conversation.

/// GET /api/v1/reference-chat/{sessionId}/history
///
/// A successful resolve also refreshes this host's metadata watch. A paired owner emits its own
/// frame; this gateway does not synthesize one, and the relay is not taught to rewrite it.
pub async fn reference_chat_history(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    reference_chat_history_with_resolver(
        state,
        session_id,
        query,
        headers,
        reference_history::resolve_reference_history_stream,
    )
    .await
}

pub async fn reference_chat_history_with_resolver<F>(
    state: Arc<RemoteGatewayState>,
    session_id: String,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
    resolver: F,
) -> Response
where
    F: FnOnce(
            &Path,
            &reference_history::ReferenceHistoryIdentity,
            &[reference_history::ReferenceHistorySibling],
        ) -> Result<reference_history::ReferenceHistoryStream, ScopeError>
        + Send
        + 'static,
{
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let read = match reference_chat_read_context(&state, &headers, &session_id, &query, true).await
    {
        Ok(read) => read,
        Err(response) => return response.into(),
    };
    // The pane's agent rotated its conversation (e.g. /new) since the caller read its session
    // rows: the caller's provider session is stale, never served in place of the current one.
    if let (Some(named), Some(current)) = (
        read.identity.provider_session_id(),
        read.identity.agent_session_id.as_deref(),
    ) {
        if named != current {
            return reference_chat_error(
                ScopeErrorCode::TargetExpired,
                "the pane's provider session changed; re-read its session rows",
            );
        }
    }
    let limit = match reference_history::normalize_reference_history_limit(
        query
            .limit
            .unwrap_or(reference_history::REFERENCE_HISTORY_DEFAULT_LIMIT),
    ) {
        Ok(limit) => limit,
        Err(error) => return reference_chat_refusal(&error),
    };
    let cursor = match reference_chat_cursor(&query) {
        Ok(cursor) => cursor,
        Err(error) => return reference_chat_refusal(&error),
    };
    let after = match reference_chat_after_anchor(query.after.as_deref()) {
        Ok(after) => after,
        Err(error) => return reference_chat_refusal(&error),
    };
    if cursor.is_some() && after.is_some() {
        return reference_chat_refusal(&reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            format!(
                "{}: cursor and after cannot be queried together",
                reference_types::REFERENCE_HISTORY_CURSOR_AND_AFTER
            ),
        ));
    }
    if reference_chat_session_is_remote(&state, &session_id).await {
        // No local file backs this stream, so there is nothing for the watch to follow; the
        // client's poll reads the paired host again.
        state.history_watch.forget(&read.target);
        let page_cursor = if after.is_some() {
            None
        } else {
            cursor.as_ref()
        };
        let (stream, page) =
            match reference_chat_remote_history_page(&state, &read.identity, limit, page_cursor)
                .await
            {
                Ok(read) => read,
                Err(error) => return reference_chat_refusal(&error),
            };
        return match crate::remote::reference_chat::history_delta::reference_history_negotiate(
            &page,
            &stream.stream_id,
            cursor.as_ref(),
            after.as_ref(),
        ) {
            Ok(crate::remote::reference_chat::history_delta::ReferenceHistoryRead::Page(_)) => {
                ([(header::CACHE_CONTROL, "no-store")], Json(&page)).into_response()
            }
            Ok(crate::remote::reference_chat::history_delta::ReferenceHistoryRead::Negotiated(
                body,
            )) => ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response(),
            Err(error) => reference_chat_refusal(&error),
        };
    }
    let Some(home) = reference_chat_history_home(&state) else {
        return reference_chat_error(
            ScopeErrorCode::Unsupported,
            "this host's transcript root is unknown",
        );
    };
    let siblings = reference_chat_siblings(&state, &session_id).await;
    let stream =
        match reference_chat_resolve_history(home, read.identity.clone(), siblings, resolver).await
        {
            Ok(stream) => stream,
            Err(error) => {
                return (
                    reference_chat_status(error.code),
                    [(header::CACHE_CONTROL, "no-store")],
                    Json(serde_json::json!({"error": {
                        "code": reference_chat_wire_code(error.code),
                        "message": error.message,
                        "retryable": error.retryable,
                        "details": error.details,
                        "requestId": uuid::Uuid::new_v4().to_string(),
                    }})),
                )
                    .into_response()
            }
        };
    reference_chat_note_history_watch(&state, &read.target, &stream).await;
    // An `after` query is answered from the newest page of this same window. The request
    // cursor, not the page's older-page cursor, is what negotiation refuses alongside `after`.
    let page_cursor = if after.is_some() {
        None
    } else {
        cursor.as_ref()
    };
    match reference_history::read_reference_history_page(
        &stream,
        &read.identity,
        limit,
        page_cursor,
    )
    .await
    {
        Ok(mut page) => {
            if after.is_none() {
                if cursor.is_none() {
                    reference_chat_attach_composer(&state, &read.identity, &mut page).await;
                }
                match crate::remote::reference_chat::history_delta::reference_history_negotiate(
                    &page,
                    &stream.stream_id,
                    cursor.as_ref(),
                    None,
                ) {
                    Ok(
                        crate::remote::reference_chat::history_delta::ReferenceHistoryRead::Page(
                            negotiated,
                        ),
                    ) => ([(header::CACHE_CONTROL, "no-store")], Json(negotiated)).into_response(),
                    Ok(
                        crate::remote::reference_chat::history_delta::ReferenceHistoryRead::Negotiated(
                            body,
                        ),
                    ) => ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response(),
                    Err(error) => reference_chat_refusal(&error),
                }
            } else {
                match crate::remote::reference_chat::history_delta::reference_history_negotiate(
                    &page,
                    &stream.stream_id,
                    cursor.as_ref(),
                    after.as_ref(),
                ) {
                    Ok(
                        crate::remote::reference_chat::history_delta::ReferenceHistoryRead::Page(
                            negotiated,
                        ),
                    ) => ([(header::CACHE_CONTROL, "no-store")], Json(negotiated)).into_response(),
                    Ok(
                        crate::remote::reference_chat::history_delta::ReferenceHistoryRead::Negotiated(
                            mut body,
                        ),
                    ) => {
                        match *body {
                            reference_types::ReferenceHistoryDeltaResponse::Reset {
                                page: ref mut reset_page,
                                ..
                            } => {
                                reference_chat_attach_composer(&state, &read.identity, reset_page)
                                    .await;
                            }
                            reference_types::ReferenceHistoryDeltaResponse::Delta {
                                ref mut selection,
                                ..
                            } => {
                                *selection = reference_chat_runtime().composer.shown_selection(
                                    &read.identity.target,
                                    std::mem::take(selection),
                                );
                            }
                        }
                        ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
                    }
                    Err(error) => reference_chat_refusal(&error),
                }
            }
        }
        Err(error) => reference_chat_refusal(&error),
    }
}

/// Parse the optional rev3 `after` anchor. Missing is rev2. Present and unreadable is refused.
pub fn reference_chat_after_anchor(
    raw: Option<&str>,
) -> Result<Option<reference_types::ReferenceHistoryAnchor>, ScopeError> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    serde_json::from_str(raw).map(Some).map_err(|error| {
        reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            format!("the after anchor is not readable: {error}"),
        )
    })
}

/// Publish composer controls only when this provider's discovery succeeded.
///
/// A miss, a timeout, or a custom launch that does not map to the verified CLI omits the
/// document. The history read itself still succeeds.
pub async fn reference_chat_attach_composer(
    state: &Arc<RemoteGatewayState>,
    identity: &reference_history::ReferenceHistoryIdentity,
    page: &mut reference_types::ReferenceHistoryPage,
) {
    if reference_control::probed_kind(&identity.registry_id).is_none() {
        return;
    }
    let home = reference_chat_history_home(state).map(|path| path.to_string_lossy().into_owned());
    let composer = &reference_chat_runtime().composer;
    page.selection =
        composer.shown_selection(&identity.target, std::mem::take(&mut page.selection));
    composer
        .attach_composer(
            page,
            &identity.registry_id,
            identity.cwd.as_deref(),
            home.as_deref(),
            None,
            &reference_control::ComposerDiscovery {
                probe: reference_control::route_discovery_probe(),
                clock: &reference_control::SystemDiscoveryClock,
            },
        )
        .await;
}

/// A payload refusal whose message never carries a host path.
pub fn reference_payload_refusal(error: &ScopeError) -> Response {
    let message = if error.message.contains('/') || error.message.contains('\\') {
        "the payload ref could not be resolved".to_string()
    } else {
        error.message.clone()
    };
    reference_chat_error(error.code, message)
}

/// GET /api/v1/reference-chat/{sessionId}/payload?ref=
///
/// Re-reads the native transcript on this host through `run_blocking`. A stale generation is
/// `TARGET_EXPIRED`. A missing part is `NOT_FOUND`. The ref is opaque and the response names no path.
pub async fn reference_chat_payload(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let read = match reference_chat_read_context(&state, &headers, &session_id, &query, true).await
    {
        Ok(read) => read,
        Err(response) => return response.into(),
    };
    let Some(raw_ref) = query
        .payload_ref
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
    else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the payload request names no ref",
        );
    };
    // Diff payloads are retired: a ref an older page issued is answered without a transcript read.
    if reference_payload::reference_payload_ref_is_retired(&raw_ref) {
        return machine_error_with_details(
            StatusCode::NOT_FOUND,
            reference_payload::REFERENCE_PAYLOAD_RETIRED_CODE,
            "diff payloads are retired",
            serde_json::Map::new(),
        );
    }
    if let (Some(named), Some(current)) = (
        read.identity.provider_session_id(),
        read.identity.agent_session_id.as_deref(),
    ) {
        if named != current {
            return reference_chat_error(
                ScopeErrorCode::TargetExpired,
                "the pane's provider session changed; re-read its session rows",
            );
        }
    }
    if reference_chat_session_is_remote(&state, &session_id).await {
        return reference_chat_error(
            ScopeErrorCode::Unsupported,
            "this session's transcript lives on its paired host; read it through that host's own \
             reference-chat route",
        );
    }
    let Some(home) = reference_chat_history_home(&state) else {
        return reference_chat_error(
            ScopeErrorCode::Unsupported,
            "this host's transcript root is unknown",
        );
    };
    let siblings = reference_chat_siblings(&state, &session_id).await;
    let stream = match reference_chat_resolve_history(
        home,
        read.identity.clone(),
        siblings,
        reference_history::resolve_reference_history_stream,
    )
    .await
    {
        Ok(stream) => stream,
        Err(error) => return reference_payload_refusal(&error),
    };
    if !stream.is_native() {
        return reference_chat_error(
            ScopeErrorCode::NotFound,
            "this pane has no native transcript",
        );
    }
    let identity = read.identity.clone();
    let resolved = ferryx_foundation::blocking::run_blocking(move || {
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(
            reference_payload::read_and_resolve_reference_payload(&stream, &identity, &raw_ref),
        )
    })
    .await;
    match resolved {
        Ok(Ok(body)) => ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response(),
        Ok(Err(error)) => reference_payload_refusal(&error),
        Err(_) => reference_chat_error(
            ScopeErrorCode::Timeout,
            "the transcript read did not finish",
        ),
    }
}

const REFERENCE_IMAGE_MAX_BYTES: usize = ATTACHMENT_MAX_FILE_BYTES as usize;

const REFERENCE_IMAGE_LINEAR_READ_CAP: usize = 32 * 1024 * 1024;

const REFERENCE_WORKSPACE_FILES_MAX_LIMIT: usize = 40;

const REFERENCE_WORKSPACE_FILES_WALK_MAX_DEPTH: usize = 6;

const REFERENCE_WORKSPACE_FILES_WALK_MAX_ENTRIES: usize = 4_000;

const REFERENCE_WORKSPACE_FILES_GIT_MAX_BYTES: usize = 16 * 1024 * 1024;

const REFERENCE_WORKSPACE_FILES_SKIP_DIRS: [&str; 6] = [
    ".git",
    "node_modules",
    "target",
    ".ferryx-worktrees",
    ".orca-worktrees",
    reference_files::REFERENCE_STAGING_DIR_NAME,
];

fn read_and_resolve_reference_image(
    stream: &reference_history::ReferenceHistoryStream,
    identity: &reference_history::ReferenceHistoryIdentity,
    raw_ref: &str,
) -> Result<crate::remote::reference_chat::DecodedReferenceImage, ScopeError> {
    use std::io::{BufRead as _, Read as _};

    reference_history::ensure_reference_history_owner(stream, identity).map_err(|error| {
        reference_chat_scope(error.code, "the transcript image could not be resolved")
    })?;
    let reference_history::ReferenceHistoryLocation::File(path) = &stream.location else {
        return Err(reference_chat_scope(
            ScopeErrorCode::NotFound,
            "this pane has no native file transcript",
        ));
    };
    // agy images are files beside the transcript, not bytes inside it.
    if stream.kind == reference_types::ReferenceNativeHistoryKind::Antigravity {
        use crate::remote::reference_chat::transcript_image::{
            resolve_antigravity_transcript_image, AntigravityImageRefusal,
        };
        let max_bytes = REFERENCE_IMAGE_MAX_BYTES as u64;
        let image = resolve_antigravity_transcript_image(path, raw_ref, max_bytes);
        return image.map_err(|refusal| match refusal {
            AntigravityImageRefusal::NotFound => reference_chat_scope(
                ScopeErrorCode::NotFound,
                "the image ref names no image in this transcript",
            ),
            AntigravityImageRefusal::TooLarge => reference_chat_scope(
                ScopeErrorCode::PayloadTooLarge,
                "the transcript image exceeds the 10 MiB limit",
            ),
        });
    }
    let metadata = std::fs::metadata(path).map_err(|_| {
        reference_chat_scope(ScopeErrorCode::NotFound, "the transcript could not be read")
    })?;
    if !metadata.is_file() {
        return Err(reference_chat_scope(
            ScopeErrorCode::NotFound,
            "the transcript could not be read",
        ));
    }
    let length = metadata.len();
    let decoded = if stream.kind == reference_types::ReferenceNativeHistoryKind::Pi {
        if length > reference_history::REFERENCE_HISTORY_MAX_PI_BYTES as u64 {
            return Err(reference_chat_scope(
                ScopeErrorCode::PayloadTooLarge,
                "the transcript is past the read cap",
            ));
        }
        let bytes = std::fs::read(path).map_err(|_| {
            reference_chat_scope(ScopeErrorCode::NotFound, "the transcript could not be read")
        })?;
        crate::remote::reference_chat::resolve_reference_transcript_image(
            stream.kind,
            &bytes,
            raw_ref,
        )
    } else if length <= REFERENCE_IMAGE_LINEAR_READ_CAP as u64 {
        let bytes = std::fs::read(path).map_err(|_| {
            reference_chat_scope(ScopeErrorCode::NotFound, "the transcript could not be read")
        })?;
        crate::remote::reference_chat::resolve_reference_transcript_image(
            stream.kind,
            &bytes,
            raw_ref,
        )
    } else {
        let file = std::fs::File::open(path).map_err(|_| {
            reference_chat_scope(ScopeErrorCode::NotFound, "the transcript could not be read")
        })?;
        let mut reader = std::io::BufReader::new(file);
        let mut line = Vec::new();
        let mut found = None;
        loop {
            line.clear();
            let read = {
                let mut limited = reader
                    .by_ref()
                    .take((REFERENCE_IMAGE_LINEAR_READ_CAP + 1) as u64);
                limited.read_until(b'\n', &mut line)
            }
            .map_err(|_| {
                reference_chat_scope(ScopeErrorCode::NotFound, "the transcript could not be read")
            })?;
            if read == 0 {
                break;
            }
            if line.len() > REFERENCE_IMAGE_LINEAR_READ_CAP {
                if !line.ends_with(b"\n") {
                    loop {
                        let buf = reader.fill_buf().unwrap_or(&[]);
                        if buf.is_empty() {
                            break;
                        }
                        if let Some(pos) = buf.iter().position(|byte| *byte == b'\n') {
                            reader.consume(pos + 1);
                            break;
                        }
                        let len = buf.len();
                        reader.consume(len);
                    }
                }
                continue;
            }
            if let Some(image) = crate::remote::reference_chat::resolve_reference_transcript_image(
                stream.kind,
                &line,
                raw_ref,
            ) {
                found = Some(image);
                break;
            }
        }
        found
    };
    let Some(image) = decoded else {
        return Err(reference_chat_scope(
            ScopeErrorCode::NotFound,
            "the image ref names no image in this transcript",
        ));
    };
    if image.bytes.len() > REFERENCE_IMAGE_MAX_BYTES {
        return Err(reference_chat_scope(
            ScopeErrorCode::PayloadTooLarge,
            "the transcript image exceeds the 10 MiB limit",
        ));
    }
    Ok(image)
}

/// Longer edge, in pixels, of the preview a transcript shows before its image is opened.
const REFERENCE_THUMBNAIL_EDGE: u32 = 400;

const REFERENCE_THUMBNAIL_DECODE_MAX_BYTES: u64 = 128 * 1024 * 1024;

/// A PNG preview of `bytes`. `None` when the original is as cheap to send, or cannot be decoded.
pub fn reference_image_thumbnail(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(REFERENCE_THUMBNAIL_DECODE_MAX_BYTES);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    if decoded.width().max(decoded.height()) <= REFERENCE_THUMBNAIL_EDGE {
        return None;
    }
    let mut preview = std::io::Cursor::new(Vec::new());
    decoded
        .thumbnail(REFERENCE_THUMBNAIL_EDGE, REFERENCE_THUMBNAIL_EDGE)
        .write_to(&mut preview, image::ImageFormat::Png)
        .ok()?;
    Some(preview.into_inner()).filter(|preview| preview.len() < bytes.len())
}

/// The directory the pane's foreground job runs in now; the shell's own where there is none.
async fn reference_chat_live_cwd(
    state: &Arc<RemoteGatewayState>,
    backend_session_id: &str,
) -> Option<PathBuf> {
    let session = state.terminal_service.get_session(backend_session_id)?;
    ferryx_foundation::blocking::run_blocking(move || {
        #[cfg(unix)]
        let foreground = session.foreground_process_group().ok().flatten();
        #[cfg(not(unix))]
        let foreground: Option<u32> = None;
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(
            foreground
                .and_then(ferryx_foundation::util::process_cwd)
                .or_else(|| session.pid().and_then(ferryx_foundation::util::process_cwd))
                .map(|cwd| ferryx_foundation::util::normalize_process_cwd(&cwd))
                .filter(|cwd| cwd.is_dir()),
        )
    })
    .await
    .ok()
    .flatten()
}

/// A picture the user attached, for an agent whose transcript records only its mention.
/// `staged` is `<attachment id>/<file name>` below the staging directory of the pane.
async fn reference_chat_staged_image(
    state: &Arc<RemoteGatewayState>,
    backend_session_id: &str,
    staged: String,
) -> Result<crate::remote::reference_chat::DecodedReferenceImage, ScopeError> {
    let live_cwd = reference_chat_live_cwd(state, backend_session_id).await;
    let spawn_worktree = state
        .session_backend
        .describe_session(backend_session_id)
        .await
        .ok()
        .and_then(|details| details.worktree_path);
    ferryx_foundation::blocking::run_blocking(move || {
        let mut refusal = ScopeErrorCode::NotFound;
        for worktree in live_cwd.into_iter().chain(spawn_worktree) {
            match reference_files::read_reference_staged_image(&worktree, &staged) {
                Ok(image) => return Ok(Ok(image)),
                Err(code) => refusal = code,
            }
        }
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(Err(refusal))
    })
    .await
    .unwrap_or(Err(ScopeErrorCode::Timeout))
    .map_err(|code| reference_chat_scope(code, "the attached image is no longer available"))
}

/// GET /api/v1/reference-chat/{sessionId}/image?ref=&thumbnail=
///
/// Resolves an opaque transcript image reference on the owning host through `run_blocking`,
/// capping decoded bytes at 10 MiB. With `thumbnail=true` a large picture is answered as a
/// preview marked `"thumbnail": true`; an unmarked answer is always the original.
pub async fn reference_chat_image(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let read = match reference_chat_read_context(&state, &headers, &session_id, &query, true).await
    {
        Ok(read) => read,
        Err(response) => return response.into(),
    };
    let Some(raw_ref) = query
        .payload_ref
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
    else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the image request names no ref",
        );
    };
    if let (Some(named), Some(current)) = (
        read.identity.provider_session_id(),
        read.identity.agent_session_id.as_deref(),
    ) {
        if named != current {
            return reference_chat_error(
                ScopeErrorCode::TargetExpired,
                "the pane's provider session changed; re-read its session rows",
            );
        }
    }
    if reference_chat_session_is_remote(&state, &session_id).await {
        return reference_chat_error(
            ScopeErrorCode::Unsupported,
            "this session's transcript lives on its paired host; read it through that host's own \
             reference-chat route",
        );
    }
    let wants_thumbnail = query.thumbnail == Some(true);
    if let Some(staged) = raw_ref.strip_prefix(reference_files::REFERENCE_STAGED_IMAGE_REF) {
        let backend_session_id = read.target.target.backend_session_id.as_str();
        return match reference_chat_staged_image(&state, backend_session_id, staged.to_string())
            .await
        {
            Ok(image) => reference_image_response(image, wants_thumbnail).await,
            Err(error) => reference_payload_refusal(&error),
        };
    }
    let Some(home) = reference_chat_history_home(&state) else {
        return reference_chat_error(
            ScopeErrorCode::Unsupported,
            "this host's transcript root is unknown",
        );
    };
    let siblings = reference_chat_siblings(&state, &session_id).await;
    let stream = match reference_chat_resolve_history(
        home,
        read.identity.clone(),
        siblings,
        reference_history::resolve_reference_history_stream,
    )
    .await
    {
        Ok(stream) => stream,
        Err(error) => return reference_payload_refusal(&error),
    };
    if !stream.is_native() {
        return reference_chat_error(
            ScopeErrorCode::NotFound,
            "this pane has no native transcript",
        );
    }
    let identity = read.identity.clone();
    let resolved = ferryx_foundation::blocking::run_blocking(move || {
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(read_and_resolve_reference_image(
            &stream, &identity, &raw_ref,
        ))
    })
    .await;
    match resolved {
        Ok(Ok(image)) => reference_image_response(image, wants_thumbnail).await,
        Ok(Err(error)) => reference_payload_refusal(&error),
        Err(_) => reference_chat_error(
            ScopeErrorCode::Timeout,
            "the transcript read did not finish",
        ),
    }
}

/// The image route's answer: the picture, or its preview when one was asked for and is smaller.
async fn reference_image_response(
    image: crate::remote::reference_chat::DecodedReferenceImage,
    wants_thumbnail: bool,
) -> Response {
    let body = ferryx_foundation::blocking::run_blocking(move || {
        use base64::Engine as _;
        let preview = wants_thumbnail
            .then(|| reference_image_thumbnail(&image.bytes))
            .flatten();
        let is_preview = preview.is_some();
        let media_type = if is_preview {
            "image/png".to_string()
        } else {
            image.media_type
        };
        let bytes = preview.unwrap_or(image.bytes);
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(serde_json::json!({
            "mediaType": media_type,
            "contentBase64": base64::engine::general_purpose::STANDARD.encode(&bytes),
            "byteLength": bytes.len(),
            "thumbnail": is_preview,
        }))
    })
    .await;
    match body {
        Ok(body) => ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response(),
        Err(_) => reference_chat_error(
            ScopeErrorCode::Timeout,
            "the image could not be prepared in time",
        ),
    }
}

fn normalize_workspace_relative_path(raw: &str) -> Option<String> {
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./");
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.chars().any(char::is_control) {
        return None;
    }
    let mut chars = trimmed.chars();
    if matches!((chars.next(), chars.next()), (Some(letter), Some(':')) if letter.is_ascii_alphabetic())
    {
        return None;
    }
    let mut segments = Vec::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
        if REFERENCE_WORKSPACE_FILES_SKIP_DIRS.contains(&segment) {
            return None;
        }
        segments.push(segment);
    }
    (!segments.is_empty()).then(|| segments.join("/"))
}

fn git_ls_workspace_files(root: &Path) -> Option<Vec<String>> {
    use std::io::Read as _;
    use std::process::Stdio;

    let mut child = crate::util::no_window_command("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut buf = Vec::new();
    let read_ok = stdout
        .by_ref()
        .take((REFERENCE_WORKSPACE_FILES_GIT_MAX_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .is_ok();
    let truncated = buf.len() > REFERENCE_WORKSPACE_FILES_GIT_MAX_BYTES;
    if !read_ok || truncated {
        let _ = child.kill();
        let _ = child.wait();
        if !read_ok {
            return None;
        }
        buf.truncate(REFERENCE_WORKSPACE_FILES_GIT_MAX_BYTES);
        if let Some(last_nul) = buf.iter().rposition(|byte| *byte == 0) {
            buf.truncate(last_nul);
        }
    } else {
        let status = child.wait().ok()?;
        if !status.success() {
            return None;
        }
    }
    let mut files = Vec::new();
    for entry in buf.split(|byte| *byte == 0) {
        if entry.is_empty() {
            continue;
        }
        let Ok(raw) = std::str::from_utf8(entry) else {
            continue;
        };
        if let Some(clean) = normalize_workspace_relative_path(raw) {
            files.push(clean);
        }
    }
    Some(files)
}

fn walk_workspace_files(root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut visited = 0usize;
    let mut queue = std::collections::VecDeque::new();
    queue.push_back((root.to_path_buf(), String::new(), 0usize));

    while let Some((dir, prefix, depth)) = queue.pop_front() {
        if visited >= REFERENCE_WORKSPACE_FILES_WALK_MAX_ENTRIES {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<std::fs::DirEntry> = entries.flatten().collect();
        children.sort_by_key(std::fs::DirEntry::file_name);
        for entry in children {
            if visited >= REFERENCE_WORKSPACE_FILES_WALK_MAX_ENTRIES {
                break;
            }
            visited += 1;
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if REFERENCE_WORKSPACE_FILES_SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if file_type.is_dir() && depth < REFERENCE_WORKSPACE_FILES_WALK_MAX_DEPTH {
                queue.push_back((entry.path(), rel, depth + 1));
            } else if file_type.is_file() {
                if let Some(clean) = normalize_workspace_relative_path(&rel) {
                    files.push(clean);
                }
            }
        }
    }
    files
}

pub fn search_workspace_files(root: &Path, query: &str, limit: usize) -> Vec<String> {
    let cap = limit.clamp(1, REFERENCE_WORKSPACE_FILES_MAX_LIMIT);
    let mut candidates = git_ls_workspace_files(root).unwrap_or_else(|| walk_workspace_files(root));
    candidates.sort();
    candidates.dedup();
    // The git index still names a file that was deleted or renamed without being staged.
    let exists = |path: &String| root.join(path).symlink_metadata().is_ok();
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return candidates.into_iter().filter(exists).take(cap).collect();
    }
    let mut ranked: Vec<(u8, usize, String)> = candidates
        .into_iter()
        .filter_map(|path| {
            let lower = path.to_ascii_lowercase();
            if !lower.contains(&needle) {
                return None;
            }
            let basename = lower.rsplit('/').next().unwrap_or(lower.as_str());
            let bucket = if basename.starts_with(&needle) {
                0u8
            } else if basename.contains(&needle) {
                1u8
            } else {
                2u8
            };
            let len = path.len();
            Some((bucket, len, path))
        })
        .collect();
    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    ranked
        .into_iter()
        .map(|(_, _, path)| path)
        .filter(exists)
        .take(cap)
        .collect()
}

/// The folder a file search runs in: the live process folder, else the session's bound folder.
///
/// A session's folder follows its processes and can leave every workspace. A Control device may
/// follow it, because its mentions must resolve where the agent runs, and passes no `jail`; any
/// other device is held to the session's registered workspace, as it is for file reads.
fn workspace_search_root(
    live_cwd: Option<PathBuf>,
    bound_cwd: Option<PathBuf>,
    workspace_id: Option<&str>,
    jail: Option<&SessionRoots>,
) -> Option<PathBuf> {
    let allowed = |dir: &Path| match jail {
        Some(roots) => roots.registered_session_root(workspace_id, dir).is_some(),
        None => true,
    };
    live_cwd
        .into_iter()
        .chain(bound_cwd)
        .find(|dir| dir.is_dir() && allowed(dir))
}

/// GET /api/v1/reference-chat/{sessionId}/workspace-files?q=&limit=
pub async fn reference_chat_workspace_files(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let read = match reference_chat_read_context(&state, &headers, &session_id, &query, false).await
    {
        Ok(read) => read,
        Err(response) => return response.into(),
    };
    if reference_chat_session_is_remote(&state, &session_id).await {
        return reference_chat_error(
            ScopeErrorCode::Unsupported,
            "this session's working directory lives on its paired host; search files through that \
             host's own reference-chat route",
        );
    }
    let live_cwd =
        reference_chat_live_cwd(&state, read.target.target.backend_session_id.as_str()).await;
    let (workspace_id, bound_cwd) = match state
        .session_backend
        .describe_session(read.target.target.backend_session_id.as_str())
        .await
    {
        Ok(details) => (details.workspace_id, details.worktree_path),
        Err(_) => (None, None),
    };
    let jail =
        (read.device.permission != DevicePermission::Control).then(|| SessionRoots::of(&state));
    let filter = query.q.unwrap_or_default();
    let limit = query
        .limit
        .unwrap_or(REFERENCE_WORKSPACE_FILES_MAX_LIMIT)
        .clamp(1, REFERENCE_WORKSPACE_FILES_MAX_LIMIT);
    let searched = ferryx_foundation::blocking::run_blocking(move || {
        let root =
            workspace_search_root(live_cwd, bound_cwd, workspace_id.as_deref(), jail.as_ref());
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(
            root.map(|root| search_workspace_files(&root, &filter, limit))
                .unwrap_or_default(),
        )
    })
    .await;
    match searched {
        Ok(files) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({ "files": files })),
        )
            .into_response(),
        Err(_) => reference_chat_error(
            ScopeErrorCode::Timeout,
            "the workspace file search did not finish",
        ),
    }
}

/// GET /api/v1/reference-chat/{sessionId}/screen
pub async fn reference_chat_screen(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let read = match reference_chat_read_context(&state, &headers, &session_id, &query, false).await
    {
        Ok(read) => read,
        Err(response) => return response.into(),
    };
    match reference_chat_poll_screen(&state, &read.target).await {
        Ok(snapshot) => ([(header::CACHE_CONTROL, "no-store")], Json(snapshot)).into_response(),
        Err(error) => reference_chat_refusal(&error),
    }
}

pub async fn reference_chat_acknowledge_outcome(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let read = match reference_chat_read_context(&state, &headers, &session_id, &query, false).await
    {
        Ok(read) => read,
        Err(response) => return response.into(),
    };
    if read.device.permission != DevicePermission::Control {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot acknowledge an agent outcome",
        );
    }
    if let Err(response) = authenticate_machine_request_async(&state, &headers).await {
        return *response;
    }
    // The phone's acknowledgement marks the daemon's read state too; a pane without a program
    // status mirror is then still acknowledged.
    let read = agent_control_service::acknowledge_read(&state, &session_id);
    state.acknowledge_push(&session_id).await;
    match state
        .session_backend
        .acknowledge_agent_outcome(&session_id)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(crate::remote::backend::OutcomeAckError::NoMirror) if read => {
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            let (status, code) = acknowledge_outcome_failure_status(&error);
            machine_error_with_details(status, code, &error.to_string(), serde_json::Map::new())
        }
    }
}

/// Not found only when the backend no longer knows the session; an owner that
/// cannot be reached or did not answer in time is an upstream failure.
pub fn acknowledge_outcome_failure_status(
    error: &crate::remote::backend::OutcomeAckError,
) -> (StatusCode, &'static str) {
    use crate::remote::backend::OutcomeAckError;
    match error {
        OutcomeAckError::Uncertain(_) => (StatusCode::GATEWAY_TIMEOUT, "TIMEOUT"),
        OutcomeAckError::UnknownSession => (StatusCode::NOT_FOUND, "NOT_FOUND"),
        OutcomeAckError::Unsupported | OutcomeAckError::NoMirror => {
            (StatusCode::UNPROCESSABLE_ENTITY, "UNSUPPORTED")
        }
        OutcomeAckError::Unreachable(_) | OutcomeAckError::Rejected(_) => {
            (StatusCode::BAD_GATEWAY, "HOST_UNAVAILABLE")
        }
    }
}

/// `outcomeUnknown` when `attempt` is a claim whose write may not have happened: the daemon may
/// have died between committing the intent and recording what the write did, so a second answer
/// must not be offered. This is the same predicate `AgentPromptView::answer_status` uses
/// (`agent_control_service::prompt_get`), so the phone and the desktop agree about one card.
pub fn answer_status_from_attempt(
    attempt: Option<&crate::agent_control::pending_input::PendingInputAttempt>,
) -> Option<String> {
    attempt
        .filter(|attempt| {
            attempt.outcome.is_none() || attempt.outcome.as_deref() == Some("outcomeUnknown")
        })
        .map(|_| "outcomeUnknown".to_string())
}

/// The durable row's `answer_status` for one card, read off the runtime (the journal is blocking
/// file I/O under a lock). A gateway with no journal, a card with no row, or a row owned by
/// another pane all answer `None`: nothing is durable here that would refuse a second answer.
pub async fn reference_card_answer_status(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    prompt_id: &str,
) -> Option<String> {
    let services = Arc::clone(state.machine_services.as_ref()?);
    let session_owned = session_id.to_string();
    let prompt_owned = prompt_id.to_string();
    let joined = ferryx_foundation::task::spawn_blocking(move || {
        crate::agent_control::pending_input::get_for_session(
            &services.workspaces.journal,
            &prompt_owned,
            &session_owned,
        )
    })
    .await;
    match joined {
        Ok(Ok(crate::agent_control::pending_input::PendingInputEntry::Owned(record))) => {
            answer_status_from_attempt(record.attempt.as_ref())
        }
        _ => None,
    }
}

/// GET /api/v1/reference-chat/{sessionId}/prompt
///
/// The card is detected in the pane's own session record and remembered, so the answer route can
/// plan against the same card the user saw. A screen with no prompt is a successful read with a
/// null prompt, not an error.
pub async fn reference_chat_prompt(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let read = match reference_chat_read_context(&state, &headers, &session_id, &query, true).await
    {
        Ok(read) => read,
        Err(response) => return response.into(),
    };
    let snapshot = match reference_chat_poll_screen(&state, &read.target).await {
        Ok(snapshot) => snapshot,
        Err(error) => return reference_chat_refusal(&error),
    };
    if !snapshot.is_answerable() {
        return reference_chat_error(
            ScopeErrorCode::RequestConflict,
            "the pane's screen could not be reconstructed, so no card may be answered from it",
        );
    }
    let agent = read.identity.registry_id.clone();
    let session =
        reference_chat_prompt_session_for_screen(&state, &read.identity, &agent, &snapshot.text)
            .await;
    let prompt =
        reference_prompts::reference_open_prompt(&agent, &snapshot.text, &session.borrow())
            .map(reference_prompts::ReferenceOpenPrompt::into_prompt);
    // The public id a card is answered under has to be the one every surface computes, so this
    // read uses the shared occurrence helper rather than the process-local ledger directly: it is
    // the same call the desktop and the generic agent-control read make, so a second occurrence
    // this daemon restarted onto (one already open on the pane) is restored only against the
    // screen that actually shows it, and never renumbers a card under another reader's feet. The
    // id it returns is still just the `prompt.id` wire field.
    //
    // A failed lookup is the route's answer, not a card with a guessed id: two occurrences that
    // both claim this pane, card and revision cannot be told apart, so the read refuses typed
    // before it records or settles either durable row. A screen whose text is empty never reaches
    // this call: `is_answerable` already refused it above, because an unreadable screen cannot
    // carry a revision an answer is checked against. A gateway with no journal is not a null
    // prompt either: the lookup then answers from this process's own occurrence ledger, so a
    // usable screen still reports the ordinary card.
    let prompt = match reference_prompts::reference_prompt_occurrence_after_restart(
        &state,
        &read.target.target.backend_session_id,
        prompt,
        &snapshot.revision,
    )
    .await
    {
        Ok(prompt) => prompt,
        Err(error) => return reference_chat_refusal(&error),
    };
    // The card this read found is recorded on the daemon's answer journal before it is returned,
    // so an answer that follows immediately (the phone's) claims the same row the desktop and the
    // generic agent-control path claim: one card is one at-most-once decision on every surface,
    // and a retry replays the receipt its first delivery produced instead of typing the answer
    // twice. A journal write never fails the read - a card it could not record is refused by the
    // answer path rather than typed unrecorded.
    agent_control_service::record_reference_card(
        &state,
        &session_id,
        &snapshot.revision,
        prompt.as_ref(),
    )
    .await;
    // The card carries the durable row's answer status, so a surface that shows live buttons can
    // still refuse a second answer for a claim whose outcome is unknown. Read after the record
    // above, so the row this read just wrote is the one consulted.
    let mut prompt = prompt;
    if let Some(card) = prompt.as_mut() {
        card.answer_status = reference_card_answer_status(&state, &session_id, &card.id).await;
    }
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "prompt": prompt,
            "screenRevision": snapshot.revision,
            "cols": snapshot.cols,
            "rows": snapshot.rows,
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------------------------
// Mutations
// ---------------------------------------------------------------------------------------------

/// Every `@<staging dir>/<attachment id>/name` mention in `text`, with its attachment id.
pub fn staged_mentions(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.split_whitespace().filter_map(|word| {
        let relative = word
            .strip_prefix('@')?
            .strip_prefix(reference_files::REFERENCE_STAGING_DIR_NAME)?
            .strip_prefix('/')?;
        let (id, _) = relative.split_once('/')?;
        Some((word, id))
    })
}

/// POST /api/v1/reference-chat/{sessionId}/submit
pub async fn reference_chat_submit(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    request: axum::extract::Request,
) -> Response {
    reference_chat_submit_with_runtime(state, session_id, request, reference_chat_runtime()).await
}

pub async fn reference_chat_submit_with_runtime(
    state: Arc<RemoteGatewayState>,
    session_id: String,
    request: axum::extract::Request,
    runtime: &'static ReferenceChatRuntime,
) -> Response {
    reference_chat_submit_with_clock(
        state,
        session_id,
        request,
        runtime,
        Arc::new(reference_input::SystemReferenceClock),
    )
    .await
}

pub async fn reference_chat_submit_with_clock(
    state: Arc<RemoteGatewayState>,
    session_id: String,
    request: axum::extract::Request,
    runtime: &'static ReferenceChatRuntime,
    clock: Arc<dyn reference_input::ReferenceInputClock>,
) -> Response {
    // Admission and staging waits spend the same arrival-relative budget as the input queue.
    let arrived_at_ms = clock.now_ms();
    let (headers, body) = match reference_chat_mutation_body::<
        ReferenceChatMutation<reference_types::ReferenceSubmitPayload>,
    >(request, &state)
    .await
    {
        Ok(parsed) => parsed,
        Err(response) => return response.into(),
    };
    let (device, target) =
        match reference_chat_mutation_context(&state, &headers, &session_id, &body).await {
            Ok(context) => context,
            Err(response) => return response.into(),
        };
    if device.permission != DevicePermission::Control {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot type into a pane",
        );
    }
    let explicit_registry = body
        .registry_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    // Judged now for a prompt answer the client can show at once; the typing gate judges the
    // pane again under its input step, right before the first byte.
    if let Err(error) =
        agent_control_service::typing_gate::refuse_no_agent(&state, &session_id, explicit_registry)
    {
        return reference_chat_result_failure(&body.request_id, &error);
    }
    // The agent the pane runs, as the host detected it, before the one the client named.
    let pane_agent = state
        .machine_services
        .as_ref()
        .and_then(|services| services.sessions.session_agent_type(&session_id))
        .or_else(|| explicit_registry.map(str::to_string));
    let remote_turn = request_is_remote_device(&headers);
    let turn_session = session_id.clone();
    // The pane's OWN bracketed-paste mode, as this host's output hub recorded it: the shaping in
    // input.rs is normative and must not assume a mode the pane never enabled.
    let hub = state.terminal_service.output_hub();
    // A pane this hub does not hold (a session still served by a legacy daemon after a handover)
    // has a mode this host cannot read. Unbracketed, a multi-line message's inner CR would submit
    // its first line as a turn of its own, so it is refused rather than typed in a guessed mode.
    if hub.session_sequence_range(&session_id).is_none()
        && reference_input::reference_composer_body(&body.params.text).contains('\r')
    {
        return reference_chat_result_failure(
            &body.request_id,
            &reference_chat_scope(
                ScopeErrorCode::Unsupported,
                "this pane's paste mode cannot be read on this host, so a multi-line message \
                 cannot be typed as one turn; nothing was typed",
            ),
        );
    }
    // The mode is read inside the target's step (input.rs), not here: a message queued behind
    // another is typed after that one's Enter may have changed it.
    let paste_hub = Arc::clone(hub);
    let paste_session = session_id.clone();
    let authorize = reference_chat_authorize(&state, &headers, &target);
    let request_id = body.request_id.clone();
    let unknown_session = session_id.clone();
    // The transaction runs on its own task: a caller that disconnects drops this handler, and
    // must not cancel the transaction between its paste and its Enter.
    let transaction = ferryx_foundation::task::spawn(async move {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(entered) = &runtime.submit_staging_entered {
            entered.send(()).expect("staging observer");
        }
        let _staging = runtime.staging_sweep.read().await;
        let target_key = reference_types::reference_draft_key(&target);
        // mhc reads `@path` as plain text, so an image reaches its model only as a pasted file.
        // The phone names it by its history reader (`omo`), so the detected agent decides.
        use ferryx_foundation::scoped_contracts::AttachmentMediaType;
        let pastes_images = pane_agent.as_deref() == Some("maho");
        let mut pasted_images = Vec::new();
        let reserved = {
            let mut staged = runtime.staged.lock();
            let mut keys = Vec::new();
            for (word, id) in staged_mentions(&body.params.text) {
                let key = reference_chat_staged_key(&target, id);
                if !staged.get(&key).is_some_and(|entry| {
                    entry.target_key == target_key
                        && !entry.pending
                        && entry.mention_text.trim_end() == word
                }) {
                    return reference_input::ReferenceInputOutcome::NotTyped {
                        error: reference_chat_scope(
                            ScopeErrorCode::NotFound,
                            "a mentioned staged file is no longer available; nothing was typed",
                        ),
                    };
                }
                if !keys.contains(&key) {
                    if let Some(entry) = staged.get(&key).filter(|entry| {
                        pastes_images
                            && matches!(
                                entry.receipt.media_type,
                                AttachmentMediaType::Png
                                    | AttachmentMediaType::Jpeg
                                    | AttachmentMediaType::Webp
                            )
                    }) {
                        if let Some(name) = Path::new(word.trim_start_matches('@')).file_name() {
                            pasted_images.push(reference_input::ReferencePastedImage {
                                mention: word.to_string(),
                                path: entry.dir.join(name).to_string_lossy().into_owned(),
                            });
                        }
                    }
                    keys.push(key);
                }
            }
            for key in &keys {
                if let Some(entry) = staged.get_mut(key) {
                    entry.submitting += 1;
                }
            }
            keys
        };
        let submit = reference_input::ReferenceSubmitRequest {
            target: &target,
            request_id: &body.request_id,
            payload: &body.params,
            bracketed_paste: &move || paste_hub.is_bracketed_paste_enabled(&paste_session),
            // The prompt guard reads the screen INSIDE the target's step (the probe below), so a
            // prompt that appears while this message waits behind earlier input is still seen.
            pasted_images: &pasted_images,
            blocked_prompt: None,
            arrived_at_ms,
            last_typed_at_ms: None,
            authorize: authorize.as_ref(),
        };
        let registry_id = body
            .registry_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let gated_session = target.target.backend_session_id.clone();
        // A person's own send may type while the agent works; never into a shell, a booting or
        // stopped agent, or an open prompt.
        let probe = || {
            agent_control_service::typing_gate::admit(
                &state,
                &target,
                &gated_session,
                registry_id,
                crate::agent_control::delivery::TypingMode::Explicit,
            )
        };
        // Marks the pane's input ledger as each byte goes out, so no supervisor delivery
        // attributes this message's turn to itself.
        let writer = TypingObserver {
            inner: reference_input::ReferenceSessionWriter::new(
                state.session_backend.as_ref(),
                &state.agent_events,
                &body.request_id,
            ),
            typed: std::sync::atomic::AtomicBool::new(false),
        };
        let outcome = runtime
            .input
            .submit_with_probe(&submit, probe, &writer, clock.as_ref())
            .await;
        // Only a submit this call actually typed starts a turn: a refused one typed nothing, and a
        // replayed request id returns its recorded outcome without writing again.
        if remote_turn
            && outcome.is_typed()
            && writer.typed.load(std::sync::atomic::Ordering::Acquire)
        {
            let gateway = Arc::downgrade(&state);
            let session = turn_session;
            state.activity_lease.hold_during_turn(move || {
                let working = gateway.upgrade().is_some_and(|state| {
                    reference_chat_agent_status(&state, &session).as_deref() == Some("working")
                });
                async move { working }
            });
        }
        // A message that may have been typed becomes a visible unknown send that holds the
        // pane's queue until the person resolves it. The draft tracker is left alone, so a real
        // draft is never cleared on its behalf.
        if matches!(
            outcome,
            reference_input::ReferenceInputOutcome::OutcomeUnknown { .. }
        ) && writer.typed.load(std::sync::atomic::Ordering::Acquire)
        {
            if let Err(error) = super::reference_chat_queue::hold_unknown_send(
                &state,
                super::reference_chat_queue::UnknownSend {
                    session_id: unknown_session,
                    request_id: body.request_id.clone(),
                    text: body.params.text.clone(),
                    expected_conversation_id: body.provider_session_id.clone(),
                    registry_id: registry_id.map(str::to_string),
                },
            )
            .await
            {
                tracing::error!(
                    request_id = %body.request_id,
                    message = %error.message,
                    "a send with an unknown outcome was not kept as an unknown row"
                );
            }
        }
        let mut staged = runtime.staged.lock();
        for key in reserved {
            if let Some(entry) = staged.get_mut(&key) {
                entry.submitting -= 1;
                entry.referenced |= !matches!(
                    outcome,
                    reference_input::ReferenceInputOutcome::NotTyped { .. }
                );
            }
        }
        outcome
    });
    reference_chat_transaction_response(&request_id, transaction.await)
}

/// A reference-chat writer that remembers whether it wrote, so the submit can tell a message it
/// typed from a refused or replayed one.
pub struct TypingObserver<'a> {
    pub inner: reference_input::ReferenceSessionWriter<'a>,
    pub typed: std::sync::atomic::AtomicBool,
}

impl reference_input::ReferenceInputWriter for TypingObserver<'_> {
    fn write<'a>(
        &'a self,
        session_id: &'a str,
        data: &'a [u8],
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        self.typed.store(true, std::sync::atomic::Ordering::Release);
        self.inner.write(session_id, data)
    }
}

/// POST /api/v1/reference-chat/{sessionId}/stop
pub async fn reference_chat_stop(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    request: axum::extract::Request,
) -> Response {
    let (headers, body) = match reference_chat_mutation_body::<
        ReferenceChatMutation<reference_types::ReferenceStopPayload>,
    >(request, &state)
    .await
    {
        Ok(parsed) => parsed,
        Err(response) => return response.into(),
    };
    let (device, target) =
        match reference_chat_mutation_context(&state, &headers, &session_id, &body).await {
            Ok(context) => context,
            Err(response) => return response.into(),
        };
    if device.permission != DevicePermission::Control {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot stop a pane's turn",
        );
    }
    let runtime = reference_chat_runtime();
    let authorize = reference_chat_authorize(&state, &headers, &target);
    // Over HTTP the caller's liveness is the request itself: a caller that has gone does not
    // reach the write, and the reauthorization above is what a revoked caller trips.
    let alive = || true;
    let stop = reference_input::ReferenceStopRequest {
        target: &target,
        request_id: &body.request_id,
        payload: &body.params,
        authorize: authorize.as_ref(),
        alive: &alive,
    };
    let writer = reference_input::ReferenceSessionWriter::new(
        state.session_backend.as_ref(),
        &state.agent_events,
        &body.request_id,
    );
    let outcome = runtime.input.stop(&stop, &writer).await;
    reference_chat_input_response(&body.request_id, outcome)
}

/// POST /api/v1/reference-chat/{sessionId}/answer
///
/// The answer is delivered through the daemon's durable answer journal, by the same service the
/// desktop and the generic agent-control op answer through: the claim decides before a key is
/// typed, so an identical retry replays the receipt its first delivery produced and a different
/// answer to the same card is refused with nothing typed. The typing itself still runs inside the
/// SAME per-target step as submit and Stop, through the one shared queue: the fresh screen read,
/// the card's re-detection and every key are one operation, which is what keeps a Stop from
/// landing between them.
pub async fn reference_chat_answer(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    request: axum::extract::Request,
) -> Response {
    let (headers, body) = match reference_chat_mutation_body::<
        ReferenceChatMutation<reference_types::ReferencePromptAnswerPayload>,
    >(request, &state)
    .await
    {
        Ok(parsed) => parsed,
        Err(response) => return response.into(),
    };
    let (device, target) =
        match reference_chat_mutation_context(&state, &headers, &session_id, &body).await {
            Ok(context) => context,
            Err(response) => return response.into(),
        };
    if device.permission != DevicePermission::Control {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot answer a prompt",
        );
    }
    // The answer is delivered by the shared service every other surface answers through, so the
    // claim that decides it is the journal's: this route no longer types through the process-local
    // answer runtime, and a card already answered here (or on the desktop, or by the generic
    // agent-control op) replays that receipt instead of typing a second time.
    let authorize = reference_chat_authorize(&state, &headers, &target);
    let request_id = body.request_id.clone();
    // Owned by its own task, like a submit: a caller that disconnects must not leave a menu moved
    // but unconfirmed, or custom text typed without its Enter.
    let transaction = ferryx_foundation::task::spawn(async move {
        agent_control_service::answer_reference_card(
            &state,
            target,
            body.registry_id,
            body.request_id,
            body.params,
            authorize,
        )
        .await
    });
    let answered = transaction.await.map_err(|error| {
        reference_chat_scope(
            ScopeErrorCode::OperationOutcomeUnknown,
            format!("the answer transaction did not finish; its outcome is unknown: {error}"),
        )
    });
    match answered.and_then(|result| result) {
        Ok(outcome) => reference_chat_input_response(&request_id, outcome),
        Err(error) => reference_chat_result_failure(&request_id, &error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReferencePromptResolvePayload {
    prompt_id: String,
    screen_revision: String,
}

/// POST /api/v1/reference-chat/{sessionId}/prompt/resolve
pub async fn reference_chat_resolve_prompt(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    request: axum::extract::Request,
) -> Response {
    let (headers, body) = match reference_chat_mutation_body::<
        ReferenceChatMutation<ReferencePromptResolvePayload>,
    >(request, &state)
    .await
    {
        Ok(parsed) => parsed,
        Err(response) => return response.into(),
    };
    let (device, _target) =
        match reference_chat_mutation_context(&state, &headers, &session_id, &body).await {
            Ok(context) => context,
            Err(response) => return response.into(),
        };
    if device.permission != DevicePermission::Control {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot resolve an ambiguous prompt",
        );
    }
    let prompt_id = body.params.prompt_id.trim().to_string();
    let screen_revision = body.params.screen_revision.trim().to_string();
    if prompt_id.is_empty() || screen_revision.is_empty() {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "prompt resolve requires promptId and screenRevision",
        );
    }
    match agent_control_service::prompt_resolve_ambiguous(
        &state,
        session_id,
        prompt_id,
        screen_revision,
    )
    .await
    {
        Ok(()) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({ "ok": true })),
        )
            .into_response(),
        Err(error) => reference_chat_refusal(&error),
    }
}

/// POST /api/v1/reference-chat/{sessionId}/files
///
/// The bytes are staged on the OWNING host — this gateway — into the lane's owner-private
/// staging root INSIDE the pane's working directory, and the receipt names the host, an opaque
/// id, the digest, the size and the media type. No absolute path is minted for the client: the
/// mention the agent receives is the staged file's path relative to the pane's cwd.
pub async fn reference_chat_stage_file(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    request: axum::extract::Request,
) -> Response {
    reference_chat_stage_file_with_runtime(state, session_id, request, reference_chat_runtime())
        .await
}

pub async fn reference_chat_stage_file_with_runtime(
    state: Arc<RemoteGatewayState>,
    session_id: String,
    request: axum::extract::Request,
    runtime: &'static ReferenceChatRuntime,
) -> Response {
    let (headers, body) = match reference_chat_mutation_body::<
        ReferenceChatMutation<reference_types::ReferenceFileStagePayload>,
    >(request, &state)
    .await
    {
        Ok(parsed) => parsed,
        Err(response) => return response.into(),
    };
    let (device, target) =
        match reference_chat_mutation_context(&state, &headers, &session_id, &body).await {
            Ok(context) => context,
            Err(response) => return response.into(),
        };
    if device.permission != DevicePermission::Control {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot stage a file for a pane",
        );
    }
    // An SSH-remote pane's working directory is on its paired host, not on this gateway: a path
    // resolved here would stage the bytes on the wrong machine (or report a misleading
    // NOT_FOUND), and the mention typed into the remote agent would name a file it cannot open.
    if reference_chat_session_is_remote(&state, &session_id).await {
        return reference_chat_error(
            ScopeErrorCode::Unsupported,
            "this session's working directory lives on its paired host; a file cannot be staged \
             for it from this gateway",
        );
    }
    // The mention is resolved by the agent from the directory it runs in NOW, which a `cd` after
    // the spawn moves away from the session's spawn worktree. The live cwd of the pane's
    // foreground job (its process group on unix; the shell itself where there is none) is the
    // staging root, and the spawn worktree is only the fallback when that cannot be read.
    let live_cwd = reference_chat_live_cwd(&state, target.target.backend_session_id.as_str()).await;
    let spawn_worktree = state
        .session_backend
        .describe_session(target.target.backend_session_id.as_str())
        .await
        .ok()
        .and_then(|details| details.worktree_path);
    let worktree = match live_cwd.or(spawn_worktree) {
        Some(worktree) => worktree,
        None => {
            return reference_chat_error(
                ScopeErrorCode::Unsupported,
                "this pane has no working directory a staged file could be opened from",
            )
        }
    };
    let ledger = reference_chat_staging_ledger(&state);
    reference_chat_prune_staged(runtime, &worktree, ledger.clone()).await;
    let preview_permit =
        match runtime.reserve_preview() {
            Ok(permit) => permit,
            Err(code) => return reference_chat_refusal(&reference_chat_scope(
                code,
                "the gateway preview handle budget is full; retry after a preview lease expires",
            )),
        };
    let target_key = reference_types::reference_draft_key(&target);
    // Check and reserve under ONE lock, so concurrent stages cannot all observe a free slot.
    let reservation = format!("{target_key}\u{1f}pending-{}", uuid::Uuid::new_v4());
    {
        let mut staged = runtime.staged.lock();
        let (existing_files, existing_turn_bytes) = staged
            .values()
            .filter(|entry| entry.target_key == target_key && !entry.referenced)
            .fold((0usize, 0u64), |(count, bytes), entry| {
                (count + 1, bytes + entry.receipt.size_bytes)
            });
        if let Err(code) = reference_files::reference_file_bounds_check(
            body.params.size_bytes,
            existing_files,
            existing_turn_bytes,
        ) {
            return reference_chat_refusal(&reference_chat_scope(
                code,
                "the staged set for this target is at its limit",
            ));
        }
        staged.insert(
            reservation.clone(),
            ReferenceStagedFile {
                target_key: target_key.clone(),
                dir: PathBuf::new(),
                preview: None,
                display_name: String::new(),
                receipt: AttachmentReceipt {
                    host_id: String::new(),
                    attachment_id: String::new(),
                    sha256: String::new(),
                    size_bytes: body.params.size_bytes,
                    media_type: body.params.media_type,
                },
                staged_at_ms: reference_input::SystemReferenceClock.now_ms(),
                pending: true,
                mention_text: String::new(),
                referenced: false,
                submitting: 0,
            },
        );
    }
    let payload = body.params.clone();
    // The write and its registration run on their own task: a caller that disconnects drops this
    // handler, and must not cancel the stage between its reservation and its registration, which
    // would leave a pending slot counted against the target's bounds but never listed.
    let transaction = ferryx_foundation::task::spawn(async move {
        let host_id = reference_files::reference_host_id();
        let stage_root = worktree.clone();
        let ledger_base = reference_files::reference_staging_base_dir(&worktree);
        let staged = ferryx_foundation::blocking::run_blocking(move || {
            let staged = reference_files::stage_reference_file_with_preview_in(
                &host_id,
                &stage_root,
                &payload,
            );
            if let (Ok(_), Some(ledger)) = (&staged, ledger.as_deref()) {
                if let Err(error) =
                    reference_files::reference_record_staging_base(ledger, &ledger_base)
                {
                    tracing::warn!(
                        "reference chat: staging base not recorded for the sweep: {error}"
                    );
                }
            }
            Ok::<_, ferryx_foundation::ipc_error::IpcError>(staged)
        })
        .await;
        let (receipt, preview) = match staged {
            Ok(Ok(staged)) => staged,
            Ok(Err(code)) => {
                runtime.staged.lock().remove(&reservation);
                return Err(reference_chat_refusal(&reference_chat_scope(
                    code,
                    "the file could not be staged on this host",
                )));
            }
            Err(_) => {
                runtime.staged.lock().remove(&reservation);
                return Err(reference_chat_error(
                    ScopeErrorCode::Unsupported,
                    "the staging thread did not finish",
                ));
            }
        };
        let dir = reference_files::reference_staging_base_dir(&worktree)
            .join(&receipt.receipt.attachment_id);
        let mut staged = runtime.staged.lock();
        staged.remove(&reservation);
        staged.insert(
            reference_chat_staged_key(&target, &receipt.receipt.attachment_id),
            ReferenceStagedFile {
                target_key,
                dir,
                preview: Some(reference_files::ReferencePreviewLease::new(
                    preview,
                    preview_permit,
                )),
                display_name: receipt.display_name.clone(),
                receipt: receipt.receipt.clone(),
                staged_at_ms: reference_input::SystemReferenceClock.now_ms(),
                pending: false,
                mention_text: receipt.mention_text.clone(),
                referenced: false,
                submitting: 0,
            },
        );
        Ok(receipt)
    });
    let receipt = match transaction.await {
        Ok(Ok(receipt)) => receipt,
        Ok(Err(response)) => return response,
        Err(_) => {
            return reference_chat_error(
                ScopeErrorCode::Unsupported,
                "the staging task did not finish",
            )
        }
    };
    reference_chat_result_ok(
        &body.request_id,
        serde_json::json!({
            "receipt": receipt.receipt,
            "displayName": receipt.display_name,
            "mentionText": receipt.mention_text,
        }),
    )
}

/// GET /api/v1/reference-chat/{sessionId}/files
///
/// The target's own staged files that no submitted turn has referenced yet: exactly the set the
/// per-turn bounds count. A client whose stage response was lost (an aborted upload, a reload)
/// rehydrates from here and can then release them explicitly.
pub async fn reference_chat_list_files(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let read = match reference_chat_read_context(&state, &headers, &session_id, &query, false).await
    {
        Ok(read) => read,
        Err(response) => return response.into(),
    };
    let target_key = reference_types::reference_draft_key(&read.target);
    let mut files = {
        let staged = reference_chat_runtime().staged.lock();
        staged
            .values()
            .filter(|entry| entry.target_key == target_key && !entry.pending && !entry.referenced)
            .map(|entry| {
                (
                    entry.staged_at_ms,
                    serde_json::json!({
                        "receipt": entry.receipt,
                        "displayName": entry.display_name,
                        "mentionText": entry.mention_text,
                    }),
                )
            })
            .collect::<Vec<_>>()
    };
    files.sort_by_key(|(staged_at, _)| *staged_at);
    let files: Vec<_> = files.into_iter().map(|(_, file)| file).collect();
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({ "files": files })),
    )
        .into_response()
}

/// GET /api/v1/reference-chat/{sessionId}/files/{fileId}
pub async fn reference_chat_preview_file(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath((session_id, file_id)): AxumPath<(String, String)>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let read = match reference_chat_read_context(&state, &headers, &session_id, &query, false).await
    {
        Ok(read) => read,
        Err(response) => return response.into(),
    };
    let runtime = reference_chat_runtime();
    let entry = {
        let staged = runtime.staged.lock();
        staged
            .get(&reference_chat_staged_key(&read.target, &file_id))
            .filter(|entry| !entry.pending)
            .and_then(|entry| {
                Some((
                    Arc::clone(entry.preview.as_ref()?),
                    entry.display_name.clone(),
                    entry.receipt.clone(),
                ))
            })
    };
    let Some((preview, display_name, receipt)) = entry else {
        return reference_chat_error(
            ScopeErrorCode::NotFound,
            "no staged file of that id belongs to this target",
        );
    };
    let expected_receipt = receipt.clone();
    let bytes = ferryx_foundation::blocking::run_blocking(move || {
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(preview.read(&expected_receipt))
    })
    .await;
    let bytes = match bytes {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(ScopeErrorCode::PayloadTooLarge)) => {
            return reference_chat_error(
                ScopeErrorCode::PayloadTooLarge,
                "the staged file is larger than a preview may carry",
            )
        }
        _ => {
            return reference_chat_error(
                ScopeErrorCode::NotFound,
                "the staged file is no longer readable",
            )
        }
    };
    use base64::Engine as _;
    let content = base64::engine::general_purpose::STANDARD.encode(&bytes);
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "receipt": receipt,
            "displayName": display_name,
            "sizeBytes": bytes.len(),
            "contentBase64": content,
        })),
    )
        .into_response()
}

/// DELETE /api/v1/reference-chat/{sessionId}/files/{fileId}
///
/// Deletion is always explicit and never implicit: a failed send deletes nothing, and only this
/// route removes a staged file.
pub async fn reference_chat_delete_file(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath((session_id, file_id)): AxumPath<(String, String)>,
    query: Result<Query<ReferenceChatReadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match reference_chat_read_query(query) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    // No liveness check: a staged file of an exited session must stay releasable, and the
    // registry key below already ties the file to its own target.
    let read =
        match reference_chat_read_context_with(&state, &headers, &session_id, &query, false, false)
            .await
        {
            Ok(read) => read,
            Err(response) => return response.into(),
        };
    if read.device.permission != DevicePermission::Control {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot delete a staged file",
        );
    }
    let runtime = reference_chat_runtime();
    let key = reference_chat_staged_key(&read.target, &file_id);
    let entry = {
        let mut staged = runtime.staged.lock();
        match staged.get(&key) {
            Some(entry) if entry.referenced || entry.submitting > 0 => {
                return reference_chat_error(
                    ScopeErrorCode::ControlConflict,
                    "a submitted or in-flight file cannot be deleted by draft cleanup",
                );
            }
            Some(entry) if !entry.pending => staged.remove(&key),
            Some(_) => {
                return reference_chat_error(
                    ScopeErrorCode::NotFound,
                    "that staged file of this target is still being written",
                );
            }
            None => None,
        }
    };
    // The key is scoped to this target, so an id it does not hold (already deleted, or dropped by
    // the TTL prune) is already gone from this target: the delete succeeds without touching any
    // other target's file.
    let Some(entry) = entry else {
        return (
            StatusCode::NO_CONTENT,
            [(header::CACHE_CONTROL, "no-store")],
        )
            .into_response();
    };
    let dir = entry.dir.clone();
    let removed = ferryx_foundation::blocking::run_blocking(move || {
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(
            reference_files::reference_cancel_staged_file(&dir),
        )
    })
    .await
    .unwrap_or(false);
    if !removed {
        // Keep the entry: the bytes are still on disk, so a retried DELETE (or the TTL prune)
        // must still be able to find and remove them.
        runtime.staged.lock().insert(key, entry);
        return reference_chat_error(
            ScopeErrorCode::Unsupported,
            "the staged file could not be removed from this host",
        );
    }
    (
        StatusCode::NO_CONTENT,
        [(header::CACHE_CONTROL, "no-store")],
    )
        .into_response()
}

pub struct ReferenceControlPane {
    pub state: Arc<RemoteGatewayState>,
    pub target: reference_types::ReferenceTargetRef,
    pub request_id: String,
}

impl reference_control::ControlPane for ReferenceControlPane {
    fn write<'a>(&'a self, data: &'a [u8]) -> BoxFuture<'a, Result<(), String>> {
        self.state.agent_events.note_input(
            &self.target.target.backend_session_id,
            Some(&self.request_id),
        );
        self.state
            .session_backend
            .write_input(&self.target.target.backend_session_id, data)
    }

    fn screen<'a>(&'a self) -> BoxFuture<'a, Option<String>> {
        let state = Arc::clone(&self.state);
        let target = self.target.clone();
        Box::pin(async move {
            reference_chat_snapshot_screen(&state, &target)
                .await
                .ok()
                .map(|snapshot| snapshot.text)
        })
    }
}

/// POST /api/v1/reference-chat/{sessionId}/control
///
/// The body is `{ requestId, target, registryId, controlId, valueId }`. The host maps those
/// ids to a provider command. A second in-flight apply for the same target is
/// CONTROL_CONFLICT. The same request id replays the recorded outcome and does not type again.
pub async fn reference_chat_control(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    request: axum::extract::Request,
) -> Response {
    let (headers, body) =
        match reference_chat_mutation_body::<reference_control::ControlRequest>(request, &state)
            .await
        {
            Ok(parsed) => parsed,
            Err(response) => return response.into(),
        };
    let device = match authenticate_machine_request_async(&state, &headers).await {
        Ok(device) => device,
        Err(response) => return *response,
    };
    if device.permission != DevicePermission::Control {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot apply a composer control",
        );
    }
    if body.request_id.trim().is_empty() {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "a control apply names no request id",
        );
    }
    let Some(named) = body.target.as_ref() else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "a control apply names no target",
        );
    };
    if named.backend_session_id != session_id {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "the control target names a different backend session than the route",
        );
    }
    let epoch = named.epoch.0.to_string();
    let target = match reference_chat_target(
        &session_id,
        Some(named.host_id.as_str()),
        Some(named.owner_id.as_str()),
        Some(epoch.as_str()),
        body.provider_session_id.as_deref(),
        state.reference_owner_id.as_str(),
        state
            .daemon_epoch
            .load(std::sync::atomic::Ordering::Acquire),
    ) {
        Ok(target) => target,
        Err(error) => return reference_chat_refusal(&error),
    };
    if let Err(error) = reference_chat_ensure_visible(&state, &device, &session_id).await {
        return reference_chat_refusal(&error);
    }
    if let Err(error) = reference_chat_ensure_live(&state, &session_id).await {
        return reference_chat_refusal(&error);
    }
    if let Err(error) = reference_chat_ensure_provider(&state, &target) {
        return reference_chat_refusal(&error);
    }
    let identity = reference_chat_identity(&state, &target, Some(body.registry_id.as_str())).await;
    let home = reference_chat_history_home(&state).map(|path| path.to_string_lossy().into_owned());
    let authorize = reference_chat_authorize(&state, &headers, &target);
    let pane = ReferenceControlPane {
        state: Arc::clone(&state),
        target: target.clone(),
        request_id: body.request_id.clone(),
    };
    let runtime = reference_chat_runtime();
    let composer = &runtime.composer;
    let queue = &runtime.input;
    let check = reference_control::AsyncControlAuthorizer(move || {
        let authorize = Arc::clone(&authorize);
        async move { authorize.authorize().await.map_err(|error| error.message) }
    });
    let outcome = composer
        .apply(reference_control::ControlApply {
            target: &target,
            registry_id: &body.registry_id,
            control_id: &body.control_id,
            value_id: &body.value_id,
            request_id: &body.request_id,
            cwd: identity.cwd.as_deref(),
            home: home.as_deref(),
            queue,
            pane: &pane,
            clock: &reference_control::SystemDiscoveryClock,
            authorize: &check,
        })
        .await;
    match outcome {
        reference_control::ControlRouteOutcome::Busy => reference_chat_result_failure(
            &body.request_id,
            &reference_chat_scope(
                ScopeErrorCode::ControlConflict,
                "another control apply is in flight for this pane",
            ),
        ),
        reference_control::ControlRouteOutcome::Settled(disposition) => reference_chat_result_ok(
            &body.request_id,
            reference_control::outcome_data(&disposition),
        ),
    }
}

#[cfg(test)]
mod workspace_search_root_tests {
    use super::*;

    #[test]
    fn only_a_control_device_follows_the_live_folder_out_of_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let bound = dir.path().join("workspace");
        let inside = bound.join("src");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let registry = crate::worktree::WorkspaceRegistry::new();
        registry.register("ws", &bound).unwrap();
        let roots = SessionRoots {
            registry,
            machine: None,
        };
        let root = |live: &Path, jail: Option<&SessionRoots>| {
            workspace_search_root(
                Some(live.to_path_buf()),
                Some(bound.clone()),
                Some("ws"),
                jail,
            )
        };

        assert_eq!(root(&outside, Some(&roots)), Some(bound.clone()));
        assert_eq!(root(&outside, None), Some(outside.clone()));
        assert_eq!(root(&inside, Some(&roots)), Some(inside.clone()));
    }
}
