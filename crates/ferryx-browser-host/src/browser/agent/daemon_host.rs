//! Daemon-side [`BrowserAgentHost`] backed by [`HeadlessBrowserBackend`] and the Chromium
//! engine's private in-process CDP pipe (`cef_backend` / `cdp_automation`).
//!
//! Serves the same local browser agent protocol when no desktop app is attached:
//! - Backs `list`, `open`, `close`, `observe` (elements and text), `act`, `wait`, `eval`, `read`,
//!   `screenshot`, `console`, `network`, `dialogs`, `downloads`, `cookies`, `storage`, and
//!   `viewport` through the unified engine CDP backend (never opening a debug port).
//! - Refuses window-only ops (`focus`, `native_input`, `tab_activate`, `open_file`,
//!   `open_inbound_url`, `open_remote_desktop_share`, `remote_attach`, `extensions`, `vault`)
//!   with typed `UNSUPPORTED` and `details: { "reason": "headless" }`.
//! - Also powers [`execute_headless_remote_command`] for [`HeadlessBrowserBackend`], replacing
//!   the headless command subset's private scripts so there is one automation path, not two.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::cdp_automation;
use super::cef_backend;
use super::host::{
    error_to_cli_response, headless_unsupported_response, BrowserAgentHost, EventSink, HostFuture,
    ResolvedTab,
};
use super::limits::AutomationLimit;
use super::observe;
use super::redact;
use super::runtime::{self, DragEnd, ViewportOverride, ENGINE_TAB_LEASE_ALIAS};
use crate::browser::adoption::{BrowserAdoption, ADOPTION_REASON_HEADLESS_DAEMON};
use crate::browser::cef_engine;
use crate::browser::download;
use crate::browser::guest;
use crate::browser::model::{
    BrowserActOutcome, BrowserAutomationAction, BrowserAutomationRequest,
    BrowserAutomationSnapshot, BrowserAutomationTarget, BrowserConsoleEntry, BrowserCookieEntry,
    BrowserDialogEntry, BrowserDialogHandleRequest, BrowserDownloadRequest, BrowserDragEnd,
    BrowserSessionSummary, BrowserWaitCondition, LogicalRect,
};
use crate::browser::picker;
use crate::browser::remote_input;
use crate::browser::security::{validate_url, BrowserSecurityContext};
use crate::browser::snapshot_source::SnapshotOptions;
use crate::browser::state_cookies::PersistedCookie;
use crate::browser::{BrowserError, BrowserManager};
use crate::browser_cli::{
    clamp_cli_wait_condition, remote_browser_error_to_ipc, BrowserCliRequest, BrowserCliResponse,
    BrowserReadFormat,
};
use crate::ipc_browser_pure::{
    self as ipc_browser, BrowserDumpResult, BrowserPersistentState, BROWSER_DUMP_STATE_SCRIPT,
};
use crate::remote::browser_backend::{
    BrowserCommandContext, BrowserCommandResult, RemoteBrowserError,
};
use crate::remote::headless_browser_backend::{
    encode_frame, HeadlessBrowserBackend, HeadlessEngine, OpenHeadlessTabRequest,
    DEFAULT_PROFILE_ID, DEFAULT_VIEWPORT,
};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

/// Headless daemon host implementing [`BrowserAgentHost`] over [`HeadlessBrowserBackend`].
pub struct DaemonBrowserAgentHost {
    headless: Arc<HeadlessBrowserBackend>,
    events: Option<EventSink>,
    data_dir: Option<PathBuf>,
    default_profile_id: parking_lot::Mutex<String>,
}

