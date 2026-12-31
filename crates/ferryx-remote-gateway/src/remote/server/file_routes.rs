//! File read, write, list and mkdir boundaries.

use super::*;

/// Serves one byte range of a regular host file to an authenticated machine peer.
/// The peer already holds terminal control of this host; admission matches paste-upload.
pub async fn file_read_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    use crate::paired_host::file_read as fr;
    let admission = crate::remote::workspace_api::admit(
        state.clone(),
        headers.clone(),
        false,
        &uuid::Uuid::new_v4().to_string(),
    )
    .await?;
    let body = project_body(request, &admission).await?;
    let req: crate::remote::machine_protocol::FileReadRequest =
        crate::remote::machine_protocol::decode_json(
            &body,
            crate::remote::machine_protocol::MACHINE_JSON_MAX_BYTES,
        )
        .map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    ensure_file_read_session_is_host_local(state.session_backend.as_ref(), &req).await?;
    let mut req = req;
    let session_base = file_read_session_base(state.session_backend.as_ref(), &req).await?;
    apply_file_read_session_base(&mut req, session_base.as_deref());
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let outcome = ferryx_foundation::blocking::run_blocking(move || {
        Ok(fr::serve_host_read(
            &req,
            home.as_deref(),
            session_base.as_deref(),
        ))
    })
    .await
    .map_err(|_| {
        machine_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
    })?;
    match outcome {
        Ok(result) => Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)).into_response()),
        Err(error) => Err(machine_error(
            StatusCode::from_u16(error.status()).unwrap_or(StatusCode::BAD_REQUEST),
            error.code(),
        )
        .into()),
    }
}

