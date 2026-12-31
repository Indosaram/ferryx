//! Headless SSH / paired-host / local daemon terminal spawn orchestration extracted from
//! `src-tauri/src/ipc/terminal.rs`.
//!
//! Takes `host_store_path: Option<PathBuf>` and `app_data_dir: Option<PathBuf>` instead of a
//! Tauri `AppHandle` and is generic over `L: DaemonLifecycle` (100% `tauri`- and
//! `ferryx-daemon`-free).

use std::path::{Path, PathBuf};

use ferryx_daemon_client::daemon::client::{DaemonClient, DaemonLifecycle, DaemonSpawnResult};
use ferryx_daemon_client::daemon::protocol::{DaemonSessionDetails, TerminalStartup};
use ferryx_daemon_client::daemon::session_service::SpawnOptions;
use ferryx_daemon_client::ipc::terminal::SpawnTerminalRequest;
use ferryx_daemon_client::remote::machine_protocol;
use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_foundation::scoped_contracts::{Epoch, RunTarget};
use ferryx_paired_host_runtime::client::{
    ClientError, Operation, OperationRequest, OperationResponse, OperationResult,
};
use ferryx_paired_host_runtime::client_error_map::map_client_error;
use ferryx_paired_host_runtime::inventory::AuthStatus;
use ferryx_paired_host_runtime::projects::{
    recover_remote_id, resolve_stored_project, save_stored_project, Project,
};
use ferryx_worktree::WorkspaceRegistry;

use crate::ipc_terminal::{
    apply_recovered_paired_workspace_id, close_abandoned_session, effective_paired_repo_root,
    forget_pending_cleanups, get_cached_cwd, infer_worktree_slug,
    is_retryable_paired_transport_error, map_remote_agent_launch_error, paired_remote_startup,
    paired_spawn_epoch, paired_spawn_needs_preflight_projects, profile_shell_startup,
    qa_pinned_shell, reconcile_ambiguous_create, require_agent_launch, require_setup_command,
    require_shell_env, require_terminal_continue, resolve_paired_spawn_target, resolve_spawn_cwd,
    send_paired_create_session, should_attempt_paired_workspace_recovery,
    should_reconcile_create_error, spawn_dimension, strip_paired_remote_prefix, SessionWatch,
    DEFAULT_SPAWN_COLS, DEFAULT_SPAWN_ROWS,
};