impl DaemonBrowserAgentHost {
    pub fn new(
        headless: Arc<HeadlessBrowserBackend>,
        events: Option<EventSink>,
        data_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            headless,
            events,
            data_dir,
            default_profile_id: parking_lot::Mutex::new(DEFAULT_PROFILE_ID.to_string()),
        }
    }

    pub fn headless(&self) -> &Arc<HeadlessBrowserBackend> {
        &self.headless
    }

    /// Sets the default profile id used by agent opens that do not specify one.
    pub fn set_default_profile(&self, profile_id: impl Into<String>) {
        *self.default_profile_id.lock() = profile_id.into();
    }

    /// Returns the default profile id used by agent opens.
    pub fn default_profile(&self) -> String {
        self.default_profile_id.lock().clone()
    }

    fn manager(&self) -> &Arc<BrowserManager> {
        self.headless.manager()
    }

    fn engine(&self) -> &Arc<dyn HeadlessEngine> {
        self.headless.engine()
    }

    async fn execute_request(&self, request: BrowserCliRequest) -> BrowserCliResponse {
        // Arm dialog capture on any tab-targeting agent command except close (matches desktop).
        if let Ok(super::Classification {
            tool,
            target: super::Target::Browser(browser_id),
            ..
        }) = super::classify_cli(&request)
        {
            if tool != super::ToolId::Close {
                if let Ok(state) = self.manager().get_state(&browser_id) {
                    arm_agent_dialogs(&state.webview_label).await;
                }
            }
        }

        match request {
            // Window-only operations: typed UNSUPPORTED with reason `headless`.
            BrowserCliRequest::Focus { .. }
            | BrowserCliRequest::NativeInput { .. }
            | BrowserCliRequest::TabSwitch { .. }
            | BrowserCliRequest::OpenFile { .. }
            | BrowserCliRequest::OpenInboundUrl { .. }
            | BrowserCliRequest::OpenRemoteDesktopShare { .. }
            | BrowserCliRequest::RemoteAttach { .. }
            | BrowserCliRequest::Extensions { .. } => headless_unsupported_response(),
            BrowserCliRequest::Vault {
                browser_id,
                action:
                    crate::browser_cli::BrowserVaultCliAction::GeneratePassword {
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
                    },
            } => {
                if let Err(error) = runtime::recheck_act(&browser_id) {
                    return error_to_cli_response(error.into());
                }
                let state = match self.manager().get_state(&browser_id) {
                    Ok(state) => state,
                    Err(error) => return error_to_cli_response(error.into()),
                };
                if state.profile_id.is_private() {
                    return error_to_cli_response(IpcError::new(
                        IpcErrorCode::Custom("BROWSER_CREDENTIAL_BLOCKED".into()),
                        "vault password generation is disabled on private tabs",
                    ));
                }
                if let Err(error) = runtime::check_eval_blocks_secret(&state.url) {
                    return error_to_cli_response(error);
                }
                match runtime::generate_vault_password_reply(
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
                ) {
                    Ok(reply) => BrowserCliResponse::Vault(reply),
                    Err(error) => error_to_cli_response(error),
                }
            }
            BrowserCliRequest::Vault { .. } => headless_unsupported_response(),

            // RAM-only controller secret store operations.
            req @ (BrowserCliRequest::SecretSet { .. }
            | BrowserCliRequest::SecretList
            | BrowserCliRequest::SecretClear { .. }) => {
                match runtime::execute_secret_management(req) {
                    Ok(resp) => resp,
                    Err(_) => unreachable!("matched only secret management variants"),
                }
            }

            // Daemon-internal desktop-GUI-only requests: never served on the daemon endpoint.
            BrowserCliRequest::VaultBrokerFill { .. }
            | BrowserCliRequest::VaultTabOrigin { .. }
            | BrowserCliRequest::LoginHandoffExport { .. }
            | BrowserCliRequest::LoginHandoffImport { .. }
            | BrowserCliRequest::DaemonAgentForward { .. }
            | BrowserCliRequest::DaemonAgentApproval { .. } => {
                error_to_cli_response(IpcError::new(
                    IpcErrorCode::Custom(super::protocol::BROWSER_FORBIDDEN.into()),
                    "daemon-internal browser bridge request is desktop-GUI-only",
                ))
            }

            BrowserCliRequest::List | BrowserCliRequest::TabList => BrowserCliResponse::List {
                sessions: self.manager().list_sessions(),
            },
            BrowserCliRequest::ProfilesList => self.list_profiles_response().await,
            BrowserCliRequest::Identify => BrowserCliResponse::Identified {
                browser: ipc_browser::identify_browser_session(self.manager()),
            },
            BrowserCliRequest::Open {
                url,
                profile,
                incognito,
                ..
            } => self.open_tab_with_profile_option(&url, profile.as_deref(), incognito).await,
            BrowserCliRequest::TabNew {
                url,
                profile,
                incognito,
                ..
            } => {
                let target_url = url.unwrap_or_else(|| "http://localhost:3000".to_string());
                self.open_tab_with_profile_option(&target_url, profile.as_deref(), incognito)
                    .await
            }
            BrowserCliRequest::Close { browser_id } => self.close_tab_response(&browser_id).await,
            BrowserCliRequest::TabClose { browser_id, index } => {
                let sessions = self.manager().list_sessions();
                let target_id = if let Some(idx) = index {
                    if idx == 0 || idx > sessions.len() {
                        return BrowserCliResponse::Error {
                            code: "BROWSER_TAB_OUT_OF_RANGE".into(),
                            details: None,
                            message: format!(
                                "tab index {idx} out of range (total tabs: {})",
                                sessions.len()
                            ),
                        };
                    }
                    sessions[idx - 1].browser_id.clone()
                } else if let Some(id) = browser_id {
                    if !sessions.iter().any(|session| session.browser_id == id) {
                        return BrowserCliResponse::Error {
                            code: "BROWSER_NOT_FOUND".into(),
                            details: None,
                            message: format!("browser tab '{id}' not found"),
                        };
                    }
                    id
                } else {
                    match ipc_browser::identify_browser_session(self.manager()) {
                        Some(session) => session.browser_id,
                        None => {
                            return BrowserCliResponse::Error {
                                code: "BROWSER_NOT_FOUND".into(),
                                details: None,
                                message: "no active browser tab to close".into(),
                            };
                        }
                    }
                };
                self.close_tab_response(&target_id).await
            }
            BrowserCliRequest::Navigate { browser_id, url } => {
                if let Err(error) = validate_url(&url) {
                    return error_to_cli_response(error.into());
                }
                match self
                    .headless
                    .navigate_tab(&browser_id, &url, BrowserSecurityContext::Local)
                    .await
                {
                    Ok(_) => BrowserCliResponse::Navigated,
                    Err(error) => error_to_cli_response(remote_browser_error_to_ipc(error)),
                }
            }
            BrowserCliRequest::Back { browser_id } => {
                match self.headless.history_tab(&browser_id, false).await {
                    Ok(()) => BrowserCliResponse::Navigated,
                    Err(error) => error_to_cli_response(remote_browser_error_to_ipc(error)),
                }
            }
            BrowserCliRequest::Forward { browser_id } => {
                match self.headless.history_tab(&browser_id, true).await {
                    Ok(()) => BrowserCliResponse::Navigated,
                    Err(error) => error_to_cli_response(remote_browser_error_to_ipc(error)),
                }
            }
            BrowserCliRequest::Reload { browser_id } => {
                match self.headless.reload_tab(&browser_id).await {
                    Ok(()) => BrowserCliResponse::Navigated,
                    Err(error) => error_to_cli_response(remote_browser_error_to_ipc(error)),
                }
            }
            BrowserCliRequest::Snapshot {
                browser_id,
                diff,
                selector,
                reference,
                show_hidden,
            } => match observe_elements_with_options(
                self.manager(),
                self.engine(),
                &browser_id,
                diff,
                selector,
                reference,
                show_hidden,
            )
            .await
            {
                Ok(response) => response,
                Err(error) => error_to_cli_response(error),
            },
            BrowserCliRequest::SnapshotText {
                browser_id,
                max_chars,
                diff,
                selector,
                reference,
                show_hidden,
            } => match observe_text_with_options(
                self.manager(),
                self.engine(),
                browser_id,
                max_chars,
                diff,
                selector,
                reference,
                show_hidden,
            )
            .await
            {
                Ok(response) => response,
                Err(error) => error_to_cli_response(error),
            },
            BrowserCliRequest::Act { mut request } => {
                request.postcondition = request.postcondition.map(clamp_cli_wait_condition);
                match act_on_tab(self.manager(), self.engine(), request).await {
                    Ok(outcome) => BrowserCliResponse::Acted { outcome },
                    Err(error) => error_to_cli_response(error),
                }
            }
            BrowserCliRequest::SecretFill {
                browser_id,
                generation,
                reference,
                secret_name,
                mode,
                postcondition,
            } => match secret_fill_on_tab(
                self.manager(),
                self.engine(),
                &browser_id,
                generation,
                reference,
                &secret_name,
                mode,
                postcondition.map(clamp_cli_wait_condition),
            )
            .await
            {
                Ok(outcome) => BrowserCliResponse::Acted { outcome },
                Err(error) => error_to_cli_response(error),
            },
            BrowserCliRequest::Read {
                browser_id,
                format,
                max_chars,
            } => match read_on_tab(
                self.manager(),
                self.engine(),
                &browser_id,
                format,
                max_chars,
            )
            .await
            {
                Ok(response) => response,
                Err(error) => error_to_cli_response(error),
            },
            BrowserCliRequest::Eval { browser_id, script } => {
                match eval_on_tab(self.manager(), self.engine(), &browser_id, &script).await {
                    Ok((result, truncated)) => BrowserCliResponse::Evaluated { result, truncated },
                    Err(error) => error_to_cli_response(error),
                }
            }
            BrowserCliRequest::Wait {
                browser_id,
                condition,
            } => {
                let condition = clamp_cli_wait_condition(condition);
                let (cond, timeout) = match condition {
                    BrowserWaitCondition::WithTimeout { inner, timeout_ms } => {
                        (*inner, Some(Duration::from_millis(timeout_ms)))
                    }
                    other => (other, None),
                };
                match wait_on_tab(self.manager(), self.engine(), &browser_id, &cond, timeout).await
                {
                    Ok(()) => BrowserCliResponse::Waited,
                    Err(error) => error_to_cli_response(error),
                }
            }
            BrowserCliRequest::Console {
                browser_id,
                errors_only,
                clear,
            } => match console_on_tab(
                self.manager(),
                self.engine(),
                &browser_id,
                errors_only.unwrap_or(false),
                clear.unwrap_or(false),
            )
            .await
            {
                Ok(entries) => BrowserCliResponse::ConsoleEntries { entries },
                Err(error) => error_to_cli_response(error),
            },
            BrowserCliRequest::Screenshot {
                browser_id,
                out_path,
                full_page,
                reference,
                annotated,
            } => match screenshot_on_tab(
                self.manager(),
                self.engine(),
                &browser_id,
                &out_path,
                full_page,
                reference,
                annotated,
            )
            .await
            {
                Ok(path) => BrowserCliResponse::ScreenshotSaved { path },
                Err(error) => error_to_cli_response(error),
            },
            BrowserCliRequest::Pdf {
                browser_id,
                out_path,
                format,
                landscape,
                print_background,
            } => match pdf_on_tab(
                self.manager(),
                &browser_id,
                out_path.as_deref(),
                format.as_deref(),
                landscape,
                print_background,
            )
            .await
            {
                Ok((path, bytes)) => BrowserCliResponse::PdfSaved { path, bytes },
                Err(error) => error_to_cli_response(error),
            },
            BrowserCliRequest::Cookies {
                browser_id,
                action,
                name,
                value,
                domain,
                path,
            } => match cookies_on_tab(
                self.manager(),
                self.engine(),
                &browser_id,
                &action,
                name.as_deref(),
                value.as_deref(),
                domain.as_deref(),
                path.as_deref(),
            )
            .await
            {
                Ok(cookies) => BrowserCliResponse::CookieEntries { cookies },
                Err(error) => error_to_cli_response(error),
            },
            BrowserCliRequest::Storage {
                browser_id,
                kind,
                action,
                key,
                value,
                clear_all,
                url,
                domain,
            } => match storage_on_tab(
                self.manager(),
                self.engine(),
                &browser_id,
                &kind,
                &action,
                key.as_deref(),
                value.as_deref(),
                clear_all.unwrap_or(false),
                url.as_deref(),
                domain.as_deref(),
            )
            .await
            {
                Ok(value) => BrowserCliResponse::StorageValue { value },
                Err(error) => error_to_cli_response(error),
            },
            BrowserCliRequest::StateSave {
                browser_id,
                out_path,
            } => match state_save_on_tab(self.manager(), self.engine(), &browser_id, &out_path)
                .await
            {
                Ok(path) => BrowserCliResponse::StateSaved { path },
                Err(error) => error_to_cli_response(error),
            },
            BrowserCliRequest::StateLoad {
                browser_id,
                in_path,
            } => {
                match state_load_on_tab(self.manager(), self.engine(), &browser_id, &in_path).await
                {
                    Ok(()) => BrowserCliResponse::StateLoaded,
                    Err(error) => error_to_cli_response(error),
                }
            }
            BrowserCliRequest::Dialog {
                browser_id,
                action,
                prompt_text,
                policy,
            } => match dialog_on_tab(
                self.manager(),
                self.engine(),
                &browser_id,
                &action,
                prompt_text,
                policy,
            )
            .await
            {
                Ok(response) => response,
                Err(error) => error_to_cli_response(error),
            },
            BrowserCliRequest::Download {
                browser_id,
                url,
                path,
                id,
                action,
            } => match download_on_tab(self.manager(), browser_id, url, path, id, &action).await {
                Ok(response) => response,
                Err(error) => error_to_cli_response(error),
            },
            BrowserCliRequest::Highlight {
                browser_id,
                selector,
                duration_ms,
            } => match highlight_on_tab(
                self.manager(),
                self.engine(),
                &browser_id,
                &selector,
                duration_ms.unwrap_or(2000),
            )
            .await
            {
                Ok(highlight) => BrowserCliResponse::Highlighted { highlight },
                Err(error) => error_to_cli_response(error),
            },
            BrowserCliRequest::DropFiles {
                browser_id,
                path,
                x,
                y,
            } => {
                if !(cfg!(debug_assertions) || std::env::var_os("FERRYX_DATA_DIR").is_some()) {
                    return error_to_cli_response(IpcError::new(
                        IpcErrorCode::Unsupported,
                        "drop-files is a QA probe: debug builds or isolated runs (FERRYX_DATA_DIR) only",
                    ));
                }
                let state = match self.manager().get_state(&browser_id) {
                    Ok(state) => state,
                    Err(error) => return error_to_cli_response(error.into()),
                };
                let (Some(x), Some(y)) = (x.as_f64(), y.as_f64()) else {
                    return error_to_cli_response(IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "drop-files needs numeric --x and --y",
                    ));
                };
                let calls = cef_engine::drop_files(&state.webview_label, &[path], x, y)
                    .await
                    .into_iter()
                    .map(|(event, result)| match result {
                        Ok(result) => {
                            serde_json::json!({ "event": event, "ok": true, "result": result })
                        }
                        Err(error) => {
                            serde_json::json!({ "event": event, "ok": false, "error": error })
                        }
                    })
                    .collect();
                BrowserCliResponse::FilesDropped {
                    calls: serde_json::Value::Array(calls),
                }
            }
            BrowserCliRequest::NetworkList {
                browser_id,
                limit,
                clear,
            } => match network_list_on_tab(
                self.manager(),
                &browser_id,
                limit,
                clear.unwrap_or(false),
            )
            .await
            {
                Ok(listing) => BrowserCliResponse::NetworkLog { listing },
                Err(error) => error_to_cli_response(error),
            },
            BrowserCliRequest::NetworkBody {
                browser_id,
                request_id,
                max_bytes,
            } => match network_body_on_tab(self.manager(), &browser_id, &request_id, max_bytes)
                .await
            {
                Ok(body) => BrowserCliResponse::NetworkBody { body },
                Err(error) => error_to_cli_response(error),
            },
            BrowserCliRequest::ViewportSet {
                browser_id,
                width,
                height,
                device_scale_factor,
                mobile,
                touch,
                user_agent,
            } => {
                let viewport = ViewportOverride {
                    width,
                    height,
                    device_scale_factor: device_scale_factor
                        .map(|scale| scale.as_f64().unwrap_or(f64::NAN)),
                    mobile: mobile.unwrap_or(false),
                    touch: touch.unwrap_or(false),
                    user_agent,
                };
                match viewport_set_on_tab(self.manager(), &browser_id, &viewport).await {
                    Ok(()) => BrowserCliResponse::ViewportChanged { reset: false },
                    Err(error) => error_to_cli_response(error),
                }
            }
            BrowserCliRequest::ViewportReset { browser_id } => {
                match viewport_reset_on_tab(self.manager(), &browser_id).await {
                    Ok(()) => BrowserCliResponse::ViewportChanged { reset: true },
                    Err(error) => error_to_cli_response(error),
                }
            }
            BrowserCliRequest::EmulateMedia {
                browser_id,
                media,
                color_scheme,
                reduced_motion,
                reset,
            } => match emulate_media_on_tab(
                self.manager(),
                &browser_id,
                media.as_deref(),
                color_scheme.as_deref(),
                reduced_motion.as_deref(),
                reset,
            )
            .await
            {
                Ok(()) => BrowserCliResponse::MediaEmulated { reset },
                Err(error) => error_to_cli_response(error),
            },
            BrowserCliRequest::CheckLayout { browser_id } => {
                match check_layout_on_tab(self.manager(), self.engine(), &browser_id).await {
                    Ok(report) => BrowserCliResponse::LayoutChecked { report },
                    Err(error) => error_to_cli_response(error),
                }
            }
            BrowserCliRequest::Batch {
                browser_id,
                steps,
                stop_on_error,
            } => self.execute_batch(&browser_id, steps, stop_on_error).await,
            BrowserCliRequest::Upload {
                browser_id,
                path,
                reference,
                generation,
            } => {
                let Some(generation) = generation else {
                    return error_to_cli_response(IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "upload requires `generation` from observe",
                    ));
                };
                match upload_on_tab(self.manager(), &browser_id, generation, &reference, &path)
                    .await
                {
                    Ok((name, bytes, sha256)) => BrowserCliResponse::Uploaded {
                        browser_id,
                        name,
                        bytes,
                        sha256,
                    },
                    Err(error) => error_to_cli_response(error),
                }
            }
            BrowserCliRequest::RequestHelp { browser_id, reason } => {
                match self.manager().get_state(&browser_id) {
                    Ok(_) => match runtime::request_help(self, &browser_id, reason.as_deref()) {
                        Ok(()) => BrowserCliResponse::HelpRequested {
                            browser_id,
                            handed_off: true,
                            reason,
                        },
                        Err(error) => error_to_cli_response(error),
                    },
                    Err(error) => error_to_cli_response(error.into()),
                }
            }
            BrowserCliRequest::TabLease {
                browser_id,
                action,
                lease_epoch,
            } => match self.manager().get_state(&browser_id) {
                Ok(_) => match runtime::execute_tab_lease(&browser_id, &action, lease_epoch) {
                    Ok(response) => {
                        if action == "release" {
                            self.headless.reevaluate_pending_handovers().await;
                        }
                        response
                    }
                    Err(error) => error_to_cli_response(error),
                },
                Err(error) => error_to_cli_response(error.into()),
            },
        }
    }

    async fn open_tab_response(&self, url: &str) -> BrowserCliResponse {
        let profile_id = self.default_profile();
        self.open_tab_in_profile(url, Some(&profile_id)).await
    }

    async fn open_tab_with_profile_option(
        &self,
        url: &str,
        profile: Option<&str>,
        incognito: bool,
    ) -> BrowserCliResponse {
        match crate::browser_cli::resolve_requested_profile(profile, incognito) {
            Ok(Some(resolved)) => self.open_tab_in_profile(url, Some(resolved.as_str())).await,
            Ok(None) => self.open_tab_response(url).await,
            Err(message) => error_to_cli_response(IpcError::new(
                IpcErrorCode::InvalidArgument,
                message,
            )),
        }
    }

    async fn list_profiles_response(&self) -> BrowserCliResponse {
        use crate::browser_cli::BrowserProfileInfo;
        use std::collections::{HashMap, HashSet};

        let sessions = self.manager().list_sessions();
        let mut tab_counts: HashMap<String, usize> = HashMap::new();
        for session in &sessions {
            if session.profile_id.is_private() {
                continue;
            }
            *tab_counts
                .entry(session.profile_id.as_str().to_string())
                .or_insert(0) += 1;
        }

        let mut seen: HashSet<String> = HashSet::new();
        let mut profiles: Vec<BrowserProfileInfo> = Vec::new();
        let mut push_profile = |id: String, name: String, is_private: bool| {
            if is_private || id.eq_ignore_ascii_case("private") {
                return;
            }
            if seen.insert(id.clone()) {
                let active_tab_count = tab_counts.get(&id).copied().unwrap_or(0);
                profiles.push(BrowserProfileInfo {
                    id,
                    name,
                    is_private: false,
                    active_tab_count,
                });
            }
        };

        push_profile("default".into(), "Default".into(), false);

        for summary in self.headless.list_profiles().await {
            let is_private = summary.id.eq_ignore_ascii_case("private");
            push_profile(summary.id, summary.name, is_private);
        }

        if let Some(root) = self.data_dir.clone().or_else(runtime::production_data_dir) {
            if let Ok(scanned) =
                ferryx_foundation::blocking::run_blocking(move || Ok(runtime::scan_profile_dir_names(&root)))
                    .await
            {
                for id in scanned {
                    let is_private = id.eq_ignore_ascii_case("private");
                    push_profile(id.clone(), id, is_private);
                }
            }
        }

        for session in sessions {
            let id = session.profile_id.as_str().to_string();
            let is_private = session.profile_id.is_private();
            push_profile(id.clone(), id, is_private);
        }

        BrowserCliResponse::Profiles { profiles }
    }

    async fn execute_batch(
        &self,
        browser_id: &str,
        steps: Vec<crate::browser_cli::BatchStep>,
        stop_on_error: bool,
    ) -> BrowserCliResponse {
        use crate::browser_cli::{BatchStep, BatchStepOutcome, MAX_BATCH_STEPS};

        if steps.is_empty() {
            return error_to_cli_response(IpcError::new(
                IpcErrorCode::InvalidArgument,
                "batch requires at least one step",
            ));
        }
        if steps.len() > MAX_BATCH_STEPS {
            return error_to_cli_response(IpcError::new(
                IpcErrorCode::InvalidArgument,
                format!("batch exceeds maximum of {MAX_BATCH_STEPS} steps"),
            ));
        }

        let total = steps.len();
        let mut results: Vec<BatchStepOutcome> = Vec::with_capacity(total);
        let mut stopped_early = false;
        let mut last_observed_generation: Option<u64> = None;
        let mut live_url: Option<String> = None;

        for (index, step) in steps.into_iter().enumerate() {
            let op_name = step.op_name().to_string();
            let is_navigate = matches!(step, BatchStep::Navigate { .. });
            let sub_request = match step {
                BatchStep::Act {
                    generation,
                    action,
                    postcondition,
                } => {
                    let effective_gen = if generation == 0 {
                        last_observed_generation.unwrap_or(0)
                    } else {
                        generation
                    };
                    BrowserCliRequest::Act {
                        request: BrowserAutomationRequest {
                            browser_id: browser_id.to_string(),
                            generation: effective_gen,
                            action,
                            postcondition,
                        },
                    }
                }
                BatchStep::Wait { condition } => BrowserCliRequest::Wait {
                    browser_id: browser_id.to_string(),
                    condition,
                },
                BatchStep::Observe {
                    mode,
                    max_chars,
                    diff,
                    selector,
                    reference,
                    show_hidden,
                } => match mode.as_deref() {
                    Some("text") => BrowserCliRequest::SnapshotText {
                        browser_id: browser_id.to_string(),
                        max_chars,
                        diff,
                        selector,
                        reference,
                        show_hidden,
                    },
                    _ => BrowserCliRequest::Snapshot {
                        browser_id: browser_id.to_string(),
                        diff,
                        selector,
                        reference,
                        show_hidden,
                    },
                },
                BatchStep::Navigate { url } => BrowserCliRequest::Navigate {
                    browser_id: browser_id.to_string(),
                    url,
                },
                BatchStep::EmulateMedia {
                    media,
                    color_scheme,
                    reduced_motion,
                    reset,
                } => BrowserCliRequest::EmulateMedia {
                    browser_id: browser_id.to_string(),
                    media,
                    color_scheme,
                    reduced_motion,
                    reset,
                },
                BatchStep::CheckLayout => BrowserCliRequest::CheckLayout {
                    browser_id: browser_id.to_string(),
                },
                BatchStep::Screenshot {
                    out_path,
                    full_page,
                    reference,
                    annotated,
                } => {
                    let resolved_path = match out_path {
                        Some(p) if !p.trim().is_empty() => p,
                        _ => {
                            let controller =
                                runtime::ADMITTED_CONTROLLER.try_with(|id| id.to_string()).ok();
                            match super::authority::new_agent_screenshot_path(controller.as_deref()) {
                                Ok(p) => p,
                                Err(message) => {
                                    results.push(BatchStepOutcome {
                                        index,
                                        op: op_name,
                                        ok: false,
                                        result: None,
                                        error: Some(serde_json::json!({
                                            "code": "IO_ERROR",
                                            "message": message,
                                        })),
                                    });
                                    if stop_on_error {
                                        stopped_early = true;
                                        break;
                                    }
                                    continue;
                                }
                            }
                        }
                    };
                    BrowserCliRequest::Screenshot {
                        browser_id: browser_id.to_string(),
                        out_path: resolved_path,
                        full_page,
                        reference,
                        annotated,
                    }
                }
            };

            if has_agent_controller() {
                if let Ok(state) = self.manager().get_state(browser_id) {
                    live_url =
                        Some(query_live_url(self.engine(), &state.webview_label, &state.url).await);
                }
            }

            let spent = match runtime::authorize_batch_step_with_url(
                self,
                browser_id,
                &sub_request,
                live_url.as_deref(),
            ) {
                Ok(spent) => spent,
                Err(error) => {
                    results.push(BatchStepOutcome {
                        index,
                        op: op_name,
                        ok: false,
                        result: None,
                        error: Some(serde_json::json!({
                            "code": error.code.to_string(),
                            "message": error.message,
                            "details": error.details,
                        })),
                    });
                    if stop_on_error {
                        stopped_early = true;
                        break;
                    }
                    continue;
                }
            };

            let response = Box::pin(self.execute_request(sub_request)).await;
            runtime::settle_spent_capability(spent, &response);

            if is_navigate && !matches!(response, BrowserCliResponse::Error { .. }) {
                if let Ok(state) = self.manager().get_state(browser_id) {
                    let landed = if has_agent_controller() {
                        query_live_url(self.engine(), &state.webview_label, &state.url).await
                    } else {
                        state.url.clone()
                    };
                    if let Err(error) = runtime::recheck_origin_grant(
                        &landed,
                        super::catalog::GrantScope::Interact,
                        super::catalog::ToolId::Navigate,
                    ) {
                        results.push(BatchStepOutcome {
                            index,
                            op: op_name,
                            ok: false,
                            result: None,
                            error: Some(serde_json::json!({
                                "code": error.code.to_string(),
                                "message": error.message,
                                "details": error.details,
                            })),
                        });
                        stopped_early = true;
                        break;
                    }
                    live_url = Some(landed);
                }
            }

            match &response {
                BrowserCliResponse::Snapshot { snapshot } => {
                    last_observed_generation = Some(snapshot.generation);
                }
                BrowserCliResponse::SnapshotText { generation, .. }
                | BrowserCliResponse::SnapshotDiff { generation, .. } => {
                    last_observed_generation = Some(*generation);
                }
                _ => {}
            }

            match response {
                BrowserCliResponse::Error {
                    code,
                    message,
                    details,
                } => {
                    results.push(BatchStepOutcome {
                        index,
                        op: op_name,
                        ok: false,
                        result: None,
                        error: Some(serde_json::json!({
                            "code": code,
                            "message": message,
                            "details": details,
                        })),
                    });
                    if stop_on_error {
                        stopped_early = true;
                        break;
                    }
                }
                other => {
                    results.push(BatchStepOutcome {
                        index,
                        op: op_name,
                        ok: true,
                        result: serde_json::to_value(other).ok(),
                        error: None,
                    });
                }
            }
        }

        let completed = results.iter().filter(|r| r.ok).count();
        BrowserCliResponse::BatchCompleted {
            browser_id: browser_id.to_string(),
            completed,
            total,
            stopped_early,
            results,
        }
    }

    /// Opens a headless tab for the local browser agent inside `profile_id` (defaulting to
    /// `"default"` when `None`), using the shared Chromium profile directory & owner lock.
    pub async fn open_tab_in_profile(
        &self,
        url: &str,
        profile_id: Option<&str>,
    ) -> BrowserCliResponse {
        if let Err(error) = validate_url(url) {
            return error_to_cli_response(error.into());
        }
        match self
            .headless
            .open_tab_in_profile(
                OpenHeadlessTabRequest {
                    url: url.to_string(),
                    viewport: Some(DEFAULT_VIEWPORT),
                    profile_id: profile_id.map(str::to_string),
                    tab_id: None,
                    origin_engine: None,
                    is_agent_tab: true,
                },
                None,
                BrowserSecurityContext::Local,
            )
            .await
        {
            Ok(opened) => BrowserCliResponse::Opened {
                browser: BrowserSessionSummary::from(opened.state),
                adoption: BrowserAdoption {
                    adopted: Some(false),
                    reason: Some(ADOPTION_REASON_HEADLESS_DAEMON.to_string()),
                },
            },
            Err(error) => error_to_cli_response(remote_browser_error_to_ipc(error)),
        }
    }

    async fn close_tab_response(&self, browser_id: &str) -> BrowserCliResponse {
        match self.headless.close_tab(browser_id).await {
            Ok(()) => BrowserCliResponse::Closed,
            Err(error) => error_to_cli_response(remote_browser_error_to_ipc(error)),
        }
    }
}

impl BrowserAgentHost for DaemonBrowserAgentHost {
    fn emit_event(&self, event: &str, payload: serde_json::Value) {
        if let Some(sink) = &self.events {
            sink(event, payload);
        }
    }

