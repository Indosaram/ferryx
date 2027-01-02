//! The running app's automation authority: one registry for every ingress, persisted under
//! the data dir, plus the desktop (app chrome) commands that resolve approvals, revoke and
//! reclaim.
//!
//! Admission: a CLI request that carries `controllerAuth` is authenticated against the
//! registry and always goes through `authorize` + [`AuthorityState::enforce`]. A request with
//! the transport token only is refused with `BROWSER_CONTROLLER_PAIRING_REQUIRED` while
//! `requirePairing` is on (the default; the app's approval card is where a pairing is
//! allowed). Turning it off in Settings > Browser > Agent access restores token-only access.
//! Exceptions under the token alone: `open-file` (editor policy) and `remoteAttach`, the remote
//! gateway's own connection, which authorizes each framed command for its paired device
//! (moving it to a separate gateway token is plan T3).

use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
#[cfg(test)]
use std::time::Duration;
use std::time::Instant;

use serde::Serialize;
use tauri::{AppHandle, Emitter};

use super::authority::{AuthorityState, ControllerSummary, PendingApproval, TabLeaseSummary};
#[cfg(test)]
use super::authority::{PersistedRegistry, TabFacts};
#[cfg(test)]
use super::catalog::Platform;
use super::catalog::{GrantScope, ToolId};
#[cfg(test)]
use super::policy::{authorize, classify_cli, Caller, PolicyContext, Target};
#[cfg(test)]
use super::protocol::PAIRING_APPROVAL_TTL;
use super::protocol::{
    ApprovalId, ApprovalResolution, AuthorityError, ControllerDirectory, ControllerId,
    ControllerStanding, Principal,
};
pub use super::runtime::{
    acquire_authority, act_fence, admit_cli, approval_reshow_left, authority_lock_path,
    authority_store_path, await_resolution, check_fence, controller_summary, ensure_loaded,
    filter_response, frame_origin_granted, has_active_tab_lease,
    inspect_local_controller_for_forward, next_tab_lease_expiry_for, note_approval_answered,
    origin_has_eval_grant, persist, production_data_dir, reacquire_authority, recheck_act,
    recheck_read_grant, release_authority_for_handover, release_authority_sync,
    request_and_await_remote_approval, request_requires_remote_approval, set_lease_change_observer,
    set_upload_cleanup_hook, settle_spent_capability, tool_requires_remote_approval, with_presence,
    with_resolved_tab, with_state, ActFence, Admission, Admitted, AgentSettings, AuthorityFileLock,
    LocalForwardedController, ACT_FENCE, ADMITTED_CONTROLLER, APPROVAL_RESHOW_GRACE,
    AUTHORITY_HANDOVER_TIMEOUT, ENGINE_TAB_LEASE_ALIAS, RESOLVED, SERVICE,
};
#[cfg(all(
    any(test, feature = "test-support"),
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub use super::runtime::{
    admitted_act_fence_for_test, with_settings_for_test, with_state_for_test,
};
#[cfg(test)]
use super::runtime::{
    after_approval_lifetime, load_registry_file, may_cancel_download, settle_spent,
    token_only_admission, visible_downloads, visible_identified, write_registry_file, LeaseWatch,
    PersistedFile,
};
#[cfg(test)]
use crate::browser::download::DownloadRecord;
use crate::browser::{BrowserError, BrowserManager, BrowserSessionSummary};
use ferryx_browser_host::browser::agent::host::{BrowserAgentHost, HostFuture, ResolvedTab};
use ferryx_browser_host::browser_cli::{BrowserCliRequest, BrowserCliResponse, ControllerAuth};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

/// Emitted to the app chrome whenever the pending approval list changes.
pub const BROWSER_AGENT_APPROVALS_EVENT: &str = "browser_agent_approvals_changed";

pub fn notify_desktop_approvals<R: tauri::Runtime>(
    app: &AppHandle<R>,
    pending: &[PendingApproval],
) {
    use super::protocol::ApprovalKind;
    let alerts: Vec<crate::hooks::BrowserApprovalAlert> = pending
        .iter()
        .map(|approval| {
            let (title, body) = match &approval.kind {
                ApprovalKind::PairController { label, .. } => (
                    "Browser agent pairing request".to_string(),
                    format!("{label} requests browser access"),
                ),
                ApprovalKind::OriginGrant { origin, .. } => (
                    "Browser access requested".to_string(),
                    format!("Allow browser agent on {origin}"),
                ),
                ApprovalKind::FileCapability { tool, path, .. } => (
                    "Browser file access requested".to_string(),
                    format!("{tool:?}: {path}"),
                ),
                ApprovalKind::NativeCapability { tool, .. } => (
                    "Browser capability requested".to_string(),
                    format!("Allow {tool:?}"),
                ),
            };
            crate::hooks::BrowserApprovalAlert {
                id: approval.id.to_string(),
                title,
                body,
            }
        })
        .collect();
    crate::hooks::sync_browser_approvals(app, &alerts);
    let _ = app.emit(BROWSER_AGENT_APPROVALS_EVENT, pending);
    RESOLVED.notify_waiters();
}

pub fn notify_approvals<R: tauri::Runtime>(app: &AppHandle<R>) {
    let pending = SERVICE.lock().state.pending_approvals(Instant::now());
    notify_desktop_approvals(app, &pending);
}

/// Minimal [`BrowserAgentHost`] adapter for desktop app-chrome hooks that only have an
/// `AppHandle` (delegates all presence, lease-watch, approval, and persistence state to the
/// single shared [`super::runtime`] authority so there is never split-brain state).
struct AppEventHost<R: tauri::Runtime> {
    app: AppHandle<R>,
}

impl<R: tauri::Runtime> AppEventHost<R> {
    fn boxed(app: &AppHandle<R>) -> Arc<dyn BrowserAgentHost> {
        Arc::new(Self { app: app.clone() })
    }
}

impl<R: tauri::Runtime> BrowserAgentHost for AppEventHost<R> {
    fn emit_event(&self, event: &str, payload: serde_json::Value) {
        let _ = self.app.emit(event, payload);
    }

    fn on_approvals_changed(&self, pending: &[PendingApproval]) {
        notify_desktop_approvals(&self.app, pending);
    }

    fn resolve_tab(&self, _browser_id: &str) -> Option<ResolvedTab> {
        None
    }

    fn list_tabs(&self) -> Vec<BrowserSessionSummary> {
        Vec::new()
    }

    fn data_dir(&self) -> Option<PathBuf> {
        production_data_dir()
    }

    fn run_tool<'a>(&'a self, _request: BrowserCliRequest) -> HostFuture<'a, BrowserCliResponse> {
        Box::pin(async {
            BrowserCliResponse::Error {
                code: "UNSUPPORTED".into(),
                details: None,
                message: "app event host does not dispatch browser tools".into(),
            }
        })
    }
}

/// Tells the app chrome when the tabs controllers act on change, delegating to the unified
/// [`super::runtime::announce_lease_changes`] watcher.
pub fn announce_lease_changes<R: tauri::Runtime>(app: &AppHandle<R>) {
    super::runtime::announce_lease_changes(AppEventHost::boxed(app));
}

/// Registers one live process of the authenticated controller in the unified [`super::runtime`]
/// presence table.
pub async fn attend(auth: &ControllerAuth) -> Result<ControllerId, IpcError> {
    super::runtime::attend_default(auth).await
}

/// One process of `controller` ended; delegates to the unified [`super::runtime::depart`].
pub fn depart<R: tauri::Runtime>(app: &AppHandle<R>, controller: ControllerId) {
    super::runtime::depart(AppEventHost::boxed(app), controller);
}

/// The requester waiting on `approval` disconnected; delegates to [`super::runtime::withdraw_approval`].
pub fn withdraw_approval<R: tauri::Runtime>(app: &AppHandle<R>, approval: &str) {
    super::runtime::withdraw_approval(AppEventHost::boxed(app).as_ref(), approval);
}

static CREDENTIAL_HANDLES: LazyLock<crate::browser::vault::grants::CredentialGrants> =
    LazyLock::new(Default::default);
use ferryx_browser_host::browser::agent::runtime::CREDENTIAL_GRANTS;