/// Runs the non-`create_only` SSH / paired-host / local daemon spawn orchestration and returns the
/// serving daemon's [`DaemonSpawnResult`].
pub async fn spawn_terminal_headless<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    registry: &WorkspaceRegistry,
    request: SpawnTerminalRequest,
    host_store_path: Option<PathBuf>,
    app_data_dir: Option<PathBuf>,
) -> Result<DaemonSpawnResult, IpcError> {
    let has_worktree = request.worktree.is_some();
    let has_cwd = request.cwd.is_some();
    let has_client_request_id = request.client_request_id.is_some();
    eprintln!(
        "[cmd_terminal_spawn] request received has_worktree={has_worktree} has_cwd={has_cwd} has_client_request_id={has_client_request_id}"
    );

    let cols = spawn_dimension(
        request.cols,
        DEFAULT_SPAWN_COLS,
        ferryx_terminal::protocol_dto::MAX_RESIZE_COLS,
    );
    let rows = spawn_dimension(
        request.rows,
        DEFAULT_SPAWN_ROWS,
        ferryx_terminal::protocol_dto::MAX_RESIZE_ROWS,
    );
    let is_remote_workspace = ferryx_ssh::projects::is_remote(&request.workspace_id);
    let is_paired_workspace = request.workspace_id.starts_with("daemon:")
        || matches!(request.startup, Some(TerminalStartup::PairedDaemon { .. }));

    if is_remote_workspace {
        if request.startup.is_some()
            && !matches!(
                request.startup,
                Some(
                    TerminalStartup::AgentResume { .. }
                        | TerminalStartup::AgentContinue { .. }
                        | TerminalStartup::AgentLaunch { .. }
                )
            )
        {
            return Err(ferryx_ssh::projects::unsupported());
        }
        if matches!(request.startup, Some(TerminalStartup::AgentContinue { .. })) {
            require_terminal_continue(daemon_client.supports_terminal_continue().await)?;
        }
        if matches!(request.startup, Some(TerminalStartup::AgentLaunch { .. })) {
            paired_remote_startup(request.startup.as_ref())?;
            require_agent_launch(daemon_client.supports_agent_launch().await)?;
        }
        let host_store_path = host_store_path.ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::IoError,
                "Failed to resolve SSH host store path",
            )
        })?;
        let lookup = host_store_path.clone();
        let id = request.workspace_id.clone();
        run_blocking(move || ferryx_ssh::projects::resolve(&lookup, &id)).await?;
        // Explicit worktree/cwd spawn at the validated remote worktree path,
        // everything else at the registered root; local process CWD is still never inherited.
        daemon_client
            .spawn_terminal_with_startup(
                request
                    .client_request_id
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                request.workspace_id,
                SpawnOptions {
                    worktree: request.worktree.clone(),
                    cwd: request.cwd.clone().map(|p| p.to_string_lossy().to_string()),
                    cols,
                    rows,
                    shell: None,
                },
                request
                    .startup
                    .or(Some(TerminalStartup::RemoteSsh { host_store_path })),
                None,
            )
            .await
    } else if is_paired_workspace {
        // A paired host spawns a shell, an agent resume/continue, or a mapped agent launch;
        // never drop an unmappable launch or setup command silently.
        if matches!(
            request.startup,
            Some(
                TerminalStartup::RemoteSsh { .. }
                    | TerminalStartup::SetupCommand { .. }
                    | TerminalStartup::Shell { .. }
            )
        ) {
            return Err(ferryx_ssh::projects::unsupported());
        }
        let paired_startup = paired_remote_startup(request.startup.as_ref())?;

        let data_dir =
            app_data_dir.ok_or_else(|| IpcError::internal("App data directory is unavailable"))?;

        let dir = data_dir.clone();
        let ws_id = request.workspace_id.clone();
        let stored_project =
            run_blocking(move || Ok::<_, IpcError>(resolve_stored_project(&dir, &ws_id))).await?;

        let (host_id, mut remote_workspace_id, repo_root): (String, String, PathBuf) =
            match &request.startup {
                Some(TerminalStartup::PairedDaemon {
                    host_id,
                    remote_workspace_id,
                }) => {
                    let repo_root = stored_project
                        .as_ref()
                        .filter(|p| {
                            matches!(&p.target,
                                RunTarget::PairedDaemon { host_id: stored_host }
                                    if stored_host == host_id)
                        })
                        .map(|p| PathBuf::from(&p.metadata.repo_root))
                        .unwrap_or_default();
                    (host_id.clone(), remote_workspace_id.clone(), repo_root)
                }
                _ => match &stored_project {
                    Some(stored) => match &stored.target {
                        RunTarget::PairedDaemon { host_id } => (
                            host_id.clone(),
                            stored.remote_workspace_id.clone(),
                            PathBuf::from(&stored.metadata.repo_root),
                        ),
                        _ => (
                            stored.remote_workspace_id.clone(),
                            stored.remote_workspace_id.clone(),
                            PathBuf::from(&stored.metadata.repo_root),
                        ),
                    },
                    None => {
                        return Err(IpcError::new(
                            IpcErrorCode::WorkspaceNotFound,
                            "Paired daemon project not found. Re-select or re-pair this project.",
                        ));
                    }
                },
            };

        let hosts = daemon_client
            .paired_host_list()
            .await
            .map_err(|e| IpcError::internal(e.message))?;
        let host = hosts
            .into_iter()
            .find(|h| h.host_id == host_id)
            .ok_or_else(|| {
                IpcError::internal(format!("Paired machine '{host_id}' not found in inventory"))
            })?;
        if host.auth_status != AuthStatus::Paired {
            return Err(IpcError::internal(
                "Machine authorization required for paired host",
            ));
        }

        // The paired host journal only accepts bare hyphenated UUIDs as request
        // ids, while local flows carry descriptive ids such as
        // `shell-replacement-<uuid>` or `restart-<session>-<uuid>`. Normalize at
        // this boundary so the host submit, journal reconciliation, and pending
        // create records all share the same host-safe id.
        let client_request_id = machine_protocol::host_request_id(
            request.client_request_id.as_deref().unwrap_or_default(),
        );

        let target_cwd = request.cwd.as_deref();
        let effective_repo_root = effective_paired_repo_root(&repo_root, target_cwd);
        let worktree_slug = infer_worktree_slug(request.worktree.as_ref(), target_cwd);
        let resolved_inherit = match &request.inherit_from_session_id {
            Some(id) if id.starts_with("daemon-session:") => {
                match daemon_client.paired_terminal_descriptor(id.clone()).await {
                    Ok(Some(d)) => Some(d.target.session_id),
                    _ => None,
                }
            }
            other => other.clone(),
        };

        let mut preflight_projects_fetched = false;
        let mut direct_external_worktree_path: Option<String> = None;

        let (target_workspace_id, create_worktree, cwd_relative): (
            String,
            Option<machine_protocol::WorktreeIdentity>,
            Option<String>,
        ) = if worktree_slug.is_some() {
            resolve_paired_spawn_target(
                &remote_workspace_id,
                &effective_repo_root,
                target_cwd,
                worktree_slug.as_deref(),
            )
        } else if let Some(cwd_path) = target_cwd {
            let cwd_str = cwd_path.to_string_lossy();
            let repo_root_str = effective_repo_root.to_string_lossy();

            if let Some(rel) = strip_paired_remote_prefix(&cwd_str, &repo_root_str) {
                (remote_workspace_id.clone(), None, rel)
            } else if paired_spawn_needs_preflight_projects(
                &effective_repo_root,
                target_cwd,
                worktree_slug.as_deref(),
            ) {
                if resolved_inherit.is_none() {
                    // External git worktree fast path (e.g. `ferryx-wt/<slug>`): try spawning
                    // directly via `worktree_path` on the base workspace without fetching the
                    // entire remote project inventory or registering an ephemeral workspace.
                    // If the host rejects with `WORKTREE_NOT_FOUND` (not a linked worktree of this
                    // repo), fall back below to `Operation::Projects` + `Operation::RegisterProject`.
                    direct_external_worktree_path = Some(cwd_str.to_string());
                    (remote_workspace_id.clone(), None, None)
                } else {
                    let resolved = resolve_external_paired_workspace(
                        daemon_client,
                        &host_id,
                        host.generation,
                        &mut remote_workspace_id,
                        &repo_root,
                        cwd_path,
                        request.startup.as_ref(),
                    )
                    .await?;
                    preflight_projects_fetched = true;
                    (resolved, None, None)
                }
            } else if cwd_path.components().all(|c| {
                matches!(
                    c,
                    std::path::Component::Normal(_) | std::path::Component::CurDir
                )
            }) && !cwd_path.as_os_str().is_empty()
            {
                (remote_workspace_id.clone(), None, Some(cwd_str.to_string()))
            } else {
                return Err(IpcError::new(
                    IpcErrorCode::InvalidPath,
                    format!(
                        "Cannot resolve target working directory '{}' on paired workspace",
                        cwd_path.display()
                    ),
                ));
            }
        } else {
            (remote_workspace_id.clone(), None, None)
        };

        let initial_cwd_relative = if resolved_inherit.is_some() {
            None
        } else {
            cwd_relative.clone()
        };

        let is_agent_launch = matches!(
            paired_startup,
            machine_protocol::Startup::AgentLaunch { .. }
        );
        let mut create_request = machine_protocol::CreateSessionRequest {
            request_id: client_request_id.clone(),
            workspace_id: target_workspace_id.clone(),
            worktree: create_worktree.clone(),
            worktree_path: direct_external_worktree_path.clone(),
            cols,
            rows,
            inherit_from_session_id: resolved_inherit.clone(),
            cwd_relative: initial_cwd_relative,
            startup: paired_startup,
            shell: None,
            opener: None,
        };

        let mut active_request_id = client_request_id.clone();

        let mut op_resp =
            send_paired_create_session(daemon_client, &host_id, host.generation, &create_request)
                .await;

        if let Err(ref e) = op_resp {
            if !e.ambiguous
                && matches!(
                    e.code.as_str(),
                    "WORKTREE_NOT_FOUND" | "INVALID_REQUEST" | "INVALID_PATH"
                )
            {
                if let Some(external_path) = direct_external_worktree_path.take() {
                    let external_cwd = Path::new(&external_path);
                    let resolved_ws = resolve_external_paired_workspace(
                        daemon_client,
                        &host_id,
                        host.generation,
                        &mut remote_workspace_id,
                        &repo_root,
                        external_cwd,
                        request.startup.as_ref(),
                    )
                    .await?;
                    preflight_projects_fetched = true;
                    let fallback_request_id = uuid::Uuid::new_v4().to_string();
                    active_request_id = fallback_request_id.clone();
                    create_request.request_id = fallback_request_id;
                    create_request.workspace_id = resolved_ws;
                    create_request.worktree_path = None;
                    op_resp = send_paired_create_session(
                        daemon_client,
                        &host_id,
                        host.generation,
                        &create_request,
                    )
                    .await;
                }
            }
        }

        if let Err(ref e) = op_resp {
            if should_attempt_paired_workspace_recovery(
                preflight_projects_fetched,
                &repo_root,
                &effective_repo_root,
                e.ambiguous,
                &e.code,
            ) {
                match daemon_client
                    .paired_host_operation(OperationRequest {
                        host_id: host_id.clone(),
                        generation: host.generation,
                        operation: Operation::Projects,
                    })
                    .await
                {
                    Ok(OperationResponse {
                        result: OperationResult::Projects(projects),
                        ..
                    }) => {
                        let recovered = recover_remote_id(
                            &projects,
                            &host_id,
                            &remote_workspace_id,
                            &repo_root.to_string_lossy(),
                        )
                        .or_else(|| {
                            (effective_repo_root != repo_root)
                                .then(|| {
                                    recover_remote_id(
                                        &projects,
                                        &host_id,
                                        &remote_workspace_id,
                                        &effective_repo_root.to_string_lossy(),
                                    )
                                })
                                .flatten()
                        })
                        .map(str::to_owned);

                        if let Some(current_id) = recovered {
                            tracing::info!(
                                host_id = %host_id,
                                stale_remote_ws = %remote_workspace_id,
                                recovered_remote_ws = %current_id,
                                error = %e.code,
                                "Lazily recovered rotated paired workspace id; retrying CreateSession"
                            );
                            remote_workspace_id = current_id.clone();
                            if let Some(mut updated_project) = stored_project.clone() {
                                updated_project.remote_workspace_id = current_id.clone();
                                let dir = data_dir.clone();
                                let saved = run_blocking(move || {
                                    save_stored_project(&dir, updated_project)
                                        .map_err(|error| IpcError::internal(error.to_string()))
                                })
                                .await;
                                if let Err(error) = saved {
                                    // The session itself is fine; only the next spawn has to
                                    // recover the rotated id again.
                                    tracing::warn!(
                                        code = %error.code,
                                        %error,
                                        workspace_id = %request.workspace_id,
                                        "Could not store the recovered paired workspace id"
                                    );
                                }
                            }
                            let recovery_request_id = uuid::Uuid::new_v4().to_string();
                            active_request_id = recovery_request_id.clone();
                            apply_recovered_paired_workspace_id(
                                &mut create_request,
                                &current_id,
                                recovery_request_id,
                            );
                            op_resp = send_paired_create_session(
                                daemon_client,
                                &host_id,
                                host.generation,
                                &create_request,
                            )
                            .await;
                        }
                    }
                    Ok(other) => {
                        tracing::warn!(
                            host_id = %host_id,
                            response = ?other,
                            "Unexpected response while lazily fetching paired projects for workspace recovery"
                        );
                    }
                    Err(proj_err) => {
                        tracing::warn!(
                            host_id = %host_id,
                            error = %proj_err.code,
                            "Failed to lazily fetch paired projects for workspace recovery"
                        );
                    }
                }
            }
        }

        if let Err(ref e) = op_resp {
            if !e.ambiguous
                && resolved_inherit.is_some()
                && matches!(
                    e.code.as_str(),
                    "SESSION_NOT_FOUND" | "PARENT_SESSION_MISMATCH" | "SESSION_EXPIRED"
                )
            {
                tracing::warn!(
                    parent_sid = ?resolved_inherit,
                    error = %e.code,
                    "Retrying paired session spawn without parent session inheritance"
                );
                let fallback_request_id = uuid::Uuid::new_v4().to_string();
                active_request_id = fallback_request_id.clone();
                let fallback_request = machine_protocol::CreateSessionRequest {
                    request_id: fallback_request_id,
                    inherit_from_session_id: None,
                    cwd_relative: cwd_relative.clone(),
                    ..create_request
                };
                op_resp = daemon_client
                    .paired_host_operation(OperationRequest {
                        host_id: host_id.clone(),
                        generation: host.generation,
                        operation: Operation::CreateSession {
                            request: fallback_request,
                        },
                    })
                    .await;
            }
        }

        let remote_session = match op_resp {
            Ok(resp) => match resp.result {
                OperationResult::CreateSession(session) => session,
                other => {
                    return Err(IpcError::internal(format!(
                        "Unexpected operation result: {other:?}"
                    )));
                }
            },
            Err(ref e) if should_reconcile_create_error(e.ambiguous, &e.code) => {
                match reconcile_ambiguous_create(
                    daemon_client,
                    &host_id,
                    host.generation,
                    &active_request_id,
                    false,
                )
                .await?
                {
                    Some(session) => session,
                    None => {
                        let unknown_err = ClientError {
                            code: "OPERATION_OUTCOME_UNKNOWN".to_string(),
                            machine_error: None,
                            request_id: Some(active_request_id.clone()),
                            ambiguous: true,
                        };
                        return Err(map_client_error(
                            &unknown_err,
                            Some(&host_id),
                            Some(host.generation),
                        ));
                    }
                }
            }
            Err(e) => {
                return Err(map_remote_agent_launch_error(
                    map_client_error(&e, Some(&host_id), Some(host.generation)),
                    is_agent_launch,
                ));
            }
        };

        let descriptor = crate::paired_daemon::Descriptor {
            host_id: host_id.clone(),
            generation: host.generation,
            target: remote_session.target.clone(),
            after_sequence: None,
        };

        let watch = SessionWatch::before_attach(daemon_client, &descriptor).await;
        let (proxy_session_id, _gen) = match daemon_client
            .paired_terminal_attach_fresh(descriptor.clone())
            .await
        {
            Ok(result) => result,
            Err(e)
                if matches!(
                    e.code.as_str(),
                    "TIMEOUT"
                        | "HOST_UNAVAILABLE"
                        | "PAIRED_PROXY_UNAVAILABLE"
                        | "PAIRED_HOST_INVALID_RESPONSE"
                ) =>
            {
                tracing::warn!(
                    error = %e.code,
                    "Retrying paired terminal reattach once after transient error"
                );
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                match daemon_client.paired_terminal_reattach(descriptor).await {
                    Ok(result) => result,
                    Err(reattach_error) => {
                        close_abandoned_session(
                            daemon_client,
                            &watch,
                            host.generation,
                            remote_session.target.daemon_epoch,
                        )
                        .await;
                        return Err(map_client_error(
                            &reattach_error,
                            Some(&host_id),
                            Some(host.generation),
                        ));
                    }
                }
            }
            Err(reattach_error) => {
                // The remote PTY was already created above; a failed reattach must
                // not leak an idle shell on the paired machine.
                close_abandoned_session(
                    daemon_client,
                    &watch,
                    host.generation,
                    remote_session.target.daemon_epoch,
                )
                .await;
                return Err(map_client_error(
                    &reattach_error,
                    Some(&host_id),
                    Some(host.generation),
                ));
            }
        };

        forget_pending_cleanups(&host_id, &remote_session.target.session_id).await;

        // Durably store project info for future sessions
        {
            let dir = data_dir.clone();
            let stored_repo_root = if !effective_repo_root.as_os_str().is_empty() {
                effective_repo_root.to_string_lossy().to_string()
            } else {
                let s = &remote_session.cwd;
                ferryx_worktree::naming::split_repo_root(s)
                    .map(str::to_string)
                    .unwrap_or_else(|| s.clone())
            };
            let p = Project {
                metadata: machine_protocol::Project {
                    workspace_id: request.workspace_id.clone(),
                    repo_root: stored_repo_root,
                    git_root: None,
                    git_common_dir: None,
                    git_remote: None,
                    git_branch: None,
                    git_head: None,
                    availability: machine_protocol::Availability::Ready,
                    revision: Epoch(1),
                },
                remote_workspace_id: remote_workspace_id.clone(),
                target: RunTarget::PairedDaemon {
                    host_id: host_id.clone(),
                },
            };
            let saved = run_blocking(move || {
                save_stored_project(&dir, p).map_err(|error| IpcError::internal(error.to_string()))
            })
            .await;
            if let Err(error) = saved {
                // The remote session is already running and attached, so failing the spawn here
                // would strand it; the store is what a later spawn of this workspace resolves.
                tracing::warn!(
                    code = %error.code,
                    %error,
                    workspace_id = %request.workspace_id,
                    "Could not store the paired project for later sessions"
                );
            }
        }

        // The attach fence proves identity by comparing the pane binding's incarnation with the
        // owner's authoritative answer, so this spawn must project the proxy's own incarnation.
        // Leaving the field empty (the previous behaviour) made the binding unbuildable, so every
        // paired attach was rejected as unprovable before it could reach the fence's owner check.
        //
        // The epoch here is the paired machine's daemon epoch, which is the domain every consumer
        // of this value speaks: the host validates it (`validate_machine_target_blocking` rejects a
        // stale one), the proxy identity hashes it into `proxy_backend_id`, `retry_owned` fences the
        // recovery tuple with it, and the pane's paired recovery compares it against
        // `target.daemonEpoch` in the remote status. It is NOT the local daemon epoch that
        // `AttachOk.epoch` reports, so the native attach fence re-derives the tuple epoch from the
        // attachment it actually served instead of demanding these two domains be equal.
        //
        // Projecting `host.generation.0` put the paired-host credential generation (e.g. `4`) into
        // a field that must hold a millisecond epoch, so no comparison could ever succeed: the pane
        // failed the epoch fence on attach (`SESSION_NOT_FOUND`) and every recovery attempt reported
        // `staleTuple`, which the UI surfaced as the generic "Native terminal identity conflict".
        let (incarnation, generation) = match daemon_client
            .describe_session(&proxy_session_id)
            .await
        {
            Ok(details) => (details.incarnation, details.generation),
            Err(error) => {
                tracing::warn!(
                    session_id = %proxy_session_id,
                    %error,
                    "paired spawn could not read the proxy incarnation; attach re-reads it from the owner"
                );
                (None, None)
            }
        };

        let target_epoch = paired_spawn_epoch(&remote_session);
        Ok(DaemonSpawnResult {
            session_id: proxy_session_id.clone(),
            epoch: target_epoch,
            session: DaemonSessionDetails {
                session_id: proxy_session_id,
                workspace_id: Some(request.workspace_id.clone()),
                worktree: request.worktree.clone(),
                cwd: request
                    .cwd
                    .map(|p| p.to_string_lossy().to_string())
                    .or(Some(remote_session.cwd)),
                cols,
                rows,
                running: true,
                start_sequence: Some(remote_session.start_sequence.0),
                end_sequence: Some(remote_session.end_sequence.0),
                last_output_age_ms: None,
                suspended: false,
                reader_paused: None,
                kernel_stopped: None,
                registry_suspended: None,
                suspension_source: None,
                // The paired proxy actor's own incarnation, as reported by its owning daemon.
                incarnation,
                recovery_authority: None,
                is_paired_proxy: Some(true),
                generation,
                stream_attachments: None,
                target_epoch: Some(target_epoch.to_string()),
                continuity: remote_session.continuity,
                agent_type: None,
                provider_session: None,
                agent_released: None,
            },
        })
    } else {
        if matches!(request.startup, Some(TerminalStartup::RemoteSsh { .. })) {
            return Err(ferryx_ssh::projects::unsupported());
        }
        let registry = registry.clone();
        let workspace_id = request.workspace_id.clone();
        let identity = request.worktree.clone();
        // Inherit the live CWD of an existing backend session when the frontend did not
        // pin one, removing the separate getTerminalCwd IPC hop on split/restore paths.
        let requested_cwd = match (request.cwd.clone(), request.inherit_from_session_id.clone()) {
            (Some(cwd), _) => Some(cwd),
            (None, Some(inherit_session_id)) => {
                if let Some(cached) = get_cached_cwd(&inherit_session_id) {
                    Some(cached)
                } else {
                    match daemon_client.describe_session(&inherit_session_id).await {
                        Ok(details) => details.cwd.map(PathBuf::from),
                        Err(err) => {
                            eprintln!(
                                "[cmd_terminal_spawn] stage=inherit_cwd failed session={inherit_session_id} code={:?}",
                                err.code
                            );
                            None
                        }
                    }
                }
            }
            (None, None) => None,
        };

        let (worktree_manager, worktree_root) = match run_blocking(move || {
            registry
                .resolve_terminal_target(&workspace_id, identity.as_ref())
                .map_err(IpcError::from)
        })
        .await
        {
            Ok(target) => target,
            Err(err) => {
                eprintln!(
                    "[cmd_terminal_spawn] stage=resolve_target failed code={:?}",
                    err.code
                );
                return Err(err);
            }
        };

        let worktree_for_validation = worktree_manager.clone();
        let worktree_root_for_validation = worktree_root.clone();
        let cwd = match run_blocking(move || {
            resolve_spawn_cwd(requested_cwd, worktree_root_for_validation, |requested| {
                worktree_for_validation
                    .canonical_allowed_path(requested)
                    .map_err(IpcError::from)
            })
        })
        .await
        {
            Ok(cwd) => cwd,
            Err(err) => {
                eprintln!(
                    "[cmd_terminal_spawn] stage=validate_cwd failed code={:?}",
                    err.code
                );
                return Err(err);
            }
        };

        let repo_root_str = worktree_manager.repo_root().to_string_lossy().to_string();
        if let Err(err) = daemon_client
            .register_workspace(&request.workspace_id, &repo_root_str)
            .await
        {
            eprintln!(
                "[cmd_terminal_spawn] stage=daemon_register failed code={:?}",
                err.code
            );
            return Err(err);
        }

        let client_request_id = request
            .client_request_id
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        // An older daemon refuses an agent launch with an untyped malformed-request error; give
        // the UI a structured UNSUPPORTED instead so it can fall back to typing the command.
        if matches!(request.startup, Some(TerminalStartup::AgentLaunch { .. })) {
            require_agent_launch(daemon_client.supports_agent_launch().await)?;
        }
        if matches!(request.startup, Some(TerminalStartup::SetupCommand { .. })) {
            require_setup_command(daemon_client.supports_setup_command().await)?;
        }
        if matches!(request.startup, Some(TerminalStartup::AgentContinue { .. })) {
            require_terminal_continue(daemon_client.supports_terminal_continue().await)?;
        }
        let startup = match request.startup {
            None => profile_shell_startup()?,
            requested => requested,
        };
        if matches!(startup, Some(TerminalStartup::Shell { .. })) {
            require_shell_env(daemon_client.supports_shell_env().await)?;
        }
        // `qa_pinned_shell` lets a QA run pin the shell; see its doc comment.
        let effective_shell = request.shell.filter(|s| !s.trim().is_empty()).or_else(|| {
            qa_pinned_shell().or_else(|| {
                ferryx_terminal::cached_terminal_preferences()
                    .default_shell
                    .clone()
            })
        });
        match daemon_client
            .spawn_terminal_with_startup(
                client_request_id,
                request.workspace_id,
                SpawnOptions {
                    worktree: request.worktree,
                    cwd: Some(cwd.to_string_lossy().to_string()),
                    cols,
                    rows,
                    shell: effective_shell,
                },
                startup,
                request.session_id,
            )
            .await
        {
            Ok(result) => Ok(result),
            Err(err) => {
                eprintln!(
                    "[cmd_terminal_spawn] stage=daemon_spawn failed code={:?}",
                    err.code
                );
                Err(err)
            }
        }
    }
}