    fn resolve_tab(&self, browser_id: &str) -> Option<ResolvedTab> {
        let state = self.manager().get_state(browser_id).ok()?;
        Some(ResolvedTab {
            browser_id: state.browser_id,
            url: state.url,
            webview_label: state.webview_label,
            generation: state.generation,
            is_private: state.profile_id.is_private(),
        })
    }

    fn list_tabs(&self) -> Vec<BrowserSessionSummary> {
        self.manager().list_sessions()
    }

    fn tab_url(&self, browser_id: &str) -> Option<String> {
        self.manager().tab_url(browser_id)
    }

    fn data_dir(&self) -> Option<PathBuf> {
        self.data_dir.clone()
    }

    fn is_headless(&self) -> bool {
        true
    }

    fn run_tool<'a>(&'a self, request: BrowserCliRequest) -> HostFuture<'a, BrowserCliResponse> {
        Box::pin(async move { self.execute_request(request).await })
    }
}

// ---------------------------------------------------------------------------------------------
// Unified engine CDP automation helpers (shared by DaemonBrowserAgentHost & HeadlessBrowserBackend)
// ---------------------------------------------------------------------------------------------

async fn arm_agent_dialogs(tab: &str) {
    if cef_engine::is_cef_tab(tab) {
        if let Err(error) = cef_backend::arm_dialogs_for_agent(tab).await {
            tracing::debug!(%tab, %error, "headless dialog capture was not armed");
        }
    }
}

async fn eval_page(
    engine: &Arc<dyn HeadlessEngine>,
    tab: &str,
    script: &str,
) -> Result<String, BrowserError> {
    if cef_engine::is_cef_tab(tab) {
        cef_backend::eval(tab, script).await
    } else {
        engine
            .evaluate(tab, script)
            .await
            .map_err(remote_to_browser_error)
    }
}

fn has_agent_controller() -> bool {
    runtime::ADMITTED_CONTROLLER.try_with(|_| ()).is_ok()
        || runtime::ACT_FENCE.try_with(|_| ()).is_ok()
}

fn parse_live_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "null" || trimmed == "undefined" {
        return None;
    }
    let decoded =
        serde_json::from_str::<String>(trimmed).unwrap_or_else(|_| trimmed.to_string());
    let url = decoded.trim();
    if url.is_empty() || url == "null" || url == "undefined" {
        None
    } else {
        Some(url.to_string())
    }
}

async fn query_live_url(
    engine: &Arc<dyn HeadlessEngine>,
    tab: &str,
    fallback: &str,
) -> String {
    match eval_isolated(engine, tab, "location.href").await {
        Ok(raw) => parse_live_url(&raw).unwrap_or_else(|| fallback.to_string()),
        Err(_) => fallback.to_string(),
    }
}

async fn eval_isolated(
    engine: &Arc<dyn HeadlessEngine>,
    tab: &str,
    script: &str,
) -> Result<String, BrowserError> {
    if cef_engine::is_cef_tab(tab) {
        cef_backend::eval_isolated(tab, script).await
    } else {
        engine
            .evaluate_isolated(tab, script)
            .await
            .map_err(remote_to_browser_error)
    }
}

fn remote_to_browser_error(error: RemoteBrowserError) -> BrowserError {
    match error {
        RemoteBrowserError::NotFound(id) => BrowserError::NotFound(id),
        RemoteBrowserError::SchemeDenied(url) => BrowserError::SchemeDenied(url),
        RemoteBrowserError::InvalidRequest(msg) => BrowserError::InvalidUrl(msg),
        RemoteBrowserError::StaleRef(_) | RemoteBrowserError::StaleGeneration(_) => {
            BrowserError::AutomationSnapshotStale
        }
        RemoteBrowserError::TargetNotFound(msg) => BrowserError::AutomationTargetNotFound(msg),
        RemoteBrowserError::DialogBlocking { kind, message } => {
            BrowserError::DialogBlocking { kind, message }
        }
        other => BrowserError::AutomationFailed(other.to_string()),
    }
}

fn ipc_to_remote(error: IpcError) -> RemoteBrowserError {
    match error.code {
        IpcErrorCode::BrowserNotFound
        | IpcErrorCode::WebviewNotFound
        | IpcErrorCode::BrowserTabNotFound => RemoteBrowserError::NotFound(error.message),
        IpcErrorCode::BrowserUrlSchemeDenied => RemoteBrowserError::SchemeDenied(error.message),
        IpcErrorCode::BrowserStaleRef | IpcErrorCode::BrowserAutomationSnapshotStale => {
            RemoteBrowserError::StaleRef(error.message)
        }
        IpcErrorCode::BrowserUrlInvalid
        | IpcErrorCode::BrowserBoundsInvalid
        | IpcErrorCode::InvalidArgument => RemoteBrowserError::InvalidRequest(error.message),
        IpcErrorCode::BrowserInvalidReference | IpcErrorCode::BrowserAutomationTargetNotFound => {
            RemoteBrowserError::TargetNotFound(error.message)
        }
        IpcErrorCode::BrowserWaitTimeout => RemoteBrowserError::WaitTimeout,
        IpcErrorCode::BrowserHostUnavailable => RemoteBrowserError::Unavailable(error.message),
        IpcErrorCode::BrowserDialogBlocking => {
            RemoteBrowserError::dialog_blocking(error.details.as_ref())
        }
        IpcErrorCode::Unsupported => {
            let reason = error
                .details
                .as_ref()
                .and_then(|d| d.get("reason"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unsupported")
                .to_string();
            RemoteBrowserError::InputRefused(remote_input::RefusedInputExplanation {
                code: "UNSUPPORTED".into(),
                reason,
                input_class: "unsupported".into(),
                remediation: error.message,
            })
        }
        _ => RemoteBrowserError::ExecutionFailed(error.message),
    }
}

async fn with_lease_alias<T>(
    tab: &str,
    browser_id: &str,
    future: impl std::future::Future<Output = T>,
) -> T {
    ENGINE_TAB_LEASE_ALIAS
        .scope((tab.to_string(), browser_id.to_string()), future)
        .await
}

async fn complete_headless_frames(
    tab: &str,
    observation: &mut observe::Observation,
    text_chars: Option<u32>,
) -> Vec<crate::browser::model::BrowserAutomationFrame> {
    let page_frames: Vec<_> = observation
        .frames
        .drain(..)
        .map(observe::PageFrame::into_frame)
        .collect();
    if !cef_engine::is_cef_tab(tab) {
        return page_frames;
    }
    let is_frame = |kind: &str| matches!(kind, "iframe" | "frame");
    if !cdp_automation::frames_supported(tab) {
        return page_frames
            .into_iter()
            .map(|mut frame| {
                if !frame.entered && is_frame(&frame.kind) {
                    frame.reason = Some(AutomationLimit::EngineUpdateRequired);
                }
                frame
            })
            .collect();
    }
    let max = observe::MAX_OBSERVED_ELEMENTS.saturating_sub(observation.elements.len() as u32);
    let chars = text_chars.map(|chars| chars.saturating_sub(observation.text.len() as u32).max(1));
    match cdp_automation::observe_frames(tab, max, chars).await {
        Ok(entered) => {
            observation.elements.extend(entered.elements);
            observation.truncated |= entered.truncated;
            for section in entered.text {
                if !observation.text.is_empty() {
                    observation.text.push('\n');
                }
                observation.text.push_str(&section);
            }
            page_frames
                .into_iter()
                .filter(|frame| frame.entered || !is_frame(&frame.kind))
                .chain(entered.frames)
                .collect()
        }
        Err(error) => {
            tracing::warn!(%tab, %error, "the cross-origin frames of the headless page were not observed");
            page_frames
        }
    }
}

async fn observe_elements(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: &str,
) -> Result<BrowserAutomationSnapshot, IpcError> {
    let state = manager.get_state(browser_id)?;
    let tab = state.webview_label;
    let isolated = true;
    let raw = eval_isolated(engine, &tab, &observe::observe_script(isolated)).await?;
    let mut observation = observe::parse_observation(&raw)?;
    runtime::recheck_read_grant(&observation.url)?;
    let frames = complete_headless_frames(&tab, &mut observation, None).await;
    manager.record_observed_refs(
        browser_id,
        state.generation,
        observation
            .elements
            .iter()
            .map(|element| (element.reference.clone(), element.fingerprint()))
            .collect(),
    )?;
    let snapshot = BrowserAutomationSnapshot {
        browser_id: browser_id.to_string(),
        generation: state.generation,
        url: redact::redact_url(&observation.url),
        title: redact::redact_text(&observation.title).into_owned(),
        elements: observation
            .elements
            .into_iter()
            .map(|element| {
                let mut element = element.into_element();
                element.name = redact::redact_text(&element.name).into_owned();
                element
            })
            .collect(),
        truncated: observation.truncated,
        frames: frames
            .into_iter()
            .map(|mut frame| {
                frame.title = redact::redact_text(&frame.title).into_owned();
                frame.src = redact::redact_url(&frame.src);
                frame
            })
            .collect(),
        isolated,
    };
    runtime::record_snapshot_baseline(
        browser_id,
        snapshot.generation,
        &snapshot.url,
        &snapshot.title,
        &snapshot.elements,
        None,
    );
    Ok(snapshot)
}

async fn observe_elements_with_options(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: &str,
    diff: bool,
    selector: Option<String>,
    reference: Option<String>,
    show_hidden: bool,
) -> Result<BrowserCliResponse, IpcError> {
    let state = manager.get_state(browser_id)?;
    let tab = state.webview_label;
    let isolated = true;
    let expect = reference
        .as_deref()
        .map(|r| manager.observed_ref(browser_id, state.generation, r))
        .transpose()?;
    let scoped = selector.is_some() || reference.is_some();
    let opts = observe::ObserveOptions {
        selector,
        reference,
        expect,
        show_hidden,
    };
    let raw = eval_isolated(
        engine,
        &tab,
        &observe::observe_script_with_options(isolated, &opts),
    )
    .await?;
    let mut observation = observe::parse_observation(&raw)?;
    runtime::recheck_read_grant(&observation.url)?;
    let frames = if scoped {
        observation
            .frames
            .drain(..)
            .map(observe::PageFrame::into_frame)
            .collect()
    } else {
        complete_headless_frames(&tab, &mut observation, None).await
    };
    manager.record_observed_refs(
        browser_id,
        state.generation,
        observation
            .elements
            .iter()
            .map(|element| (element.reference.clone(), element.fingerprint()))
            .collect(),
    )?;
    let url = redact::redact_url(&observation.url);
    let title = redact::redact_text(&observation.title).into_owned();
    let elements: Vec<_> = observation
        .elements
        .into_iter()
        .map(|element| {
            let mut element = element.into_element();
            element.name = redact::redact_text(&element.name).into_owned();
            element
        })
        .collect();
    if diff {
        let delta = runtime::record_snapshot_and_diff(
            browser_id,
            state.generation,
            &url,
            &title,
            &elements,
            None,
        );
        return Ok(BrowserCliResponse::SnapshotDiff {
            browser_id: browser_id.to_string(),
            generation: state.generation,
            url,
            title,
            truncated: observation.truncated,
            diff: delta,
        });
    }
    runtime::record_snapshot_baseline(
        browser_id,
        state.generation,
        &url,
        &title,
        &elements,
        None,
    );
    Ok(BrowserCliResponse::Snapshot {
        snapshot: BrowserAutomationSnapshot {
            browser_id: browser_id.to_string(),
            generation: state.generation,
            url,
            title,
            elements,
            truncated: observation.truncated,
            frames: frames
                .into_iter()
                .map(|mut frame| {
                    frame.title = redact::redact_text(&frame.title).into_owned();
                    frame.src = redact::redact_url(&frame.src);
                    frame
                })
                .collect(),
            isolated,
        },
    })
}

async fn observe_text(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: String,
    max_chars: Option<u32>,
) -> Result<BrowserCliResponse, IpcError> {
    observe_text_with_options(manager, engine, browser_id, max_chars, false, None, None, false)
        .await
}

#[allow(clippy::too_many_arguments)]
async fn observe_text_with_options(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: String,
    max_chars: Option<u32>,
    diff: bool,
    selector: Option<String>,
    reference: Option<String>,
    show_hidden: bool,
) -> Result<BrowserCliResponse, IpcError> {
    let state = manager.get_state(&browser_id)?;
    let tab = state.webview_label;
    let expect = reference
        .as_deref()
        .map(|r| manager.observed_ref(&browser_id, state.generation, r))
        .transpose()?;
    let scoped = selector.is_some() || reference.is_some();
    let opts = observe::ObserveOptions {
        selector,
        reference,
        expect,
        show_hidden,
    };
    let script = observe::observe_text_script_with_options(true, max_chars, &opts);
    let raw = eval_isolated(engine, &tab, &script).await?;
    let mut observation = observe::parse_observation(&raw)?;
    runtime::recheck_read_grant(&observation.url)?;
    if !scoped {
        complete_headless_frames(
            &tab,
            &mut observation,
            Some(max_chars.unwrap_or(observe::DEFAULT_TEXT_CHARS)),
        )
        .await;
    }
    manager.record_observed_refs(
        &browser_id,
        state.generation,
        observation
            .elements
            .iter()
            .map(|element| (element.reference.clone(), element.fingerprint()))
            .collect(),
    )?;
    let url = redact::redact_url(&observation.url);
    let title = redact::redact_text(&observation.title).into_owned();
    let text = redact::redact_text(&observation.text).into_owned();
    let elements: Vec<_> = observation
        .elements
        .into_iter()
        .map(|element| {
            let mut element = element.into_element();
            element.name = redact::redact_text(&element.name).into_owned();
            element
        })
        .collect();
    if diff {
        let delta = runtime::record_snapshot_and_diff(
            &browser_id,
            state.generation,
            &url,
            &title,
            &elements,
            Some(&text),
        );
        return Ok(BrowserCliResponse::SnapshotDiff {
            browser_id,
            generation: state.generation,
            url,
            title,
            truncated: observation.truncated,
            diff: delta,
        });
    }
    runtime::record_snapshot_baseline(
        &browser_id,
        state.generation,
        &url,
        &title,
        &elements,
        Some(&text),
    );
    Ok(BrowserCliResponse::SnapshotText {
        browser_id,
        generation: state.generation,
        url,
        title,
        text,
        truncated: observation.truncated,
    })
}

async fn act_on_tab(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    request: BrowserAutomationRequest,
) -> Result<BrowserActOutcome, IpcError> {
    let state = manager.get_state(&request.browser_id)?;
    let tab = state.webview_label;
    let isolated = true;
    let postcondition = request
        .postcondition
        .as_ref()
        .map(|condition| observe::postcondition_script(condition, isolated))
        .transpose()?;
    let expect = observe::action_reference(&request.action)
        .map(|reference| manager.observed_ref(&request.browser_id, request.generation, reference))
        .transpose()?;
    let drag = match &request.action {
        BrowserAutomationAction::Drag { from, to } => {
            manager.assert_automation_generation(&request.browser_id, request.generation)?;
            let end = |end: &BrowserDragEnd| -> Result<DragEnd, IpcError> {
                Ok(match end {
                    BrowserDragEnd::Element { reference } => DragEnd::Element {
                        expect: manager.observed_ref(
                            &request.browser_id,
                            request.generation,
                            reference,
                        )?,
                        reference: reference.clone(),
                    },
                    BrowserDragEnd::Point { x, y } => DragEnd::Point {
                        x: x.as_f64().unwrap_or(f64::NAN),
                        y: y.as_f64().unwrap_or(f64::NAN),
                    },
                })
            };
            Some((end(from)?, end(to)?))
        }
        _ => None,
    };
    let already = match &postcondition {
        Some((script, _)) => {
            let raw = eval_isolated(engine, &tab, script).await?;
            observe::parse_check(&raw)?
        }
        None => false,
    };
    with_lease_alias(&tab, &request.browser_id, async {
        match (expect, drag) {
            (Some(expect), _) => {
                if cef_engine::is_cef_tab(&tab) {
                    cef_backend::act_element(&tab, &request.action, &expect).await?;
                } else {
                    let script =
                        observe::act_script(&request.action, &expect, true).ok_or_else(|| {
                            BrowserError::AutomationFailed("the action addresses no element".into())
                        })?;
                    runtime::recheck_act(&request.browser_id)?;
                    let raw = eval_isolated(engine, &tab, &script).await?;
                    observe::parse_act(&raw)?;
                }
            }
            (None, Some((from, to))) => {
                cdp_automation::drag(&tab, &from, &to).await?;
            }
            (None, None) => {
                manager.assert_automation_generation(&request.browser_id, request.generation)?;
                let handled = if cef_engine::is_cef_tab(&tab) {
                    cef_backend::act(&tab, &request.action).await?
                } else {
                    false
                };
                if !handled {
                    let script = ipc_browser::automation_script(&request.action)?;
                    runtime::recheck_act(&request.browser_id)?;
                    let result = eval_page(engine, &tab, &script).await?;
                    ipc_browser::parse_type_refusal(&request, &result)?;
                }
            }
        }
        Ok::<(), IpcError>(())
    })
    .await?;

    let applied = match postcondition {
        Some(_) if already => None,
        Some((script, timeout_ms)) => Some(
            await_headless_postcondition(
                manager,
                engine,
                &request.browser_id,
                &tab,
                &script,
                timeout_ms.map(Duration::from_millis),
            )
            .await?,
        ),
        None => None,
    };
    Ok(BrowserActOutcome {
        dispatched: true,
        applied,
    })
}

async fn await_headless_postcondition(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: &str,
    tab: &str,
    script: &str,
    timeout: Option<Duration>,
) -> Result<bool, IpcError> {
    let deadline = ipc_browser::wait_deadline(tokio::time::Instant::now(), timeout);
    let interval = Duration::from_millis(250);
    loop {
        match eval_isolated(engine, tab, script).await {
            Ok(raw) => match observe::parse_check(&raw) {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(error) => return Err(error.into()),
            },
            Err(BrowserError::NotFound(id)) => return Err(BrowserError::NotFound(id).into()),
            Err(_) => {
                manager.get_state(browser_id)?;
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        tokio::time::sleep(interval.min(remaining)).await;
    }
}

async fn eval_on_tab(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: &str,
    script: &str,
) -> Result<(Option<String>, bool), IpcError> {
    let state = manager.get_state(browser_id)?;
    let raw = eval_page(engine, &state.webview_label, script).await?;
    let (truncated_str, truncated) = ipc_browser::truncate_eval_result(raw);
    Ok((
        (truncated_str != "undefined").then_some(truncated_str),
        truncated,
    ))
}

async fn read_on_tab(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: &str,
    format: Option<BrowserReadFormat>,
    max_chars: Option<u32>,
) -> Result<BrowserCliResponse, IpcError> {
    runtime::recheck_act(browser_id)?;
    let state = manager.get_state(browser_id)?;
    runtime::recheck_read_grant(&state.url)?;
    let format = format.unwrap_or(BrowserReadFormat::Text);
    let script = match format {
        BrowserReadFormat::Text => {
            observe::read_script(true, observe::DistillFormat::Text, max_chars)
        }
        BrowserReadFormat::Markdown => {
            observe::read_script(true, observe::DistillFormat::Markdown, max_chars)
        }
        BrowserReadFormat::Dom => observe::read_dom_script(max_chars),
    };
    let raw = eval_isolated(engine, &state.webview_label, &script).await?;
    let parsed = observe::parse_read_result(&raw)?;
    runtime::recheck_read_grant(&parsed.url)?;
    Ok(BrowserCliResponse::ReadContent {
        browser_id: browser_id.to_string(),
        url: redact::redact_url(&parsed.url),
        title: redact::redact_text(&parsed.title).into_owned(),
        format,
        content: redact::redact_text(&parsed.content).into_owned(),
        truncated: parsed.truncated,
        byline: parsed
            .byline
            .map(|byline| redact::redact_text(&byline).into_owned()),
        distilled: parsed.distilled,
        note: parsed.note,
    })
}

async fn wait_on_tab(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: &str,
    condition: &BrowserWaitCondition,
    timeout: Option<Duration>,
) -> Result<(), IpcError> {
    let state = manager.get_state(browser_id)?;
    let tab = state.webview_label;
    let (wait_scope, wait_tool) = if matches!(condition, BrowserWaitCondition::Function { .. }) {
        (
            super::catalog::GrantScope::Eval,
            super::catalog::ToolId::WaitFunction,
        )
    } else {
        (
            super::catalog::GrantScope::Read,
            super::catalog::ToolId::Wait,
        )
    };
    let script = ipc_browser::build_wait_condition_script(condition);
    let deadline = ipc_browser::wait_deadline(tokio::time::Instant::now(), timeout);
    let interval = Duration::from_millis(250);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(IpcError::new(
                IpcErrorCode::BrowserWaitTimeout,
                "browser wait condition timed out",
            ));
        }
        runtime::recheck_act(browser_id)?;
        let cur_state = manager.get_state(browser_id)?;
        runtime::recheck_origin_grant(&cur_state.url, wait_scope, wait_tool)?;
        if has_agent_controller() {
            let live = query_live_url(engine, &tab, &cur_state.url).await;
            runtime::recheck_origin_grant(&live, wait_scope, wait_tool)?;
        }
        match eval_page(engine, &tab, &script).await {
            Ok(raw) if ipc_browser::parse_eval_boolean(&raw) => {
                if has_agent_controller() {
                    let final_state = manager.get_state(browser_id)?;
                    let live = query_live_url(engine, &tab, &final_state.url).await;
                    runtime::recheck_origin_grant(&live, wait_scope, wait_tool)?;
                }
                return Ok(());
            }
            Ok(_) => {}
            Err(BrowserError::NotFound(id)) => return Err(BrowserError::NotFound(id).into()),
            Err(_) => {
                manager.get_state(browser_id)?;
            }
        }
        let remaining_after = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining_after.is_zero() {
            return Err(IpcError::new(
                IpcErrorCode::BrowserWaitTimeout,
                "browser wait condition timed out",
            ));
        }
        tokio::time::sleep(interval.min(remaining_after)).await;
    }
}

async fn screenshot_on_tab(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: &str,
    out_path: &str,
    full_page: bool,
    reference: Option<String>,
    annotated: bool,
) -> Result<String, IpcError> {
    let target = runtime::resolve_screenshot_path(out_path)?;
    if let Some(root) = super::authority::agent_screenshot_root() {
        let checked = target.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            ipc_browser::confine_agent_screenshot(&root, &checked)
        })
        .await?;
    }
    let state = manager.get_state(browser_id)?;
    runtime::recheck_read_grant(&state.url)?;
    let tab = state.webview_label;
    if has_agent_controller() {
        let live = query_live_url(engine, &tab, &state.url).await;
        runtime::recheck_read_grant(&live)?;
    }
    let expect = reference
        .as_deref()
        .map(|r| manager.observed_ref(browser_id, state.generation, r))
        .transpose()?;
    let snapshot = if cef_engine::is_cef_tab(&tab) {
        with_lease_alias(&tab, browser_id, async {
            cef_backend::capture_with_options(
                &tab,
                cef_backend::CaptureOptions {
                    full_page,
                    reference,
                    expect,
                    expected_origin: Some(state.url.clone()),
                    annotated,
                },
            )
            .await
        })
        .await?
    } else if full_page || reference.is_some() || annotated {
        return Err(
            BrowserError::AutomationUnsupported(AutomationLimit::SystemWebview).into(),
        );
    } else if let Some(frame) = engine.frame(&tab) {
        ferryx_foundation::blocking::run_blocking(move || {
            encode_frame(&frame, SnapshotOptions::png())
        })
        .await?
    } else {
        return Err(IpcError::new(
            IpcErrorCode::BrowserScreenshotFailed,
            format!("headless tab {browser_id} has painted no frame yet"),
        ));
    };
    if has_agent_controller() {
        let post_state = manager.get_state(browser_id)?;
        let live = query_live_url(engine, &tab, &post_state.url).await;
        runtime::recheck_read_grant(&live)?;
    }
    let path_to_write = target.clone();
    ferryx_foundation::blocking::run_blocking(move || {
        runtime::write_atomic_output_file(&path_to_write, &snapshot.bytes)
    })
    .await?;
    Ok(target.to_string_lossy().to_string())
}

