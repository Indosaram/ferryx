//! File read, write, list and mkdir boundaries.

use super::*;

/// Serves one byte range of a regular host file to an authenticated machine peer.
/// The peer already holds terminal control of this host; admission matches paste-upload.
pub(super) async fn file_read_boundary(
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
    let outcome = crate::ipc::run_blocking(move || {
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
pub(super) async fn worktree_file_read_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    use crate::remote::worktree_file_read::{self as wfr, ReadRoot, WorktreeFileReadError as E};
    let deadline = tokio::time::Instant::now() + Duration::from_secs(35);
    let gateway_timeout = || machine_error(StatusCode::GATEWAY_TIMEOUT, "TIMEOUT");
    // Read on this task: the browser session the middleware verified is not visible on the
    // blocking workers below.
    let credential = RequestCredential::of(&headers);
    let permit = crate::remote::workspace_api::AUTH_SLOTS
        .clone()
        .try_acquire_owned()
        .map_err(|_| machine_error(StatusCode::TOO_MANY_REQUESTS, "CAPACITY_EXCEEDED"))?;
    let auth_state = state.clone();
    let (device, mut revoked) = tokio::time::timeout_at(
        deadline,
        crate::ipc::run_blocking(move || {
            let _permit = permit;
            Ok(credential
                .and_then(|credential| credential.device(&auth_state.auth_manager))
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
                let roots = SessionRoots::of(&state);
                let workspace_id = details.workspace_id;
                let root = crate::ipc::run_blocking(move || {
                    Ok(roots.registered_session_root(workspace_id.as_deref(), &cwd))
                })
                .await
                .map_err(|_| Refusal::from(E::Unavailable))?
                .ok_or_else(|| Refusal::from(E::WorktreeNotFound))?;
                Ok::<_, Refusal>((root, vec![raw_cwd], Some(id)))
            }
            ReadRoot::Worktree { workspace_id, slug } => {
                if workspace_runs_off_host(&workspace_id) {
                    return Err(E::UnsupportedRemote.into());
                }
                let roots = SessionRoots::of(&state);
                let mirror_only = device.access_scope == DeviceAccessScope::Mirror;
                let resolved = crate::ipc::run_blocking(move || {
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
                Ok::<_, Refusal>((root, Vec::new(), None))
            }
        }
    };
    let (root, aliases, session_id) = tokio::select! {
        biased;
        _ = revoked.wait_for(|revoked| *revoked) => {
            return Err(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED").into());
        }
        resolved = tokio::time::timeout_at(deadline, root_lookup) => {
            resolved.map_err(|_| gateway_timeout())??
        }
    };
    let live_cwd = match session_id
        .as_deref()
        .filter(|_| wfr::is_pure_relative(&req.path))
    {
        Some(id) => {
            let cwd_fut = state.session_backend.live_cwd(id);
            tokio::select! {
                biased;
                _ = revoked.wait_for(|revoked| *revoked) => {
                    return Err(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED").into());
                }
                cwd = tokio::time::timeout_at(deadline, cwd_fut) => {
                    cwd.map_err(|_| gateway_timeout())?
                }
            }
        }
        None => None,
    };
    let read_root = root.clone();
    let read_aliases = aliases.clone();
    let read_path = req.path.clone();
    let read_line = req.line;
    let read = crate::ipc::run_blocking(move || {
        // When a session's shell has cd'd into a subdirectory inside the registered root, prefer
        // resolving relative paths from that jailed live cwd first (so e.g. `package.json` under
        // `cd ui` opens `ui/package.json` instead of being shadowed by the repo root), and fall
        // back to the registered root only on `NotFound` (preserving 403 escaping-symlink refusals
        // at either anchor).
        if let Some(live_cwd) = live_cwd {
            if let (Ok(canonical_root), Ok(canonical_live)) = (
                std::fs::canonicalize(&read_root),
                std::fs::canonicalize(live_cwd),
            ) {
                if canonical_live != canonical_root
                    && wfr::path_starts_with(&canonical_live, &canonical_root)
                {
                    let from_cwd = wfr::read_in_root_with_options(
                        &read_root,
                        &read_aliases,
                        Some(&canonical_live),
                        &read_path,
                        read_line,
                    );
                    if !matches!(from_cwd, Err(E::NotFound)) {
                        return Ok(from_cwd);
                    }
                }
            }
        }
        Ok(if read_aliases.is_empty() {
            wfr::read_in_root(&read_root, &read_path, read_line)
        } else {
            wfr::read_in_root_with_options(&read_root, &read_aliases, None, &read_path, read_line)
        })
    });
    let outcome = tokio::select! {
        biased;
        _ = revoked.wait_for(|revoked| *revoked) => {
            return Err(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED").into());
        }
        outcome = tokio::time::timeout_at(deadline, read) => outcome,
    };
    let file = outcome
        .map_err(|_| gateway_timeout())?
        .map_err(|_| E::Unavailable)??;
    if *revoked.borrow() {
        return Err(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED").into());
    }
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(file)).into_response())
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
pub(super) struct SessionRoots {
    pub(super) registry: crate::worktree::WorkspaceRegistry,
    pub(super) machine: Option<Arc<crate::daemon::workspace_service::DaemonWorkspaceService>>,
}

impl SessionRoots {
    pub(super) fn of(state: &RemoteGatewayState) -> Self {
        Self {
            registry: state.workspace_registry.clone(),
            machine: state
                .machine_services
                .as_ref()
                .map(|services| Arc::clone(&services.workspaces)),
        }
    }

    pub(super) fn registered_session_root(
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

    pub(super) fn registered_worktree_root(
        &self,
        workspace_id: &str,
        slug: &str,
        mirror_only: bool,
    ) -> Option<PathBuf> {
        if let Ok(path) =
            crate::ipc::worktree::remote_worktree_path(&self.registry, workspace_id, slug)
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
pub(super) async fn worktree_has_visible_session(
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
    let Ok(inside) = crate::ipc::run_blocking(move || {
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
pub(super) fn workspace_runs_off_host(workspace_id: &str) -> bool {
    crate::ssh::projects::is_remote(workspace_id)
        || workspace_id.starts_with("ssh:")
        || workspace_id.starts_with("daemon:")
}

/// Writes one byte range of a regular host file for an authenticated machine peer.
/// Admission matches paste-upload: the peer already holds control of this host.
pub(super) async fn file_write_boundary(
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
    let outcome = crate::ipc::run_blocking(move || {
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
pub(super) async fn file_list_boundary(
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
    let outcome = crate::ipc::run_blocking(move || {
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
pub(super) async fn file_mkdir_boundary(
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
    let outcome = crate::ipc::run_blocking(move || {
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
pub(super) async fn ensure_file_read_session_is_host_local(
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
pub(super) async fn session_is_host_local(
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
pub(super) async fn file_read_session_base(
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
pub(super) fn apply_file_read_session_base(
    req: &mut crate::remote::machine_protocol::FileReadRequest,
    base: Option<&std::path::Path>,
) {
    if base.is_some() {
        req.cwd = None;
    }
}