fn credential_binding(browser_id: &str, handle: &str, generation: u64) -> Result<String, IpcError> {
    ACT_FENCE
        .try_with(|fence| {
            format!(
                "{}:{}:{browser_id}:{generation}:{handle}",
                fence.controller, fence.session_epoch
            )
        })
        .map_err(|_| IpcError::from(AuthorityError::CredentialBlocked))
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn fill_chromium(browser_id: &str, script: String) -> Result<(), IpcError> {
    Ok(crate::browser::cef_engine::fill(browser_id, script)?)
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn fill_chromium(_browser_id: &str, _script: String) -> Result<(), IpcError> {
    Err(IpcError::new(
        IpcErrorCode::UnsupportedCapability,
        "the Chromium engine is not available here",
    ))
}

fn parse_totp_fill_outcome(raw: &str) -> bool {
    let trimmed = raw.trim();
    let decoded =
        serde_json::from_str::<String>(trimmed).unwrap_or_else(|_| trimmed.to_string());
    decoded.trim() == "filled"
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn fill_totp_chromium(browser_id: &str, script: &str) -> Result<bool, IpcError> {
    let outcome = super::cef_backend::eval_isolated(browser_id, script).await?;
    Ok(parse_totp_fill_outcome(&outcome))
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
async fn fill_totp_chromium(_browser_id: &str, _script: &str) -> Result<bool, IpcError> {
    Err(IpcError::new(
        IpcErrorCode::UnsupportedCapability,
        "the Chromium engine is not available here",
    ))
}

/// Runs only inside the admitted controller's task-local lease fence.
pub async fn execute_vault<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    action: ferryx_browser_host::browser_cli::BrowserVaultCliAction,
) -> Result<ferryx_browser_host::browser_cli::VaultCliReply, IpcError> {
    use crate::browser::agent::protocol::VaultAction;
    use crate::browser::vault::origin_of_page;
    use ferryx_browser_host::browser_cli::{
        BrowserVaultCliAction as A, VaultCliReply as Reply, VaultCredentialHandle, VaultFillStatus,
    };
    use tauri::Manager;
    let refused = || {
        IpcError::new(IpcErrorCode::Custom("BROWSER_CREDENTIAL_BLOCKED".into()), "credential capability is expired, consumed, or does not match this origin; use `ferryx browser vault`")
    };
    if ACT_FENCE.try_with(|_| ()).is_err() {
        return Err(refused());
    }
    recheck_act(browser_id)?;
    let state = manager.get_state(browser_id)?;
    if state.profile_id.is_private() {
        return match action {
            A::ListForPage => Ok(Reply::ListForPage {
                handles: Vec::new(),
            }),
            _ => Err(refused()),
        };
    }
    let origin = origin_of_page(&state.url).map_err(|_| refused())?;
    // F6: eval reaches page-world values, so a controller allowed to run eval on this origin
    // could read back anything a fill just wrote. Vault and eval are mutually exclusive on the
    // same origin; the controller has to give up the eval grant first.
    {
        let service = SERVICE.lock();
        let fence = ACT_FENCE
            .try_with(|fence| (fence.controller, fence.session_epoch))
            .map_err(|_| refused())?;
        if service.state.eval_blocks_vault(&fence.0, &state.url) {
            return Err(IpcError::new(
                IpcErrorCode::Custom("BROWSER_CREDENTIAL_BLOCKED".into()),
                "this controller holds an eval grant on this origin, so a credential could be read back after filling; revoke the eval grant to use the vault",
            ));
        }
    }
    match action {
        A::ListForPage => {
            let items = crate::hooks::vault_matches(app, state.url).await?;
            recheck_act(browser_id)?;
            if origin_of_page(&manager.get_state(browser_id)?.url)
                .ok()
                .as_ref()
                != Some(&origin)
            {
                return Err(refused());
            }
            let binding = credential_binding(browser_id, "", state.generation)?;
            let handles = items
                .into_iter()
                .map(|item| VaultCredentialHandle {
                    handle: CREDENTIAL_HANDLES.issue(
                        &binding,
                        &item.id,
                        origin.clone(),
                        VaultAction::RequestUse,
                    ),
                    origin: item.origin,
                    username: item.username,
                })
                .collect();
            Ok(Reply::ListForPage { handles })
        }
        A::RequestUse { handle } => {
            let item_id = CREDENTIAL_HANDLES
                .take(
                    &handle,
                    &credential_binding(browser_id, "", state.generation)?,
                    VaultAction::RequestUse,
                    &origin,
                )
                .ok_or_else(refused)?;
            let requested_item = item_id.clone();
            let requested_origin = origin.as_str().to_owned();
            let principal = ACT_FENCE
                .try_with(|fence| fence.controller.to_string())
                .map_err(|_| refused())?;
            let lease_id = crate::hooks::vault_request_fill_lease(
                app,
                requested_item,
                requested_origin,
                principal,
            )
            .await?;
            recheck_act(browser_id)?;
            if origin_of_page(&manager.get_state(browser_id)?.url)
                .ok()
                .as_ref()
                != Some(&origin)
            {
                return Err(refused());
            }
            let generation = manager.get_state(browser_id)?.generation;
            let grant = CREDENTIAL_GRANTS.issue_leased(
                &credential_binding(browser_id, &handle, generation)?,
                &item_id,
                origin,
                VaultAction::Fill,
                lease_id,
            );
            Ok(Reply::RequestUse {
                grant,
                expires_in_secs: 60,
            })
        }
        A::Fill { handle, grant } => {
            let generation = manager.get_state(browser_id)?.generation;
            let (item_id, lease_id) = CREDENTIAL_GRANTS
                .take_leased(
                    &grant,
                    &credential_binding(browser_id, &handle, generation)?,
                    VaultAction::Fill,
                    &origin,
                )
                .ok_or_else(refused)?;
            // Captured after the one-shot grant is consumed and before the store read: from
            // here until the write, a revocation, reclaim, or navigation must abort the fill.
            let captured = CREDENTIAL_GRANTS.generation();
            let url = state.url.clone();
            let expected_origin = origin.as_str().to_owned();
            let script =
                crate::hooks::vault_fill_script(app, item_id, lease_id, expected_origin, url)
                    .await?;
            recheck_act(browser_id)?;
            let current = manager.get_state(browser_id)?;
            if origin_of_page(&current.url).ok().as_ref() != Some(&origin) {
                return Err(refused());
            }
            // Last check before the secret leaves this process: the grant was consumed, so
            // only the generation can tell us that authority changed while we were reading.
            if !CREDENTIAL_GRANTS.still_current(captured) {
                return Err(refused());
            }
            match current.engine {
                crate::browser::BrowserEngine::Chromium => {
                    fill_chromium(browser_id, script.to_string())?
                }
                crate::browser::BrowserEngine::System => {
                    if current.trusted_bridge != crate::browser::TrustedBridgeKind::Isolated {
                        return Err(IpcError::new(IpcErrorCode::UnsupportedCapability, "this tab has no isolated script world, so a password cannot be filled safely"));
                    }
                    let webview = app.get_webview(&current.webview_label).ok_or_else(|| {
                        BrowserError::WebviewNotFound(current.webview_label.clone())
                    })?;
                    let outcome =
                        crate::browser::bridge::eval_in_world(webview, script.to_string()).await?;
                    return Ok(Reply::Fill {
                        status: VaultFillStatus::from_script_token(&outcome),
                    });
                }
            }
            // The Chromium engine dispatches the script to the tab but does not return its
            // result to this caller, so success here means "dispatched", never "filled".
            Ok(Reply::Fill {
                status: VaultFillStatus::Dispatched,
            })
        }
        A::Totp { handle, grant } => {
            let generation = manager.get_state(browser_id)?.generation;
            let binding = credential_binding(browser_id, &handle, generation)?;
            let (item_id, lease_id) = CREDENTIAL_GRANTS
                .take_leased_any(&grant, &binding, &[VaultAction::Totp, VaultAction::Fill], &origin)
                .ok_or_else(refused)?;
            if lease_id.trim().is_empty() {
                return Err(refused());
            }
            let captured = CREDENTIAL_GRANTS.generation();
            let url = state.url.clone();
            // Redeem and consume the single-use broker lease so expiry, revocation, and origin
            // binding are enforced cleanly; immediately drop the password without formatting it.
            let redeem_item = item_id.clone();
            let redeem_lease = lease_id.clone();
            let redeem_origin = origin.as_str().to_owned();
            let redeem_url = url.clone();
            crate::ipc_browser_vault::with_store(app, move |store, _| {
                let credential =
                    store.leased_credential(&redeem_item, &redeem_lease, &redeem_origin)?;
                if !crate::browser::vault::credential_origin_matches(
                    credential.origin.as_str(),
                    &redeem_url,
                ) {
                    return Err(crate::browser::vault::VaultError::InvalidArgument(
                        "credential origin changed".into(),
                    ));
                }
                drop(credential);
                Ok(())
            })
            .await?;
            let data_dir = crate::browser::data_paths::app_data_root(app)
                .map_err(|error| IpcError::new(IpcErrorCode::IoError, error))?;
            let (script, code) = ferryx_foundation::blocking::run_blocking(move || {
                let vault_dir = data_dir.join(crate::browser::vault::VAULT_DIR);
                let keystore = crate::browser::vault::keystore::platform(&vault_dir);
                let store = crate::browser::vault::TotpStore::open_in_data_dir(
                    &data_dir,
                    keystore.as_ref(),
                )
                .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
                let code = store
                    .generate_current_code(&item_id, &url)
                    .map_err(|error| match error {
                        crate::browser::vault::TotpError::NotFound => IpcError::new(
                            IpcErrorCode::Custom("BROWSER_VAULT_NO_TOTP".into()),
                            "no one-time-code secret is stored for this login",
                        ),
                        other => IpcError::new(IpcErrorCode::IoError, other.to_string()),
                    })?;
                let script = crate::browser::vault::fill_totp_for_page(&code, &url)
                    .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
                Ok((script, code))
            })
            .await?;
            recheck_act(browser_id)?;
            let current = manager.get_state(browser_id)?;
            if origin_of_page(&current.url).ok().as_ref() != Some(&origin) {
                return Err(refused());
            }
            if !CREDENTIAL_GRANTS.still_current(captured) {
                return Err(refused());
            }
            let filled = match current.engine {
                crate::browser::BrowserEngine::Chromium => {
                    fill_totp_chromium(browser_id, script.as_str())
                        .await
                        .map_err(|err| {
                            IpcError::new(
                                err.code,
                                ferryx_browser_host::browser::agent::secrets::scrub_secret(
                                    &err.message,
                                    code.as_str(),
                                ),
                            )
                        })?
                }
                crate::browser::BrowserEngine::System => {
                    if current.trusted_bridge != crate::browser::TrustedBridgeKind::Isolated {
                        return Err(IpcError::new(
                            IpcErrorCode::UnsupportedCapability,
                            "this tab has no isolated script world, so a one-time code cannot be filled safely",
                        ));
                    }
                    let webview = app.get_webview(&current.webview_label).ok_or_else(|| {
                        BrowserError::WebviewNotFound(current.webview_label.clone())
                    })?;
                    let outcome =
                        crate::browser::bridge::eval_in_world(webview, script.to_string())
                            .await
                            .map_err(|err| {
                                IpcError::new(
                                    IpcErrorCode::BrowserAutomationFailed,
                                    ferryx_browser_host::browser::agent::secrets::scrub_secret(
                                        &err.to_string(),
                                        code.as_str(),
                                    ),
                                )
                            })?;
                    parse_totp_fill_outcome(&outcome)
                }
            };
            tracing::info!(%browser_id, filled, "vault totp fill completed");
            Ok(Reply::Totp {
                filled,
                code_never_returned: true,
            })
        }
        A::GeneratePassword {
            length,
            mode,
            include_lowercase,
            include_uppercase,
            include_digits,
            include_symbols,
            avoid_ambiguous,
            word_count,
            separator,
            capitalize,
            include_number,
            store_as,
        } => super::runtime::generate_vault_password_reply(
            length,
            mode,
            include_lowercase,
            include_uppercase,
            include_digits,
            include_symbols,
            avoid_ambiguous,
            word_count,
            separator,
            capitalize,
            include_number,
            store_as,
        ),
    }
}

/// Starts a pairing request; the desktop user approves or denies it in the app.
pub async fn request_pairing<R: tauri::Runtime>(
    app: &AppHandle<R>,
    controller: &str,
    label: &str,
    secret: &str,
) -> Result<ApprovalId, IpcError> {
    super::runtime::request_pairing(AppEventHost::boxed(app), controller, label, secret).await
}

/// Starts an origin grant or one-shot capability request for an authenticated controller.
pub async fn request_grant<R: tauri::Runtime>(
    app: &AppHandle<R>,
    auth: &ControllerAuth,
    origin: Option<&str>,
    scopes: &[GrantScope],
    tool: Option<&str>,
    path: Option<&str>,
) -> Result<ApprovalId, IpcError> {
    super::runtime::request_grant(AppEventHost::boxed(app), auth, origin, scopes, tool, path).await
}

/// A controller revokes itself (`browser controllers revoke`).
pub async fn revoke_self<R: tauri::Runtime>(
    app: &AppHandle<R>,
    auth: &ControllerAuth,
) -> Result<(), IpcError> {
    super::runtime::set_upload_cleanup_hook(Arc::new(super::page::cleanup_upload_staging));
    super::runtime::revoke_self(AppEventHost::boxed(app).as_ref(), auth).await
}

/// A desktop browser command takes the tab back from agents (implicit reclaim).
pub fn desktop_touched(browser_id: &str) {
    let mut service = SERVICE.lock();
    if service.state.lease_epoch(browser_id).is_some() {
        service.state.reclaim(browser_id);
        // Reclaim ends the agent lease; a fill already holding a consumed grant must not
        // still be able to write after the desktop user took the tab back.
        CREDENTIAL_GRANTS.bump_generation();
        super::page::cleanup_upload_staging(browser_id);
    }
}

/// An agent explicitly hands control of `browser_id` back to the desktop user without closing
/// the tab. Reclaims the tab (ending any active agent lease and blocking further agent mutations
/// until desktop chrome resumes) and notifies app chrome.
pub fn request_help<R: tauri::Runtime>(
    app: &AppHandle<R>,
    browser_id: &str,
    reason: Option<&str>,
) -> Result<(), IpcError> {
    // An admitted controller runs under a fence; desktop and token-only callers have none.
    let caller = ACT_FENCE.try_with(|fence| fence.controller).ok();
    {
        let mut service = SERVICE.lock();
        reclaim_for_help(&mut service.state, caller, browser_id, Instant::now())?;
        CREDENTIAL_GRANTS.bump_generation();
    }
    super::page::cleanup_upload_staging(browser_id);
    notify_approvals(app);
    let _ = app.emit(
        "browser-agent:help-requested",
        serde_json::json!({
            "browserId": browser_id,
            "reason": reason,
        }),
    );
    Ok(())
}

/// Resolves a browser handoff from the remote gateway or MCP server:
/// - `cancel == false`: hands the tab back to agents (`state.resume`), matching desktop Done.
/// - `cancel == true`: keeps the tab reclaimed (`state.reclaim`), matching desktop Cancel / Take over.
pub fn done_handoff_remote<R: tauri::Runtime>(
    app: &AppHandle<R>,
    browser_id: &str,
    cancel: bool,
) -> Result<(), IpcError> {
    {
        let mut service = SERVICE.lock();
        if cancel {
            service.state.reclaim(browser_id);
            CREDENTIAL_GRANTS.bump_generation();
        } else {
            service.state.resume(browser_id);
        }
    }
    if cancel {
        super::page::cleanup_upload_staging(browser_id);
    }
    notify_approvals(app);
    let _ = app.emit(
        "browser-agent:handoff-resolved",
        serde_json::json!({
            "browserId": browser_id,
            "outcome": if cancel { "cancel" } else { "complete" },
            "agentControlled": !cancel,
        }),
    );
    Ok(())
}

/// Reclaims `browser_id` for the desktop user. A controller (`Some`) may only do so for a tab it
/// currently leases; the desktop user (`None`) reclaims unconditionally.
fn reclaim_for_help(
    state: &mut AuthorityState,
    caller: Option<ControllerId>,
    browser_id: &str,
    now: Instant,
) -> Result<(), AuthorityError> {
    if let Some(caller) = caller {
        if state
            .lease_holder(browser_id, now)
            .map(|(holder, _)| holder)
            != Some(caller)
        {
            return Err(AuthorityError::Forbidden {
                tool: Some(ToolId::RequestHelp),
                reason: "only the controller holding this tab's lease can hand it to the user",
            });
        }
    }
    state.reclaim(browser_id);
    Ok(())
}

/// Runs an admitted explicit `browser lease` claim or release on the tab's agent lease.
/// Admission only authenticates the caller (the tool carries no lease obligation), so the
/// claim here is the one state transition and its typed busy/reclaimed refusals reach the
/// caller. Release checks the admitted controller is the holder and never fabricates success
/// for a lease it did not hold.
pub fn execute_tab_lease(
    browser_id: &str,
    action: &str,
    lease_epoch: Option<u64>,
) -> Result<BrowserCliResponse, IpcError> {
    let caller = ADMITTED_CONTROLLER.try_with(|id| *id).ok();
    let now = Instant::now();
    let mut service = SERVICE.lock();
    match action {
        "acquire" => {
            let Some(controller) = caller else {
                // The desktop user and token-only callers drive tabs without a lease.
                return Err(IpcError::from(AuthorityError::Forbidden {
                    tool: Some(ToolId::TabLease),
                    reason: "only a paired controller claims a tab lease",
                }));
            };
            match service.state.standing(&controller) {
                ControllerStanding::Active { .. } => {}
                ControllerStanding::Revoked => {
                    return Err(IpcError::from(AuthorityError::Revoked { controller }));
                }
                ControllerStanding::Unpaired => {
                    return Err(IpcError::from(AuthorityError::PairingRequired));
                }
            }
            let (epoch, ttl) = service.state.claim_tab_lease(controller, browser_id, now)?;
            Ok(BrowserCliResponse::TabLeaseAcquired {
                browser_id: browser_id.to_string(),
                lease_epoch: epoch,
                expires_in_ms: ttl.as_millis() as u64,
            })
        }
        "release" => {
            service
                .state
                .release_tab_lease(caller, browser_id, lease_epoch, now)?;
            Ok(BrowserCliResponse::TabLeaseReleased {
                browser_id: browser_id.to_string(),
            })
        }
        other => Err(IpcError::from(AuthorityError::UnknownCapability {
            name: format!("lease:{other}"),
        })),
    }
}

/// Forgets a closed tab's lease, reclaim mark, upload staging, and cached snapshot baseline.
pub fn tab_closed(browser_id: &str) {
    SERVICE.lock().state.release_tab(browser_id);
    CREDENTIAL_GRANTS.bump_generation();
    super::page::cleanup_upload_staging(browser_id);
    super::runtime::forget_tab_snapshots(browser_id);
}

pub fn desktop_only<R: tauri::Runtime>(webview: &tauri::Webview<R>) -> Result<(), IpcError> {
    Principal::for_app_webview(webview.label())
        .map(|_| ())
        .map_err(IpcError::from)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentOverview {
    pub settings: AgentSettings,
    pub pending: Vec<PendingApproval>,
    pub controllers: Vec<ControllerSummary>,
    /// The tabs controllers are acting on now; the app shows only these as controlled.
    pub leases: Vec<TabLeaseSummary>,
}

pub async fn agent_overview<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
) -> Result<AgentOverview, IpcError> {
    desktop_only(&webview)?;
    ensure_loaded().await?;
    let mut service = SERVICE.lock();
    let now = Instant::now();
    Ok(AgentOverview {
        settings: service.settings.clone(),
        pending: service.state.pending_approvals(now),
        controllers: with_presence(service.state.controllers()),
        leases: service.state.active_leases(now),
    })
}

pub async fn agent_resolve<R: tauri::Runtime>(
    app: AppHandle<R>,
    webview: tauri::Webview<R>,
    approval_id: String,
    resolution: ApprovalResolution,
) -> Result<(), IpcError> {
    desktop_only(&webview)?;
    ensure_loaded().await?;
    let approval = ApprovalId::parse(&approval_id)
        .ok_or_else(|| IpcError::new(IpcErrorCode::InvalidArgument, "unknown approval id"))?;
    let resolved = SERVICE
        .lock()
        .state
        .resolve(approval, resolution, Instant::now());
    // Every surface replaces its list from this event, so an answer to an approval that is no
    // longer open (expired, answered elsewhere, its requester gone) still closes its card.
    if resolved.is_err() {
        notify_approvals(&app);
    }
    resolved?;
    note_approval_answered(Instant::now());
    persist().await?;
    notify_approvals(&app);
    Ok(())
}

pub async fn agent_revoke<R: tauri::Runtime>(
    app: AppHandle<R>,
    webview: tauri::Webview<R>,
    controller_id: String,
    origin: Option<String>,
) -> Result<bool, IpcError> {
    desktop_only(&webview)?;
    ensure_loaded().await?;
    let controller = ControllerId::parse(&controller_id)?;
    let (changed, leased_tabs) = {
        let mut service = SERVICE.lock();
        // Collected before `revoke` drops the controller's leases.
        let leased_tabs = service.state.leased_tabs(&controller);
        let changed = match origin.as_deref() {
            Some(origin) => service.state.revoke_grant(&controller, origin),
            None => service.state.revoke(&controller, Instant::now()),
        };
        (changed, leased_tabs)
    };
    if origin.is_none() {
        ferryx_browser_host::browser::agent::secrets::SECRET_STORE
            .clear(&controller.to_string(), None);
        for browser_id in &leased_tabs {
            super::page::cleanup_upload_staging(browser_id);
        }
    }
    CREDENTIAL_HANDLES.revoke_all();
    CREDENTIAL_GRANTS.revoke_all();
    persist().await?;
    notify_approvals(&app);
    Ok(changed)
}

/// Take control (`reclaim: true`) or hand a tab back to agents (`false`).
pub async fn agent_reclaim<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    browser_id: String,
    reclaim: bool,
) -> Result<(), IpcError> {
    desktop_only(&webview)?;
    ensure_loaded().await?;
    {
        let mut service = SERVICE.lock();
        if reclaim {
            service.state.reclaim(&browser_id);
        } else {
            service.state.resume(&browser_id);
        }
    }
    if reclaim {
        super::page::cleanup_upload_staging(&browser_id);
    }
    Ok(())
}

pub async fn agent_set_settings<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    settings: AgentSettings,
) -> Result<(), IpcError> {
    desktop_only(&webview)?;
    ensure_loaded().await?;
    SERVICE.lock().settings = settings;
    persist().await
}

/// Test seam: a fresh agent controller takes the tab's lease; refused once the user reclaimed it.
#[cfg(any(test, feature = "test-support"))]
pub fn lease_tab_for_test(browser_id: &str) -> Result<Option<u64>, AuthorityError> {
    let mut service = SERVICE.lock();
    service
        .state
        .lease_for_test(ControllerId::generate(), browser_id, Instant::now())?;
    Ok(service.state.lease_epoch(browser_id))
}

/// Test seam: the epoch of the agent lease currently held on a tab, if any.
#[cfg(any(test, feature = "test-support"))]
pub fn tab_lease_epoch_for_test(browser_id: &str) -> Option<u64> {
    SERVICE.lock().state.lease_epoch(browser_id)
}

/// Executes an admitted `browser read`: re-checks the admitted controller's read grant against
/// the tab's *live* URL (a navigation after admission must not carry the granted origin's grant
/// onto another page's content), then extracts the page content in the requested format.
/// Read holds no tab lease, so the controller comes from [`ADMITTED_CONTROLLER`], which every
/// admitted controller request runs inside; a desktop or token-only caller has none and was
/// admitted with full authority, as [`frame_origin_granted`] treats it.
pub async fn execute_read<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    format: Option<ferryx_browser_host::browser_cli::BrowserReadFormat>,
    max_chars: Option<u32>,
) -> Result<ferryx_browser_host::browser_cli::BrowserCliResponse, IpcError> {
    recheck_act(browser_id)?;
    if let Ok(controller) = ADMITTED_CONTROLLER.try_with(|id| *id) {
        let state = manager.get_state(browser_id)?;
        let service = SERVICE.lock();
        if !service
            .state
            .has_grant(&controller, &state.url, GrantScope::Read)
        {
            return Err(IpcError::from(AuthorityError::Forbidden {
                tool: Some(ToolId::Read),
                reason: "no grant for this tab's origin and scope; request one and have the desktop user approve it",
            }));
        }
    }
    super::page::browser_read_content(app, manager, browser_id, format, max_chars).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::download::DownloadStatus;
    use crate::browser::BrowserProfileId;

    /// Todo 68: the app chrome hears when the set of leased tabs changes (not on every renewal),
    /// and one wake-up is kept for the earliest lease expiry so a lapse is announced too.
    #[test]
    fn the_lease_watch_announces_changes_and_keeps_the_earliest_wake() {
        let mut watch = LeaseWatch::default();
        let a = ControllerId::generate();
        let now = Instant::now();
        let soon = now + Duration::from_secs(5);
        let later = now + Duration::from_secs(9);

        assert_eq!(
            watch.observe(vec![("b1".into(), a)], Some(later)),
            (true, Some(later))
        );
        // A renewal changes nothing the chrome shows and needs no second wake-up.
        assert_eq!(
            watch.observe(vec![("b1".into(), a)], Some(later)),
            (false, None)
        );
        // An earlier expiry gets its own wake-up.
        assert_eq!(
            watch.observe(vec![("b1".into(), a), ("b2".into(), a)], Some(soon)),
            (true, Some(soon))
        );
        watch.woke(soon);
        // The lapse: nothing leased any more, nothing to wake for.
        assert_eq!(watch.observe(Vec::new(), None), (true, None));
    }

    #[test]
    fn vault_never_uses_token_only_pairing_bypass() {
        let request = BrowserCliRequest::Vault {
            browser_id: "b1".into(),
            action: ferryx_browser_host::browser_cli::BrowserVaultCliAction::ListForPage,
        };
        assert!(token_only_admission(
            &AgentSettings {
                require_pairing: false
            },
            &request
        )
        .is_none());
        assert!(token_only_admission(
            &AgentSettings {
                require_pairing: true
            },
            &request
        )
        .is_none());
    }

    #[test]
    fn explicit_tab_lease_admission_needs_no_grant_and_takes_no_lease() {
        let now = Instant::now();
        let (mut state, id) = granted_state(now);
        let principal = state.authenticate(&id.to_string(), SECRET).unwrap();
        for action in ["acquire", "release"] {
            let request = BrowserCliRequest::TabLease {
                browser_id: "granted".into(),
                action: action.into(),
                lease_epoch: None,
            };
            let classification = classify_cli(&request).expect("classified");
            assert_eq!(classification.tool, ToolId::TabLease);
            assert!(matches!(
                classification.target,
                Target::Browser(ref id) if id == "granted"
            ));
            let ctx = PolicyContext {
                controllers: &state,
                platform: Platform::current(),
            };
            // The lease op needs no origin grant and no admission-time lease: admission only
            // authenticates; `execute_tab_lease` makes the one claim or release.
            let authorization =
                authorize(&Caller::Principal(principal.clone()), &classification, &ctx)
                    .expect("authorized");
            assert!(authorization.obligations.is_empty(), "{action}");
            state
                .enforce(
                    &principal,
                    &authorization,
                    Some(TabFacts {
                        browser_id: "granted",
                        url: GRANTED,
                        is_private: false,
                    }),
                    now,
                )
                .expect("admitted");
            assert_eq!(
                state.lease_epoch("granted"),
                None,
                "admission takes no lease"
            );
        }
    }

    /// The explicit release of a lease nobody holds is the typed stale-lease refusal, and a
    /// foreign holder answers the typed busy refusal: neither is turned into a success.
    #[test]
    fn explicit_lease_release_and_busy_claim_are_typed_refusals() {
        use crate::browser::agent::protocol::{BROWSER_DRIVER_BUSY, BROWSER_STALE_LEASE};
        // The lease registry is keyed by tab id only, so a tab id no other test uses keeps
        // this test independent of the shared authority state.
        const TAB: &str = "explicit-lease-typed-refusals";
        // Only a paired controller claims a lease, so both are paired first.
        let paired = || {
            with_state_for_test(|state| {
                let (id, now) = (ControllerId::generate(), Instant::now());
                let pairing = state.request_pairing(id, "qa", SECRET, now).unwrap();
                state
                    .resolve(pairing, ApprovalResolution::ApproveOnce, now)
                    .unwrap();
                id
            })
        };
        let (holder, other) = (paired(), paired());
        let lease = |controller: ControllerId, action: &str, epoch: Option<u64>| {
            ADMITTED_CONTROLLER.sync_scope(controller, || execute_tab_lease(TAB, action, epoch))
        };
        let refused = |result: Result<BrowserCliResponse, IpcError>, code: &str| {
            assert_eq!(
                result.expect_err("refused").code,
                IpcErrorCode::from_code_str(code)
            );
        };
        refused(lease(holder, "release", None), BROWSER_STALE_LEASE);
        let Ok(BrowserCliResponse::TabLeaseAcquired { lease_epoch, .. }) =
            lease(holder, "acquire", None)
        else {
            panic!("the first claim is granted");
        };
        refused(lease(other, "acquire", None), BROWSER_DRIVER_BUSY);
        refused(lease(other, "release", None), BROWSER_STALE_LEASE);
        assert!(matches!(
            lease(holder, "release", Some(lease_epoch)),
            Ok(BrowserCliResponse::TabLeaseReleased { .. })
        ));
        let stale = lease(holder, "release", Some(lease_epoch));
        refused(stale, BROWSER_STALE_LEASE);
    }

    #[test]
    fn request_help_needs_the_lease_for_a_controller_but_not_for_the_desktop_user() {
        let now = Instant::now();
        let (mut state, a) = granted_state(now);
        let b = ControllerId::generate();
        state.lease_for_test(a, "tab", now).unwrap();
        // Controller B does not hold the lease: refused, and A's lease survives.
        assert!(matches!(
            reclaim_for_help(&mut state, Some(b), "tab", now),
            Err(AuthorityError::Forbidden {
                tool: Some(ToolId::RequestHelp),
                ..
            })
        ));
        assert_eq!(
            state.lease_holder("tab", now).map(|(holder, _)| holder),
            Some(a)
        );
        // A controller with no lease at all is refused too.
        assert!(reclaim_for_help(&mut state, Some(a), "untouched", now).is_err());
        // The holder hands the tab back.
        assert_eq!(reclaim_for_help(&mut state, Some(a), "tab", now), Ok(()));
        assert_eq!(state.lease_holder("tab", now), None);
        // The desktop user (no controller) reclaims unconditionally.
        state.resume("tab");
        state.lease_for_test(a, "tab", now).unwrap();
        assert_eq!(reclaim_for_help(&mut state, None, "tab", now), Ok(()));
        assert_eq!(state.lease_holder("tab", now), None);
    }

    #[test]
    fn a_self_revoke_sweeps_the_staging_of_every_tab_it_held() {
        // `revoke` drops the leases, so the tab list has to be read *before* it or the staged
        // files stay on disk until the tab closes. This pins that ordering against the sweep.
        let now = Instant::now();
        let (mut state, a) = granted_state(now);
        let other = ControllerId::generate();
        state.lease_for_test(a, "tab-a", now).unwrap();
        state.lease_for_test(other, "tab-other", now).unwrap();
        for tab in ["tab-a", "tab-other"] {
            let dir = std::env::temp_dir().join(format!(
                "ferryx-revoke-staging-{}-{tab}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("upload");
            std::fs::write(&path, b"x").unwrap();
            crate::browser::agent::page::register_staged_for_test(tab, path, 1);
        }
        let leased = state.leased_tabs(&a);
        state.revoke(&a, now);
        for browser_id in &leased {
            crate::browser::agent::page::cleanup_upload_staging(browser_id);
        }
        assert_eq!(
            leased,
            vec!["tab-a".to_string()],
            "only the revoked controller's tabs"
        );
        assert_eq!(
            crate::browser::agent::page::staged_count_for_test("tab-a"),
            0
        );
        assert_eq!(
            crate::browser::agent::page::staged_count_for_test("tab-other"),
            1,
            "another controller's staging is untouched"
        );
        crate::browser::agent::page::cleanup_upload_staging("tab-other");
    }

    #[test]
    fn leased_tabs_lists_only_the_controllers_own_tabs() {
        let now = Instant::now();
        let (mut state, a) = granted_state(now);
        let b = ControllerId::generate();
        state.lease_for_test(a, "t1", now).unwrap();
        state.lease_for_test(b, "t2", now).unwrap();
        assert_eq!(state.leased_tabs(&a), vec!["t1".to_string()]);
        state.revoke(&a, now);
        assert!(state.leased_tabs(&a).is_empty());
    }

    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
    const GRANTED: &str = "https://granted.test/page";

    /// A registry with one paired controller holding a read grant on `GRANTED`'s origin.
    fn granted_state(now: Instant) -> (AuthorityState, ControllerId) {
        let mut state = AuthorityState::default();
        let id = ControllerId::generate();
        let pairing = state.request_pairing(id, "qa", SECRET, now).unwrap();
        state
            .resolve(pairing, ApprovalResolution::ApproveOnce, now)
            .unwrap();
        let grant = state
            .request_origin_grant(id, GRANTED, &[GrantScope::Read], now)
            .unwrap();
        state
            .resolve(grant, ApprovalResolution::ApproveOnce, now)
            .unwrap();
        (state, id)
    }

    /// An answer to an approval that expired (its requester exited and never waited) is the
    /// typed `BROWSER_APPROVAL_CLOSED`, so the card closes instead of showing an error and
    /// staying (todo 58), and the approvals event is sent again once the lifetime has passed.
    #[test]
    fn answering_an_expired_approval_is_the_typed_closed_refusal() {
        let now = Instant::now();
        let (mut state, id) = granted_state(now);
        let approval = state
            .request_origin_grant(id, "https://other.test", &[GrantScope::Read], now)
            .unwrap();
        let later = now + PAIRING_APPROVAL_TTL;
        assert!(
            state.pending_approvals(later).is_empty(),
            "expired, so no card"
        );
        for resolution in [ApprovalResolution::Deny, ApprovalResolution::ApproveOnce] {
            let error = state.resolve(approval, resolution, later).unwrap_err();
            assert_eq!(
                error.code(),
                super::super::protocol::BROWSER_APPROVAL_CLOSED
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_approvals_event_is_sent_again_once_a_request_has_expired() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let fired = Arc::new(AtomicBool::new(false));
        let flag = fired.clone();
        let notice = tokio::spawn(after_approval_lifetime(move || {
            flag.store(true, Ordering::SeqCst)
        }));
        // Let the notice start its timer before the clock moves.
        tokio::task::yield_now().await;
        tokio::time::advance(PAIRING_APPROVAL_TTL - Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert!(
            !fired.load(Ordering::SeqCst),
            "not before the lifetime ends"
        );
        tokio::time::advance(Duration::from_millis(1)).await;
        notice.await.unwrap();
        assert!(fired.load(Ordering::SeqCst));
    }

    /// The capability a tab refused before doing anything is given back (todo 57: the approval
    /// card hid the tab, and the screenshot right after Approve was refused `tab_hidden`); an
    /// answer that may have had an effect, or a success, keeps it spent.
    #[test]
    fn a_capability_comes_back_only_from_a_refusal_that_committed_nothing() {
        let now = Instant::now();
        let (mut state, id) = granted_state(now);
        let principal = state.authenticate(&id.to_string(), SECRET).unwrap();
        const PATH: &str = "/tmp/settle-capability.png";
        let request = BrowserCliRequest::Screenshot {
            browser_id: "granted".into(),
            out_path: PATH.into(),
            full_page: false,
            reference: None,
            annotated: false,
        };
        let classification = classify_cli(&request).expect("screenshot classifies");
        let authorization = {
            let ctx = PolicyContext {
                controllers: &state,
                platform: Platform::MacOs,
            };
            authorize(&Caller::Principal(principal.clone()), &classification, &ctx)
                .expect("authorized")
        };
        let admit = |state: &mut AuthorityState| {
            state.enforce(
                &principal,
                &authorization,
                Some(TabFacts {
                    browser_id: "granted",
                    url: GRANTED,
                    is_private: false,
                }),
                now,
            )
        };
        let approve = |state: &mut AuthorityState| {
            let approval = state
                .request_capability(id, ToolId::Screenshot, Some(PATH), now)
                .unwrap();
            state
                .resolve(approval, ApprovalResolution::ApproveOnce, now)
                .unwrap();
        };
        let refusal = |reason: &str| BrowserCliResponse::Error {
            code: "UNSUPPORTED".into(),
            message: String::new(),
            details: Some(serde_json::json!({ "reason": reason })),
        };

        approve(&mut state);
        let spent = admit(&mut state).unwrap().expect("the approval is spent");
        settle_spent(&mut state, spent, &refusal("tab_hidden"));
        let spent = admit(&mut state)
            .expect("a tab_hidden refusal gives the approval back")
            .expect("spent again");
        settle_spent(&mut state, spent, &refusal("input_unconfirmed"));
        assert!(
            admit(&mut state).is_err(),
            "an input that may have landed keeps the approval spent"
        );

        approve(&mut state);
        let spent = admit(&mut state).unwrap().expect("spent");
        settle_spent(
            &mut state,
            spent,
            &BrowserCliResponse::ScreenshotSaved { path: PATH.into() },
        );
        assert!(admit(&mut state).is_err(), "a success keeps it spent");

        approve(&mut state);
        let spent = admit(&mut state).unwrap().expect("spent");
        let forbidden = BrowserCliResponse::Error {
            code: "BROWSER_FORBIDDEN".into(),
            message: String::new(),
            details: Some(serde_json::json!({ "reason": "tab_hidden" })),
        };
        settle_spent(&mut state, spent, &forbidden);
        assert!(
            admit(&mut state).is_err(),
            "only an UNSUPPORTED automation limit is a refusal before any effect"
        );
    }

    fn summary(browser_id: &str, url: &str) -> BrowserSessionSummary {
        BrowserSessionSummary {
            browser_id: browser_id.into(),
            webview_label: format!("browser-{browser_id}"),
            workspace_id: None,
            profile_id: BrowserProfileId::Default,
            url: url.into(),
            title: None,
            visible: true,
            engine: crate::browser::model::BrowserEngine::System,
            zoom_factor: 1.0,
            suspended: false,
        }
    }

    fn download(id: &str, browser_id: Option<&str>) -> DownloadRecord {
        DownloadRecord {
            id: id.into(),
            url: "https://granted.test/f.zip".into(),
            file_path: "/tmp/f.zip".into(),
            status: DownloadStatus::InProgress,
            total_bytes: None,
            received_bytes: 0,
            error: None,
            created_at_ms: 0,
            updated_at_ms: 0,
            can_cancel: true,
            can_pause: false,
            failure: None,
            browser_id: browser_id.map(str::to_string),
        }
    }

    /// Open tabs: `granted` on the granted origin, `other` elsewhere.
    fn tab_url(browser_id: &str) -> Option<String> {
        match browser_id {
            "granted" => Some(GRANTED.into()),
            "other" => Some("https://other.test/".into()),
            _ => None,
        }
    }

    #[test]
    fn identify_shows_only_a_tab_the_controller_may_list() {
        let (state, id) = granted_state(Instant::now());
        let granted = summary("granted", GRANTED);
        assert_eq!(
            visible_identified(&state, &id, Some(granted.clone())),
            Some(granted)
        );
        assert_eq!(
            visible_identified(&state, &id, Some(summary("other", "https://other.test/"))),
            None
        );
        assert_eq!(visible_identified(&state, &id, None), None);
    }

    #[test]
    fn downloads_are_limited_to_open_tabs_the_controller_may_list() {
        let (state, id) = granted_state(Instant::now());
        let downloads = vec![
            download("d-granted", Some("granted")),
            download("d-other", Some("other")),
            download("d-closed", Some("closed")),
            download("d-unowned", None),
        ];
        let visible = visible_downloads(&state, &id, downloads, tab_url);
        assert_eq!(
            visible
                .iter()
                .map(|record| record.id.as_str())
                .collect::<Vec<_>>(),
            ["d-granted"]
        );
    }

    #[test]
    fn a_controller_cancels_only_a_download_it_may_see() {
        let (state, id) = granted_state(Instant::now());
        assert!(
            may_cancel_download(&state, &id, Some(&download("d1", Some("granted"))), tab_url)
                .is_ok()
        );
        for record in [
            Some(download("d2", Some("other"))),
            Some(download("d3", None)),
            None,
        ] {
            let error = may_cancel_download(&state, &id, record.as_ref(), tab_url).unwrap_err();
            assert_eq!(
                error.code(),
                super::super::protocol::BROWSER_FORBIDDEN,
                "{record:?}"
            );
        }
    }

    #[test]
    fn a_tab_close_by_index_is_rewritten_to_the_tab_admission_resolved() {
        let by_index = BrowserCliRequest::TabClose {
            browser_id: None,
            index: Some(2),
        };
        assert_eq!(
            with_resolved_tab(by_index.clone(), Some("b2".into())),
            BrowserCliRequest::TabClose {
                browser_id: Some("b2".into()),
                index: None
            }
        );
        // Out of range at admission: the dispatcher reports it.
        assert_eq!(with_resolved_tab(by_index.clone(), None), by_index);
        let by_id = BrowserCliRequest::TabClose {
            browser_id: Some("b1".into()),
            index: None,
        };
        assert_eq!(with_resolved_tab(by_id.clone(), Some("b2".into())), by_id);
    }

    #[test]
    fn a_fence_holds_only_while_the_session_and_lease_are_unchanged() {
        use crate::browser::model::{BrowserAutomationAction, BrowserAutomationRequest};
        let now = Instant::now();
        let (mut state, id) = granted_state(now);
        let grant = state
            .request_origin_grant(id, GRANTED, &[GrantScope::Interact], now)
            .unwrap();
        state
            .resolve(grant, ApprovalResolution::ApproveOnce, now)
            .unwrap();
        let principal = state.authenticate(&id.to_string(), SECRET).unwrap();
        let request = BrowserCliRequest::Act {
            request: BrowserAutomationRequest {
                postcondition: None,
                browser_id: "granted".into(),
                generation: 1,
                action: BrowserAutomationAction::Click {
                    reference: "d1.1".into(),
                },
            },
        };
        let classification = classify_cli(&request).unwrap();
        let authorization = {
            let ctx = PolicyContext {
                controllers: &state,
                platform: Platform::current(),
            };
            authorize(&Caller::Principal(principal.clone()), &classification, &ctx).unwrap()
        };
        state
            .enforce(
                &principal,
                &authorization,
                Some(TabFacts {
                    browser_id: "granted",
                    url: GRANTED,
                    is_private: false,
                }),
                now,
            )
            .unwrap();
        let fence = act_fence(&state, &principal, &authorization, Some("granted")).unwrap();
        assert_eq!(check_fence(&state, &fence, "granted", now), Ok(()));
        // The lease is per tab.
        assert_eq!(
            check_fence(&state, &fence, "other", now)
                .unwrap_err()
                .code(),
            super::super::protocol::BROWSER_FORBIDDEN
        );
        // The user reclaimed the tab.
        state.reclaim("granted");
        assert_eq!(
            check_fence(&state, &fence, "granted", now)
                .unwrap_err()
                .code(),
            super::super::protocol::BROWSER_FORBIDDEN
        );
        // The controller was revoked.
        state.revoke(&id, now);
        assert_eq!(
            check_fence(&state, &fence, "granted", now)
                .unwrap_err()
                .code(),
            super::super::protocol::BROWSER_CONTROLLER_REVOKED
        );
        // Read-only tools take no lease and get no fence.
        let snapshot = classify_cli(&BrowserCliRequest::Snapshot {
            browser_id: "granted".into(),
            diff: false,
            selector: None,
            reference: None,
            show_hidden: false,
        })
        .unwrap();
        let (state, id) = granted_state(now);
        let principal = state.authenticate(&id.to_string(), SECRET).unwrap();
        let ctx = PolicyContext {
            controllers: &state,
            platform: Platform::current(),
        };
        let read = authorize(&Caller::Principal(principal.clone()), &snapshot, &ctx).unwrap();
        assert_eq!(act_fence(&state, &principal, &read, Some("granted")), None);
    }

    #[test]
    fn recheck_without_a_fence_passes() {
        assert_eq!(recheck_act("recheck-unfenced-tab"), Ok(()));
    }

    #[test]
    fn a_corrupt_registry_is_moved_aside_and_the_registry_starts_empty() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("agent-authority.json");
        assert_eq!(
            load_registry_file(&path).unwrap().registry,
            PersistedRegistry::default()
        );
        std::fs::write(&path, b"{not json").unwrap();
        let file = load_registry_file(&path).unwrap();
        assert_eq!(file.registry, PersistedRegistry::default());
        assert!(file.settings.require_pairing);
        assert!(!path.exists());
        let kept: Vec<_> = std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|kept| {
                kept.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("agent-authority.json.corrupt-")
            })
            .collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read(&kept[0]).unwrap(), b"{not json");
    }

    #[test]
    fn an_older_registry_snapshot_never_replaces_a_newer_one() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("browser").join("agent-authority.json");
        let written = parking_lot::Mutex::new(0);
        let newer = PersistedFile {
            settings: AgentSettings {
                require_pairing: false,
            },
            ..PersistedFile::default()
        };
        let older = PersistedFile {
            settings: AgentSettings {
                require_pairing: true,
            },
            ..PersistedFile::default()
        };
        write_registry_file(&path, 2, &written, &newer).unwrap();
        write_registry_file(&path, 1, &written, &older).unwrap();
        let on_disk = load_registry_file(&path).unwrap();
        assert!(
            !on_disk.settings.require_pairing,
            "snapshot 2 stays on disk"
        );
        assert_eq!(*written.lock(), 2);
        write_registry_file(&path, 3, &written, &older).unwrap();
        assert!(load_registry_file(&path).unwrap().settings.require_pairing);
    }

    #[test]
    fn pairing_is_required_by_default_and_for_files_written_before_the_setting() {
        assert!(AgentSettings::default().require_pairing);
        let old: PersistedFile = serde_json::from_str("{}").expect("empty file");
        assert!(old.settings.require_pairing);
        let old: PersistedFile = serde_json::from_str(r#"{"settings":{}}"#).expect("no field");
        assert!(old.settings.require_pairing);
        let off: PersistedFile =
            serde_json::from_str(r#"{"settings":{"requirePairing":false}}"#).expect("off");
        assert!(!off.settings.require_pairing);
    }

    #[test]
    fn token_only_requests_go_to_the_policy_while_pairing_is_required() {
        let on = AgentSettings {
            require_pairing: true,
        };
        assert!(token_only_admission(&on, &BrowserCliRequest::List).is_none());
        let attach = BrowserCliRequest::RemoteAttach {
            protocol_version: None,
        };
        assert!(matches!(
            token_only_admission(&on, &attach),
            Some(Admission::Allowed(Admitted {
                listing: None,
                fence: None,
                resolved_tab: None,
                controller: None,
                spent: None,
            }))
        ));
        let off = AgentSettings {
            require_pairing: false,
        };
        assert!(matches!(
            token_only_admission(&off, &BrowserCliRequest::List),
            Some(Admission::Allowed(Admitted {
                listing: None,
                fence: None,
                resolved_tab: None,
                controller: None,
                spent: None,
            }))
        ));
    }

    #[test]
    fn a_token_only_list_is_refused_with_pairing_required() {
        let classification = classify_cli(&BrowserCliRequest::List).expect("list classifies");
        let state = AuthorityState::default();
        let ctx = PolicyContext {
            controllers: &state,
            platform: Platform::current(),
        };
        let error = authorize(&Caller::TransportOnly, &classification, &ctx).expect_err("refused");
        assert_eq!(
            error.code(),
            super::super::protocol::BROWSER_CONTROLLER_PAIRING_REQUIRED
        );
        assert!(error
            .to_string()
            .contains("ferryx browser controllers pair"));
    }

    // T6 grant-surface contract for eval and read. A local CLI caller never reaches
    // eval/read unconditionally: `admit_cli` classifies, `authorize` attaches an
    // OriginGrant obligation scoped by the tool's catalog spec, and `enforce` refuses with
    // the typed BROWSER_FORBIDDEN error when the controller holds no grant for the tab's
    // origin. A granted caller is admitted. A read request additionally rechecks the grant
    // against the tab's *live* URL before the content is extracted, so a navigation after
    // admission cannot smuggle a granted origin's grant onto another page's content.
    mod eval_read_grant_surface {
        use super::*;
        use crate::browser::agent::authority::TabFacts;
        use crate::browser::agent::BROWSER_FORBIDDEN;

        const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
        const ORIGIN: &str = "https://example.test";
        const PAGE: &str = "https://example.test/article";
        const OTHER_PAGE: &str = "https://other.test/article";

        fn paired(state: &mut AuthorityState, now: Instant) -> Principal {
            let id = ControllerId::generate();
            let approval = state.request_pairing(id, "qa-t6", SECRET, now).unwrap();
            state
                .resolve(approval, ApprovalResolution::ApproveOnce, now)
                .unwrap();
            state.authenticate(&id.to_string(), SECRET).unwrap()
        }

        fn grant(
            state: &mut AuthorityState,
            principal: &Principal,
            scopes: &[GrantScope],
            now: Instant,
        ) {
            let Principal::LocalController { id, .. } = principal else {
                panic!("test pairs a local controller");
            };
            let approval = state
                .request_origin_grant(*id, ORIGIN, scopes, now)
                .unwrap();
            state
                .resolve(approval, ApprovalResolution::ApproveOnce, now)
                .unwrap();
        }

        fn admit_request(
            state: &mut AuthorityState,
            principal: &Principal,
            request: &BrowserCliRequest,
            url: &str,
            now: Instant,
        ) -> Result<(), AuthorityError> {
            let classification = classify_cli(request)?;
            let authorization = {
                let ctx = PolicyContext {
                    controllers: &*state,
                    platform: Platform::current(),
                };
                authorize(&Caller::Principal(principal.clone()), &classification, &ctx)?
            };
            state
                .enforce(
                    principal,
                    &authorization,
                    Some(TabFacts {
                        browser_id: "b1",
                        url,
                        is_private: false,
                    }),
                    now,
                )
                .map(|_| ())
        }

        fn eval_request() -> BrowserCliRequest {
            BrowserCliRequest::Eval {
                browser_id: "b1".into(),
                script: "document.title".into(),
            }
        }

        fn read_request() -> BrowserCliRequest {
            BrowserCliRequest::Read {
                browser_id: "b1".into(),
                format: Some(ferryx_browser_host::browser_cli::BrowserReadFormat::Markdown),
                max_chars: Some(1_000),
            }
        }

        fn admit_request_tokenless(request: &BrowserCliRequest) -> Result<(), AuthorityError> {
            let classification = classify_cli(request)?;
            let state = AuthorityState::default();
            let ctx = PolicyContext {
                controllers: &state,
                platform: Platform::current(),
            };
            authorize(&Caller::TransportOnly, &classification, &ctx).map(|_| ())
        }

        #[test]
        fn eval_is_admitted_with_an_eval_grant_and_refused_without_one() {
            let now = Instant::now();
            let mut state = AuthorityState::default();
            let principal = paired(&mut state, now);
            // No grant: refused with the typed grant error, never a hang.
            let error = admit_request(&mut state, &principal, &eval_request(), PAGE, now)
                .expect_err("eval without a grant is refused");
            assert_eq!(error.code(), BROWSER_FORBIDDEN);
            assert!(error.to_string().contains("no grant for this tab's origin"));
            // A read or interact grant is not an eval grant: still refused.
            grant(
                &mut state,
                &principal,
                &[GrantScope::Read, GrantScope::Interact],
                now,
            );
            let error = admit_request(&mut state, &principal, &eval_request(), PAGE, now)
                .expect_err("eval needs the eval scope");
            assert_eq!(error.code(), BROWSER_FORBIDDEN);
            // Eval grant on the origin: admitted.
            grant(&mut state, &principal, &[GrantScope::Eval], now);
            admit_request(&mut state, &principal, &eval_request(), PAGE, now)
                .expect("eval with an eval grant is admitted");
        }

        #[test]
        fn read_is_admitted_with_a_read_grant_and_refused_without_one() {
            let now = Instant::now();
            let mut state = AuthorityState::default();
            let principal = paired(&mut state, now);
            // No grant: the same typed refusal eval gets.
            let error = admit_request(&mut state, &principal, &read_request(), PAGE, now)
                .expect_err("read without a grant is refused");
            assert_eq!(error.code(), BROWSER_FORBIDDEN);
            // A read grant on a different origin does not cover this tab.
            let error = admit_request(&mut state, &principal, &read_request(), OTHER_PAGE, now)
                .expect_err("read on an ungranted origin is refused");
            assert_eq!(error.code(), BROWSER_FORBIDDEN);
            grant(&mut state, &principal, &[GrantScope::Read], now);
            admit_request(&mut state, &principal, &read_request(), PAGE, now)
                .expect("read with a read grant is admitted");
            // An eval grant alone does not open read (the scopes are distinct).
            let mut state = AuthorityState::default();
            let principal = paired(&mut state, now);
            grant(&mut state, &principal, &[GrantScope::Eval], now);
            let error = admit_request(&mut state, &principal, &read_request(), PAGE, now)
                .expect_err("an eval grant does not cover read");
            assert_eq!(error.code(), BROWSER_FORBIDDEN);
            // And a caller without the transport token's pairing (token-only admission off)
            // never reaches eval or read at all.
            for request in [eval_request(), read_request()] {
                let error = admit_request_tokenless(&request).expect_err("pairing required");
                assert_eq!(
                    error.code(),
                    super::super::super::protocol::BROWSER_CONTROLLER_PAIRING_REQUIRED
                );
            }
        }

        #[test]
        fn read_rechecks_the_grant_against_the_tab_live_url() {
            let now = Instant::now();
            let mut state = AuthorityState::default();
            let principal = paired(&mut state, now);
            grant(&mut state, &principal, &[GrantScope::Read], now);
            // Admitted on the granted origin, then the tab navigated elsewhere before the
            // extraction ran: the fence-time recheck must refuse rather than return the new
            // page's content.
            admit_request(&mut state, &principal, &read_request(), PAGE, now)
                .expect("admitted on the granted origin");
            let error = admit_request(&mut state, &principal, &read_request(), OTHER_PAGE, now)
                .expect_err("a post-admission navigation to another origin is refused");
            assert_eq!(error.code(), BROWSER_FORBIDDEN);
        }
    }

    #[test]
    fn parse_totp_fill_outcome_maps_closed_script_tokens() {
        assert!(parse_totp_fill_outcome("filled"));
        assert!(parse_totp_fill_outcome(r#""filled""#));
        assert!(parse_totp_fill_outcome("  \"filled\"  "));
        assert!(!parse_totp_fill_outcome(r#""no-fields""#));
        assert!(!parse_totp_fill_outcome("no-fields"));
        assert!(!parse_totp_fill_outcome(r#""not-top""#));
        assert!(!parse_totp_fill_outcome(r#""origin-mismatch""#));
        assert!(!parse_totp_fill_outcome(""));
    }

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn fill_totp_chromium_reports_real_isolated_world_outcome() {
        use super::super::fake_cdp::{world, FakeCdp, Reply};
        use serde_json::json;

        let token = Arc::new(parking_lot::Mutex::new("no-fields".to_string()));
        let token_ref = Arc::clone(&token);
        let cdp = FakeCdp::start("totp-honest-outcome", move |method, params| {
            world(method, 19).unwrap_or_else(|| {
                if method == "Runtime.evaluate" {
                    assert_eq!(params["contextId"], 19);
                    let current = token_ref.lock().clone();
                    Reply::Ok(json!({ "result": { "type": "string", "value": current } }))
                } else {
                    Reply::Ok(json!({}))
                }
            })
        });

        assert!(
            !fill_totp_chromium(&cdp.tab, "(() => 'no-fields')()")
                .await
                .expect("eval no-fields"),
            "Chromium TOTP must report filled=false when script returns no-fields"
        );
        *token.lock() = "filled".to_string();
        assert!(
            fill_totp_chromium(&cdp.tab, "(() => 'filled')()")
                .await
                .expect("eval filled"),
            "Chromium TOTP must report filled=true when script returns filled"
        );
    }

    #[test]
    fn totp_accepts_fill_grant_from_request_use_without_destroying_it_first() {
        use crate::browser::agent::protocol::VaultAction;
        use crate::browser::vault::origin_of_page;

        let origin = origin_of_page("https://totp-regression.test/login").expect("origin");
        let binding = format!("totp-regression:{}", uuid::Uuid::new_v4());
        // RequestUse issues a VaultAction::Fill leased grant; A::Totp must accept it atomically
        // via take_leased_any without a prior mismatched take_leased destroying the token.
        let grant = CREDENTIAL_GRANTS.issue_leased(
            &binding,
            "login-item-1",
            origin.clone(),
            VaultAction::Fill,
            "broker-lease-1".into(),
        );
        let redeemed = CREDENTIAL_GRANTS.take_leased_any(
            &grant,
            &binding,
            &[VaultAction::Totp, VaultAction::Fill],
            &origin,
        );
        assert_eq!(
            redeemed,
            Some(("login-item-1".into(), "broker-lease-1".into()))
        );
        // The grant remains strictly one-shot after redemption.
        assert!(CREDENTIAL_GRANTS
            .take_leased_any(
                &grant,
                &binding,
                &[VaultAction::Totp, VaultAction::Fill],
                &origin,
            )
            .is_none());
    }
}