/// Serves one text file from a session's or managed worktree's root to any live paired device
/// (View or Control, mirror or machine scope), so a phone can open the file links its chat shows.
/// The read is jailed and text-only (`worktree_file_read`); `file_read_boundary` stays
/// machine-only. A Mirror device must be able to see the root: a session root must be
/// mirror-exposed, and a worktree root needs Control permission or a mirror-exposed session
/// running in it; anything else is answered like an unknown session.
pub async fn worktree_file_read_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    use crate::remote::worktree_file_read::{self as wfr, ReadRoot, WorktreeFileReadError as E};
    let deadline = tokio::time::Instant::now() + Duration::from_secs(35);
    let gateway_timeout = || machine_error(StatusCode::GATEWAY_TIMEOUT, "TIMEOUT");
    let token = extract_token(&headers);
    let permit = crate::remote::workspace_api::AUTH_SLOTS
        .clone()
        .try_acquire_owned()
        .map_err(|_| machine_error(StatusCode::TOO_MANY_REQUESTS, "CAPACITY_EXCEEDED"))?;
    let auth_state = state.clone();
    let (device, mut revoked) = tokio::time::timeout_at(
        deadline,
        ferryx_foundation::blocking::run_blocking(move || {
            let _permit = permit;
            Ok(token
                .and_then(|token| auth_state.auth_manager.validate_token(&token).ok())
                .and_then(|device| {
                    let revoked = auth_state.auth_manager.device_revocation(&device.id).ok()?;
                    Some((device, revoked))
                }))
        }),
    )
    .await
    .map_err(|_| gateway_timeout())?
    .map_err(|_| E::Unavailable)?
    .ok_or_else(|| machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED"))?;
    let body = tokio::time::timeout_at(
        deadline,
        axum::body::to_bytes(
            request.into_body(),
            crate::remote::machine_protocol::MACHINE_JSON_MAX_BYTES,
        ),
    )
    .await
    .map_err(|_| gateway_timeout())?
    .map_err(|_| machine_error(StatusCode::PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE"))?;
    let req: wfr::WorktreeFileReadRequest =
        serde_json::from_slice(&body).map_err(|_| E::InvalidRequest)?;
    let root_req = req.root()?;
    let root_lookup = async {
        match root_req {
            ReadRoot::Session(id) => {
                // A machine-only session is answered exactly like an unknown one for a Mirror
                // device, before anything else is looked up, so the route is no existence oracle.
                reference_chat_ensure_visible(&state, &device, &id)
                    .await
                    .map_err(|_| Refusal::from(E::SessionNotFound))?;
                if crate::terminal::paired_runtime::Runtime::owns(&id) {
                    return Err(E::UnsupportedRemote.into());
                }
                let details = state
                    .session_backend
                    .describe_session(&id)
                    .await
                    .map_err(|_| Refusal::from(E::SessionNotFound))?;
                if details
                    .workspace_id
                    .as_deref()
                    .is_some_and(workspace_runs_off_host)
                {
                    return Err(E::UnsupportedRemote.into());
                }
                let cwd = details
                    .worktree_path
                    .ok_or_else(|| Refusal::from(E::WorktreeNotFound))?;
                let raw_cwd = cwd.clone();
                let session_cwd = cwd.clone();
                let roots = SessionRoots::of(&state);
                let workspace_id = details.workspace_id;
                let root = ferryx_foundation::blocking::run_blocking(move || {
                    Ok(roots.registered_session_root(workspace_id.as_deref(), &cwd))
                })
                .await
                .map_err(|_| Refusal::from(E::Unavailable))?;
                Ok::<_, Refusal>((root, vec![raw_cwd], Some(id), Some(session_cwd)))
            }
            ReadRoot::Worktree { workspace_id, slug } => {
                if workspace_runs_off_host(&workspace_id) {
                    return Err(E::UnsupportedRemote.into());
                }
                let roots = SessionRoots::of(&state);
                let mirror_only = device.access_scope == DeviceAccessScope::Mirror;
                let resolved = ferryx_foundation::blocking::run_blocking(move || {
                    Ok(roots.registered_worktree_root(&workspace_id, &slug, mirror_only))
                })
                .await
                .map_err(|_| Refusal::from(E::Unavailable))?;
                let root = if device.access_scope == DeviceAccessScope::Mirror
                    && device.permission != DevicePermission::Control
                {
                    // A missing worktree and one this device cannot see get the same answer, so the
                    // route is no existence oracle for worktrees either.
                    let root = resolved.ok_or_else(|| Refusal::from(E::SessionNotFound))?;
                    if !worktree_has_visible_session(&state, &device, &root).await {
                        return Err(E::SessionNotFound.into());
                    }
                    root
                } else {
                    resolved.ok_or_else(|| Refusal::from(E::WorktreeNotFound))?
                };
                Ok::<_, Refusal>((Some(root), Vec::new(), None, None))
            }
        }
    };
    let (root, aliases, session_id, session_cwd) = tokio::select! {
        biased;
        _ = revoked.wait_for(|revoked| *revoked) => {
            return Err(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED").into());
        }
        resolved = tokio::time::timeout_at(deadline, root_lookup) => {
            resolved.map_err(|_| gateway_timeout())??
        }
    };
    let home = reference_chat_history_home(&state);
    // `~` is the host user's home for every device; the root jail below still applies.
    let requested = crate::remote::shown_path::expand_tilde(&req.path, home.as_deref())
        .to_string_lossy()
        .into_owned();
    // For an asset request `path` is the document: it is authorized and read as text first.
    let options = if req.asset_refs.is_empty() {
        req.options()
    } else {
        wfr::ReadOptions::default()
    };
    // Only a Control device reading through a session may leave the worktree.
    let outside_session = session_id
        .as_deref()
        .filter(|_| device.permission == DevicePermission::Control);
    let read = async {
        let live_cwd = match session_id
            .as_deref()
            .filter(|_| wfr::is_pure_relative(&requested))
        {
            Some(id) => state.session_backend.live_cwd(id).await,
            None => None,
        };
        let in_root = match root.clone() {
            Some(root) => {
                let (path, aliases, options) =
                    (requested.clone(), aliases.clone(), options.clone());
                ferryx_foundation::blocking::run_blocking(move || {
                    Ok(read_under_root(&root, &aliases, live_cwd, &path, &options))
                })
                .await
                .map_err(|_| E::Unavailable)
                .and_then(|read| read)
            }
            // A session outside every workspace has no jail to read under.
            None if outside_session.is_some() => Err(E::OutsideWorktree),
            None => Err(E::WorktreeNotFound),
        };
        let (error, sid) = match (in_root, outside_session) {
            (Err(error @ (E::OutsideWorktree | E::NotFound)), Some(sid)) => (error, sid),
            (result, _) => return result,
        };
        // A relative path that is missing under the root can still be a file next to a session
        // whose shell left the root.
        if error == E::NotFound && !wfr::is_pure_relative(&requested) {
            return Err(error);
        }
        let cwd = state
            .session_backend
            .live_cwd(sid)
            .await
            .or_else(|| session_cwd.clone());
        if error == E::NotFound {
            let (root, cwd) = (root.clone(), cwd.clone());
            let inside = ferryx_foundation::blocking::run_blocking(move || {
                Ok(match (root, cwd) {
                    (Some(root), Some(cwd)) => std::fs::canonicalize(root)
                        .and_then(|root| Ok((root, std::fs::canonicalize(cwd)?)))
                        .is_ok_and(|(root, cwd)| wfr::path_starts_with(&cwd, &root)),
                    _ => false,
                })
            })
            .await
            .map_err(|_| E::Unavailable)?;
            if inside {
                return Err(error);
            }
        }
        // The same path on this disk is a different file from the one a remote session showed.
        if reference_chat_session_is_remote(&state, sid).await {
            return Err(E::UnsupportedRemote);
        }
        let not_shown = if error == E::NotFound {
            E::NotFound
        } else {
            E::NotShownInSession
        };
        let Some(shown) =
            crate::remote::shown_path::ShownPath::new(&requested, home.as_deref(), cwd.as_deref())
        else {
            return Err(not_shown);
        };
        let target = shown.target().to_path_buf();
        if !session_shown_path(&state, sid, req.registry_id.as_deref(), shown).await? {
            return Err(not_shown);
        }
        let options = options.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            Ok(wfr::read_outside_worktree_shown(&target, &options))
        })
        .await
        .map_err(|_| E::Unavailable)?
    };
    let outcome = tokio::select! {
        biased;
        _ = revoked.wait_for(|revoked| *revoked) => {
            return Err(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED").into());
        }
        outcome = tokio::time::timeout_at(deadline, read) => outcome,
    };
    let mut file = outcome.map_err(|_| gateway_timeout())??;
    if !req.asset_refs.is_empty() {
        let (root, chain, options) = (root.clone(), req.asset_refs.clone(), req.options());
        let asset = ferryx_foundation::blocking::run_blocking(move || {
            Ok(wfr::read_document_asset(
                root.as_deref(),
                &file,
                &chain,
                &options,
            ))
        });
        file = tokio::select! {
            biased;
            _ = revoked.wait_for(|revoked| *revoked) => {
                return Err(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED").into());
            }
            asset = tokio::time::timeout_at(deadline, asset) => {
                asset.map_err(|_| gateway_timeout())?.map_err(|_| E::Unavailable)??
            }
        };
    }
    if *revoked.borrow() {
        return Err(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED").into());
    }
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(file)).into_response())
}

/// Opens a capability-token HTTP Range media stream (`POST /api/v1/workspace/worktree-file-stream-open`)
/// under the exact same device authorization, worktree jail, and `session_shown_path` rules as
/// [`worktree_file_read_boundary`], without the 8 MiB whole-file ceiling for video, audio, and PDF.
pub async fn worktree_file_stream_open_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    use crate::remote::worktree_file_read::{self as wfr, ReadRoot, WorktreeFileReadError as E};
    use crate::remote::worktree_file_stream as wfs;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(35);
    let gateway_timeout = || machine_error(StatusCode::GATEWAY_TIMEOUT, "TIMEOUT");
    let token = extract_token(&headers);
    let permit = crate::remote::workspace_api::AUTH_SLOTS
        .clone()
        .try_acquire_owned()
        .map_err(|_| machine_error(StatusCode::TOO_MANY_REQUESTS, "CAPACITY_EXCEEDED"))?;
    let auth_state = state.clone();
    let (device, mut revoked) = tokio::time::timeout_at(
        deadline,
        ferryx_foundation::blocking::run_blocking(move || {
            let _permit = permit;
            Ok(token
                .and_then(|token| auth_state.auth_manager.validate_token(&token).ok())
                .and_then(|device| {
                    let revoked = auth_state.auth_manager.device_revocation(&device.id).ok()?;
                    Some((device, revoked))
                }))
        }),
    )
    .await
    .map_err(|_| gateway_timeout())?
    .map_err(|_| E::Unavailable)?
    .ok_or_else(|| machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED"))?;

    let body = tokio::time::timeout_at(
        deadline,
        axum::body::to_bytes(
            request.into_body(),
            crate::remote::machine_protocol::MACHINE_JSON_MAX_BYTES,
        ),
    )
    .await
    .map_err(|_| gateway_timeout())?
    .map_err(|_| machine_error(StatusCode::PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE"))?;
    let req: wfs::WorktreeFileStreamOpenRequest =
        serde_json::from_slice(&body).map_err(|_| E::InvalidRequest)?;
    let root_req = req.root()?;

    let root_lookup = async {
        match root_req {
            ReadRoot::Session(id) => {
                reference_chat_ensure_visible(&state, &device, &id)
                    .await
                    .map_err(|_| Refusal::from(E::SessionNotFound))?;
                if crate::terminal::paired_runtime::Runtime::owns(&id) {
                    return Err(E::UnsupportedRemote.into());
                }
                let details = state
                    .session_backend
                    .describe_session(&id)
                    .await
                    .map_err(|_| Refusal::from(E::SessionNotFound))?;
                if details
                    .workspace_id
                    .as_deref()
                    .is_some_and(workspace_runs_off_host)
                {
                    return Err(E::UnsupportedRemote.into());
                }
                let cwd = details
                    .worktree_path
                    .ok_or_else(|| Refusal::from(E::WorktreeNotFound))?;
                let raw_cwd = cwd.clone();
                let session_cwd = cwd.clone();
                let roots = SessionRoots::of(&state);
                let workspace_id = details.workspace_id;
                let root = ferryx_foundation::blocking::run_blocking(move || {
                    Ok(roots.registered_session_root(workspace_id.as_deref(), &cwd))
                })
                .await
                .map_err(|_| Refusal::from(E::Unavailable))?;
                Ok::<_, Refusal>((root, vec![raw_cwd], Some(id), Some(session_cwd)))
            }
            ReadRoot::Worktree { workspace_id, slug } => {
                if workspace_runs_off_host(&workspace_id) {
                    return Err(E::UnsupportedRemote.into());
                }
                let roots = SessionRoots::of(&state);
                let mirror_only = device.access_scope == DeviceAccessScope::Mirror;
                let resolved = ferryx_foundation::blocking::run_blocking(move || {
                    Ok(roots.registered_worktree_root(&workspace_id, &slug, mirror_only))
                })
                .await
                .map_err(|_| Refusal::from(E::Unavailable))?;
                let root = if device.access_scope == DeviceAccessScope::Mirror
                    && device.permission != DevicePermission::Control
                {
                    let root = resolved.ok_or_else(|| Refusal::from(E::SessionNotFound))?;
                    if !worktree_has_visible_session(&state, &device, &root).await {
                        return Err(E::SessionNotFound.into());
                    }
                    root
                } else {
                    resolved.ok_or_else(|| Refusal::from(E::WorktreeNotFound))?
                };
                Ok::<_, Refusal>((Some(root), Vec::new(), None, None))
            }
        }
    };

    let (root, aliases, session_id, session_cwd) = tokio::select! {
        biased;
        _ = revoked.wait_for(|revoked| *revoked) => {
            return Err(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED").into());
        }
        resolved = tokio::time::timeout_at(deadline, root_lookup) => {
            resolved.map_err(|_| gateway_timeout())??
        }
    };

    let home = reference_chat_history_home(&state);
    let requested = crate::remote::shown_path::expand_tilde(&req.path, home.as_deref())
        .to_string_lossy()
        .into_owned();
    let outside_session = session_id
        .as_deref()
        .filter(|_| device.permission == DevicePermission::Control);

    let open = async {
        let live_cwd = match session_id
            .as_deref()
            .filter(|_| wfr::is_pure_relative(&requested))
        {
            Some(id) => state.session_backend.live_cwd(id).await,
            None => None,
        };
        let in_root = match root.clone() {
            Some(root) => {
                let (path, aliases) = (requested.clone(), aliases.clone());
                ferryx_foundation::blocking::run_blocking(move || {
                    Ok(open_stream_under_root(&root, &aliases, live_cwd, &path))
                })
                .await
                .map_err(|_| E::Unavailable)
                .and_then(|res| res)
            }
            None if outside_session.is_some() => Err(E::OutsideWorktree),
            None => Err(E::WorktreeNotFound),
        };
        let (error, sid) = match (in_root, outside_session) {
            (Err(error @ (E::OutsideWorktree | E::NotFound)), Some(sid)) => (error, sid),
            (result, _) => return result,
        };
        if error == E::NotFound && !wfr::is_pure_relative(&requested) {
            return Err(error);
        }
        let cwd = state
            .session_backend
            .live_cwd(sid)
            .await
            .or_else(|| session_cwd.clone());
        if error == E::NotFound {
            let (root, cwd) = (root.clone(), cwd.clone());
            let inside = ferryx_foundation::blocking::run_blocking(move || {
                Ok(match (root, cwd) {
                    (Some(root), Some(cwd)) => std::fs::canonicalize(root)
                        .and_then(|root| Ok((root, std::fs::canonicalize(cwd)?)))
                        .is_ok_and(|(root, cwd)| wfr::path_starts_with(&cwd, &root)),
                    _ => false,
                })
            })
            .await
            .map_err(|_| E::Unavailable)?;
            if inside {
                return Err(error);
            }
        }
        if reference_chat_session_is_remote(&state, sid).await {
            return Err(E::UnsupportedRemote);
        }
        let not_shown = if error == E::NotFound {
            E::NotFound
        } else {
            E::NotShownInSession
        };
        let Some(shown) =
            crate::remote::shown_path::ShownPath::new(&requested, home.as_deref(), cwd.as_deref())
        else {
            return Err(not_shown);
        };
        let target = shown.target().to_path_buf();
        if !session_shown_path(&state, sid, req.registry_id.as_deref(), shown).await? {
            return Err(not_shown);
        }
        ferryx_foundation::blocking::run_blocking(move || {
            Ok(wfs::open_stream_outside_worktree_shown(&target))
        })
        .await
        .map_err(|_| E::Unavailable)?
    };

    let outcome = tokio::select! {
        biased;
        _ = revoked.wait_for(|revoked| *revoked) => {
            return Err(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED").into());
        }
        outcome = tokio::time::timeout_at(deadline, open) => outcome,
    };
    let opened = outcome.map_err(|_| gateway_timeout())??;
    if *revoked.borrow() {
        return Err(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED").into());
    }
    let Some(payload) = state
        .worktree_file_streams
        .register(device.id, opened, revoked)
    else {
        return Err(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED").into());
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(payload)).into_response())
}

fn open_stream_under_root(
    root: &Path,
    aliases: &[PathBuf],
    live_cwd: Option<PathBuf>,
    path: &str,
) -> Result<
    crate::remote::worktree_file_stream::OpenedStreamFile,
    crate::remote::worktree_file_read::WorktreeFileReadError,
> {
    use crate::remote::worktree_file_read as wfr;
    use crate::remote::worktree_file_stream as wfs;
    if let Some(live_cwd) = live_cwd {
        if let (Ok(canonical_root), Ok(canonical_live)) =
            (std::fs::canonicalize(root), std::fs::canonicalize(live_cwd))
        {
            if canonical_live != canonical_root
                && wfr::path_starts_with(&canonical_live, &canonical_root)
            {
                let from_cwd =
                    wfs::open_stream_in_root(root, aliases, Some(&canonical_live), path);
                if !matches!(from_cwd, Err(wfr::WorktreeFileReadError::NotFound)) {
                    return from_cwd;
                }
            }
        }
    }
    wfs::open_stream_in_root(root, aliases, None, path)
}

/// Serves `GET` / `HEAD /api/v1/workspace/worktree-file-stream/{token}`.
///
/// The 256-bit random capability token authorizes reads of the single opened file without
/// placing a long-lived device bearer token into `<video src>` URLs, while re-verifying on every
/// request both the open-time revocation/downgrade watch and disk-backed device liveness
/// (including cross-process revocation journal and idle expiry).
pub async fn worktree_file_stream_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    method: axum::http::Method,
    axum::extract::Path(stream_token): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(record) = state.worktree_file_streams.lookup(&stream_token) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if record.is_revoked() {
        state.worktree_file_streams.revoke(&stream_token);
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let device_id = record.device_id.clone();
    let auth_state = Arc::clone(&state);
    let active = ferryx_foundation::blocking::run_blocking(move || {
        Ok(auth_state
            .auth_manager
            .is_device_active(&device_id)
            .unwrap_or(false))
    })
    .await
    .unwrap_or(false);
    if !active || record.is_revoked() {
        state.worktree_file_streams.revoke_device(&record.device_id);
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(permit) = state.worktree_file_streams.try_acquire_stream() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    crate::remote::worktree_file_stream::serve_stream_response(
        method,
        &headers,
        record,
        permit,
        Arc::clone(&state.worktree_file_streams),
    )
    .await
}

/// Serves `DELETE /api/v1/workspace/worktree-file-stream/{token}`.
///
/// Requires a valid device bearer token and revokes the stream only if owned by the caller
/// (or by a `Control` device). Returns `204` without acting as a token existence oracle.
pub async fn worktree_file_stream_delete_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    axum::extract::Path(stream_token): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Response {
    let token = extract_token(&headers);
    let Ok(permit) = crate::remote::workspace_api::AUTH_SLOTS
        .clone()
        .try_acquire_owned()
    else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let auth_state = Arc::clone(&state);
    let device = ferryx_foundation::blocking::run_blocking(move || {
        let _permit = permit;
        Ok(token.and_then(|t| auth_state.auth_manager.validate_token(&t).ok()))
    })
    .await
    .ok()
    .flatten();
    let Some(device) = device else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let is_control = device.permission == crate::remote::auth::DevicePermission::Control;
    state
        .worktree_file_streams
        .revoke_if_authorized(&stream_token, &device.id, is_control);
    StatusCode::NO_CONTENT.into_response()
}

/// Resolves the canonical directory a session's files may be read from: its bound cwd, but only
/// when that lies inside the repository root or a registered worktree of the workspace the
/// session belongs to. A machine session's cwd follows the agent's live process cwd, which can leave every
/// workspace (`$HOME`, `/`), and a session with no registered workspace has no jail at all;
/// both answer `None`. Blocks on the filesystem and `git worktree list`.
///
/// The workspace is looked up in the mirror registry first, then in the daemon's machine catalog
/// (`registerProject`, `register_machine`, hub lanes), which a daemon without a desktop app is
/// the only source of; the same fallback the terminal spawn path uses.
#[derive(Clone)]
pub struct SessionRoots {
    pub registry: crate::worktree::WorkspaceRegistry,
    pub machine: Option<Arc<crate::daemon::workspace_service::DaemonWorkspaceService>>,
}

impl SessionRoots {
    pub fn of(state: &RemoteGatewayState) -> Self {
        Self {
            registry: state.workspace_registry.clone(),
            machine: state
                .machine_services
                .as_ref()
                .map(|services| Arc::clone(&services.workspaces)),
        }
    }

    pub fn registered_session_root(
        &self,
        workspace_id: Option<&str>,
        cwd: &Path,
    ) -> Option<PathBuf> {
        let workspace_id = workspace_id?;
        let manager = match self.registry.manager(workspace_id) {
            Ok(manager) => manager,
            Err(_) => self
                .machine
                .as_ref()?
                .worktree_manager(workspace_id, false)
                .ok()?,
        };
        if let Ok(inside_repo) = manager.canonical_allowed_path(cwd) {
            return Some(inside_repo);
        }
        // An external worktree of the same repository lives outside `repo_root`.
        manager.resolve_registered_worktree_ancestor(cwd)?;
        std::fs::canonicalize(cwd).ok()
    }

    pub fn registered_worktree_root(
        &self,
        workspace_id: &str,
        slug: &str,
        mirror_only: bool,
    ) -> Option<PathBuf> {
        if let Ok(path) =
            crate::remote_ipc::worktree::remote_worktree_path(&self.registry, workspace_id, slug)
        {
            return Some(path);
        }
        let manager = self
            .machine
            .as_ref()?
            .worktree_manager(workspace_id, mirror_only)
            .ok()?;
        let worktree = manager.find_worktree_by_slug(workspace_id, slug).ok()??;
        let canonical = manager.canonical_allowed_path(&worktree.path).ok()?;
        crate::worktree::WorktreeManager::format_branch_name(workspace_id, slug).ok()?;
        if !manager.is_identity_branch(worktree.branch_short_name(), workspace_id, slug) {
            return None;
        }
        Some(canonical)
    }
}

/// Whether some session `device` can see runs in the worktree at `root` on this host, the
/// Mirror gate of the worktree root of `worktree_file_read_boundary`. A session counts only
/// through its [`SessionRoots::registered_session_root`], the same jail its own file reads use.
pub async fn worktree_has_visible_session(
    state: &RemoteGatewayState,
    device: &DeviceInfo,
    root: &Path,
) -> bool {
    let mut candidates = Vec::new();
    for id in state.session_backend.list_sessions().await {
        if crate::terminal::paired_runtime::Runtime::owns(&id) {
            continue;
        }
        let Ok(details) = state.session_backend.describe_session(&id).await else {
            continue;
        };
        if details
            .workspace_id
            .as_deref()
            .is_some_and(workspace_runs_off_host)
        {
            continue;
        }
        if let Some(path) = details.worktree_path {
            candidates.push((id, details.workspace_id, path));
        }
    }
    if candidates.is_empty() {
        return false;
    }
    let root = root.to_path_buf();
    let roots = SessionRoots::of(state);
    let Ok(inside) = ferryx_foundation::blocking::run_blocking(move || {
        let Ok(root) = std::fs::canonicalize(&root) else {
            return Ok(Vec::new());
        };
        Ok(candidates
            .into_iter()
            .filter(|(_, workspace_id, cwd)| {
                roots
                    .registered_session_root(workspace_id.as_deref(), cwd)
                    .is_some_and(|session_root| {
                        crate::remote::worktree_file_read::path_starts_with(&session_root, &root)
                    })
            })
            .map(|(id, _, _)| id)
            .collect::<Vec<_>>())
    })
    .await
    else {
        return false;
    };
    for id in inside {
        if reference_chat_ensure_visible(state, device, &id)
            .await
            .is_ok()
        {
            return true;
        }
    }
    false
}

/// A workspace whose terminals run on an SSH remote or behind another daemon: paths its
/// sessions print name files on THAT machine, not on this host.
pub fn workspace_runs_off_host(workspace_id: &str) -> bool {
    crate::ssh::projects::is_remote(workspace_id)
        || workspace_id.starts_with("ssh:")
        || workspace_id.starts_with("daemon:")
}

/// Writes one byte range of a regular host file for an authenticated machine peer.
/// Admission matches paste-upload: the peer already holds control of this host.
pub async fn file_write_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    let admission = crate::remote::workspace_api::admit(
        state.clone(),
        headers.clone(),
        true,
        &uuid::Uuid::new_v4().to_string(),
    )
    .await?;
    let body = project_body(request, &admission).await?;
    let req: crate::remote::machine_protocol::FileWriteRequest =
        crate::remote::machine_protocol::decode_json(
            &body,
            crate::remote::machine_protocol::MACHINE_JSON_MAX_BYTES,
        )
        .map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let outcome = ferryx_foundation::blocking::run_blocking(move || {
        Ok(crate::paired_host::file_write::serve_host_write(
            &req,
            home.as_deref(),
        ))
    })
    .await
    .map_err(|_| {
        machine_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
    })?;
    match outcome {
        Ok(result) => Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)).into_response()),
        Err(error) => Err(machine_error(
            StatusCode::from_u16(error.status()).unwrap_or(StatusCode::BAD_REQUEST),
            error.code(),
        )
        .into()),
    }
}

/// Lists one page of a host directory for an authenticated machine peer.
pub async fn file_list_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    let admission = crate::remote::workspace_api::admit(
        state.clone(),
        headers.clone(),
        true,
        &uuid::Uuid::new_v4().to_string(),
    )
    .await?;
    let body = project_body(request, &admission).await?;
    let req: crate::remote::machine_protocol::FileListRequest =
        crate::remote::machine_protocol::decode_json(
            &body,
            crate::remote::machine_protocol::MACHINE_JSON_MAX_BYTES,
        )
        .map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let outcome = ferryx_foundation::blocking::run_blocking(move || {
        Ok(crate::paired_host::file_tree::serve_host_list(
            &req,
            home.as_deref(),
        ))
    })
    .await
    .map_err(|_| {
        machine_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
    })?;
    match outcome {
        Ok(result) => Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)).into_response()),
        Err(error) => Err(machine_error(
            StatusCode::from_u16(error.status()).unwrap_or(StatusCode::BAD_REQUEST),
            error.code(),
        )
        .into()),
    }
}

