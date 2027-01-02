//! Renderer-facing sanitized inventory API; credentials are daemon-owned.
use crate::{
    daemon::client::DaemonClient,
    paired_host::{
        inventory::{HostView, MigrationReceipt},
        service::{
            InventoryChangeEvent, MigrationRequest, RedeemGrantRequest, Result, ServiceError,
        },
    },
};
use ferryx_foundation::ipc_error::IpcError;
use std::sync::Arc;
#[cfg(feature = "desktop")]
use tauri::{Emitter, Manager, State};

pub use ferryx_paired_host_runtime::service::PAIRED_HOST_INVENTORY_CHANGED_EVENT;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedSessionRetryResult {
    pub admitted: bool,
    pub owner_unavailable: bool,
    pub stale_tuple: bool,
    pub blocked: bool,
    pub affirmative_exit: bool,
    /// The owner's own block reason, so the pane can show the real failure instead of a
    /// generic identity conflict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_code: Option<String>,
    pub actor_identity: Option<PairedSessionActorIdentity>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedSessionActorIdentity {
    pub backend_session_id: String,
    pub daemon_epoch: String,
    pub incarnation: String,
    pub generation: Option<u64>,
}

/// Fetches the older history a paired host held back at attach.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_paired_load_history(
    daemon: State<'_, Arc<DaemonClient>>,
    backend_session_id: String,
) -> std::result::Result<(), crate::ipc::IpcError> {
    use crate::daemon::protocol::DaemonResponse;

    match daemon.paired_load_history(backend_session_id).await? {
        DaemonResponse::PairedHistoryRequested => Ok(()),
        other => Err(crate::ipc::IpcError::internal(format!(
            "Unexpected daemon response: {other:?}"
        ))),
    }
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_retry_paired_session<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
    backend_session_id: String,
    daemon_epoch: String,
    incarnation: String,
    takeover: Option<bool>,
) -> std::result::Result<PairedSessionRetryResult, crate::ipc::IpcError> {
    use crate::daemon::protocol::DaemonResponse;

    let res = daemon
        .retry_paired_session(
            backend_session_id.clone(),
            daemon_epoch.clone(),
            incarnation.clone(),
            takeover.unwrap_or(false),
        )
        .await?;
    let retry_res = match res {
        DaemonResponse::RetryPairedSessionResult {
            admitted,
            owner_unavailable,
            stale_tuple,
            blocked,
            affirmative_exit,
            blocked_code,
        } => PairedSessionRetryResult {
            admitted,
            owner_unavailable,
            stale_tuple,
            blocked,
            affirmative_exit,
            blocked_code,
            actor_identity: None,
        },
        other => {
            return Err(crate::ipc::IpcError::internal(format!(
                "Unexpected daemon response: {other:?}"
            )))
        }
    };

    let actor_identity = match daemon
        .paired_recovery_outcome(backend_session_id.clone())
        .await
    {
        Ok(DaemonResponse::PairedRecoveryOutcomeResult {
            outcome: Some(outcome),
        }) if outcome.backend_session_id == backend_session_id
            && outcome.daemon_epoch == daemon_epoch
            && outcome.incarnation == incarnation =>
        {
            let actor = PairedSessionActorIdentity {
                backend_session_id: outcome.backend_session_id.clone(),
                daemon_epoch: outcome.daemon_epoch.clone(),
                incarnation: outcome.incarnation.clone(),
                generation: outcome.generation,
            };
            let _ = app.emit("paired_session_recovery_status", &outcome);
            // A proxy that is already attached publishes no new status after an admitted retry,
            // so a pane recovering on it would wait for a `connected` event that never comes.
            // Replay the current connected status once, before this command returns.
            if outcome.state == "proxy_attached" {
                if let (Some(generation), Ok(Some(descriptor))) = (
                    outcome.generation,
                    daemon
                        .paired_terminal_descriptor(backend_session_id.clone())
                        .await,
                ) {
                    let _ = app.emit(
                        "terminal_remote_status",
                        serde_json::json!({
                            "sessionId": backend_session_id,
                            "state": "connected",
                            "generation": generation,
                            "failure": null,
                            "replayGap": null,
                            "descriptor": {
                                "backendSessionId": backend_session_id,
                                "hostId": descriptor.host_id,
                                "target": descriptor.target,
                                "incarnation": outcome.incarnation,
                                "daemonEpoch": outcome.daemon_epoch,
                            },
                        }),
                    );
                }
            }
            Some(actor)
        }
        _ => None,
    };
    if let Some(actor_identity) = actor_identity {
        return Ok(PairedSessionRetryResult {
            actor_identity: Some(actor_identity),
            ..retry_res
        });
    }

    Ok(retry_res)
}

