use crate::browser::model::{
    BrowserAutomationAction, BrowserAutomationRequest, CreateBrowserRequest,
};
use crate::browser::BrowserManager;
use crate::daemon::protocol::{DaemonRequest, DaemonResponse, MCP_REQUEST_PREFIX};
use crate::daemon::DaemonClient;
use crate::ipc::project::register_canonical_project;
use crate::ipc::{run_blocking, IpcError};
use crate::mcp::audit::McpAuditEntry;
use crate::mcp::config::mcp_config_path_in_dir;
use crate::mcp::protocol::McpToolCallResult;
use crate::mcp::tools::{require_generation, McpBackend, McpToolError, McpToolFuture};
use crate::mcp::{McpClientSnippetsDto, McpManager, McpRotateTokenDto, McpStatusDto};
use crate::terminal::TerminalSignal;
use crate::worktree::{WorkspaceRegistry, WorktreeIdentity};
use ferryx_notify::{NavigationTarget, SystemNoticeKind};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tauri::{AppHandle, Manager, Runtime, State};

/// Resolve the GUI process MCP config path respecting dev vs prod separation and `FERRYX_DATA_DIR`.
pub fn resolve_gui_mcp_config_path<R: Runtime>(app: &AppHandle<R>) -> Option<PathBuf> {
    if let Some(root) =
        crate::browser::data_paths::isolated_root(std::env::var_os("FERRYX_DATA_DIR").as_deref())
    {
        return Some(root.join(crate::mcp::config::MCP_CONFIG_FILENAME));
    }
    let app_dir = app.path().app_data_dir().ok()?;
    Some(mcp_config_path_in_dir(
        &app_dir,
        crate::daemon::server::is_dev_runtime(),
    ))
}

/// The id, title and body of the notice an MCP client asked for. The id is fresh every time, so
/// repeated notifications are not taken for one.
fn notification_notice(args: &Value) -> (String, String, String) {
    let text = |field: &str, max_len: usize| {
        let raw = args.get(field).and_then(Value::as_str).unwrap_or_default();
        crate::notification::truncate_text(&crate::notification::sanitize_text(raw), max_len)
    };
    let mut title = text("title", crate::notification::MAX_TITLE_LEN);
    if title.is_empty() {
        title = "MCP Notification".to_string();
    }
    (
        format!("mcp-{}", uuid::Uuid::new_v4()),
        title,
        text("body", crate::notification::MAX_BODY_LEN),
    )
}

/// GUI-backed MCP tool executor.
///
/// Dispatches workspace/worktree/terminal operations through the GUI's existing `DaemonClient`
/// (never instantiating a second `DaemonSessionService`) and browser/notification operations
/// through GUI managed state.
pub struct TauriMcpBackend<R: Runtime> {
    app: AppHandle<R>,
    daemon_client: Arc<DaemonClient>,
    workspace_registry: WorkspaceRegistry,
    browser_manager: Arc<BrowserManager>,
    rd_controller_id: String,
    rd_leases: Arc<parking_lot::Mutex<std::collections::HashMap<Option<String>, String>>>,
}

impl<R: Runtime> TauriMcpBackend<R> {
    pub fn new(
        app: AppHandle<R>,
        daemon_client: Arc<DaemonClient>,
        workspace_registry: WorkspaceRegistry,
        browser_manager: Arc<BrowserManager>,
    ) -> Self {
        Self {
            app,
            daemon_client,
            workspace_registry,
            browser_manager,
            rd_controller_id: format!("app-mcp-{}", uuid::Uuid::new_v4()),
            rd_leases: Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new())),
        }
    }
}

fn ipc_to_mcp(err: IpcError) -> McpToolError {
    let mut mcp_err = McpToolError::internal(err.code.to_string(), err.message);
    if let Some(details) = err.details {
        mcp_err = mcp_err.with_details(details);
    }
    mcp_err
}

fn parse_signal(raw: &str) -> Result<TerminalSignal, McpToolError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "int" | "sigint" | "interrupt" => Ok(TerminalSignal::Interrupt),
        "term" | "sigterm" | "terminate" => Ok(TerminalSignal::Terminate),
        "kill" | "sigkill" => Ok(TerminalSignal::Kill),
        other => Err(McpToolError::invalid_params(
            "INVALID_SIGNAL",
            format!("unsupported signal `{other}`; expected interrupt, terminate, or kill"),
        )),
    }
}

fn parse_worktree_identity(
    args: &Value,
    workspace_id: &str,
    key: &str,
) -> Result<WorktreeIdentity, McpToolError> {
    let raw = args
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            McpToolError::invalid_params(
                "INVALID_PARAMS",
                format!("missing or empty required string argument `{key}`"),
            )
        })?;
    Ok(WorktreeIdentity {
        ws_id: workspace_id.to_string(),
        slug: raw.to_string(),
    })
}

async fn enforce_desktop_mcp_rd_allowlist(
    allowed_apps: &crate::mcp::tools_rd::AppAllowlist,
    tool_name: &str,
    args: &Value,
    host: Option<&str>,
    detect_local: impl FnOnce() -> Option<crate::mcp::tools_rd::RdFocusedApp> + Send + 'static,
) -> Result<(), McpToolError> {
    use crate::mcp::tools_rd;

    if allowed_apps.is_empty() || !tools_rd::rd_tool_requires_app_allowlist(tool_name, args) {
        return Ok(());
    }
    if let Some(remote_host) = host {
        return Err(tools_rd::RdAppAllowlistRefusal {
            code: tools_rd::RD_APP_NOT_ALLOWED_CODE.to_owned(),
            message: format!(
                "Remote desktop tool `{tool_name}` refused: cannot verify focused application on remote host `{remote_host}` against local allowedApps [{}]",
                allowed_apps.entries().join(", ")
            ),
            focused_app: None,
            allowed_apps: allowed_apps.entries().to_vec(),
        }
        .to_mcp_tool_error());
    }
    let observed = ferryx_foundation::blocking::run_blocking(move || Ok(detect_local()))
        .await
        .ok()
        .flatten();
    tools_rd::enforce_rd_tool_app_allowlist(allowed_apps, tool_name, args, observed.as_ref())
}