/// Creates one host directory for an authenticated machine peer.
pub async fn file_mkdir_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    let admission = crate::remote::workspace_api::admit(
        state.clone(),
        headers.clone(),
        true,
        &uuid::Uuid::new_v4().to_string(),
    )
    .await?;
    let body = project_body(request, &admission).await?;
    let req: crate::remote::machine_protocol::FileMkdirRequest =
        crate::remote::machine_protocol::decode_json(
            &body,
            crate::remote::machine_protocol::MACHINE_JSON_MAX_BYTES,
        )
        .map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let outcome = ferryx_foundation::blocking::run_blocking(move || {
        Ok(crate::paired_host::file_tree::serve_host_mkdir(
            &req,
            home.as_deref(),
        ))
    })
    .await
    .map_err(|_| {
        machine_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
    })?;
    match outcome {
        Ok(result) => Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)).into_response()),
        Err(error) => Err(machine_error(
            StatusCode::from_u16(error.status()).unwrap_or(StatusCode::BAD_REQUEST),
            error.code(),
        )
        .into()),
    }
}

/// A session whose shell runs on an SSH remote or another paired host printed paths of
/// THAT machine, not of this host: serving them would hand the paired desktop a
/// different file under the same name. Session-less requests and host-local PTYs pass;
/// a session that cannot be described is refused.
pub async fn ensure_file_read_session_is_host_local(
    backend: &dyn crate::remote::backend::RemoteSessionBackend,
    req: &crate::remote::machine_protocol::FileReadRequest,
) -> Result<(), Refusal> {
    let Some(id) = req.session_id.as_deref() else {
        return Ok(());
    };
    session_is_host_local(backend, id)
        .await
        .map(|_| ())
        .map_err(|(status, code)| machine_error(status, code).into())
}