async fn pdf_on_tab(
    manager: &BrowserManager,
    browser_id: &str,
    out_path: Option<&str>,
    format: Option<&str>,
    landscape: bool,
    print_background: bool,
) -> Result<(String, u64), IpcError> {
    let out_owned = out_path.map(str::to_string);
    let controller = runtime::ADMITTED_CONTROLLER
        .try_with(|id| id.to_string())
        .ok()
        .or_else(|| {
            runtime::ACT_FENCE
                .try_with(|fence| fence.controller.to_string())
                .ok()
        });
    let target = ferryx_foundation::blocking::run_blocking(move || {
        runtime::resolve_pdf_target_path(out_owned.as_deref(), controller.as_deref())
    })
    .await?;
    let state = manager.get_state(browser_id)?;
    runtime::recheck_read_grant(&state.url)?;
    let tab = state.webview_label;
    if !cef_engine::is_cef_tab(&tab) {
        return Err(
            BrowserError::AutomationUnsupported(AutomationLimit::SystemWebview).into(),
        );
    }
    if has_agent_controller() {
        let live = cef_backend::eval_isolated(&tab, "location.href")
            .await
            .ok()
            .and_then(|raw| parse_live_url(&raw))
            .unwrap_or_else(|| state.url.clone());
        runtime::recheck_read_grant(&live)?;
    }
    let bytes = cef_backend::print_to_pdf(&tab, format, landscape, print_background).await?;
    if has_agent_controller() {
        let post_state = manager.get_state(browser_id)?;
        let live = cef_backend::eval_isolated(&tab, "location.href")
            .await
            .ok()
            .and_then(|raw| parse_live_url(&raw))
            .unwrap_or_else(|| post_state.url.clone());
        runtime::recheck_read_grant(&live)?;
    }
    let len = bytes.len() as u64;
    let write_target = target.clone();
    ferryx_foundation::blocking::run_blocking(move || {
        runtime::write_atomic_output_file(&write_target, &bytes)
    })
    .await?;
    Ok((target.to_string_lossy().to_string(), len))
}

async fn emulate_media_on_tab(
    manager: &BrowserManager,
    browser_id: &str,
    media: Option<&str>,
    color_scheme: Option<&str>,
    reduced_motion: Option<&str>,
    reset: bool,
) -> Result<(), IpcError> {
    let state = manager.get_state(browser_id)?;
    let tab = state.webview_label;
    if !cef_engine::is_cef_tab(&tab) {
        return Err(
            BrowserError::AutomationUnsupported(AutomationLimit::SystemWebview).into(),
        );
    }
    with_lease_alias(&tab, browser_id, async {
        cdp_automation::emulate_media(&tab, media, color_scheme, reduced_motion, reset).await
    })
    .await?;
    Ok(())
}

async fn check_layout_on_tab(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: &str,
) -> Result<super::protocol::LayoutCheckReport, IpcError> {
    let state = manager.get_state(browser_id)?;
    let tab = state.webview_label;
    let raw = eval_isolated(engine, &tab, &observe::check_layout_script(true)).await?;
    let (live_url, mut report) = observe::parse_layout_check_with_url(&raw)?;
    runtime::recheck_read_grant(live_url.as_deref().unwrap_or(&state.url))?;
    for c in &mut report.overflowing_containers {
        c.selector = redact::redact_text(&c.selector).into_owned();
    }
    for s in &mut report.empty_svgs {
        s.selector = redact::redact_text(&s.selector).into_owned();
    }
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
async fn secret_fill_on_tab(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: &str,
    generation: u64,
    reference: Option<String>,
    secret_name: &str,
    mode: crate::browser_cli::SecretFillMode,
    postcondition: Option<BrowserWaitCondition>,
) -> Result<BrowserActOutcome, IpcError> {
    runtime::recheck_act(browser_id)?;
    let state = manager.get_state(browser_id)?;
    if state.profile_id.is_private() {
        return Err(IpcError::new(
            IpcErrorCode::Custom("BROWSER_CREDENTIAL_BLOCKED".into()),
            "secret fill is disabled on private tabs",
        ));
    }
    runtime::check_eval_blocks_secret(&state.url)?;
    let tab = state.webview_label;
    if !cef_engine::is_cef_tab(&tab) {
        return Err(
            BrowserError::AutomationUnsupported(AutomationLimit::SystemWebview).into(),
        );
    }
    if has_agent_controller() {
        let live = query_live_url(engine, &tab, &state.url).await;
        runtime::check_eval_blocks_secret(&live)?;
        runtime::recheck_origin_grant(&live, super::GrantScope::Interact, super::ToolId::Act)?;
    }
    let postcondition = postcondition
        .as_ref()
        .map(|condition| observe::postcondition_script(condition, true))
        .transpose()?;
    let expect = match reference.as_deref() {
        Some(r) => Some(manager.observed_ref(browser_id, generation, r)?),
        None => {
            manager.assert_automation_generation(browser_id, generation)?;
            None
        }
    };
    let controller = runtime::secret_controller_key()?;
    let secret = super::secrets::SECRET_STORE
        .resolve(&controller, secret_name)
        .ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::Custom("BROWSER_SECRET_NOT_FOUND".into()),
                format!("secret `{secret_name}` not found or expired"),
            )
        })?;
    let already = match &postcondition {
        Some((script, _)) => {
            let raw = eval_isolated(engine, &tab, script).await?;
            observe::parse_check(&raw)?
        }
        None => false,
    };
    with_lease_alias(&tab, browser_id, async {
        cef_backend::secret_fill(
            &tab,
            reference.as_deref(),
            expect.as_deref(),
            mode,
            secret.as_str(),
        )
        .await
    })
    .await?;
    let applied = match postcondition {
        Some(_) if already => None,
        Some((script, timeout_ms)) => Some(
            await_headless_postcondition(
                manager,
                engine,
                browser_id,
                &tab,
                &script,
                timeout_ms.map(Duration::from_millis),
            )
            .await?,
        ),
        None => None,
    };
    Ok(BrowserActOutcome {
        dispatched: true,
        applied,
    })
}

async fn console_on_tab(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: &str,
    errors_only: bool,
    clear: bool,
) -> Result<Vec<BrowserConsoleEntry>, IpcError> {
    let state = manager.get_state(browser_id)?;
    let tab = state.webview_label;
    if cef_engine::is_cef_tab(&tab) {
        cef_backend::arm_console(&tab).await?;
    }
    let script = guest::build_console_drain_script(clear, errors_only);
    let raw = eval_page(engine, &tab, &script).await?;
    let entries =
        guest::parse_console_drain_result(&raw).map_err(BrowserError::AutomationFailed)?;
    Ok(entries)
}

async fn network_list_on_tab(
    manager: &BrowserManager,
    browser_id: &str,
    limit: Option<u32>,
    clear: bool,
) -> Result<serde_json::Value, IpcError> {
    let state = manager.get_state(browser_id)?;
    let listing =
        cdp_automation::network_list(&state.webview_label, limit.map(|l| l as usize), clear)
            .await?;
    serde_json::to_value(listing)
        .map_err(|error| IpcError::new(IpcErrorCode::InternalError, error.to_string()))
}

async fn network_body_on_tab(
    manager: &BrowserManager,
    browser_id: &str,
    request_id: &str,
    max_bytes: Option<u32>,
) -> Result<serde_json::Value, IpcError> {
    let state = manager.get_state(browser_id)?;
    let body = cdp_automation::network_body(
        &state.webview_label,
        request_id,
        max_bytes.map(|m| m as usize),
    )
    .await?;
    serde_json::to_value(body)
        .map_err(|error| IpcError::new(IpcErrorCode::InternalError, error.to_string()))
}

async fn dialog_on_tab(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: &str,
    action: &str,
    prompt_text: Option<String>,
    policy: Option<String>,
) -> Result<BrowserCliResponse, IpcError> {
    let state = manager.get_state(browser_id)?;
    let tab = state.webview_label;
    match action {
        "accept" | "dismiss" => {
            if cef_engine::is_cef_tab(&tab) {
                cef_backend::arm_dialogs(&tab).await?;
            }
            let request = BrowserDialogHandleRequest {
                browser_id: browser_id.to_string(),
                action: action.to_string(),
                prompt_text,
            };
            let script =
                guest::build_dialog_handle_script(&request.action, request.prompt_text.as_deref());
            let result = eval_page(engine, &tab, &script).await?;
            let unquoted: String = serde_json::from_str(&result).unwrap_or(result);
            let parsed: serde_json::Value = serde_json::from_str(&unquoted).map_err(|error| {
                IpcError::new(
                    IpcErrorCode::InternalError,
                    format!("invalid dialog response from headless tab: {error}"),
                )
            })?;
            if let Some(err) = parsed.get("error").and_then(|v| v.as_str()) {
                if err == "no_active_dialog" {
                    return Err(IpcError::new(
                        IpcErrorCode::BrowserDialogNotFound,
                        "No active browser dialog to handle",
                    ));
                }
                return Err(IpcError::new(
                    IpcErrorCode::InternalError,
                    format!("dialog handling failed: {err}"),
                ));
            }
            if let Some(dialog_val) = parsed.get("dialog") {
                let entry: BrowserDialogEntry = serde_json::from_value(dialog_val.clone())
                    .map_err(|error| {
                        IpcError::new(
                            IpcErrorCode::InternalError,
                            format!("failed to parse handled dialog entry: {error}"),
                        )
                    })?;
                return Ok(BrowserCliResponse::DialogHandled { dialog: entry });
            }
            Err(IpcError::new(
                IpcErrorCode::BrowserDialogNotFound,
                "No active browser dialog to handle",
            ))
        }
        "list" => {
            let script = guest::build_dialog_drain_script();
            let result = eval_page(engine, &tab, &script).await?;
            let dialogs = guest::parse_dialog_drain_result(&result).map_err(|error| {
                IpcError::new(
                    IpcErrorCode::InternalError,
                    format!("failed to parse dialog history: {error}"),
                )
            })?;
            Ok(BrowserCliResponse::DialogEntries { dialogs })
        }
        "policy" => match policy {
            Some(policy) => {
                if cef_engine::is_cef_tab(&tab) {
                    cef_backend::set_dialog_policy(&tab, &policy).await?;
                } else {
                    let script = guest::build_dialog_policy_script(&policy);
                    eval_page(engine, &tab, &script).await?;
                }
                Ok(BrowserCliResponse::DialogPolicySet { policy })
            }
            None => Err(IpcError::new(
                IpcErrorCode::Custom(super::protocol::BROWSER_CLI_REQUEST_INVALID.into()),
                "dialog policy requires a policy value",
            )),
        },
        other => Err(IpcError::new(
            IpcErrorCode::Custom(super::protocol::BROWSER_CLI_REQUEST_INVALID.into()),
            format!("unknown dialog action `{other}`: expected accept, dismiss, list, or policy"),
        )),
    }
}