fn inject_rd_status_allowed_apps(
    tool_name: &str,
    allowed_apps: &crate::mcp::tools_rd::AppAllowlist,
    value: &mut Value,
) {
    if tool_name == crate::mcp::tools_rd::TOOL_RD_STATUS && !allowed_apps.is_empty() {
        if let Some(obj) = value.as_object_mut() {
            obj.insert("allowedApps".to_owned(), json!(allowed_apps.entries()));
        }
    }
}

impl<R: Runtime> McpBackend for TauriMcpBackend<R> {
    fn execute_tool<'a>(&'a self, name: &'a str, args: Value) -> McpToolFuture<'a> {
        let name = name.to_string();
        let app = self.app.clone();
        let daemon = Arc::clone(&self.daemon_client);
        let registry = self.workspace_registry.clone();
        let browser_manager = Arc::clone(&self.browser_manager);

        Box::pin(async move {
            match name.as_str() {
                // --- Workspaces ---
                "ferryx_workspace_list" => {
                    let catalog = daemon.list_catalog_projects().await.map_err(ipc_to_mcp)?;
                    let value = serde_json::to_value(catalog)
                        .map_err(|e| McpToolError::internal("SERIALIZE_ERROR", e.to_string()))?;
                    Ok(McpToolCallResult::ok_json(&value))
                }
                "ferryx_workspace_register" => {
                    let repo_path = PathBuf::from(
                        args.get("repoPath")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    );
                    let requested_id = args
                        .get("workspaceId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let registered = run_blocking(move || {
                        register_canonical_project(&registry, &repo_path, requested_id.as_deref())
                    })
                    .await
                    .map_err(ipc_to_mcp)?;
                    daemon
                        .register_workspace(
                            &registered.workspace_id,
                            &registered.repo_root.to_string_lossy(),
                        )
                        .await
                        .map_err(ipc_to_mcp)?;
                    let value = serde_json::to_value(registered)
                        .map_err(|e| McpToolError::internal("SERIALIZE_ERROR", e.to_string()))?;
                    Ok(McpToolCallResult::ok_json(&value))
                }
                "ferryx_workspace_unregister" => {
                    let workspace_id = args
                        .get("workspaceId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    daemon
                        .unregister_workspace(&workspace_id)
                        .await
                        .map_err(ipc_to_mcp)?;
                    registry.unregister(&workspace_id);
                    Ok(McpToolCallResult::ok_json(&json!({
                        "unregistered": true,
                        "workspaceId": workspace_id
                    })))
                }

                // --- Worktrees ---
                "ferryx_worktree_list" => {
                    let workspace_id = args
                        .get("workspaceId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let worktrees = run_blocking(move || {
                        let manager = registry.manager(&workspace_id).map_err(IpcError::from)?;
                        manager.list_worktrees().map_err(IpcError::from)
                    })
                    .await
                    .map_err(ipc_to_mcp)?;
                    let value = serde_json::to_value(worktrees)
                        .map_err(|e| McpToolError::internal("SERIALIZE_ERROR", e.to_string()))?;
                    Ok(McpToolCallResult::ok_json(&value))
                }
                "ferryx_worktree_create" => {
                    let workspace_id = args
                        .get("workspaceId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let identity = parse_worktree_identity(&args, &workspace_id, "branch")?;
                    let base_ref = args
                        .get("baseRef")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let resp = daemon
                        .send_request(DaemonRequest::CreateWorktree {
                            workspace_id,
                            worktree: identity,
                            base_ref,
                        })
                        .await
                        .map_err(ipc_to_mcp)?;
                    match resp {
                        DaemonResponse::CreateWorktreeOk { worktree } => {
                            let value = serde_json::to_value(worktree).map_err(|e| {
                                McpToolError::internal("SERIALIZE_ERROR", e.to_string())
                            })?;
                            Ok(McpToolCallResult::ok_json(&value))
                        }
                        DaemonResponse::WorktreeError { error } => Err(ipc_to_mcp(error)),
                        _ => Err(McpToolError::internal(
                            "UNEXPECTED_RESPONSE",
                            "unexpected daemon response for CreateWorktree",
                        )),
                    }
                }
                "ferryx_worktree_status" => {
                    let workspace_id = args
                        .get("workspaceId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let identity = parse_worktree_identity(&args, &workspace_id, "worktree")?;
                    let status = run_blocking(move || {
                        let (manager, wt) = registry
                            .resolve_worktree(&workspace_id, &identity)
                            .map_err(IpcError::from)?;
                        let canonical = manager
                            .canonical_allowed_path(&wt.path)
                            .map_err(IpcError::from)?;
                        crate::worktree::git_status_porcelain(&canonical).map_err(IpcError::from)
                    })
                    .await
                    .map_err(ipc_to_mcp)?;
                    let value = serde_json::to_value(status)
                        .map_err(|e| McpToolError::internal("SERIALIZE_ERROR", e.to_string()))?;
                    Ok(McpToolCallResult::ok_json(&value))
                }
                "ferryx_worktree_delete" => {
                    let workspace_id = args
                        .get("workspaceId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let identity = parse_worktree_identity(&args, &workspace_id, "worktree")?;
                    let destructive = args
                        .get("destructive")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let resp = daemon
                        .send_request(DaemonRequest::DeleteWorktree {
                            workspace_id,
                            worktree: identity,
                            delete_branch: false,
                            destructive,
                        })
                        .await
                        .map_err(ipc_to_mcp)?;
                    match resp {
                        DaemonResponse::DeleteWorktreeOk { pruned } => {
                            Ok(McpToolCallResult::ok_json(&json!({
                                "deleted": true,
                                "pruned": pruned,
                                "destructive": destructive
                            })))
                        }
                        DaemonResponse::WorktreeError { error } => Err(ipc_to_mcp(error)),
                        _ => Err(McpToolError::internal(
                            "UNEXPECTED_RESPONSE",
                            "unexpected daemon response for DeleteWorktree",
                        )),
                    }
                }

                // --- Terminals / PTY Sessions ---
                "ferryx_terminal_list" => {
                    let summaries = daemon.list_session_summaries().await.map_err(ipc_to_mcp)?;
                    let sessions = summaries.map(|list| list.sessions).unwrap_or_default();
                    let value = serde_json::to_value(sessions)
                        .map_err(|e| McpToolError::internal("SERIALIZE_ERROR", e.to_string()))?;
                    Ok(McpToolCallResult::ok_json(&value))
                }
                "ferryx_terminal_spawn" => {
                    let workspace_id = args
                        .get("workspaceId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let cwd = args.get("cwd").and_then(Value::as_str).map(str::to_string);
                    let shell = args
                        .get("shell")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let cols = args
                        .get("cols")
                        .and_then(Value::as_u64)
                        .and_then(|v| u16::try_from(v).ok())
                        .unwrap_or(120);
                    let rows = args
                        .get("rows")
                        .and_then(Value::as_u64)
                        .and_then(|v| u16::try_from(v).ok())
                        .unwrap_or(36);
                    let request_id = format!("{MCP_REQUEST_PREFIX}{}", uuid::Uuid::new_v4());
                    let resp = daemon
                        .send_request(DaemonRequest::Spawn {
                            client_request_id: request_id,
                            workspace_id,
                            worktree: None,
                            cwd,
                            cols,
                            rows,
                            shell,
                            startup: None,
                            local_split: None,
                            session_id: None,
                        })
                        .await
                        .map_err(ipc_to_mcp)?;
                    match resp {
                        DaemonResponse::SpawnOk {
                            session_id,
                            epoch,
                            session,
                        } => Ok(McpToolCallResult::ok_json(&json!({
                            "sessionId": session_id,
                            "epoch": epoch,
                            "session": session
                        }))),
                        DaemonResponse::Error { message, .. } => {
                            Err(McpToolError::internal("DAEMON_ERROR", message))
                        }
                        _ => Err(McpToolError::internal(
                            "UNEXPECTED_RESPONSE",
                            "unexpected daemon response for Spawn",
                        )),
                    }
                }
                "ferryx_terminal_write" => {
                    let session_id = args
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let data = args
                        .get("data")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let expected_conversation_id = args
                        .get("expectedConversationId")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    daemon
                        .write_terminal_guarded(
                            &session_id,
                            data.into_bytes(),
                            expected_conversation_id,
                        )
                        .await
                        .map_err(ipc_to_mcp)?;
                    Ok(McpToolCallResult::ok_json(&json!({ "ok": true })))
                }
                "ferryx_terminal_read_snapshot" => {
                    let session_id = args
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let attachment = daemon.attach(&session_id, None).await.map_err(ipc_to_mcp)?;
                    let history = String::from_utf8_lossy(&attachment.history).into_owned();
                    attachment.stream_task.abort();
                    Ok(McpToolCallResult::ok_text(history))
                }
                "ferryx_terminal_resize" => {
                    let session_id = args
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let cols = args.get("cols").and_then(Value::as_u64).unwrap_or(120) as u16;
                    let rows = args.get("rows").and_then(Value::as_u64).unwrap_or(36) as u16;
                    daemon
                        .resize_terminal(&session_id, cols, rows)
                        .await
                        .map_err(ipc_to_mcp)?;
                    Ok(McpToolCallResult::ok_json(&json!({ "ok": true })))
                }
                "ferryx_terminal_signal" => {
                    let session_id = args
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let signal_str = args
                        .get("signal")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let signal = parse_signal(signal_str)?;
                    daemon
                        .signal_terminal(&session_id, signal)
                        .await
                        .map_err(ipc_to_mcp)?;
                    Ok(McpToolCallResult::ok_json(&json!({ "ok": true })))
                }
                "ferryx_terminal_close" => {
                    let session_id = args
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    crate::ipc::terminal::invalidate_cached_cwd(&session_id);
                    daemon
                        .close_terminal(&session_id)
                        .await
                        .map_err(ipc_to_mcp)?;
                    Ok(McpToolCallResult::ok_json(&json!({ "closed": true })))
                }

                // --- Embedded Browser ---
                "ferryx_browser_list" => {
                    let sessions = browser_manager.list_sessions();
                    let value = serde_json::to_value(sessions)
                        .map_err(|e| McpToolError::internal("SERIALIZE_ERROR", e.to_string()))?;
                    Ok(McpToolCallResult::ok_json(&value))
                }
                "ferryx_browser_create" => {
                    let url = args
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let workspace_id = args
                        .get("workspaceId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let worktree_path = args
                        .get("worktreePath")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let request = CreateBrowserRequest {
                        browser_id: None,
                        workspace_id,
                        worktree_path,
                        url,
                        profile: None,
                        zoom_factor: None,
                        bounds: None,
                        visible: None,
                    };
                    let state = crate::ipc::browser::create_browser_session(
                        &app,
                        &browser_manager,
                        request,
                    )
                    .await
                    .map_err(ipc_to_mcp)?;
                    let value = serde_json::to_value(state)
                        .map_err(|e| McpToolError::internal("SERIALIZE_ERROR", e.to_string()))?;
                    Ok(McpToolCallResult::ok_json(&value))
                }
                "ferryx_browser_navigate" => {
                    let browser_id = args
                        .get("browserId")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let url = args.get("url").and_then(Value::as_str).unwrap_or_default();
                    crate::ipc::browser::navigate_browser_session(
                        &app,
                        &browser_manager,
                        browser_id,
                        url,
                    )
                    .await
                    .map_err(ipc_to_mcp)?;
                    Ok(McpToolCallResult::ok_json(&json!({ "ok": true })))
                }
                "ferryx_browser_snapshot" => {
                    let browser_id = args
                        .get("browserId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let snap = crate::ipc::browser::browser_automation_snapshot(
                        app,
                        &browser_manager,
                        browser_id,
                    )
                    .await
                    .map_err(ipc_to_mcp)?;
                    let value = serde_json::to_value(snap)
                        .map_err(|e| McpToolError::internal("SERIALIZE_ERROR", e.to_string()))?;
                    Ok(McpToolCallResult::ok_json(&value))
                }
                "ferryx_browser_act" => {
                    let browser_id = args
                        .get("browserId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let action: BrowserAutomationAction =
                        serde_json::from_value(args.get("action").cloned().unwrap_or(Value::Null))
                            .map_err(|e| {
                                McpToolError::invalid_params(
                                    "INVALID_ACTION",
                                    format!("bad action: {e}"),
                                )
                            })?;
                    let postcondition = args
                        .get("postcondition")
                        .cloned()
                        .filter(|v| !v.is_null())
                        .map(serde_json::from_value)
                        .transpose()
                        .map_err(|e| {
                            McpToolError::invalid_params(
                                "INVALID_POSTCONDITION",
                                format!("bad postcondition: {e}"),
                            )
                        })?;
                    let generation = require_generation(&args)?;
                    let outcome = crate::ipc::browser::browser_automation_act(
                        app,
                        &browser_manager,
                        BrowserAutomationRequest {
                            browser_id,
                            generation,
                            action,
                            postcondition,
                        },
                    )
                    .await
                    .map_err(ipc_to_mcp)?;
                    let value = serde_json::to_value(outcome)
                        .map_err(|e| McpToolError::internal("SERIALIZE_ERROR", e.to_string()))?;
                    Ok(McpToolCallResult::ok_json(&value))
                }
                "ferryx_browser_close" => {
                    let browser_id = args
                        .get("browserId")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    crate::ipc::browser::close_browser_session(
                        &app,
                        &browser_manager,
                        browser_id,
                        None,
                    )
                    .await
                    .map_err(ipc_to_mcp)?;
                    Ok(McpToolCallResult::ok_json(&json!({ "closed": true })))
                }
                "ferryx_browser_request_help" => {
                    let browser_id = args
                        .get("browserId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or_default()
                        .to_string();
                    let reason = args
                        .get("reason")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or_default()
                        .to_string();
                    let session = browser_manager
                        .list_sessions()
                        .into_iter()
                        .find(|s| s.browser_id == browser_id)
                        .ok_or_else(|| {
                            McpToolError::internal(
                                "NOT_FOUND",
                                format!("browser tab `{browser_id}` not found"),
                            )
                        })?;
                    crate::browser::agent::service::request_help(
                        &app,
                        &browser_id,
                        Some(reason.as_str()),
                    )
                    .map_err(ipc_to_mcp)?;
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    Ok(McpToolCallResult::ok_json(&json!({
                        "requestId": format!("handoff_{}", uuid::Uuid::new_v4()),
                        "browserId": session.browser_id,
                        "status": "pending",
                        "reason": reason,
                        "title": session.title,
                        "url": session.url,
                        "agentControlled": false,
                        "requestedAtMs": now_ms,
                        "updatedAtMs": now_ms,
                    })))
                }
                "ferryx_browser_handoff_status" => {
                    let browser_id = args
                        .get("browserId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or_default()
                        .to_string();
                    let session = browser_manager
                        .list_sessions()
                        .into_iter()
                        .find(|s| s.browser_id == browser_id)
                        .ok_or_else(|| {
                            McpToolError::internal(
                                "NOT_FOUND",
                                format!("browser tab `{browser_id}` not found"),
                            )
                        })?;
                    // The persisted reclaims must be loaded before the state is read.
                    crate::browser::agent::service::ensure_loaded()
                        .await
                        .map_err(ipc_to_mcp)?;
                    let now = std::time::Instant::now();
                    let (status, agent_controlled) =
                        crate::browser::agent::runtime::with_state(|state| {
                            handoff_status(state, &browser_id, now)
                        });
                    Ok(McpToolCallResult::ok_json(&json!({
                        "browserId": session.browser_id,
                        "status": status,
                        "title": session.title,
                        "url": session.url,
                        "agentControlled": agent_controlled,
                    })))
                }

                // --- Notifications ---
                "ferryx_notification_send" => {
                    let (id, title, body) = notification_notice(&args);
                    let session_id = args
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let workspace_id = args
                        .get("workspaceId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let target = session_id
                        .as_deref()
                        .filter(|sid| *sid != "mcp")
                        .map(|sid| NavigationTarget::Session {
                            host_id: "local".to_string(),
                            backend_session_id: sid.to_string(),
                            workspace_hint: workspace_id.clone(),
                        });
                    let submitted = if let Some(actor) =
                        app.try_state::<crate::notification::DesktopNotificationActor>()
                    {
                        actor
                            .submit_system_notice_checked(
                                SystemNoticeKind::Mcp,
                                id,
                                title,
                                body,
                                target,
                            )
                            .await
                    } else {
                        false
                    };
                    let value = serde_json::json!({ "submitted": submitted });
                    Ok(McpToolCallResult::ok_json(&value))
                }

                // --- Agent Control (deliver / queue / wait-any / wait-all / follow) ---
                "ferryx_agent_deliver" => {
                    let session_id = args
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let text = args
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let observe_ms = args.get("observeMs").and_then(Value::as_u64).unwrap_or(0);
                    let request_id = args
                        .get("requestId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("mcp-deliver-{}", uuid::Uuid::new_v4()));
                    let expected_conversation_id = args
                        .get("expectedConversationId")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let host_id = args
                        .get("hostId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let op = crate::agent_control::AgentControlOp::Deliver {
                        session_id,
                        text,
                        request_id,
                        observe_ms,
                        expected_conversation_id,
                    };
                    let resp = daemon
                        .send_request(DaemonRequest::AgentControl {
                            request: op,
                            host_id,
                            supervisor_fence: None,
                            supervisor_account: None,
                            supervisor_id: None,
                        })
                        .await
                        .map_err(ipc_to_mcp)?;
                    match resp {
                        DaemonResponse::AgentControlOk { result } => {
                            Ok(McpToolCallResult::ok_json(&result))
                        }
                        DaemonResponse::Error {
                            message,
                            code,
                            details,
                        } => {
                            let mut err = McpToolError::internal(
                                code.unwrap_or_else(|| "DAEMON_ERROR".to_string()),
                                message,
                            );
                            if let Some(d) = details {
                                err = err.with_details(d);
                            }
                            Err(err)
                        }
                        _ => Err(McpToolError::internal(
                            "UNEXPECTED_RESPONSE",
                            "unexpected daemon response for ferryx_agent_deliver",
                        )),
                    }
                }
                "ferryx_agent_queue" => {
                    let session_id = args
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let text = args
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let mode = match args.get("mode").and_then(Value::as_str) {
                        Some("interrupt") => crate::agent_control::SendMode::Interrupt,
                        Some("nextWake" | "next-wake") => crate::agent_control::SendMode::NextWake,
                        Some("atMs" | "at-ms") => crate::agent_control::SendMode::AtMs(
                            args.get("atMs").and_then(Value::as_u64).unwrap_or(0),
                        ),
                        _ => crate::agent_control::SendMode::AfterTurn,
                    };
                    let request_id = args
                        .get("requestId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("mcp-queue-{}", uuid::Uuid::new_v4()));
                    let expected_conversation_id = args
                        .get("expectedConversationId")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let host_id = args
                        .get("hostId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let op = crate::agent_control::AgentControlOp::ScheduledSend(
                        crate::agent_control::ScheduledSendPayload {
                            request_id,
                            session_id,
                            text,
                            mode,
                            expected_conversation_id,
                        },
                    );
                    let resp = daemon
                        .send_request(DaemonRequest::AgentControl {
                            request: op,
                            host_id,
                            supervisor_fence: None,
                            supervisor_account: None,
                            supervisor_id: None,
                        })
                        .await
                        .map_err(ipc_to_mcp)?;
                    match resp {
                        DaemonResponse::AgentControlOk { result } => {
                            Ok(McpToolCallResult::ok_json(&result))
                        }
                        DaemonResponse::Error {
                            message,
                            code,
                            details,
                        } => {
                            let mut err = McpToolError::internal(
                                code.unwrap_or_else(|| "DAEMON_ERROR".to_string()),
                                message,
                            );
                            if let Some(d) = details {
                                err = err.with_details(d);
                            }
                            Err(err)
                        }
                        _ => Err(McpToolError::internal(
                            "UNEXPECTED_RESPONSE",
                            "unexpected daemon response for ferryx_agent_queue",
                        )),
                    }
                }
                "ferryx_agent_wait_any" | "ferryx_agent_wait_all" => {
                    let mode = if name == "ferryx_agent_wait_any" {
                        crate::agent_control::WaitMode::Any
                    } else {
                        crate::agent_control::WaitMode::All
                    };
                    let session_ids: Vec<String> = args
                        .get("sessionIds")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    let until = args
                        .get("until")
                        .and_then(Value::as_str)
                        .unwrap_or("idle")
                        .to_string();
                    let timeout_ms = args
                        .get("timeoutMs")
                        .and_then(Value::as_u64)
                        .unwrap_or(30_000);
                    let host_id = args
                        .get("hostId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let op = crate::agent_control::AgentControlOp::WaitMulti {
                        session_ids,
                        mode,
                        until,
                        timeout_ms,
                    };
                    let resp = daemon
                        .send_request(DaemonRequest::AgentControl {
                            request: op,
                            host_id,
                            supervisor_fence: None,
                            supervisor_account: None,
                            supervisor_id: None,
                        })
                        .await
                        .map_err(ipc_to_mcp)?;
                    match resp {
                        DaemonResponse::AgentControlOk { result } => {
                            Ok(McpToolCallResult::ok_json(&result))
                        }
                        DaemonResponse::Error {
                            message,
                            code,
                            details,
                        } => {
                            let mut err = McpToolError::internal(
                                code.unwrap_or_else(|| "DAEMON_ERROR".to_string()),
                                message,
                            );
                            if let Some(d) = details {
                                err = err.with_details(d);
                            }
                            Err(err)
                        }
                        _ => Err(McpToolError::internal(
                            "UNEXPECTED_RESPONSE",
                            "unexpected daemon response for ferryx_agent_wait",
                        )),
                    }
                }
                "ferryx_agent_follow" => {
                    let plan = ferryx_agent_control::FollowPlan {
                        session_id: args
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        text: args.get("text").and_then(Value::as_str).map(str::to_string),
                        until: args
                            .get("until")
                            .and_then(Value::as_str)
                            .unwrap_or("idle")
                            .to_string(),
                        observe_ms: args.get("observeMs").and_then(Value::as_u64).unwrap_or(0),
                        timeout_ms: args
                            .get("timeoutMs")
                            .and_then(Value::as_u64)
                            .unwrap_or(30_000),
                        request_id: args
                            .get("requestId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("mcp-follow-{}", uuid::Uuid::new_v4())),
                        expected_conversation_id: args
                            .get("expectedConversationId")
                            .and_then(Value::as_str)
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty()),
                        host_id: args
                            .get("hostId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
                    };
                    let (value, code) =
                        ferryx_agent_control::execute_follow_with(plan, move |op, host_id| {
                            let daemon = Arc::clone(&daemon);
                            async move {
                                match daemon
                                    .send_request(DaemonRequest::AgentControl {
                                        request: op,
                                        host_id,
                                        supervisor_fence: None,
                                        supervisor_account: None,
                                        supervisor_id: None,
                                    })
                                    .await
                                {
                                    Ok(DaemonResponse::AgentControlOk { result }) => {
                                        let mut out = json!({ "ok": true });
                                        if let (Some(map), Value::Object(fields)) =
                                            (out.as_object_mut(), result)
                                        {
                                            map.extend(fields);
                                        }
                                        (out, ferryx_agent_control::EXIT_OK)
                                    }
                                    Ok(DaemonResponse::Error { message, code, .. }) => {
                                        let code = code.unwrap_or_else(|| "INTERNAL".to_string());
                                        ferryx_agent_control::failure(&code, &message)
                                    }
                                    Ok(_) => ferryx_agent_control::failure(
                                        "INTERNAL",
                                        "unexpected daemon response",
                                    ),
                                    Err(err) => ferryx_agent_control::failure(
                                        &err.code.to_string(),
                                        &err.message,
                                    ),
                                }
                            }
                        })
                        .await;
                    if code == ferryx_agent_control::EXIT_OK {
                        Ok(McpToolCallResult::ok_json(&value))
                    } else {
                        let err_code = value
                            .get("code")
                            .and_then(Value::as_str)
                            .unwrap_or("FOLLOW_FAILED");
                        let err_msg = value
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("ferryx_agent_follow failed");
                        Err(McpToolError::internal(err_code, err_msg).with_details(value))
                    }
                }

                // --- Universal Agent Ask-User ---
                crate::mcp::tools_ask_user::TOOL_NAME => {
                    let parsed = crate::mcp::tools_ask_user::parse_and_validate_args(&args)?;
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |elapsed| elapsed.as_millis() as u64);
                    let request_id = format!("mcp-ask-{}", uuid::Uuid::new_v4());
                    let payload = crate::agent_control::AskPayload {
                        request_id,
                        session_id: parsed.session_id.clone(),
                        question: parsed.question.clone(),
                        options: parsed.wire_option_labels(),
                        expires_at_ms: Some(now_ms.saturating_add(parsed.timeout_ms)),
                        hold: crate::agent_control::AskHold {
                            blocking: parsed.blocking,
                            replace_key: parsed.replace_key.clone(),
                            secret_request: None,
                        },
                        deliver_to_session: parsed.deliver_to_session,
                        expected_conversation_id: parsed.expected_conversation_id.clone(),
                    };
                    let req = DaemonRequest::AgentControl {
                        request: crate::agent_control::AgentControlOp::Ask(payload),
                        host_id: None,
                        supervisor_fence: None,
                        supervisor_account: None,
                        supervisor_id: None,
                    };
                    let wait_budget = std::time::Duration::from_millis(parsed.timeout_ms);
                    let resp = if parsed.blocking {
                        match tokio::time::timeout(wait_budget, daemon.send_request_one_shot(req))
                            .await
                        {
                            Ok(Ok(resp)) => resp,
                            Ok(Err(err)) => {
                                return Err(crate::mcp::tools_ask_user::map_ask_user_error(
                                    &err.code.to_string(),
                                    err.message,
                                ));
                            }
                            Err(_) => {
                                return Err(McpToolError::internal(
                                    crate::mcp::tools_ask_user::ASK_USER_TIMEOUT_CODE,
                                    "ask-user timed out before the user answered",
                                ));
                            }
                        }
                    } else {
                        daemon.send_request_one_shot(req).await.map_err(|err| {
                            crate::mcp::tools_ask_user::map_ask_user_error(
                                &err.code.to_string(),
                                err.message,
                            )
                        })?
                    };
                    match resp {
                        DaemonResponse::AgentControlOk { result } => {
                            let formatted = crate::mcp::tools_ask_user::format_ask_user_reply(
                                &parsed, &result,
                            )?;
                            Ok(McpToolCallResult::ok_json(&formatted))
                        }
                        DaemonResponse::Error { code, message, .. } => {
                            Err(crate::mcp::tools_ask_user::map_ask_user_error(
                                code.as_deref().unwrap_or("DAEMON_ERROR"),
                                message,
                            ))
                        }
                        _ => Err(McpToolError::internal(
                            "UNEXPECTED_RESPONSE",
                            "unexpected daemon response for AgentControlOp::Ask",
                        )),
                    }
                }

                // --- Agent Account Quotas ---
                "ferryx_agent_accounts_quota" => {
                    let parsed = crate::mcp::tools_quota::validate_args(&args)?;
                    match parsed.host {
                        None => crate::mcp::tools_quota::execute_local_quota(&parsed).await,
                        Some(host_ref) => {
                            let hosts = daemon.paired_host_list().await.map_err(|error| {
                                McpToolError::internal(error.code, error.message)
                            })?;
                            let host =
                                crate::paired_host::host_ref::resolve_host(&hosts, &host_ref)
                                    .map_err(|miss| {
                                        McpToolError::invalid_params(miss.code, miss.message)
                                    })?;
                            let response = daemon
                                .paired_host_operation(
                                    crate::paired_host::client::OperationRequest {
                                        host_id: host.host_id.clone(),
                                        generation: host.generation,
                                        operation:
                                            crate::paired_host::client::Operation::AgentAccounts,
                                    },
                                )
                                .await
                                .map_err(|error| {
                                    McpToolError::internal(
                                        error.code.clone(),
                                        format!(
                                            "remote host `{}` returned {}",
                                            host.host_id, error.code
                                        ),
                                    )
                                })?;
                            let raw_view = match response.result {
                                crate::paired_host::client::OperationResult::AgentAccounts(v) => v,
                                _ => {
                                    return Err(McpToolError::internal(
                                        "INTERNAL",
                                        "unexpected paired-host result for agent-accounts",
                                    ));
                                }
                            };
                            let quota = crate::mcp::tools_quota::project_remote_quota(
                                raw_view,
                                &host.host_id,
                                parsed.provider,
                                crate::agent_accounts::now_ms(),
                            )?;
                            let value = serde_json::to_value(&quota).map_err(|e| {
                                McpToolError::internal("SERIALIZE_ERROR", e.to_string())
                            })?;
                            Ok(McpToolCallResult::ok_json(&value))
                        }
                    }
                }

                other if crate::mcp::tools_rd::is_rd_tool(other) => {
                    use crate::daemon::protocol::{
                        RdAgentCropRect, RdAgentInputAction, RdAgentOp, RdAgentScreenshotFormat,
                    };
                    use crate::mcp::tools_rd;

                    let host = args
                        .get("host")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);

                    let allowed_apps = tools_rd::parse_rd_allowed_apps_env(
                        std::env::var(tools_rd::RD_ALLOWED_APPS_ENV).ok().as_deref(),
                    )
                    .map_err(|err| {
                        McpToolError::invalid_params(
                            "INVALID_CONFIG",
                            format!("invalid {}: {err}", tools_rd::RD_ALLOWED_APPS_ENV),
                        )
                    })?;
                    enforce_desktop_mcp_rd_allowlist(
                        &allowed_apps,
                        other,
                        &args,
                        host.as_deref(),
                        tools_rd::detect_local_frontmost_app,
                    )
                    .await?;
                    let lease_key = match host.as_deref() {
                        None => None,
                        Some(raw) => {
                            let canonical =
                                self.daemon_client.paired_host_list().await.ok().and_then(
                                    |hosts| {
                                        hosts.into_iter().find_map(|h| {
                                            (h.host_id.eq_ignore_ascii_case(raw)
                                                || h.machine_id.eq_ignore_ascii_case(raw)
                                                || h.display_label.eq_ignore_ascii_case(raw))
                                            .then_some(h.host_id)
                                        })
                                    },
                                );
                            Some(canonical.unwrap_or_else(|| raw.to_owned()))
                        }
                    };
                    let stored_lease = self.rd_leases.lock().get(&lease_key).cloned();
                    let explicit_lease = args
                        .get("leaseToken")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let lease_token = explicit_lease.or(stored_lease);

                    let op = match other {
                        tools_rd::TOOL_RD_STATUS => RdAgentOp::Status,
                        tools_rd::TOOL_RD_SCREEN_INFO => RdAgentOp::ScreenInfo,
                        tools_rd::TOOL_RD_CLIPBOARD_READ => RdAgentOp::ClipboardRead,
                        tools_rd::TOOL_RD_HANDOFF_STATUS => RdAgentOp::HandoffStatus,
                        tools_rd::TOOL_RD_DRIVER_CLAIM => RdAgentOp::DriverClaim {
                            ttl_secs: args.get("ttlSecs").and_then(Value::as_u64),
                        },
                        tools_rd::TOOL_RD_DRIVER_RELEASE => {
                            let token = lease_token.ok_or_else(|| {
                                McpToolError::invalid_params(
                                    "RD_DRIVER_REQUIRED",
                                    "no active RD driver lease for this host",
                                )
                            })?;
                            RdAgentOp::DriverRelease { lease_token: token }
                        }
                        tools_rd::TOOL_RD_SCREENSHOT => {
                            let format = match args.get("format").and_then(Value::as_str) {
                                None | Some("jpeg") => RdAgentScreenshotFormat::Jpeg,
                                Some("png") => RdAgentScreenshotFormat::Png,
                                _ => RdAgentScreenshotFormat::Jpeg,
                            };
                            let crop = match args.get("crop").filter(|v| !v.is_null()) {
                                Some(v) => Some(
                                    serde_json::from_value::<RdAgentCropRect>(v.clone()).map_err(
                                        |e| {
                                            McpToolError::invalid_params(
                                                "INVALID_PARAMS",
                                                format!("invalid crop: {e}"),
                                            )
                                        },
                                    )?,
                                ),
                                None => None,
                            };
                            RdAgentOp::Screenshot {
                                format,
                                quality: args
                                    .get("quality")
                                    .and_then(Value::as_u64)
                                    .map(|v| v.clamp(1, 100) as u8),
                                max_edge: args
                                    .get("maxEdge")
                                    .and_then(Value::as_u64)
                                    .map(|v| v.min(3840) as u32),
                                crop,
                                include_cursor: args
                                    .get("includeCursor")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(true),
                            }
                        }
                        tools_rd::TOOL_RD_WAIT_CHANGE => RdAgentOp::WaitScreenChange {
                            last_frame_id: args.get("lastFrameId").and_then(Value::as_u64),
                            timeout_ms: args.get("timeoutMs").and_then(Value::as_u64),
                        },
                        tools_rd::TOOL_RD_SWITCH_DISPLAY => RdAgentOp::SwitchDisplay {
                            display_index: args["displayIndex"].as_u64().unwrap_or(0) as u8,
                            lease_token,
                        },
                        tools_rd::TOOL_RD_ACT => {
                            let action: RdAgentInputAction =
                                serde_json::from_value(args["action"].clone()).map_err(|e| {
                                    McpToolError::invalid_params(
                                        "INVALID_PARAMS",
                                        format!("invalid RD action: {e}"),
                                    )
                                })?;
                            RdAgentOp::Action {
                                action,
                                lease_token,
                            }
                        }
                        tools_rd::TOOL_RD_CLIPBOARD_WRITE => RdAgentOp::ClipboardWrite {
                            text: args["text"].as_str().unwrap_or_default().to_owned(),
                            lease_token,
                        },
                        tools_rd::TOOL_RD_REQUEST_HELP => RdAgentOp::RequestHelp {
                            reason: args["reason"].as_str().unwrap_or_default().to_owned(),
                            lease_token,
                        },
                        _ => unreachable!(),
                    };

                    let is_screenshot = matches!(op, RdAgentOp::Screenshot { .. });
                    let is_claim = matches!(op, RdAgentOp::DriverClaim { .. });
                    let is_release = matches!(op, RdAgentOp::DriverRelease { .. });

                    let mut value = self
                        .daemon_client
                        .remote_desktop_agent(
                            host.clone(),
                            self.rd_controller_id.clone(),
                            "ferryx-app-mcp".to_owned(),
                            op,
                        )
                        .await
                        .map_err(|err| {
                            let code = err.code.to_string();
                            if matches!(code.as_str(), "RD_DRIVER_EXPIRED" | "RD_DRIVER_REQUIRED") {
                                self.rd_leases.lock().remove(&lease_key);
                            }
                            ipc_to_mcp(err)
                        })?;

                    inject_rd_status_allowed_apps(other, &allowed_apps, &mut value);

                    if is_claim {
                        if let Some(tok) = value.get("leaseToken").and_then(Value::as_str) {
                            self.rd_leases.lock().insert(lease_key, tok.to_owned());
                        }
                    } else if is_release {
                        self.rd_leases.lock().remove(&lease_key);
                    }

                    if is_screenshot {
                        let data = value
                            .get("base64")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let mime = value
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .unwrap_or("image/jpeg")
                            .to_owned();
                        if let Some(obj) = value.as_object_mut() {
                            obj.remove("base64");
                        }
                        Ok(McpToolCallResult::ok_image_with_json(data, mime, &value))
                    } else {
                        Ok(McpToolCallResult::ok_json(&value))
                    }
                }

                other => Err(McpToolError::not_found(other)),
            }
        })
    }
}

#[tauri::command]
pub async fn cmd_mcp_status(manager: State<'_, McpManager>) -> Result<McpStatusDto, IpcError> {
    Ok(manager.status().await)
}

#[tauri::command]
pub async fn cmd_mcp_set_enabled<R: Runtime>(
    app: AppHandle<R>,
    manager: State<'_, McpManager>,
    enabled: bool,
) -> Result<McpStatusDto, IpcError> {
    if app
        .try_state::<crate::DemoModeState>()
        .map(|s| s.is_demo())
        .unwrap_or(false)
    {
        return Err(IpcError::internal(
            "MCP server cannot be modified in demo mode",
        ));
    }
    manager
        .set_enabled(enabled)
        .await
        .map_err(IpcError::internal)
}

#[tauri::command]
pub async fn cmd_mcp_rotate_token<R: Runtime>(
    app: AppHandle<R>,
    manager: State<'_, McpManager>,
) -> Result<McpRotateTokenDto, IpcError> {
    if app
        .try_state::<crate::DemoModeState>()
        .map(|s| s.is_demo())
        .unwrap_or(false)
    {
        return Err(IpcError::internal(
            "MCP server cannot be modified in demo mode",
        ));
    }
    manager.rotate_token().await.map_err(IpcError::internal)
}

#[tauri::command]
pub async fn cmd_mcp_get_client_snippets(
    manager: State<'_, McpManager>,
) -> Result<McpClientSnippetsDto, IpcError> {
    Ok(manager.client_snippets().await)
}

#[tauri::command]
pub async fn cmd_mcp_audit_list(
    manager: State<'_, McpManager>,
    limit: Option<usize>,
) -> Result<Vec<McpAuditEntry>, IpcError> {
    Ok(manager.audit_list(limit))
}

#[tauri::command]
pub async fn cmd_mcp_audit_clear(manager: State<'_, McpManager>) -> Result<(), IpcError> {
    manager.audit_clear();
    Ok(())
}

/// A tab's handoff status and whether an agent controls it now: a tab the user reclaimed waits
/// for the user (`pending`) and no agent controls it, whatever lease it had; otherwise it is
/// `idle`, controlled while an agent holds an unexpired lease on it.
fn handoff_status(
    state: &crate::browser::agent::authority::AuthorityState,
    browser_id: &str,
    now: std::time::Instant,
) -> (&'static str, bool) {
    if state.is_reclaimed(browser_id) {
        return ("pending", false);
    }
    ("idle", state.lease_holder(browser_id, now).is_some())
}

#[cfg(test)]
mod handoff_status_tests {
    use super::handoff_status;
    use crate::browser::agent::authority::AuthorityState;
    use crate::browser::agent::{ApprovalResolution, ControllerId};
    use std::time::{Duration, Instant};

    #[test]
    fn a_reclaimed_tab_waits_for_the_user_and_only_an_unexpired_lease_controls_a_tab() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let id = ControllerId::generate();
        let pairing = state
            .request_pairing(id, "handoff", "0123456789abcdef0123456789abcdef", now)
            .expect("pairing request");
        state
            .resolve(pairing, ApprovalResolution::ApproveOnce, now)
            .expect("pairing approved");

        assert_eq!(handoff_status(&state, "tab-1", now), ("idle", false));
        let (_, life) = state.claim_tab_lease(id, "tab-1", now).expect("lease");
        assert_eq!(handoff_status(&state, "tab-1", now), ("idle", true));
        // A lease that ran out controls nothing, even before anything pruned it.
        assert_eq!(
            handoff_status(&state, "tab-1", now + life + Duration::from_millis(1)),
            ("idle", false)
        );

        state.reclaim("tab-1");
        assert_eq!(handoff_status(&state, "tab-1", now), ("pending", false));
        state.resume("tab-1");
        assert_eq!(handoff_status(&state, "tab-1", now), ("idle", false));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notification::{MAX_BODY_LEN, MAX_TITLE_LEN};

    #[test]
    fn a_notification_keeps_the_clients_title_and_body_within_bounds() {
        let args = json!({ "title": " Build\ndone ", "body": "42 tests passed" });
        let (first_id, title, body) = notification_notice(&args);
        assert_eq!(title, "Build done");
        assert_eq!(body, "42 tests passed");
        assert_ne!(notification_notice(&args).0, first_id);

        let (_, title, body) = notification_notice(&json!({
            "title": "t".repeat(MAX_TITLE_LEN + 1),
            "body": "b".repeat(MAX_BODY_LEN + 1)
        }));
        assert_eq!(title.chars().count(), MAX_TITLE_LEN);
        assert_eq!(body.chars().count(), MAX_BODY_LEN);

        let (_, title, body) = notification_notice(&json!({ "title": " " }));
        assert_eq!(title, "MCP Notification");
        assert_eq!(body, "");
    }

    #[tokio::test]
    async fn desktop_mcp_rd_allowlist_enforces_local_focus_blocks_remote_and_injects_status() {
        use crate::mcp::tools_rd::{
            self, AppAllowlist, RdFocusedApp, RD_APP_NOT_ALLOWED_CODE, TOOL_RD_ACT,
            TOOL_RD_CLIPBOARD_READ, TOOL_RD_CLIPBOARD_WRITE, TOOL_RD_SCREENSHOT, TOOL_RD_STATUS,
            TOOL_RD_SWITCH_DISPLAY,
        };

        let allowlist = AppAllowlist::parse(["Safari"]).unwrap();
        let click_args = json!({
            "action": { "action": "click", "x": 0.5, "y": 0.5, "normalized": true }
        });

        // Local matching OS focus succeeds.
        assert!(enforce_desktop_mcp_rd_allowlist(
            &allowlist,
            TOOL_RD_ACT,
            &click_args,
            None,
            || Some(RdFocusedApp::from_name("Safari")),
        )
        .await
        .is_ok());

        // Local mismatched or unknown OS focus fails closed with RD_APP_NOT_ALLOWED.
        for (tool, args) in [
            (TOOL_RD_ACT, click_args.clone()),
            (TOOL_RD_CLIPBOARD_READ, json!({})),
            (TOOL_RD_CLIPBOARD_WRITE, json!({ "text": "hello" })),
            (TOOL_RD_SWITCH_DISPLAY, json!({ "displayIndex": 1 })),
        ] {
            let wrong = enforce_desktop_mcp_rd_allowlist(&allowlist, tool, &args, None, || {
                Some(RdFocusedApp::from_name("Finder"))
            })
            .await
            .unwrap_err();
            assert_eq!(wrong.error_code, RD_APP_NOT_ALLOWED_CODE, "{tool}");

            let unknown =
                enforce_desktop_mcp_rd_allowlist(&allowlist, tool, &args, None, || None)
                    .await
                    .unwrap_err();
            assert_eq!(unknown.error_code, RD_APP_NOT_ALLOWED_CODE, "{tool}");

            // Remote host fails closed without consulting local OS focus.
            let remote = enforce_desktop_mcp_rd_allowlist(
                &allowlist,
                tool,
                &args,
                Some("maho-win"),
                || panic!("remote RD call must not inspect local OS focus"),
            )
            .await
            .unwrap_err();
            assert_eq!(remote.error_code, RD_APP_NOT_ALLOWED_CODE, "{tool}");
        }

        // Exempt tools and emergency release_all pass without probing local focus.
        for (tool, args) in [
            (TOOL_RD_STATUS, json!({})),
            (TOOL_RD_SCREENSHOT, json!({})),
            (
                TOOL_RD_ACT,
                json!({ "action": { "action": "release_all" } }),
            ),
        ] {
            assert!(enforce_desktop_mcp_rd_allowlist(
                &allowlist,
                tool,
                &args,
                Some("maho-win"),
                || panic!("exempt tool must not inspect local OS focus"),
            )
            .await
            .is_ok());
        }

        // Status response injects allowedApps when non-empty.
        let mut status = json!({ "enabled": true });
        inject_rd_status_allowed_apps(TOOL_RD_STATUS, &allowlist, &mut status);
        assert_eq!(status["allowedApps"], json!(["safari"]));

        // Invalid FERRYX_RD_ALLOWED_APPS fails closed.
        assert!(tools_rd::parse_rd_allowed_apps_env(Some(r#"["*"]"#)).is_err());
    }
}