/// Whether a terminal session's shell runs on this host. A session relayed from another
/// paired host or projected from an SSH remote runs on a different machine; a session this
/// host cannot describe cannot be proven local and is refused.
pub async fn session_is_host_local(
    backend: &dyn crate::remote::backend::RemoteSessionBackend,
    id: &str,
) -> Result<RemoteSessionDetails, (StatusCode, &'static str)> {
    // A session relayed from another paired host runs its shell on a third machine.
    if crate::terminal::paired_runtime::Runtime::owns(id) {
        return Err((StatusCode::BAD_REQUEST, "UNSUPPORTED_PATH"));
    }
    // Fail closed: a session this host cannot describe cannot be proven host-local.
    let details = backend
        .describe_session(id)
        .await
        .map_err(|_| (StatusCode::NOT_FOUND, "SESSION_NOT_FOUND"))?;
    if details
        .workspace_id
        .as_deref()
        .is_some_and(workspace_runs_off_host)
    {
        return Err((StatusCode::BAD_REQUEST, "UNSUPPORTED_PATH"));
    }
    Ok(details)
}

/// Where a relative file-read path anchors. The session's live shell cwd wins: it is
/// what the terminal printed relative to, while the request cwd is only the desktop's
/// stored spawn directory. Neither that stale directory nor the worktree is a fallback.
pub async fn file_read_session_base(
    backend: &dyn crate::remote::backend::RemoteSessionBackend,
    req: &crate::remote::machine_protocol::FileReadRequest,
) -> Result<Option<PathBuf>, Refusal> {
    use crate::paired_host::file_read as fr;
    let Some(id) = req.session_id.as_deref() else {
        return Ok(None);
    };
    if fr::is_home_or_absolute(&req.path) {
        return Ok(None);
    }
    if let Some(live) = backend.live_cwd(id).await.filter(|p| p.is_absolute()) {
        return Ok(Some(live));
    }
    Err(machine_error(StatusCode::BAD_REQUEST, "REMOTE_CWD_UNKNOWN").into())
}