/// Adopts an existing host PTY as a local paired proxy and returns the proxy session id. It never
/// creates a host session: layout sync uses it for a pane a paired document names but this
/// window has never attached.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_paired_terminal_reattach(
    daemon: State<'_, Arc<DaemonClient>>,
    descriptor: crate::terminal::paired_daemon::Descriptor,
    workspace_id: Option<String>,
) -> std::result::Result<String, crate::paired_host::client::ClientError> {
    let host_id = descriptor.host_id.clone();
    let owner_session_id = descriptor.target.session_id.clone();
    let (session_id, _generation) = daemon
        .paired_terminal_reattach_in(descriptor, workspace_id)
        .await?;
    ferryx_terminal_runtime::ipc_terminal::forget_pending_cleanups(&host_id, &owner_session_id)
        .await;
    Ok(session_id)
}

#[cfg(feature = "desktop")]
pub fn emit_paired_host_inventory_changed<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    event: &InventoryChangeEvent,
) -> tauri::Result<()> {
    if let Some(forwards) = app.try_state::<crate::ipc::paired_forward::PairedPortForwards>() {
        forwards.reconcile_inventory_event(event);
    }
    let event_type = event.r#type.trim().to_ascii_lowercase();
    let unpaired = event.host.as_ref().is_some_and(|h| {
        !matches!(
            h.auth_status,
            crate::paired_host::inventory::AuthStatus::Paired
        )
    });
    if matches!(
        event_type.as_str(),
        "remove" | "removed" | "revoke" | "revoked" | "forget" | "forgotten"
    ) || unpaired
    {
        if let Some(host_id) = event
            .host_id
            .as_deref()
            .or_else(|| event.host.as_ref().map(|h| h.host_id.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            crate::ipc::remote_localhost_forward::reap_host_best_effort(
                crate::ipc::remote_localhost_forward::RemoteForwardHostKind::Paired,
                host_id.to_owned(),
            );
        }
    }
    app.emit(PAIRED_HOST_INVENTORY_CHANGED_EVENT, event)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn paired_host_operation(
    daemon: State<'_, Arc<DaemonClient>>,
    request: crate::paired_host::client::OperationRequest,
) -> std::result::Result<
    crate::paired_host::client::OperationResponse,
    crate::paired_host::client::ClientError,
> {
    // An auth failure is not announced here: the daemon re-checks it and publishes the
    // `revoke` inventory event itself only when the revoke is confirmed.
    daemon.paired_host_operation(request).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn paired_host_list(daemon: State<'_, Arc<DaemonClient>>) -> Result<Vec<ListedHost>> {
    let hosts = daemon.paired_host_list().await?;
    // The daemon keeps these beside its inventory, in the directory both processes share.
    let aliases = crate::ipc::run_blocking(|| {
        let directory =
            crate::remote::auth::canonical_identity_dir().map_err(IpcError::internal)?;
        crate::paired_host::inventory::ssh_aliases_in(&directory)
            .map_err(|error| IpcError::internal(format!("{error:?}")))
    })
    .await
    .map_err(|error| ServiceError::new(error.code.to_string(), error.message))?;
    Ok(hosts
        .into_iter()
        .map(|view| ListedHost {
            ssh_alias_host_ids: aliases.get(&view.host_id).cloned().unwrap_or_default(),
            view,
        })
        .collect())
}

/// A host row as the renderer reads it: the daemon's view and its further SSH hosts.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedHost {
    #[serde(flatten)]
    view: HostView,
    #[serde(skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    ssh_alias_host_ids: std::collections::BTreeSet<String>,
}

/// Mirrors `PairedHostReachabilityList` in ui/src/lib/pairedHostReachability.ts.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedHostReachabilityList {
    pub supported: bool,
    pub entries: Vec<crate::paired_host::reachability::HostReachability>,
}

/// An older daemon without `pairedHostReachabilityV1` yields `supported: false`, never an
/// error, so the renderer falls back to the legacy `online` flag.
pub async fn reachability_list_view(daemon: &DaemonClient) -> Result<PairedHostReachabilityList> {
    Ok(match daemon.paired_host_reachability_list().await? {
        Some(entries) => PairedHostReachabilityList {
            supported: true,
            entries,
        },
        None => PairedHostReachabilityList {
            supported: false,
            entries: Vec::new(),
        },
    })
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn paired_host_reachability_list(
    daemon: State<'_, Arc<DaemonClient>>,
) -> Result<PairedHostReachabilityList> {
    reachability_list_view(&daemon).await
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedHostPlatformList {
    pub supported: bool,
    pub entries: Vec<crate::paired_host::platform_view::HostPlatformView>,
}

pub async fn platform_list_view(daemon: &DaemonClient) -> Result<PairedHostPlatformList> {
    Ok(match daemon.paired_host_platform_list().await? {
        Some(entries) => PairedHostPlatformList {
            supported: true,
            entries,
        },
        None => PairedHostPlatformList {
            supported: false,
            entries: Vec::new(),
        },
    })
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn paired_host_platform_list(
    daemon: State<'_, Arc<DaemonClient>>,
) -> Result<PairedHostPlatformList> {
    platform_list_view(&daemon).await
}

/// Mirrors `PairedHostRouteList` in ui/src/lib/pairedHostRoute.ts.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedHostRouteList {
    pub supported: bool,
    pub entries: Vec<crate::paired_host::route_view::HostRoute>,
}

/// An older daemon without `pairedHostRouteV1` yields `supported: false`, never an error, so
/// the renderer keeps the transport label it showed before.
pub async fn route_list_view(daemon: &DaemonClient) -> Result<PairedHostRouteList> {
    Ok(match daemon.paired_host_route_list().await? {
        Some(entries) => PairedHostRouteList {
            supported: true,
            entries,
        },
        None => PairedHostRouteList {
            supported: false,
            entries: Vec::new(),
        },
    })
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn paired_host_route_list(
    daemon: State<'_, Arc<DaemonClient>>,
) -> Result<PairedHostRouteList> {
    route_list_view(&daemon).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn paired_host_migrate_legacy<R: tauri::Runtime>(
    _app: tauri::AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
    request: MigrationRequest,
) -> Result<MigrationReceipt> {
    let receipt = daemon.paired_host_migrate_legacy(request).await?;
    Ok(receipt)
}

#[cfg(feature = "desktop")]
/// Redeems an account grant end-to-end encrypted with this client's own attach key.
#[tauri::command]
pub async fn paired_host_redeem_grant<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
    request: RedeemGrantRequest,
) -> Result<HostView> {
    let host = daemon.paired_host_redeem_grant(request).await?;
    let _ = emit_paired_host_inventory_changed(
        &app,
        &InventoryChangeEvent {
            r#type: "pair".into(),
            host: Some(host.clone()),
            host_id: Some(host.host_id.clone()),
            generation: Some(host.generation.0.to_string()),
        },
    );
    Ok(host)
}

#[cfg(feature = "desktop")]
/// Pairs every machine of the signed-in account. The desktop calls this once on sign-in and
/// after a reconnect; there is no per-machine Connect action to call instead.
#[tauri::command]
pub async fn paired_host_reconcile(
    daemon: State<'_, Arc<DaemonClient>>,
) -> Result<crate::paired_host::account_reconcile::ReconcileReport> {
    daemon.paired_host_reconcile().await
}

#[cfg(feature = "desktop")]
/// The desktop's account session, handed to the daemon. Signing in pairs every machine of the
/// account and opens agent control; there is no separate registration step in the UI.
/// `session_token: None` clears the session; `forget_account_hosts: Some(true)` (explicit
/// sign-out) also forgets account-sourced paired hosts for `account_origin`.
#[tauri::command]
pub async fn paired_host_adopt_account_session<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
    account_origin: String,
    session_token: Option<String>,
    forget_account_hosts: Option<bool>,
) -> Result<crate::paired_host::account_reconcile::ReconcileReport> {
    let report = daemon
        .paired_host_adopt_account_session(
            account_origin,
            session_token,
            forget_account_hosts.unwrap_or(false),
        )
        .await?;
    for host_id in &report.forgotten {
        let _ = emit_paired_host_inventory_changed(
            &app,
            &InventoryChangeEvent {
                r#type: "forget".into(),
                host: None,
                host_id: Some(host_id.clone()),
                generation: None,
            },
        );
    }
    Ok(report)
}

#[cfg(feature = "desktop")]
/// The public half of the key this client attaches with; the grant binds it. The private
/// half never leaves the daemon.
#[tauri::command]
pub async fn paired_host_client_attach_public_key(
    daemon: State<'_, Arc<DaemonClient>>,
) -> Result<String> {
    daemon.paired_host_client_attach_public_key().await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn paired_host_forget<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
    request: MigrationReceipt,
) -> Result<()> {
    let reap_id = request.host_id.clone();
    daemon
        .paired_host_forget(request.host_id.clone(), request.generation)
        .await?;
    crate::ipc::remote_localhost_forward::reap_host_best_effort(
        crate::ipc::remote_localhost_forward::RemoteForwardHostKind::Paired,
        reap_id,
    );
    let _ = emit_paired_host_inventory_changed(
        &app,
        &InventoryChangeEvent {
            r#type: "forget".into(),
            host: None,
            host_id: Some(request.host_id),
            generation: Some(request.generation.0.to_string()),
        },
    );
    Ok(())
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn paired_host_read(
    daemon: State<'_, Arc<DaemonClient>>,
    request: MigrationReceipt,
) -> Result<HostView> {
    daemon.paired_host_read(request).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn paired_host_capabilities(
    daemon: State<'_, Arc<DaemonClient>>,
) -> Result<serde_json::Value> {
    daemon.paired_host_capabilities().await
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteClipboardImagePaste {
    pub remote_path: String,
    pub byte_length: usize,
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_daemon_paste_clipboard_image<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
    workspace_id: String,
) -> std::result::Result<Option<RemoteClipboardImagePaste>, crate::ipc::IpcError> {
    let Some(image) = crate::clipboard_image::read_clipboard_image_for_app(&app).await? else {
        return Ok(None);
    };

    let byte_length = image.bytes.len();
    if byte_length > crate::clipboard_image::MAX_CLIPBOARD_IMAGE_BYTES {
        return Err(crate::ipc::IpcError::new(
            crate::ipc::error::IpcErrorCode::PayloadTooLarge,
            format!(
                "Clipboard image exceeds maximum size of {} bytes",
                crate::clipboard_image::MAX_CLIPBOARD_IMAGE_BYTES
            ),
        ));
    }

    let file_name = format!("{}.{}", uuid::Uuid::new_v4(), image.extension);

    if workspace_id.starts_with("daemon:") {
        let data_dir = app
            .path()
            .app_data_dir()
            .map_err(|e| crate::ipc::IpcError::internal(e.to_string()))?;
        let remote_path = crate::paired_host::upload::upload_temp_bytes(
            &daemon,
            &data_dir,
            &workspace_id,
            &file_name,
            image.bytes,
        )
        .await?;

        return Ok(Some(RemoteClipboardImagePaste {
            remote_path,
            byte_length,
        }));
    }

    let res = daemon
        .send_request(
            crate::daemon::protocol::DaemonRequest::UploadClipboardImage {
                file_name,
                data: image.bytes,
            },
        )
        .await
        .map_err(|e| {
            crate::ipc::IpcError::internal(format!("Daemon communication error: {e:?}"))
        })?;

    match res {
        crate::daemon::protocol::DaemonResponse::UploadClipboardImageOk {
            remote_path,
            byte_length,
        } => Ok(Some(RemoteClipboardImagePaste {
            remote_path,
            byte_length,
        })),
        crate::daemon::protocol::DaemonResponse::Error { message, .. } => {
            Err(crate::ipc::IpcError::internal(message))
        }
        other => Err(crate::ipc::IpcError::internal(format!(
            "Unexpected daemon response: {other:?}"
        ))),
    }
}

/// The session id a relayed proxy (`daemon-session:<hash>`) stands for on the machine that runs it.
/// The paired host's own reports name that id, so the UI needs it to match them to its pane.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_paired_session_owner(
    daemon: State<'_, Arc<DaemonClient>>,
    session_id: String,
) -> std::result::Result<Option<String>, crate::ipc::IpcError> {
    crate::paired_host::file_read::resolve_host_session_id(Some(session_id), |id| async {
        daemon
            .paired_terminal_descriptor(id)
            .await
            .map(|descriptor| descriptor.map(|d| d.target.session_id))
    })
    .await
}

#[cfg(feature = "desktop")]
/// Fetches a file a paired-host terminal names into the local remote-files cache.
///
/// `session_id` is the id the desktop UI holds: the local relayed proxy id
/// (`daemon-session:<hash>`). It is mapped through the daemon's paired-runtime descriptor
/// to the HOST-side session id, which anchors relative paths on the host; an id the paired
/// runtime does not own is forwarded unchanged, and a relayed id that no longer maps is
/// refused rather than dropped, so the host can still check where the shell runs.
#[tauri::command]
pub async fn cmd_paired_file_fetch<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
    workspace_id: String,
    path: String,
    cwd: Option<String>,
    session_id: Option<String>,
) -> std::result::Result<crate::ipc::remote_file::RemoteFileFetched, crate::ipc::IpcError> {
    let io = |e: tauri::Error| {
        crate::ipc::IpcError::new(crate::ipc::error::IpcErrorCode::IoError, e.to_string())
    };
    let data_dir = app.path().app_data_dir().map_err(io)?;
    let cache_root = app.path().app_cache_dir().map_err(io)?;
    let host_session_id =
        crate::paired_host::file_read::resolve_host_session_id(session_id, |id| async {
            daemon
                .paired_terminal_descriptor(id)
                .await
                .map(|descriptor| descriptor.map(|d| d.target.session_id))
        })
        .await?;
    let (local, remote_path, byte_length) = crate::paired_host::file_read::fetch_paired_file(
        &daemon,
        &data_dir,
        &cache_root,
        &workspace_id,
        host_session_id,
        cwd,
        path,
    )
    .await?;
    Ok(crate::ipc::remote_file::RemoteFileFetched {
        local_path: local.to_string_lossy().into_owned(),
        remote_path,
        byte_length,
    })
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn paired_host_attach_session(
    daemon: State<'_, Arc<DaemonClient>>,
) -> Result<crate::remote::attach_client::AttachSession> {
    daemon.remote_allocate_attach_session().await
}

/// The `daemon:` id this desktop gives a paired host's workspace. Only Rust mints it, so the
/// renderer asks here instead of re-implementing the hash.
#[cfg_attr(feature = "desktop", tauri::command)]
pub fn cmd_paired_desktop_workspace_id(host_id: String, remote_workspace_id: String) -> String {
    crate::paired_host::projects::id(&host_id, &remote_workspace_id)
}

#[cfg(test)]
mod tests {
    #[test]
    fn paired_desktop_workspace_id_matches_the_inventory_mapping() {
        let host = "https://relay.test/host/machine-b";
        for remote in ["ferryx", "ferryx-2", "\u{d55c}\u{ae00}"] {
            let id = super::cmd_paired_desktop_workspace_id(host.into(), remote.into());
            assert_eq!(id, crate::paired_host::projects::id(host, remote));
            assert!(id.starts_with("daemon:"), "{id}");
        }
        let other = "https://relay.test/host/machine-c";
        let mine = super::cmd_paired_desktop_workspace_id(host.into(), "ferryx".into());
        let theirs = super::cmd_paired_desktop_workspace_id(other.into(), "ferryx".into());
        assert_ne!(mine, theirs);
    }
}