async fn resolve_external_paired_workspace<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    host_id: &str,
    generation: Epoch,
    remote_workspace_id: &mut String,
    repo_root: &Path,
    cwd_path: &Path,
    startup: Option<&TerminalStartup>,
) -> Result<String, IpcError> {
    let cwd_str = cwd_path.to_string_lossy();
    let inventory = daemon_client
        .paired_host_operation(OperationRequest {
            host_id: host_id.to_owned(),
            generation,
            operation: Operation::Projects,
        })
        .await
        .map_err(|e| map_client_error(&e, Some(host_id), Some(generation)))?;
    let OperationResult::Projects(projects) = inventory.result else {
        return Err(IpcError::internal(
            "Unexpected paired project inventory response",
        ));
    };
    if let Some(current_id) = recover_remote_id(
        &projects,
        host_id,
        remote_workspace_id,
        &repo_root.to_string_lossy(),
    ) {
        *remote_workspace_id = current_id.to_owned();
    }

    let cached_id = projects
        .projects
        .iter()
        .find(|p| {
            p.metadata.repo_root == cwd_str
                && p.metadata.availability == machine_protocol::Availability::Ready
        })
        .map(|p| p.remote_workspace_id.clone());

    if let Some(cached_id) = cached_id {
        tracing::info!(
            path = %cwd_path.display(),
            remote_ws = %cached_id,
            "Using cached worktree workspace on paired host"
        );
        return Ok(cached_id);
    }

    let reg_request_id = uuid::Uuid::new_v4().to_string();
    let reg_op = || Operation::RegisterProject {
        request: machine_protocol::RegisterRequest {
            request_id: reg_request_id.clone(),
            repo_path: cwd_str.to_string(),
        },
    };
    let mut reg_resp = daemon_client
        .paired_host_operation(OperationRequest {
            host_id: host_id.to_owned(),
            generation,
            operation: reg_op(),
        })
        .await;
    {
        let mut resubmits = 0;
        loop {
            let retryable = match &reg_resp {
                Err(e) => is_retryable_paired_transport_error(&e.code),
                Ok(_) => false,
            };
            if !retryable || resubmits >= 2 {
                break;
            }
            resubmits += 1;
            tokio::time::sleep(std::time::Duration::from_millis(300 * resubmits)).await;
            reg_resp = daemon_client
                .paired_host_operation(OperationRequest {
                    host_id: host_id.to_owned(),
                    generation,
                    operation: reg_op(),
                })
                .await;
        }
    }
    match reg_resp {
        Ok(OperationResponse {
            result: OperationResult::RegisterProject(data),
            ..
        }) => {
            tracing::info!(
                path = %cwd_path.display(),
                remote_ws = %data.remote_workspace_id,
                "Registered worktree workspace on paired host"
            );
            Ok(data.remote_workspace_id)
        }
        Ok(other) => {
            if matches!(
                startup,
                Some(
                    TerminalStartup::AgentResume { .. }
                        | TerminalStartup::AgentContinue { .. }
                        | TerminalStartup::AgentLaunch { .. }
                )
            ) {
                return Err(IpcError::internal(
                    "Remote agent workspace registration returned an unexpected response",
                ));
            }
            tracing::warn!(
                path = %cwd_path.display(),
                response = ?other,
                "Remote machine rejected registration for worktree path, falling back to base remote workspace"
            );
            Ok(remote_workspace_id.clone())
        }
        Err(e) => {
            if matches!(
                startup,
                Some(
                    TerminalStartup::AgentResume { .. }
                        | TerminalStartup::AgentContinue { .. }
                        | TerminalStartup::AgentLaunch { .. }
                )
            ) {
                return Err(map_client_error(&e, Some(host_id), Some(generation)));
            }
            tracing::warn!(
                path = %cwd_path.display(),
                error = %e.code,
                "Failed to register remote worktree path, falling back to base remote workspace"
            );
            Ok(remote_workspace_id.clone())
        }
    }
}