/// A live shell cwd replaces the desktop-supplied cwd, which is only the session's
/// stored spawn directory and goes stale once the shell cd's.
pub fn apply_file_read_session_base(
    req: &mut crate::remote::machine_protocol::FileReadRequest,
    base: Option<&std::path::Path>,
) {
    if base.is_some() {
        req.cwd = None;
    }
}

/// The in-root read. When a session's shell has cd'd into a subdirectory inside the registered
/// root, relative paths resolve from that jailed live cwd first (so e.g. `package.json` under
/// `cd ui` opens `ui/package.json` instead of being shadowed by the repo root), and fall back to
/// the registered root only on `NotFound` (preserving 403 escaping-symlink refusals at either
/// anchor). Blocking.
fn read_under_root(
    root: &Path,
    aliases: &[PathBuf],
    live_cwd: Option<PathBuf>,
    path: &str,
    options: &crate::remote::worktree_file_read::ReadOptions,
) -> Result<
    crate::remote::worktree_file_read::WorktreeFileRead,
    crate::remote::worktree_file_read::WorktreeFileReadError,
> {
    use crate::remote::worktree_file_read as wfr;
    if let Some(live_cwd) = live_cwd {
        if let (Ok(canonical_root), Ok(canonical_live)) =
            (std::fs::canonicalize(root), std::fs::canonicalize(live_cwd))
        {
            if canonical_live != canonical_root
                && wfr::path_starts_with(&canonical_live, &canonical_root)
            {
                let from_cwd =
                    wfr::read_in_root_ranged(root, aliases, Some(&canonical_live), path, options);
                if !matches!(from_cwd, Err(wfr::WorktreeFileReadError::NotFound)) {
                    return from_cwd;
                }
            }
        }
    }
    wfr::read_in_root_ranged(root, aliases, None, path, options)
}