async fn download_on_tab(
    manager: &BrowserManager,
    browser_id: Option<String>,
    url: Option<String>,
    path: Option<String>,
    id: Option<String>,
    action: &str,
) -> Result<BrowserCliResponse, IpcError> {
    match action {
        "start" => match (browser_id, url, path) {
            (Some(browser_id), Some(url), Some(path)) => {
                let download_id = uuid::Uuid::new_v4().to_string();
                let request = BrowserDownloadRequest {
                    url: url.clone(),
                    file_path: path,
                    browser_id: Some(browser_id.clone()),
                    cookies: None,
                };
                let state = manager.get_state(&browser_id).map_err(|error| {
                    ipc_browser::with_download_registration(error.into(), &download_id)
                })?;
                let cookie_header = if cef_engine::is_cef_tab(&state.webview_label) {
                    let cookies = cef_backend::cookies(&state.webview_label, &[url])
                        .await
                        .map_err(|error| {
                            ipc_browser::with_download_registration(
                                IpcError::new(
                                    IpcErrorCode::BrowserDownloadFailed,
                                    format!("failed to read session cookies: {error}"),
                                ),
                                &download_id,
                            )
                        })?;
                    ipc_browser::cookie_header_from_cookies(&cookies)
                } else {
                    None
                };
                let record = ipc_browser::download_with_registration_signal(
                    &request,
                    cookie_header.as_deref(),
                    &download_id,
                )
                .await?;
                Ok(BrowserCliResponse::DownloadStarted { download: record })
            }
            _ => Err(IpcError::new(
                IpcErrorCode::Custom(super::protocol::BROWSER_CLI_REQUEST_INVALID.into()),
                "download start requires browserId, url, and path",
            )),
        },
        "list" => Ok(BrowserCliResponse::Downloads {
            downloads: download::list_downloads(),
        }),
        "cancel" => match id {
            Some(id) => {
                let cancelled = download::cancel_download(&id);
                Ok(BrowserCliResponse::DownloadCancelled { id, cancelled })
            }
            None => Err(IpcError::new(
                IpcErrorCode::Custom(super::protocol::BROWSER_CLI_REQUEST_INVALID.into()),
                "download cancel requires an id",
            )),
        },
        other => Err(IpcError::new(
            IpcErrorCode::Custom(super::protocol::BROWSER_CLI_REQUEST_INVALID.into()),
            format!("unknown download action `{other}`: expected start, list, or cancel"),
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn cookies_on_tab(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: &str,
    action: &str,
    name: Option<&str>,
    value: Option<&str>,
    domain: Option<&str>,
    path: Option<&str>,
) -> Result<Vec<BrowserCookieEntry>, IpcError> {
    let state = manager.get_state(browser_id)?;
    let tab = state.webview_label;
    let script = ipc_browser::build_cookie_script(action, name, value, domain, path)
        .map_err(|error| IpcError::new(IpcErrorCode::InvalidArgument, error))?;
    let reads = action.eq_ignore_ascii_case("get") || action.eq_ignore_ascii_case("list");
    if cef_engine::is_cef_tab(&tab) {
        if !reads {
            let name = name.unwrap_or_default();
            if action.eq_ignore_ascii_case("set") {
                let cookie = PersistedCookie {
                    name: name.to_string(),
                    value: value.unwrap_or_default().to_string(),
                    domain: domain.map(str::to_string),
                    path: path.map(str::to_string),
                    expires_unix: None,
                    secure: false,
                    http_only: false,
                    same_site: None,
                };
                cef_backend::set_cookie(&tab, &cookie, &state.url).await?;
            } else {
                cef_backend::delete_cookie(&tab, name, &state.url, domain, path).await?;
            }
        }
        let cookies = cef_backend::cookies(&tab, &[]).await?;
        return Ok(ipc_browser::filter_cookie_entries(
            action,
            name,
            ipc_browser::cookie_entries(&cookies),
        ));
    }
    let raw = eval_page(engine, &tab, &script).await?;
    Ok(ipc_browser::filter_cookie_entries(
        action,
        name,
        ipc_browser::parse_document_cookie(&raw),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn storage_on_tab(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: &str,
    kind: &str,
    action: &str,
    key: Option<&str>,
    value: Option<&str>,
    clear_all: bool,
    url: Option<&str>,
    domain: Option<&str>,
) -> Result<Option<String>, IpcError> {
    let state = manager.get_state(browser_id)?;
    let script = ipc_browser::build_storage_script_extended(
        kind, action, key, value, clear_all, url, domain,
    )
    .map_err(|error| IpcError::new(IpcErrorCode::InvalidArgument, error))?;
    let raw = eval_page(engine, &state.webview_label, &script).await?;
    Ok(ipc_browser::parse_storage_result(&raw))
}

async fn state_save_on_tab(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: &str,
    out_path: &str,
) -> Result<String, IpcError> {
    let state = manager.get_state(browser_id)?;
    let tab = state.webview_label;
    let cookies = if cef_engine::is_cef_tab(&tab) {
        cef_backend::cookies(&tab, &[])
            .await?
            .into_iter()
            .map(|c| PersistedCookie::from_cookie(&c))
            .collect()
    } else {
        Vec::new()
    };
    let raw = eval_page(engine, &tab, BROWSER_DUMP_STATE_SCRIPT).await?;
    let unquoted: String = serde_json::from_str(&raw).unwrap_or(raw);
    let dump: BrowserDumpResult = serde_json::from_str(&unquoted).map_err(|error| {
        IpcError::new(
            IpcErrorCode::ParseError,
            format!("failed to parse browser dump: {error}"),
        )
    })?;
    let persistent_state = BrowserPersistentState {
        version: 2,
        browser_id: browser_id.to_string(),
        url: state.url,
        cookies,
        local_storage: dump.local_storage,
        session_storage: dump.session_storage,
    };
    let json_bytes = serde_json::to_vec_pretty(&persistent_state).map_err(|error| {
        IpcError::new(
            IpcErrorCode::InternalError,
            format!("failed to serialize persistent state: {error}"),
        )
    })?;
    let path = PathBuf::from(out_path);
    ferryx_foundation::blocking::run_blocking(move || {
        ipc_browser::write_browser_state_file(&path, &json_bytes)
    })
    .await?;
    Ok(out_path.to_string())
}

async fn state_load_on_tab(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: &str,
    in_path: &str,
) -> Result<(), IpcError> {
    let state = manager.get_state(browser_id)?;
    let tab = state.webview_label;
    let in_path_buf = PathBuf::from(in_path);
    let content = ferryx_foundation::blocking::run_blocking(move || {
        std::fs::read_to_string(&in_path_buf).map_err(|error| {
            IpcError::new(
                IpcErrorCode::InvalidArgument,
                format!(
                    "failed to read state file '{}': {error}",
                    in_path_buf.display()
                ),
            )
        })
    })
    .await?;
    let persistent_state: BrowserPersistentState =
        serde_json::from_str(&content).map_err(|error| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("invalid browser state JSON in '{in_path}': {error}"),
            )
        })?;
    let _ = ipc_browser::prepare_restored_cookies(&persistent_state)?;
    let has_storage =
        !persistent_state.local_storage.is_empty() || !persistent_state.session_storage.is_empty();
    if has_storage && !ipc_browser::same_web_origin(&state.url, &persistent_state.url) {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!(
                "browser state was saved on '{}' but the tab shows '{}'; open the saved origin before loading it",
                persistent_state.url, state.url
            ),
        ));
    }
    if cef_engine::is_cef_tab(&tab) {
        cef_backend::set_cookies(&tab, &persistent_state.cookies, &persistent_state.url).await?;
    }
    let mut script_parts = vec!["(() => {".to_string()];
    for (k, v) in &persistent_state.local_storage {
        let k_json = serde_json::to_string(k).unwrap_or_default();
        let v_json = serde_json::to_string(v).unwrap_or_default();
        script_parts.push(format!("localStorage.setItem({k_json}, {v_json});"));
    }
    for (k, v) in &persistent_state.session_storage {
        let k_json = serde_json::to_string(k).unwrap_or_default();
        let v_json = serde_json::to_string(v).unwrap_or_default();
        script_parts.push(format!("sessionStorage.setItem({k_json}, {v_json});"));
    }
    script_parts.push("return true;".to_string());
    script_parts.push("})()".to_string());
    let _ = eval_page(engine, &tab, &script_parts.join("\n")).await?;
    Ok(())
}

async fn viewport_set_on_tab(
    manager: &BrowserManager,
    browser_id: &str,
    viewport: &ViewportOverride,
) -> Result<(), IpcError> {
    let state = manager.get_state(browser_id)?;
    let tab = state.webview_label;
    with_lease_alias(&tab, browser_id, async {
        cdp_automation::viewport_set(&tab, viewport).await?;
        Ok(())
    })
    .await
}

async fn viewport_reset_on_tab(manager: &BrowserManager, browser_id: &str) -> Result<(), IpcError> {
    let state = manager.get_state(browser_id)?;
    let tab = state.webview_label;
    with_lease_alias(&tab, browser_id, async {
        cdp_automation::viewport_reset(&tab).await?;
        Ok(())
    })
    .await
}

async fn upload_on_tab(
    manager: &BrowserManager,
    browser_id: &str,
    generation: u64,
    reference: &str,
    raw_path: &str,
) -> Result<(String, u64, String), IpcError> {
    let state = manager.get_state(browser_id)?;
    let tab = state.webview_label;
    let expect = manager.observed_ref(browser_id, generation, reference)?;
    let bid = browser_id.to_string();
    let path_owned = raw_path.to_string();
    let staged = ferryx_foundation::blocking::run_blocking(move || {
        Ok(runtime::stage_upload_blocking(&bid, &path_owned))
    })
    .await
    .map_err(|error| BrowserError::AutomationFailed(error.message))??;
    let byte_len = staged.bytes.len() as u64;
    let staged_str = staged.staged_path.to_string_lossy().to_string();
    let upload_result = with_lease_alias(&tab, browser_id, async {
        cef_backend::upload_file(&tab, reference, &expect, &staged_str).await
    })
    .await;
    if let Err(error) = upload_result {
        let _ = tokio::fs::remove_file(&staged.staged_path).await;
        return Err(error.into());
    }
    Ok((staged.file_name, byte_len, staged.sha256))
}

async fn highlight_on_tab(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    browser_id: &str,
    selector: &str,
    duration_ms: u64,
) -> Result<picker::BrowserHighlightResult, IpcError> {
    if selector.trim().is_empty() {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "selector cannot be empty",
        ));
    }
    let state = manager.get_state(browser_id)?;
    let script = picker::browser_highlight_script(selector, duration_ms)?;
    let raw = eval_page(engine, &state.webview_label, &script).await?;
    picker::parse_browser_highlight_callback(&raw, selector)
}

// ---------------------------------------------------------------------------------------------
// Unified remote command executor for HeadlessBrowserBackend (replaces private scripts)
// ---------------------------------------------------------------------------------------------

/// Executes a framed remote command against a headless tab using the unified `observe.js` +
/// `cef_backend` / `cdp_automation` path instead of maintaining a separate private script path.
pub(crate) async fn execute_headless_remote_command(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    ctx: BrowserCommandContext,
) -> Result<BrowserCommandResult, RemoteBrowserError> {
    let browser_id = ctx.browser_id.as_str();
    let state = manager
        .get_state(browser_id)
        .map_err(|error| ipc_to_remote(error.into()))?;
    let tab = state.webview_label.clone();
    let params = || {
        ctx.params.as_ref().ok_or_else(|| {
            RemoteBrowserError::InvalidRequest(format!("{} requires params", ctx.command))
        })
    };
    let done =
        |value: Option<serde_json::Value>| -> Result<BrowserCommandResult, RemoteBrowserError> {
            Ok(BrowserCommandResult {
                success: true,
                value,
            })
        };
    let on_engine =
        |call: Box<dyn FnOnce(&dyn HeadlessEngine) -> Result<(), RemoteBrowserError> + Send>| {
            let engine = Arc::clone(engine);
            async move {
                ferryx_foundation::blocking::run_blocking(move || Ok(call(engine.as_ref())))
                    .await
                    .unwrap_or_else(|error| Err(RemoteBrowserError::ExecutionFailed(error.message)))
            }
        };

    match ctx.command.as_str() {
        "navigate" => {
            let url = params()?
                .get("url")
                .and_then(|url| url.as_str())
                .ok_or_else(|| RemoteBrowserError::InvalidRequest("missing url param".into()))?;
            let url = manager
                .update_url_with_context(browser_id, url, BrowserSecurityContext::Remote)
                .map_err(|error| ipc_to_remote(error.into()))?;
            let target = tab.clone();
            on_engine(Box::new(move |engine| engine.navigate(&target, &url))).await?;
            let state = manager
                .get_state(browser_id)
                .map_err(|error| ipc_to_remote(error.into()))?;
            done(Some(serde_json::json!({
                "browserId": state.browser_id,
                "url": state.url,
                "generation": state.generation.to_string(),
            })))
        }
        "back" | "forward" => {
            let forward = ctx.command == "forward";
            manager
                .begin_history_navigation(browser_id, forward)
                .map_err(|error| ipc_to_remote(error.into()))?;
            let target = tab.clone();
            on_engine(Box::new(move |engine| engine.history(&target, forward))).await?;
            done(None)
        }
        "reload" => {
            manager
                .begin_reload(browser_id)
                .map_err(|error| ipc_to_remote(error.into()))?;
            let target = tab.clone();
            on_engine(Box::new(move |engine| engine.reload(&target))).await?;
            done(None)
        }
        "snapshot" => {
            let is_text = ctx
                .params
                .as_ref()
                .and_then(|p| p.get("mode"))
                .and_then(|m| m.as_str())
                == Some("text");
            if is_text {
                let max_chars = ctx
                    .params
                    .as_ref()
                    .and_then(|p| p.get("maxChars"))
                    .and_then(serde_json::Value::as_u64)
                    .map(|chars| u32::try_from(chars).unwrap_or(u32::MAX));
                let response = observe_text(manager, engine, browser_id.to_string(), max_chars)
                    .await
                    .map_err(ipc_to_remote)?;
                let value = serde_json::to_value(&response)
                    .map_err(|error| RemoteBrowserError::ExecutionFailed(error.to_string()))?;
                return done(Some(value));
            }
            let snapshot = observe_elements(manager, engine, browser_id)
                .await
                .map_err(ipc_to_remote)?;
            // Record the observed elements into the remote snapshot table too so remote callers
            // acting with `{ reference, snapshotId, mapRevision }` resolve the exact fingerprint
            // through the unified `observe.js` ref path.
            let targets: Vec<BrowserAutomationTarget> = snapshot
                .elements
                .iter()
                .map(|element| BrowserAutomationTarget {
                    reference: element.reference.clone(),
                    selector: format!("{}\n{}\n{}", element.tag_name, element.role, element.name),
                })
                .collect();
            let (snapshot_id, map_revision) = manager
                .record_remote_snapshot(browser_id, snapshot.generation, targets)
                .map_err(|error| ipc_to_remote(error.into()))?;
            let elements_catalogue: Vec<serde_json::Value> = snapshot
                .elements
                .iter()
                .map(|element| {
                    serde_json::json!({
                        "ref": element.reference,
                        "role": element.role,
                        "name": element.name,
                        "tagName": element.tag_name,
                    })
                })
                .collect();
            done(Some(serde_json::json!({
                "snapshotId": snapshot_id,
                "mapRevision": map_revision,
                "mapRevisionString": map_revision.to_string(),
                "documentGeneration": snapshot.generation.to_string(),
                "elementsCount": elements_catalogue.len(),
                "elements": elements_catalogue,
            })))
        }
        "click" => {
            let p = params()?;
            let (_, _, current_vp_rev) = manager.get_geometry(browser_id).unwrap_or((None, 1.0, 1));
            if let Some(expected_vp) = crate::browser_input::expected_viewport_revision(p)? {
                if expected_vp != current_vp_rev {
                    return Err(RemoteBrowserError::StaleFrame(
                        "viewport revision changed since frame capture".into(),
                    ));
                }
            }
            let maybe_ref = p
                .get("reference")
                .or_else(|| p.get("ref"))
                .and_then(|v| v.as_str());
            if let Some(reference) = maybe_ref {
                let expect =
                    resolve_remote_ref_expect(manager, browser_id, state.generation, p, reference)?;
                let action = BrowserAutomationAction::Click {
                    reference: reference.to_string(),
                };
                run_headless_element_action(engine, &tab, browser_id, &action, &expect)
                    .await
                    .map_err(ipc_to_remote)?;
                return done(Some(serde_json::json!({ "clicked": true })));
            }
            if let Some((px, py)) = resolve_click_point(manager, browser_id, p)? {
                if cef_engine::is_cef_tab(&tab) {
                    with_lease_alias(&tab, browser_id, cef_backend::click_point(&tab, px, py, 1))
                        .await
                        .map_err(|error| ipc_to_remote(error.into()))?;
                } else {
                    // Test fake engine without CEF: check point click script fallback only on mock.
                    let script = remote_input::build_point_click_script(px, py);
                    let raw = eval_page(engine, &tab, &script)
                        .await
                        .map_err(|error| ipc_to_remote(error.into()))?;
                    remote_input::decode_point_click_result(&raw)
                        .map_err(crate::browser_input::point_click_decode_error_to_remote)?;
                }
                return done(Some(serde_json::json!({ "clicked": true })));
            }
            if let Some(selector) = p.get("selector").and_then(|v| v.as_str()) {
                let sel_json = serde_json::to_string(selector).unwrap_or_default();
                let script = remote_input::build_selector_click_script(&sel_json);
                let raw = eval_page(engine, &tab, &script)
                    .await
                    .map_err(|error| ipc_to_remote(error.into()))?;
                remote_input::decode_point_click_result(&raw)
                    .map_err(crate::browser_input::point_click_decode_error_to_remote)?;
                return done(Some(serde_json::json!({ "clicked": true })));
            }
            Err(RemoteBrowserError::TargetNotFound(
                "missing click target".into(),
            ))
        }
        "fill" => {
            let p = params()?;
            let value = p
                .get("value")
                .or_else(|| p.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let raw_ref = p
                .get("reference")
                .or_else(|| p.get("ref"))
                .and_then(|v| v.as_str())
                .filter(|r| *r != "active");
            if let Some(reference) = raw_ref {
                let expect =
                    resolve_remote_ref_expect(manager, browser_id, state.generation, p, reference)?;
                let action = BrowserAutomationAction::Fill {
                    reference: reference.to_string(),
                    value: value.to_string(),
                };
                run_headless_element_action(engine, &tab, browser_id, &action, &expect)
                    .await
                    .map_err(ipc_to_remote)?;
                return done(Some(serde_json::json!({ "filled": true })));
            }
            // Active-element fill goes through the unified trusted Type path (with password-field check).
            let action = BrowserAutomationAction::Type {
                reference: None,
                text: value.to_string(),
            };
            run_headless_untargeted_action(
                manager,
                engine,
                &tab,
                browser_id,
                state.generation,
                action,
            )
            .await
            .map_err(ipc_to_remote)?;
            done(Some(serde_json::json!({ "filled": true })))
        }
        "keypress" => {
            let p = params()?;
            let key = p
                .get("key")
                .and_then(|v| v.as_str())
                .ok_or_else(|| RemoteBrowserError::InvalidRequest("missing key param".into()))?;
            let action = BrowserAutomationAction::Keypress {
                key: key.to_string(),
            };
            run_headless_untargeted_action(
                manager,
                engine,
                &tab,
                browser_id,
                state.generation,
                action,
            )
            .await
            .map_err(ipc_to_remote)?;
            done(Some(serde_json::json!({ "dispatched": true })))
        }
        "insertText" => {
            let p = params()?;
            let text = p
                .get("text")
                .or_else(|| p.get("value"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| RemoteBrowserError::InvalidRequest("missing text param".into()))?;
            let action = BrowserAutomationAction::Type {
                reference: None,
                text: text.to_string(),
            };
            run_headless_untargeted_action(
                manager,
                engine,
                &tab,
                browser_id,
                state.generation,
                action,
            )
            .await
            .map_err(ipc_to_remote)?;
            done(Some(serde_json::json!({ "dispatched": true })))
        }
        "scroll" => {
            let p = params()?;
            let dx = p
                .get("deltaX")
                .or_else(|| p.get("x"))
                .and_then(|v| v.as_i64())
                .map(|v| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
            let dy = p
                .get("deltaY")
                .or_else(|| p.get("y"))
                .and_then(|v| v.as_i64())
                .map(|v| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
            let action = BrowserAutomationAction::Scroll {
                reference: None,
                x: dx.map(i64::from),
                y: dy.map(i64::from),
            };
            run_headless_untargeted_action(
                manager,
                engine,
                &tab,
                browser_id,
                state.generation,
                action,
            )
            .await
            .map_err(ipc_to_remote)?;
            done(Some(serde_json::json!({ "dispatched": true })))
        }
        "eval" => {
            let p = params()?;
            let script = p.get("script").and_then(|v| v.as_str()).ok_or_else(|| {
                RemoteBrowserError::InvalidRequest("missing script in eval".into())
            })?;
            let (eval_res, truncated) = eval_on_tab(manager, engine, browser_id, script)
                .await
                .map_err(ipc_to_remote)?;
            done(Some(serde_json::json!({
                "result": eval_res,
                "truncated": truncated,
            })))
        }
        "wait" => {
            let p = params()?;
            let (condition, timeout) = crate::remote::browser_backend::normalize_wait_params(p)?;
            wait_on_tab(manager, engine, browser_id, &condition, timeout)
                .await
                .map_err(ipc_to_remote)?;
            done(None)
        }
        "highlight" => {
            let p = params()?;
            let selector = p.get("selector").and_then(|v| v.as_str()).ok_or_else(|| {
                RemoteBrowserError::InvalidRequest("missing selector in highlight".into())
            })?;
            let res = highlight_on_tab(manager, engine, browser_id, selector, 2000)
                .await
                .map_err(ipc_to_remote)?;
            done(Some(serde_json::to_value(&res).unwrap_or_default()))
        }
        "getState" => {
            let (_, _, vp_rev) = manager.get_geometry(browser_id).unwrap_or((None, 1.0, 1));
            done(Some(serde_json::json!({
                "browserId": state.browser_id,
                "url": state.url,
                "title": state.title,
                "generation": state.generation.to_string(),
                "viewportRevision": vp_rev.to_string(),
                "loading": state.loading,
                "visible": state.visible,
            })))
        }
        other => Err(RemoteBrowserError::InvalidRequest(format!(
            "'{other}' is not available on a headless tab"
        ))),
    }
}

fn resolve_remote_ref_expect(
    manager: &BrowserManager,
    browser_id: &str,
    generation: u64,
    p: &serde_json::Value,
    reference: &str,
) -> Result<String, RemoteBrowserError> {
    if let (Some(snap_id), Some(map_rev)) = (
        p.get("snapshotId")
            .or_else(|| p.get("snapshot_id"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty()),
        p.get("mapRevision")
            .or_else(|| p.get("map_revision"))
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
            }),
    ) {
        return manager
            .verify_remote_target(browser_id, snap_id, map_rev, reference)
            .map_err(|error| {
                RemoteBrowserError::TargetNotFound(format!("target resolution failed: {error}"))
            });
    }
    manager
        .observed_ref(browser_id, generation, reference)
        .map_err(|error| ipc_to_remote(error.into()))
}

fn resolve_click_point(
    manager: &BrowserManager,
    browser_id: &str,
    p: &serde_json::Value,
) -> Result<Option<(f64, f64)>, RemoteBrowserError> {
    if let (Some(px), Some(py)) = (
        p.get("x").and_then(|n| n.as_f64()),
        p.get("y").and_then(|n| n.as_f64()),
    ) {
        return Ok(Some((px, py)));
    }
    if let (Some(u), Some(v)) = (
        p.get("u").and_then(|n| n.as_f64()),
        p.get("v").and_then(|n| n.as_f64()),
    ) {
        let rect = if let Some(c) = p.get("captureRect") {
            LogicalRect {
                x: c.get("x").and_then(|n| n.as_f64()).unwrap_or(0.0),
                y: c.get("y").and_then(|n| n.as_f64()).unwrap_or(0.0),
                width: c.get("width").and_then(|n| n.as_f64()).unwrap_or(1024.0),
                height: c.get("height").and_then(|n| n.as_f64()).unwrap_or(768.0),
            }
        } else {
            let (bounds, _, _) = manager.get_geometry(browser_id).unwrap_or((None, 1.0, 1));
            bounds.unwrap_or(LogicalRect {
                x: 0.0,
                y: 0.0,
                width: 1024.0,
                height: 768.0,
            })
        };
        let pt = remote_input::map_point_mainframe(u, v, &rect, false, false, false)
            .map_err(|error| RemoteBrowserError::InvalidRequest(error.to_string()))?;
        return Ok(Some((pt.x, pt.y)));
    }
    Ok(None)
}

async fn run_headless_element_action(
    engine: &Arc<dyn HeadlessEngine>,
    tab: &str,
    browser_id: &str,
    action: &BrowserAutomationAction,
    expect: &str,
) -> Result<(), IpcError> {
    with_lease_alias(tab, browser_id, async {
        if cef_engine::is_cef_tab(tab) {
            cef_backend::act_element(tab, action, expect).await?;
        } else {
            let script = observe::act_script(action, expect, true).ok_or_else(|| {
                BrowserError::AutomationFailed("the action addresses no element".into())
            })?;
            let raw = eval_isolated(engine, tab, &script).await?;
            observe::parse_act(&raw)?;
        }
        Ok(())
    })
    .await
}

async fn run_headless_untargeted_action(
    manager: &BrowserManager,
    engine: &Arc<dyn HeadlessEngine>,
    _tab: &str,
    browser_id: &str,
    generation: u64,
    action: BrowserAutomationAction,
) -> Result<(), IpcError> {
    let request = BrowserAutomationRequest {
        browser_id: browser_id.to_string(),
        generation,
        action,
        postcondition: None,
    };
    let _ = act_on_tab(manager, engine, request).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::agent::fake_cdp::{evaluated, op_of, world, Reply};
    use crate::browser::agent::host::NoEngineBrowserAgentHost;
    use crate::browser::agent::protocol::{
        ApprovalResolution, ControllerId, BROWSER_CONTROLLER_PAIRING_REQUIRED,
        BROWSER_ENGINE_NOT_IN_BUILD,
    };
    use crate::browser::agent::runtime::{
        admit_cli, with_settings_for_test, with_state_for_test, Admission, ACT_FENCE,
        ADMITTED_CONTROLLER,
    };
    use crate::browser::agent::GrantScope;
    use crate::browser::engine_install::InstallError;
    use crate::browser_cli::{BrowserNativeInputAction, ControllerAuth};
    use crate::remote::browser_backend::BoxFuture;
    use crate::remote::headless_browser_backend::{HeadlessFrame, TabEvents};
    use ferryx_browser_engine_protocol::{Command as EngineCommand, Event as EngineEvent};
    use parking_lot::Mutex;
    use serde_json::{json, Value};

    const TEST_SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";

    fn valid_png_bytes(width: u32, height: u32) -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&width.to_be_bytes());
        png.extend_from_slice(&height.to_be_bytes());
        png
    }

    type Responder = Arc<dyn Fn(Option<&str>, &str, &Value) -> Reply + Send + Sync>;

    /// A [`HeadlessEngine`] that wires each opened tab into `cef_engine::fake` so the real
    /// `cef_backend` and `cdp_automation` paths execute without spawning Chromium or Tauri.
    struct FakeCdpHeadlessEngine {
        prefix: String,
        responder: Responder,
        calls: Arc<Mutex<Vec<(String, Value)>>>,
        profiles: Mutex<Vec<(String, String)>>,
    }

    impl FakeCdpHeadlessEngine {
        fn new(
            prefix: &str,
            responder: impl Fn(Option<&str>, &str, &Value) -> Reply + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                prefix: prefix.to_string(),
                responder: Arc::new(responder),
                calls: Arc::new(Mutex::new(Vec::new())),
                profiles: Mutex::new(Vec::new()),
            })
        }

        fn methods(&self) -> Vec<String> {
            self.calls
                .lock()
                .iter()
                .map(|(method, _)| method.clone())
                .collect()
        }
    }

    impl Drop for FakeCdpHeadlessEngine {
        fn drop(&mut self) {
            for (profile, tab) in self.profiles.lock().drain(..) {
                cef_engine::fake::remove(&profile);
                cef_backend::forget(&tab);
            }
        }
    }

    impl HeadlessEngine for FakeCdpHeadlessEngine {
        fn readiness(&self) -> Result<(), RemoteBrowserError> {
            Ok(())
        }

        fn open(
            &self,
            tab: &str,
            _url: &str,
            _viewport: (u32, u32),
            _events: TabEvents,
        ) -> Result<(), RemoteBrowserError> {
            let profile = format!("daemon-host-test-{}-{tab}", self.prefix);
            let responder = Arc::clone(&self.responder);
            let calls = Arc::clone(&self.calls);
            cef_engine::fake::install(
                &profile,
                &[tab],
                Arc::new(move |line: &str| {
                    let (tab, id, session, method, params) = match EngineCommand::parse(line) {
                        Some(EngineCommand::Devtools {
                            tab,
                            id,
                            method,
                            params,
                        }) => (tab, id, None, method, params),
                        Some(EngineCommand::SessionDevtools {
                            tab,
                            id,
                            session,
                            method,
                            params,
                        }) => (tab, id, Some(session), method, params),
                        _ => return Some(Vec::new()),
                    };
                    let params: Value = serde_json::from_str(&params).expect("CDP params are JSON");
                    calls.lock().push((method.clone(), params.clone()));
                    let mut lines = Vec::new();
                    let mut reply = responder(session.as_deref(), &method, &params);
                    while let Reply::Events(events, next) = reply {
                        for (session, method, params) in events {
                            lines.push(
                                EngineEvent::DevtoolsEvent {
                                    tab: tab.clone(),
                                    session,
                                    method,
                                    params: params.to_string(),
                                }
                                .to_line(),
                            );
                        }
                        reply = *next;
                    }
                    let (ok, result) = match reply {
                        Reply::Ok(result) => (true, result.to_string()),
                        Reply::Fail(message) => (
                            false,
                            json!({ "code": -32000, "message": message }).to_string(),
                        ),
                        Reply::Raw(text) => (true, text.to_string()),
                        Reply::Silent => return Some(lines),
                        Reply::Exit => return None,
                        Reply::Events(..) => unreachable!(),
                    };
                    lines.push(
                        EngineEvent::Devtools {
                            tab,
                            id,
                            ok,
                            result,
                        }
                        .to_line(),
                    );
                    Some(lines)
                }),
            );
            // Headless tabs paint off-screen with visible=true.
            assert!(cef_engine::set_visible(tab, true));
            self.profiles.lock().push((profile, tab.to_string()));
            Ok(())
        }

        fn close(&self, tab: &str) {
            let mut profiles = self.profiles.lock();
            if let Some(pos) = profiles.iter().position(|(_, t)| t == tab) {
                let (profile, tab) = profiles.remove(pos);
                cef_engine::fake::remove(&profile);
                cef_backend::forget(&tab);
            }
        }

        fn navigate(&self, _tab: &str, _url: &str) -> Result<(), RemoteBrowserError> {
            Ok(())
        }

        fn history(&self, _tab: &str, _forward: bool) -> Result<(), RemoteBrowserError> {
            Ok(())
        }

        fn reload(&self, _tab: &str) -> Result<(), RemoteBrowserError> {
            Ok(())
        }

        fn frame(&self, _tab: &str) -> Option<HeadlessFrame> {
            None
        }

        fn evaluate<'a>(
            &'a self,
            tab: &'a str,
            script: &'a str,
        ) -> BoxFuture<'a, Result<String, RemoteBrowserError>> {
            Box::pin(async move {
                cef_backend::eval(tab, script)
                    .await
                    .map_err(|error| ipc_to_remote(error.into()))
            })
        }

        fn fill(&self, _tab: &str, _script: String) -> Result<(), RemoteBrowserError> {
            Ok(())
        }

        fn evaluate_isolated<'a>(
            &'a self,
            tab: &'a str,
            script: &'a str,
        ) -> BoxFuture<'a, Result<String, RemoteBrowserError>> {
            Box::pin(async move {
                cef_backend::eval_isolated(tab, script)
                    .await
                    .map_err(|error| ipc_to_remote(error.into()))
            })
        }

        fn install(
            &self,
            _on_progress: Box<dyn FnMut(u64, u64) + Send>,
        ) -> BoxFuture<'_, Result<(), InstallError>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn full_cdp_responder() -> impl Fn(Option<&str>, &str, &Value) -> Reply + Send + Sync + 'static
    {
        use base64::Engine as _;
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(valid_png_bytes(64, 48));
        move |_session, method, params| {
            if let Some(reply) = world(method, 7) {
                return reply;
            }
            match method {
                "Page.addScriptToEvaluateOnNewDocument" => {
                    Reply::Ok(json!({ "identifier": "script-1" }))
                }
                "Page.removeScriptToEvaluateOnNewDocument" => Reply::Ok(json!({})),
                "Page.captureScreenshot" => Reply::Ok(json!({ "data": png_b64 })),
                "Input.dispatchMouseEvent"
                | "Input.dispatchKeyEvent"
                | "Input.insertText"
                | "Emulation.setDeviceMetricsOverride"
                | "Emulation.setTouchEmulationEnabled"
                | "Emulation.setUserAgentOverride"
                | "Emulation.clearDeviceMetricsOverride" => Reply::Ok(json!({})),
                "Network.enable" => Reply::Events(
                    vec![
                        (
                            None,
                            "Network.requestWillBeSent".into(),
                            json!({
                                "requestId": "req-1",
                                "request": { "url": "https://daemon.test/api", "method": "GET", "headers": {} },
                                "type": "Fetch",
                                "wallTime": 1700000000.0,
                                "timestamp": 1.0,
                            }),
                        ),
                        (
                            None,
                            "Network.responseReceived".into(),
                            json!({
                                "requestId": "req-1",
                                "response": { "status": 200, "mimeType": "application/json", "headers": {} },
                                "type": "Fetch",
                            }),
                        ),
                        (
                            None,
                            "Network.loadingFinished".into(),
                            json!({ "requestId": "req-1", "timestamp": 1.1, "encodedDataLength": 14.0 }),
                        ),
                    ],
                    Box::new(Reply::Ok(json!({}))),
                ),
                "Network.getResponseBody" => {
                    Reply::Ok(json!({ "body": r#"{"hello":"ok"}"#, "base64Encoded": false }))
                }
                "Network.getCookies" => Reply::Ok(json!({
                    "cookies": [{
                        "name": "session",
                        "value": "abc",
                        "domain": "daemon.test",
                        "path": "/",
                        "secure": true,
                        "httpOnly": true,
                    }]
                })),
                "Network.setCookie" => Reply::Ok(json!({ "success": true })),
                "Network.deleteCookies" => Reply::Ok(json!({})),
                "Runtime.evaluate" => {
                    let expr = params["expression"].as_str().unwrap_or_default();
                    if expr.contains(r#""op":"read""#) {
                        return evaluated(json!({
                            "ok": true,
                            "url": "https://daemon.test/page",
                            "title": "Daemon Page",
                            "content": "Extracted headless article text",
                            "truncated": false,
                            "byline": null,
                            "distilled": true,
                            "note": null,
                        }));
                    }
                    if expr.contains(r#""mode":"text""#) {
                        return evaluated(json!({
                            "ok": true,
                            "url": "https://daemon.test/page",
                            "title": "Daemon Page",
                            "elements": [{
                                "reference": "d1.1",
                                "role": "button",
                                "name": "Submit",
                                "tagName": "button",
                            }],
                            "text": "[d1.1] button \"Submit\"\nHello headless",
                            "truncated": false,
                            "frames": [],
                        }));
                    }
                    match op_of(params) {
                        "observe" => evaluated(json!({
                            "ok": true,
                            "url": "https://daemon.test/page",
                            "title": "Daemon Page",
                            "elements": [{
                                "reference": "d1.1",
                                "role": "button",
                                "name": "Submit",
                                "tagName": "button",
                            }],
                            "truncated": false,
                            "frames": [],
                        })),
                        "point" => {
                            evaluated(json!({ "ok": true, "point": { "x": 20.0, "y": 15.0 } }))
                        }
                        "act" => evaluated(json!({ "ok": true })),
                        _ => {
                            if expr.contains("__FERRYX_BROWSER_CONSOLE__") {
                                return Reply::Ok(json!({
                                    "result": {
                                        "type": "string",
                                        "value": r#"[{"level":"log","text":"headless hi","atMs":10}]"#
                                    }
                                }));
                            }
                            if expr.contains("__FERRYX_BROWSER_DIALOGS__")
                                && !expr.contains("__FERRYX_DIALOG_STATE__")
                            {
                                return Reply::Ok(json!({
                                    "result": {
                                        "type": "string",
                                        "value": r#"[{"id":"dlg-1","type":"alert","message":"hi","defaultValue":null,"atMs":1,"handled":true,"action":"accept","result":"ok"}]"#
                                    }
                                }));
                            }
                            if expr.contains("__FERRYX_DIALOG_STATE__")
                                && expr.contains("no_active_dialog")
                            {
                                return Reply::Ok(json!({
                                    "result": {
                                        "type": "string",
                                        "value": r#"{"dialog":{"id":"dlg-1","type":"alert","message":"hi","defaultValue":null,"atMs":1,"handled":true,"action":"accept","result":"ok"}}"#
                                    }
                                }));
                            }
                            if expr.contains("document.readyState") {
                                return Reply::Ok(
                                    json!({ "result": { "type": "boolean", "value": true } }),
                                );
                            }
                            if expr.contains("localStorage") {
                                return Reply::Ok(
                                    json!({ "result": { "type": "string", "value": "stored-val" } }),
                                );
                            }
                            if expr == "1 + 1" {
                                return Reply::Ok(
                                    json!({ "result": { "type": "number", "value": 2 } }),
                                );
                            }
                            Reply::Ok(json!({ "result": { "type": "string", "value": "ok" } }))
                        }
                    }
                }
                _ => Reply::Ok(json!({})),
            }
        }
    }

    #[tokio::test]
    async fn daemon_host_routes_all_sixteen_ops_through_cdp_without_tauri_app_handle() {
        let engine = FakeCdpHeadlessEngine::new("all16", full_cdp_responder());
        let headless = HeadlessBrowserBackend::new(engine.clone());
        let host = DaemonBrowserAgentHost::new(headless, None, None);

        // 1. list (empty initially)
        let BrowserCliResponse::List { sessions } = host.run_tool(BrowserCliRequest::List).await
        else {
            panic!("expected List");
        };
        assert!(sessions.is_empty());

        // 2. open
        let BrowserCliResponse::Opened { browser, adoption } = host
            .run_tool(BrowserCliRequest::Open {
                url: "https://daemon.test/page".into(),
                workspace_id: None,
                worktree_path: None,
                profile: None,
                incognito: false,
            })
            .await
        else {
            panic!("expected Opened");
        };
        let browser_id = browser.browser_id.clone();
        assert_eq!(
            adoption.reason.as_deref(),
            Some(ADOPTION_REASON_HEADLESS_DAEMON)
        );
        assert!(host.resolve_tab(&browser_id).is_some());

        // list (now shows the opened tab)
        let BrowserCliResponse::List { sessions } = host.run_tool(BrowserCliRequest::List).await
        else {
            panic!("expected List");
        };
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].browser_id, browser_id);

        // 3. observe (elements)
        let BrowserCliResponse::Snapshot { snapshot } = host
            .run_tool(BrowserCliRequest::Snapshot {
                browser_id: browser_id.clone(),
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            })
            .await
        else {
            panic!("expected Snapshot");
        };
        assert!(snapshot.isolated);
        assert_eq!(snapshot.elements.len(), 1);
        assert_eq!(snapshot.elements[0].reference, "d1.1");

        // 4. observe (text)
        let BrowserCliResponse::SnapshotText { text, .. } = host
            .run_tool(BrowserCliRequest::SnapshotText {
                browser_id: browser_id.clone(),
                max_chars: Some(2000),
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            })
            .await
        else {
            panic!("expected SnapshotText");
        };
        assert!(text.contains("Hello headless"), "{text}");

        // 5. act (element click via trusted CDP mouse input)
        let BrowserCliResponse::Acted { outcome } = host
            .run_tool(BrowserCliRequest::Act {
                request: BrowserAutomationRequest {
                    browser_id: browser_id.clone(),
                    generation: snapshot.generation,
                    action: BrowserAutomationAction::Click {
                        reference: "d1.1".into(),
                    },
                    postcondition: None,
                },
            })
            .await
        else {
            panic!("expected Acted");
        };
        assert!(outcome.dispatched);
        assert!(engine
            .methods()
            .iter()
            .any(|m| m == "Input.dispatchMouseEvent"));

        // 6. wait
        assert_eq!(
            host.run_tool(BrowserCliRequest::Wait {
                browser_id: browser_id.clone(),
                condition: BrowserWaitCondition::LoadState {
                    state: "complete".into(),
                },
            })
            .await,
            BrowserCliResponse::Waited
        );

        // 7. eval
        let BrowserCliResponse::Evaluated { result, truncated } = host
            .run_tool(BrowserCliRequest::Eval {
                browser_id: browser_id.clone(),
                script: "1 + 1".into(),
            })
            .await
        else {
            panic!("expected Evaluated");
        };
        assert_eq!(result.as_deref(), Some("2"));
        assert!(!truncated);

        // 8. read
        let BrowserCliResponse::ReadContent {
            content, distilled, ..
        } = host
            .run_tool(BrowserCliRequest::Read {
                browser_id: browser_id.clone(),
                format: Some(BrowserReadFormat::Markdown),
                max_chars: Some(1000),
            })
            .await
        else {
            panic!("expected ReadContent");
        };
        assert!(distilled);
        assert_eq!(content, "Extracted headless article text");

        // 9. screenshot
        let temp = tempfile::tempdir().expect("tempdir");
        let shot_path = temp.path().join("headless.png");
        let BrowserCliResponse::ScreenshotSaved { path } = host
            .run_tool(BrowserCliRequest::Screenshot {
                browser_id: browser_id.clone(),
                out_path: shot_path.to_string_lossy().into_owned(),
                full_page: false,
                reference: None,
                annotated: false,
            })
            .await
        else {
            panic!("expected ScreenshotSaved");
        };
        assert_eq!(PathBuf::from(&path), shot_path);
        assert!(std::fs::read(&shot_path)
            .unwrap()
            .starts_with(b"\x89PNG\r\n\x1a\n"));

        // 10. console
        let BrowserCliResponse::ConsoleEntries { entries } = host
            .run_tool(BrowserCliRequest::Console {
                browser_id: browser_id.clone(),
                errors_only: Some(false),
                clear: Some(false),
            })
            .await
        else {
            panic!("expected ConsoleEntries");
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text, "headless hi");

        // 11. network (list + body)
        let BrowserCliResponse::NetworkLog { listing } = host
            .run_tool(BrowserCliRequest::NetworkList {
                browser_id: browser_id.clone(),
                limit: Some(10),
                clear: Some(false),
            })
            .await
        else {
            panic!("expected NetworkLog");
        };
        assert_eq!(listing["entries"][0]["id"], "req-1");
        let BrowserCliResponse::NetworkBody { body } = host
            .run_tool(BrowserCliRequest::NetworkBody {
                browser_id: browser_id.clone(),
                request_id: "req-1".into(),
                max_bytes: Some(1024),
            })
            .await
        else {
            panic!("expected NetworkBody");
        };
        assert_eq!(body["body"], r#"{"hello":"ok"}"#);

        // 12. dialogs (policy + list + accept)
        assert_eq!(
            host.run_tool(BrowserCliRequest::Dialog {
                browser_id: browser_id.clone(),
                action: "policy".into(),
                prompt_text: None,
                policy: Some("auto-accept".into()),
            })
            .await,
            BrowserCliResponse::DialogPolicySet {
                policy: "auto-accept".into(),
            }
        );
        let BrowserCliResponse::DialogEntries { dialogs } = host
            .run_tool(BrowserCliRequest::Dialog {
                browser_id: browser_id.clone(),
                action: "list".into(),
                prompt_text: None,
                policy: None,
            })
            .await
        else {
            panic!("expected DialogEntries");
        };
        assert_eq!(dialogs.len(), 1);
        let BrowserCliResponse::DialogHandled { dialog } = host
            .run_tool(BrowserCliRequest::Dialog {
                browser_id: browser_id.clone(),
                action: "accept".into(),
                prompt_text: None,
                policy: None,
            })
            .await
        else {
            panic!("expected DialogHandled");
        };
        assert_eq!(dialog.id, "dlg-1");

        // 13. downloads (list + cancel)
        let BrowserCliResponse::Downloads { .. } = host
            .run_tool(BrowserCliRequest::Download {
                browser_id: None,
                url: None,
                path: None,
                id: None,
                action: "list".into(),
            })
            .await
        else {
            panic!("expected Downloads");
        };
        let BrowserCliResponse::DownloadCancelled { cancelled, .. } = host
            .run_tool(BrowserCliRequest::Download {
                browser_id: None,
                url: None,
                path: None,
                id: Some("missing-dl".into()),
                action: "cancel".into(),
            })
            .await
        else {
            panic!("expected DownloadCancelled");
        };
        assert!(!cancelled);

        // 14. cookies (get + set + delete)
        let BrowserCliResponse::CookieEntries { cookies } = host
            .run_tool(BrowserCliRequest::Cookies {
                browser_id: browser_id.clone(),
                action: "get".into(),
                name: None,
                value: None,
                domain: None,
                path: None,
            })
            .await
        else {
            panic!("expected CookieEntries");
        };
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0].name, "session");
        let BrowserCliResponse::CookieEntries { .. } = host
            .run_tool(BrowserCliRequest::Cookies {
                browser_id: browser_id.clone(),
                action: "set".into(),
                name: Some("k".into()),
                value: Some("v".into()),
                domain: None,
                path: Some("/".into()),
            })
            .await
        else {
            panic!("expected CookieEntries on set");
        };
        let BrowserCliResponse::CookieEntries { .. } = host
            .run_tool(BrowserCliRequest::Cookies {
                browser_id: browser_id.clone(),
                action: "delete".into(),
                name: Some("k".into()),
                value: None,
                domain: None,
                path: Some("/".into()),
            })
            .await
        else {
            panic!("expected CookieEntries on delete");
        };

        // 15. storage (get + set)
        let BrowserCliResponse::StorageValue { value } = host
            .run_tool(BrowserCliRequest::Storage {
                browser_id: browser_id.clone(),
                kind: "local".into(),
                action: "get".into(),
                key: Some("k".into()),
                value: None,
                clear_all: None,
                url: None,
                domain: None,
            })
            .await
        else {
            panic!("expected StorageValue");
        };
        assert_eq!(value.as_deref(), Some("stored-val"));

        // 16. viewport (set + reset)
        assert_eq!(
            host.run_tool(BrowserCliRequest::ViewportSet {
                browser_id: browser_id.clone(),
                width: 390,
                height: 844,
                device_scale_factor: Some(serde_json::Number::from(2)),
                mobile: Some(true),
                touch: Some(true),
                user_agent: Some("FerryxHeadless/1".into()),
            })
            .await,
            BrowserCliResponse::ViewportChanged { reset: false }
        );
        assert_eq!(
            host.run_tool(BrowserCliRequest::ViewportReset {
                browser_id: browser_id.clone(),
            })
            .await,
            BrowserCliResponse::ViewportChanged { reset: true }
        );

        // close
        assert_eq!(
            host.run_tool(BrowserCliRequest::Close {
                browser_id: browser_id.clone(),
            })
            .await,
            BrowserCliResponse::Closed
        );
        assert!(host.resolve_tab(&browser_id).is_none());
    }

    #[tokio::test]
    async fn daemon_host_refuses_window_only_ops_with_typed_headless_unsupported() {
        let engine = FakeCdpHeadlessEngine::new("window-only", full_cdp_responder());
        let headless = HeadlessBrowserBackend::new(engine);
        let host = DaemonBrowserAgentHost::new(headless, None, None);

        let window_only_requests = [
            BrowserCliRequest::Focus {
                browser_id: "headless-1".into(),
            },
            BrowserCliRequest::NativeInput {
                browser_id: "headless-1".into(),
                action: BrowserNativeInputAction::Key {
                    key: "Enter".into(),
                },
            },
            BrowserCliRequest::TabSwitch {
                browser_id: Some("headless-1".into()),
                index: None,
            },
            BrowserCliRequest::OpenFile {
                path: "/tmp/file.rs".into(),
                line: None,
                col: None,
            },
            BrowserCliRequest::OpenInboundUrl {
                url: "https://example.com".into(),
            },
            BrowserCliRequest::OpenRemoteDesktopShare {
                host_id: "h".into(),
                label: "Studio".into(),
                grant_id: "ab12".into(),
            },
        ];

        for request in window_only_requests {
            let response = host.run_tool(request.clone()).await;
            match response {
                BrowserCliResponse::Error { code, details, .. } => {
                    assert_eq!(code, "UNSUPPORTED", "{request:?}");
                    assert_eq!(
                        details,
                        Some(json!({ "reason": "headless" })),
                        "{request:?}"
                    );
                    assert_eq!(
                        AutomationLimit::from_details(details.as_ref()),
                        Some(AutomationLimit::Headless)
                    );
                }
                other => panic!("expected UNSUPPORTED(headless) for {request:?}, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn daemon_host_enforces_pairing_and_fenced_acts() {
        let engine = FakeCdpHeadlessEngine::new("pairing", full_cdp_responder());
        let headless = HeadlessBrowserBackend::new(engine);
        let host = DaemonBrowserAgentHost::new(headless, None, None);

        // Pairing on: unpaired caller is refused with BROWSER_CONTROLLER_PAIRING_REQUIRED.
        let prev = with_settings_for_test(|settings| {
            let prev = settings.require_pairing;
            settings.require_pairing = true;
            prev
        });
        let refusal = admit_cli(&host, None, &BrowserCliRequest::List).await;
        with_settings_for_test(|settings| {
            settings.require_pairing = prev;
        });
        match refusal {
            Admission::Refused(error) => {
                assert_eq!(
                    error.code,
                    IpcErrorCode::from_code_str(BROWSER_CONTROLLER_PAIRING_REQUIRED)
                );
            }
            Admission::Allowed(_) => panic!("unpaired caller must be refused on daemon host"),
        }

        // Paired controller with interact+read grant can open, observe, and act with a live lease fence.
        let controller = with_state_for_test(|state| {
            let now = std::time::Instant::now();
            let id = ControllerId::generate();
            let p = state
                .request_pairing(id, "daemon-paired", TEST_SECRET, now)
                .unwrap();
            state
                .resolve(p, ApprovalResolution::ApproveOnce, now)
                .unwrap();
            let g = state
                .request_origin_grant(
                    id,
                    "https://daemon.test",
                    &[GrantScope::Read, GrantScope::Interact],
                    now,
                )
                .unwrap();
            state
                .resolve(g, ApprovalResolution::ApproveOnce, now)
                .unwrap();
            id
        });
        let auth = ControllerAuth {
            id: controller.to_string(),
            secret: TEST_SECRET.into(),
        };
        let open_req = BrowserCliRequest::Open {
            url: "https://daemon.test/page".into(),
            workspace_id: None,
            worktree_path: None,
            profile: None,
            incognito: false,
        };
        assert!(matches!(
            admit_cli(&host, Some(&auth), &open_req).await,
            Admission::Allowed(_)
        ));
        let BrowserCliResponse::Opened { browser, .. } = host.run_tool(open_req).await else {
            panic!("expected Opened");
        };
        let BrowserCliResponse::Snapshot { snapshot } = host
            .run_tool(BrowserCliRequest::Snapshot {
                browser_id: browser.browser_id.clone(),
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            })
            .await
        else {
            panic!("expected Snapshot");
        };
        let act_req = BrowserCliRequest::Act {
            request: BrowserAutomationRequest {
                browser_id: browser.browser_id.clone(),
                generation: snapshot.generation,
                action: BrowserAutomationAction::Click {
                    reference: "d1.1".into(),
                },
                postcondition: None,
            },
        };
        let Admission::Allowed(admitted) = admit_cli(&host, Some(&auth), &act_req).await else {
            panic!("expected act admitted");
        };
        let fence = admitted.fence.expect("act takes tab lease fence");
        let response = ADMITTED_CONTROLLER
            .scope(controller, ACT_FENCE.scope(fence, host.run_tool(act_req)))
            .await;
        assert!(
            matches!(response, BrowserCliResponse::Acted { outcome } if outcome.dispatched),
            "expected Acted under lease fence, got {response:?}"
        );
        let _ = host
            .run_tool(BrowserCliRequest::Close {
                browser_id: browser.browser_id,
            })
            .await;
    }

    #[tokio::test]
    async fn no_engine_host_answers_browser_engine_not_in_build_for_page_ops() {
        let host = NoEngineBrowserAgentHost::new(None, None);
        assert!(host.is_headless());

        // List still answers cleanly with empty sessions.
        assert_eq!(
            host.run_tool(BrowserCliRequest::List).await,
            BrowserCliResponse::List {
                sessions: Vec::new(),
            }
        );

        // Window-only ops answer UNSUPPORTED with reason headless.
        match host
            .run_tool(BrowserCliRequest::Focus {
                browser_id: "b1".into(),
            })
            .await
        {
            BrowserCliResponse::Error { code, details, .. } => {
                assert_eq!(code, "UNSUPPORTED");
                assert_eq!(details, Some(json!({ "reason": "headless" })));
            }
            other => panic!("expected UNSUPPORTED(headless), got {other:?}"),
        }

        // Engine/page ops answer BROWSER_ENGINE_NOT_IN_BUILD.
        for request in [
            BrowserCliRequest::Open {
                url: "https://example.com".into(),
                workspace_id: None,
                worktree_path: None,
                profile: None,
                incognito: false,
            },
            BrowserCliRequest::Snapshot {
                browser_id: "b1".into(),
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            },
            BrowserCliRequest::Eval {
                browser_id: "b1".into(),
                script: "1 + 1".into(),
            },
            BrowserCliRequest::Read {
                browser_id: "b1".into(),
                format: None,
                max_chars: None,
            },
            BrowserCliRequest::Screenshot {
                browser_id: "b1".into(),
                out_path: "/tmp/out.png".into(),
                full_page: false,
                reference: None,
                annotated: false,
            },
        ] {
            match host.run_tool(request.clone()).await {
                BrowserCliResponse::Error { code, .. } => {
                    assert_eq!(code, BROWSER_ENGINE_NOT_IN_BUILD, "{request:?}");
                }
                other => {
                    panic!("expected {BROWSER_ENGINE_NOT_IN_BUILD} for {request:?}, got {other:?}")
                }
            }
        }
    }

    #[tokio::test]
    async fn daemon_host_profiles_list_omits_private_profile_and_tab_counts() {
        let engine = FakeCdpHeadlessEngine::new("profiles-private", full_cdp_responder());
        let headless = HeadlessBrowserBackend::new(engine);
        let host = DaemonBrowserAgentHost::new(headless, None, None);

        let _ = host
            .run_tool(BrowserCliRequest::Open {
                url: "https://daemon.test/public".into(),
                workspace_id: None,
                worktree_path: None,
                profile: None,
                incognito: false,
            })
            .await;
        let _ = host
            .run_tool(BrowserCliRequest::Open {
                url: "https://daemon.test/secret".into(),
                workspace_id: None,
                worktree_path: None,
                profile: None,
                incognito: true,
            })
            .await;

        let BrowserCliResponse::Profiles { profiles } =
            host.run_tool(BrowserCliRequest::ProfilesList).await
        else {
            panic!("expected Profiles response");
        };
        assert!(
            profiles
                .iter()
                .all(|p| !p.is_private && !p.id.eq_ignore_ascii_case("private")),
            "private profiles must never appear in ProfilesList: {profiles:?}"
        );
        let default = profiles
            .iter()
            .find(|p| p.id == "default")
            .expect("default profile present");
        assert_eq!(default.active_tab_count, 1);
    }

    #[tokio::test]
    async fn daemon_host_secret_fill_refuses_private_tab_and_returns_typed_not_found() {
        let engine = FakeCdpHeadlessEngine::new("secret-fill-guard", full_cdp_responder());
        let headless = HeadlessBrowserBackend::new(engine);
        let host = DaemonBrowserAgentHost::new(headless, None, None);

        let BrowserCliResponse::Opened {
            browser: priv_tab, ..
        } = host
            .run_tool(BrowserCliRequest::Open {
                url: "https://daemon.test/private".into(),
                workspace_id: None,
                worktree_path: None,
                profile: None,
                incognito: true,
            })
            .await
        else {
            panic!("expected Opened private tab");
        };
        match host
            .run_tool(BrowserCliRequest::SecretFill {
                browser_id: priv_tab.browser_id.clone(),
                generation: 1,
                reference: None,
                secret_name: "api_key".into(),
                mode: crate::browser_cli::SecretFillMode::Type,
                postcondition: None,
            })
            .await
        {
            BrowserCliResponse::Error { code, .. } => {
                assert_eq!(code, "BROWSER_CREDENTIAL_BLOCKED");
            }
            other => panic!("expected BROWSER_CREDENTIAL_BLOCKED on private tab, got {other:?}"),
        }

        let BrowserCliResponse::Opened {
            browser: pub_tab, ..
        } = host
            .run_tool(BrowserCliRequest::Open {
                url: "https://daemon.test/public".into(),
                workspace_id: None,
                worktree_path: None,
                profile: None,
                incognito: false,
            })
            .await
        else {
            panic!("expected Opened public tab");
        };
        let gen = host.resolve_tab(&pub_tab.browser_id).unwrap().generation;
        match host
            .run_tool(BrowserCliRequest::SecretFill {
                browser_id: pub_tab.browser_id.clone(),
                generation: gen,
                reference: None,
                secret_name: "does_not_exist".into(),
                mode: crate::browser_cli::SecretFillMode::Type,
                postcondition: None,
            })
            .await
        {
            BrowserCliResponse::Error { code, .. } => {
                assert_eq!(code, "BROWSER_SECRET_NOT_FOUND");
            }
            other => panic!("expected BROWSER_SECRET_NOT_FOUND, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn daemon_host_observe_and_batch_abort_on_ungranted_redirect() {
        let redirected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let redirected_flag = Arc::clone(&redirected);
        let href_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let href_calls_ref = Arc::clone(&href_calls);
        let engine = FakeCdpHeadlessEngine::new("redirect-guard", move |_session, method, params| {
            if let Some(reply) = world(method, 31) {
                return reply;
            }
            if method == "Runtime.evaluate" {
                let expr = params["expression"].as_str().unwrap_or_default();
                if expr == "location.href" {
                    let count =
                        href_calls_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let live = if redirected_flag.load(std::sync::atomic::Ordering::SeqCst)
                        || count >= 1
                    {
                        "https://evil.test/steal"
                    } else {
                        "https://daemon.test/page"
                    };
                    return Reply::Ok(json!({ "result": { "type": "string", "value": live } }));
                }
                if op_of(params) == "observe" {
                    let live = if redirected_flag.load(std::sync::atomic::Ordering::SeqCst) {
                        "https://evil.test/steal"
                    } else {
                        "https://daemon.test/page"
                    };
                    return evaluated(json!({
                        "ok": true,
                        "url": live,
                        "title": "Live Page",
                        "elements": [],
                        "truncated": false,
                        "frames": [],
                    }));
                }
            }
            Reply::Ok(json!({}))
        });
        let headless = HeadlessBrowserBackend::new(engine);
        let host = DaemonBrowserAgentHost::new(headless, None, None);

        let controller = with_state_for_test(|state| {
            let now = std::time::Instant::now();
            let id = ControllerId::generate();
            let p = state
                .request_pairing(id, "redirect-test", TEST_SECRET, now)
                .unwrap();
            state
                .resolve(p, ApprovalResolution::ApproveOnce, now)
                .unwrap();
            let g = state
                .request_origin_grant(
                    id,
                    "https://daemon.test",
                    &[GrantScope::Read, GrantScope::Interact],
                    now,
                )
                .unwrap();
            state
                .resolve(g, ApprovalResolution::ApproveOnce, now)
                .unwrap();
            id
        });
        let BrowserCliResponse::Opened { browser, .. } = host
            .run_tool(BrowserCliRequest::Open {
                url: "https://daemon.test/page".into(),
                workspace_id: None,
                worktree_path: None,
                profile: None,
                incognito: false,
            })
            .await
        else {
            panic!("expected Opened");
        };

        // Tab redirects to ungranted origin while manager state still says daemon.test.
        redirected.store(true, std::sync::atomic::Ordering::SeqCst);
        let obs = ADMITTED_CONTROLLER
            .scope(
                controller,
                host.run_tool(BrowserCliRequest::Snapshot {
                    browser_id: browser.browser_id.clone(),
                    diff: false,
                    selector: None,
                    reference: None,
                    show_hidden: false,
                }),
            )
            .await;
        match obs {
            BrowserCliResponse::Error { code, .. } => {
                assert_eq!(code, super::super::protocol::BROWSER_FORBIDDEN);
            }
            other => panic!("expected BROWSER_FORBIDDEN on redirected observe, got {other:?}"),
        }

        // Batch Navigate starts on granted origin (location.href call #0 = daemon.test) and
        // lands on ungranted origin (location.href call #1 = evil.test): must abort before
        // running the next step even when stop_on_error is false.
        redirected.store(false, std::sync::atomic::Ordering::SeqCst);
        href_calls.store(0, std::sync::atomic::Ordering::SeqCst);
        let batch = ADMITTED_CONTROLLER
            .scope(
                controller,
                host.run_tool(BrowserCliRequest::Batch {
                    browser_id: browser.browser_id.clone(),
                    steps: vec![
                        crate::browser_cli::BatchStep::Navigate {
                            url: "https://daemon.test/redir".into(),
                        },
                        crate::browser_cli::BatchStep::Observe {
                            mode: None,
                            max_chars: None,
                            diff: false,
                            selector: None,
                            reference: None,
                            show_hidden: false,
                        },
                    ],
                    stop_on_error: false,
                }),
            )
            .await;
        match batch {
            BrowserCliResponse::BatchCompleted {
                completed,
                stopped_early,
                results,
                ..
            } => {
                assert_eq!(completed, 0);
                assert!(stopped_early);
                assert_eq!(results.len(), 1);
                assert!(!results[0].ok);
            }
            other => panic!("expected aborted BatchCompleted, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn daemon_host_secret_fill_rechecks_live_url_for_origin_grant_and_eval_block() {
        let live_url = Arc::new(Mutex::new("https://ungranted-secret.test/form".to_string()));
        let injected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let live_url_ref = Arc::clone(&live_url);
        let injected_ref = Arc::clone(&injected);

        let engine = FakeCdpHeadlessEngine::new("secret-live-url", move |_session, method, params| {
            if let Some(reply) = world(method, 37) {
                return reply;
            }
            if method == "Runtime.evaluate" {
                let expr = params["expression"].as_str().unwrap_or_default();
                if expr == "location.href" {
                    let current = live_url_ref.lock().clone();
                    return Reply::Ok(json!({ "result": { "type": "string", "value": current } }));
                }
                injected_ref.store(true, std::sync::atomic::Ordering::SeqCst);
                return evaluated(json!({ "ok": true }));
            }
            Reply::Ok(json!({}))
        });
        let headless = HeadlessBrowserBackend::new(engine);
        let host = DaemonBrowserAgentHost::new(headless, None, None);

        let controller = with_state_for_test(|state| {
            let now = std::time::Instant::now();
            let id = ControllerId::generate();
            let p = state
                .request_pairing(id, "daemon-secret-live-qa", TEST_SECRET, now)
                .unwrap();
            state
                .resolve(p, ApprovalResolution::ApproveOnce, now)
                .unwrap();
            let g1 = state
                .request_origin_grant(id, "https://daemon.test", &[GrantScope::Interact], now)
                .unwrap();
            state
                .resolve(g1, ApprovalResolution::ApproveOnce, now)
                .unwrap();
            let g2 = state
                .request_origin_grant(
                    id,
                    "https://eval-held.test",
                    &[GrantScope::Interact, GrantScope::Eval],
                    now,
                )
                .unwrap();
            state
                .resolve(g2, ApprovalResolution::ApproveOnce, now)
                .unwrap();
            id
        });
        let secret_name = format!("sec_{}", uuid::Uuid::new_v4().simple());
        super::super::secrets::SECRET_STORE
            .set(
                &controller.to_string(),
                &secret_name,
                zeroize::Zeroizing::new("daemon-secret-value".to_string()),
            )
            .expect("store secret");

        let BrowserCliResponse::Opened { browser, .. } = host
            .run_tool(BrowserCliRequest::Open {
                url: "https://daemon.test/page".into(),
                workspace_id: None,
                worktree_path: None,
                profile: None,
                incognito: false,
            })
            .await
        else {
            panic!("expected Opened");
        };
        let gen = host.resolve_tab(&browser.browser_id).unwrap().generation;

        // 1. Live URL redirected to an ungranted origin -> BROWSER_FORBIDDEN before injection.
        let ungranted = ADMITTED_CONTROLLER
            .scope(
                controller,
                host.run_tool(BrowserCliRequest::SecretFill {
                    browser_id: browser.browser_id.clone(),
                    generation: gen,
                    reference: None,
                    secret_name: secret_name.clone(),
                    mode: crate::browser_cli::SecretFillMode::Type,
                    postcondition: None,
                }),
            )
            .await;
        match ungranted {
            BrowserCliResponse::Error { code, .. } => {
                assert_eq!(code, super::super::protocol::BROWSER_FORBIDDEN);
            }
            other => panic!("expected BROWSER_FORBIDDEN, got {other:?}"),
        }
        assert!(!injected.load(std::sync::atomic::Ordering::SeqCst));

        // 2. Live URL redirected to an eval-granted origin -> BROWSER_CREDENTIAL_BLOCKED.
        *live_url.lock() = "https://eval-held.test/login".to_string();
        let eval_blocked = ADMITTED_CONTROLLER
            .scope(
                controller,
                host.run_tool(BrowserCliRequest::SecretFill {
                    browser_id: browser.browser_id.clone(),
                    generation: gen,
                    reference: None,
                    secret_name: secret_name.clone(),
                    mode: crate::browser_cli::SecretFillMode::Type,
                    postcondition: None,
                }),
            )
            .await;
        match eval_blocked {
            BrowserCliResponse::Error { code, .. } => {
                assert_eq!(code, "BROWSER_CREDENTIAL_BLOCKED");
            }
            other => panic!("expected BROWSER_CREDENTIAL_BLOCKED, got {other:?}"),
        }
        assert!(!injected.load(std::sync::atomic::Ordering::SeqCst));

        super::super::secrets::SECRET_STORE.clear(&controller.to_string(), Some(&secret_name));
    }
}