/// How much of a transcript or provider log the shown-path scan reads from its end.
const SHOWN_SCAN_TRANSCRIPT_BYTES: u64 = 4 * 1024 * 1024;

/// Whether this session's server-held output shows the path: its terminal ring and screen, the
/// transcript page the chat history route serves, or the agent transcript the agent-history
/// route reads. Nothing the client sends counts, and no other session is consulted.
async fn session_shown_path(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    registry_id: Option<&str>,
    shown: crate::remote::shown_path::ShownPath,
) -> Result<bool, crate::remote::worktree_file_read::WorktreeFileReadError> {
    use crate::remote::worktree_file_read::WorktreeFileReadError as E;
    let shown = Arc::new(shown);
    if let Some(hub) = state.session_backend.grid_hub(session_id) {
        let (shown, id) = (Arc::clone(&shown), session_id.to_string());
        let in_terminal = ferryx_foundation::blocking::run_blocking(move || {
            let ring = hub.export_session_state(&id).is_some_and(|snapshot| {
                let bytes: Vec<u8> = snapshot
                    .chunks
                    .iter()
                    .flat_map(|chunk| chunk.bytes.iter().copied())
                    .collect();
                shown.in_terminal(&bytes)
            });
            // A full-screen program repaints with cursor moves; the mirrored screen holds the
            // result. Rows that fill the width are also read joined, as the terminal wrapped them.
            Ok(ring
                || hub.visible_screen_text(&id).is_some_and(|screen| {
                    let mut joined = String::new();
                    for row in screen.text.split('\n') {
                        joined.push_str(row);
                        if row.chars().count() < usize::from(screen.cols) {
                            joined.push('\n');
                        }
                    }
                    shown.in_text(&screen.text) || shown.in_text(&joined)
                }))
        })
        .await
        .map_err(|_| E::Unavailable)?;
        if in_terminal {
            return Ok(true);
        }
    }
    let Some(home) = reference_chat_history_home(state) else {
        return Ok(false);
    };
    if let Some(registry_id) = registry_id.map(str::trim).filter(|id| !id.is_empty()) {
        if shown_in_chat_history(state, session_id, registry_id, home.clone(), &shown).await? {
            return Ok(true);
        }
    }
    let provider = state
        .machine_services
        .as_ref()
        .and_then(|services| services.sessions.session_shown_provider_session(session_id));
    let session_id = session_id.to_string();
    ferryx_foundation::blocking::run_blocking(move || {
        let transcript = provider
            .as_ref()
            .and_then(|provider| {
                provider
                    .transcript_path
                    .as_deref()
                    .map(PathBuf::from)
                    .filter(|path| path.is_file())
                    .or_else(|| {
                        crate::agent_transcript::transcript_path_for_session(&home, &provider.id)
                    })
            })
            .or_else(|| crate::agent_transcript::transcript_path_for_session(&home, &session_id));
        let Some(transcript) = transcript else {
            return Ok(false);
        };
        let tail = read_tail(&transcript, SHOWN_SCAN_TRANSCRIPT_BYTES)
            .map_err(|error| ferryx_foundation::ipc_error::IpcError::internal(error.to_string()))?;
        let (messages, _) =
            crate::agent_transcript::read_conversation_from_bytes(&tail, 1000, None);
        serde_json::to_value(messages)
            .map(|value| shown.in_json(&value))
            .map_err(|error| ferryx_foundation::ipc_error::IpcError::internal(error.to_string()))
    })
    .await
    .map_err(|error| {
        tracing::warn!(%error, "shown-path transcript scan failed");
        E::Unavailable
    })
}

fn read_tail(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(limit)))?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The newest page of the conversation, through the reader of the chat history route.
async fn shown_in_chat_history(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    registry_id: &str,
    home: PathBuf,
    shown: &Arc<crate::remote::shown_path::ShownPath>,
) -> Result<bool, crate::remote::worktree_file_read::WorktreeFileReadError> {
    use crate::remote::worktree_file_read::WorktreeFileReadError as E;
    let epoch = state
        .daemon_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    let target = reference_chat_target(
        session_id,
        None,
        Some(state.reference_owner_id.as_str()),
        Some(&epoch.to_string()),
        None,
        state.reference_owner_id.as_str(),
        epoch,
    )
    .map_err(|_| E::Unavailable)?;
    let identity = reference_chat_identity(state, &target, Some(registry_id)).await;
    let siblings = reference_chat_siblings(state, session_id).await;
    // A reader that cannot resolve or read this pane simply has shown nothing; the other
    // sources still decide.
    let page = async {
        let stream = reference_chat_resolve_history(
            home,
            identity.clone(),
            siblings,
            reference_history::resolve_reference_history_stream,
        )
        .await?;
        reference_history::read_reference_history_page(
            &stream,
            &identity,
            reference_history::REFERENCE_HISTORY_MAX_LIMIT,
            None,
        )
        .await
    }
    .await;
    let page = match page {
        Ok(page) => page,
        Err(error) => {
            tracing::debug!(code = ?error.code, "shown-path history read refused");
            return Ok(false);
        }
    };
    let shown = Arc::clone(shown);
    ferryx_foundation::blocking::run_blocking(move || {
        serde_json::to_value(page)
            .map(|value| shown.in_json(&value))
            .map_err(|error| ferryx_foundation::ipc_error::IpcError::internal(error.to_string()))
    })
    .await
    .map_err(|_| E::Unavailable)
}
