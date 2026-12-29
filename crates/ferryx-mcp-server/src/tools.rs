#![allow(clippy::result_large_err)]

use crate::protocol::{
    McpToolCallResult, McpToolDefinition, INTERNAL_ERROR, INVALID_PARAMS, METHOD_NOT_FOUND,
};
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;

#[derive(Debug, Clone)]
pub struct McpToolError {
    pub rpc_code: i64,
    pub error_code: String,
    pub message: String,
    pub details: Option<Value>,
}

impl McpToolError {
    pub fn invalid_params(error_code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            rpc_code: INVALID_PARAMS,
            error_code: error_code.into(),
            message: message.into(),
            details: None,
        }
    }

    pub fn not_found(name: &str) -> Self {
        Self {
            rpc_code: METHOD_NOT_FOUND,
            error_code: "UNKNOWN_TOOL".to_string(),
            message: format!("unknown MCP tool `{name}`"),
            details: None,
        }
    }

    pub fn internal(error_code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            rpc_code: INTERNAL_ERROR,
            error_code: error_code.into(),
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }
}

pub type McpToolFuture<'a> =
    Pin<Box<dyn Future<Output = Result<McpToolCallResult, McpToolError>> + Send + 'a>>;

/// Backend abstraction implemented by the GUI process (`TauriMcpBackend`) and test mocks.
///
/// The GUI implementation MUST dispatch workspace/worktree/terminal tools through its existing
/// `DaemonClient` (never spawning a second `DaemonSessionService`) and browser/notification tools
/// through GUI managed state.
pub trait McpBackend: Send + Sync + 'static {
    fn execute_tool<'a>(&'a self, name: &'a str, args: Value) -> McpToolFuture<'a>;
}

/// Fallback backend returning a structured unavailable error when no GUI backend is attached.
#[derive(Default)]
pub struct UnavailableMcpBackend;

impl McpBackend for UnavailableMcpBackend {
    fn execute_tool<'a>(&'a self, name: &'a str, _args: Value) -> McpToolFuture<'a> {
        let name = name.to_string();
        Box::pin(async move {
            Err(McpToolError::internal(
                "BACKEND_UNAVAILABLE",
                format!("MCP backend unavailable for tool `{name}`"),
            ))
        })
    }
}

fn tool_def(name: &str, description: &str, input_schema: Value) -> McpToolDefinition {
    McpToolDefinition {
        name: name.to_string(),
        description: description.to_string(),
        input_schema,
    }
}

pub fn tool_definitions() -> Vec<McpToolDefinition> {
    let mut defs = vec![
        // Workspaces
        tool_def(
            "ferryx_workspace_list",
            "List registered Ferryx workspaces.",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        ),
        tool_def(
            "ferryx_workspace_register",
            "Register a local Git repository as a Ferryx workspace.",
            json!({
                "type": "object",
                "properties": {
                    "repoPath": { "type": "string" },
                    "workspaceId": { "type": "string" }
                },
                "required": ["repoPath"]
            }),
        ),
        tool_def(
            "ferryx_workspace_unregister",
            "Unregister a Ferryx workspace from the catalog and daemon.",
            json!({
                "type": "object",
                "properties": { "workspaceId": { "type": "string" } },
                "required": ["workspaceId"]
            }),
        ),
        // Worktrees
        tool_def(
            "ferryx_worktree_list",
            "List Git worktrees for a workspace.",
            json!({
                "type": "object",
                "properties": { "workspaceId": { "type": "string" } },
                "required": ["workspaceId"]
            }),
        ),
        tool_def(
            "ferryx_worktree_create",
            "Create a new Git worktree in a workspace. Ferryx picks its directory and returns it.",
            json!({
                "type": "object",
                "properties": {
                    "workspaceId": { "type": "string" },
                    "branch": { "type": "string" },
                    "baseRef": { "type": "string" }
                },
                "required": ["workspaceId", "branch"]
            }),
        ),
        tool_def(
            "ferryx_worktree_status",
            "Inspect dirty/clean status for a worktree.",
            json!({
                "type": "object",
                "properties": {
                    "workspaceId": { "type": "string" },
                    "worktree": { "type": "string" }
                },
                "required": ["workspaceId", "worktree"]
            }),
        ),
        tool_def(
            "ferryx_worktree_delete",
            "Delete a worktree. When destructive=true, explicit confirm=true is required.",
            json!({
                "type": "object",
                "properties": {
                    "workspaceId": { "type": "string" },
                    "worktree": { "type": "string" },
                    "destructive": { "type": "boolean" },
                    "confirm": { "type": "boolean" }
                },
                "required": ["workspaceId", "worktree"]
            }),
        ),
        // Terminals / PTY Sessions
        tool_def(
            "ferryx_terminal_list",
            "List live terminal/PTY sessions managed by the Ferryx daemon.",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        ),
        tool_def(
            "ferryx_terminal_spawn",
            "Spawn a new terminal/PTY session via the Ferryx daemon.",
            json!({
                "type": "object",
                "properties": {
                    "cwd": { "type": "string" },
                    "shell": { "type": "string" },
                    "cols": { "type": "integer", "minimum": 1 },
                    "rows": { "type": "integer", "minimum": 1 },
                    "workspaceId": { "type": "string" }
                },
                "required": ["workspaceId"]
            }),
        ),
        tool_def(
            "ferryx_terminal_write",
            "Write UTF-8 input bytes to a terminal session.",
            json!({
                "type": "object",
                "properties": {
                    "sessionId": { "type": "string" },
                    "data": { "type": "string" },
                    "expectedConversationId": {
                        "type": "string",
                        "description": "Optional active conversation/provider session ID precondition. Refuses the write with 0 bytes written if the active conversation differs or is unknown."
                    }
                },
                "required": ["sessionId", "data"]
            }),
        ),
        tool_def(
            "ferryx_terminal_read_snapshot",
            "Read a scrollback/state snapshot from a terminal session.",
            json!({
                "type": "object",
                "properties": { "sessionId": { "type": "string" } },
                "required": ["sessionId"]
            }),
        ),
        tool_def(
            "ferryx_terminal_resize",
            "Resize a terminal PTY grid.",
            json!({
                "type": "object",
                "properties": {
                    "sessionId": { "type": "string" },
                    "cols": { "type": "integer", "minimum": 1 },
                    "rows": { "type": "integer", "minimum": 1 }
                },
                "required": ["sessionId", "cols", "rows"]
            }),
        ),
        tool_def(
            "ferryx_terminal_signal",
            "Send a signal (e.g. interrupt, terminate, kill) to a terminal session.",
            json!({
                "type": "object",
                "properties": {
                    "sessionId": { "type": "string" },
                    "signal": { "type": "string" }
                },
                "required": ["sessionId", "signal"]
            }),
        ),
        tool_def(
            "ferryx_terminal_close",
            "Close a terminal session on the Ferryx daemon.",
            json!({
                "type": "object",
                "properties": { "sessionId": { "type": "string" } },
                "required": ["sessionId"]
            }),
        ),
        // Embedded Browser
        tool_def(
            "ferryx_browser_list",
            "List embedded browser tabs.",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        ),
        tool_def(
            "ferryx_browser_create",
            "Create a new embedded browser tab with a validated http/https URL.",
            json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "workspaceId": { "type": "string" },
                    "worktreePath": { "type": "string" }
                },
                "required": ["url"]
            }),
        ),
        tool_def(
            "ferryx_browser_navigate",
            "Navigate an embedded browser tab to a validated http/https URL.",
            json!({
                "type": "object",
                "properties": {
                    "browserId": { "type": "string" },
                    "url": { "type": "string" }
                },
                "required": ["browserId", "url"]
            }),
        ),
        tool_def(
            "ferryx_browser_snapshot",
            "Capture an automation snapshot of an embedded browser tab.",
            json!({
                "type": "object",
                "properties": { "browserId": { "type": "string" } },
                "required": ["browserId"]
            }),
        ),
        tool_def(
            "ferryx_browser_act",
            "Perform an automation action (click/fill/keypress/etc.) on an embedded browser tab.",
            json!({
                "type": "object",
                "properties": {
                    "browserId": { "type": "string" },
                    "generation": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "The generation returned by the latest ferryx_browser_snapshot of this tab. A stale value is refused, because the page has changed since."
                    },
                    "action": { "type": "object" },
                    "postcondition": { "type": "object" }
                },
                "required": ["browserId", "generation", "action"]
            }),
        ),
        tool_def(
            "ferryx_browser_close",
            "Close an embedded browser tab.",
            json!({
                "type": "object",
                "properties": { "browserId": { "type": "string" } },
                "required": ["browserId"]
            }),
        ),
        // Notifications
        tool_def(
            "ferryx_notification_send",
            "Send a desktop notification through Ferryx.",
            json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "body": { "type": "string" },
                    "sessionId": { "type": "string" }
                },
                "required": ["title"]
            }),
        ),
        // Universal Agent Ask-User (backed by AgentControlOp::Ask)
        crate::tools_ask_user::tool_definition(),
        // Agent Account Quotas
        crate::tools_quota::tool_definition(),
    ];
    defs.extend(crate::tools_agent::agent_tool_definitions());
    defs.extend(crate::tools_browser_handoff::browser_handoff_tool_definitions());
    defs.extend(crate::tools_rd::rd_tool_definitions());
    defs
}

fn require_non_empty_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, McpToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            McpToolError::invalid_params(
                "INVALID_PARAMS",
                format!("missing or empty required string argument `{key}`"),
            )
        })
}

/// The page generation a browser action was planned against. It has no default: guessing the
/// current one would let an action hit a page the client has not seen.
pub fn require_generation(args: &Value) -> Result<u64, McpToolError> {
    args.get("generation")
        .and_then(Value::as_u64)
        .filter(|generation| *generation > 0)
        .ok_or_else(|| {
            McpToolError::invalid_params(
                "INVALID_PARAMS",
                "`generation` must be the one the latest ferryx_browser_snapshot returned",
            )
        })
}

fn require_bool(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn sanitize_url(url_str: &str) -> Result<String, String> {
    let parsed = url::Url::parse(url_str).map_err(|e| format!("Invalid URL format: {e}"))?;

    let scheme = parsed.scheme().to_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("Disallowed URL scheme: {scheme}"));
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URL contains embedded credentials".to_string());
    }

    Ok(parsed.to_string())
}

/// Validates tool name, required parameters, and safety guards before dispatching to `backend`.
pub fn dispatch_tool_call<'a>(
    backend: &'a dyn McpBackend,
    name: &'a str,
    mut args: Value,
) -> McpToolFuture<'a> {
    if !args.is_object() {
        if args.is_null() {
            args = json!({});
        } else {
            return Box::pin(async {
                Err(McpToolError::invalid_params(
                    "INVALID_PARAMS",
                    "tool arguments must be a JSON object",
                ))
            });
        }
    }

    let validation: Result<(), McpToolError> = match name {
        "ferryx_workspace_list" | "ferryx_terminal_list" | "ferryx_browser_list" => Ok(()),
        "ferryx_workspace_register" => require_non_empty_str(&args, "repoPath").map(|_| ()),
        "ferryx_workspace_unregister" | "ferryx_worktree_list" | "ferryx_terminal_spawn" => {
            require_non_empty_str(&args, "workspaceId").map(|_| ())
        }
        "ferryx_worktree_create" => require_non_empty_str(&args, "workspaceId")
            .and_then(|_| require_non_empty_str(&args, "branch"))
            .map(|_| ()),
        "ferryx_worktree_status" => require_non_empty_str(&args, "workspaceId")
            .and_then(|_| require_non_empty_str(&args, "worktree"))
            .map(|_| ()),
        "ferryx_worktree_delete" => require_non_empty_str(&args, "workspaceId")
            .and_then(|_| require_non_empty_str(&args, "worktree"))
            .and_then(|_| {
                let destructive = require_bool(&args, "destructive");
                let confirmed = require_bool(&args, "confirm");
                if destructive && !confirmed {
                    return Err(McpToolError::invalid_params(
                        "DESTRUCTIVE_CONFIRM_REQUIRED",
                        "DESTRUCTIVE_CONFIRM_REQUIRED: ferryx_worktree_delete with destructive=true requires explicit confirm=true",
                    ));
                }
                Ok(())
            }),
        "ferryx_terminal_write" => require_non_empty_str(&args, "sessionId")
            .and_then(|_| {
                args.get("data")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        McpToolError::invalid_params(
                            "INVALID_PARAMS",
                            "missing required string argument `data`",
                        )
                    })
            })
            .and_then(|_| {
                if let Some(raw) = args.get("expectedConversationId").filter(|v| !v.is_null()) {
                    let s = raw.as_str().ok_or_else(|| {
                        McpToolError::invalid_params(
                            "INVALID_PARAMS",
                            "optional argument `expectedConversationId` must be a string",
                        )
                    })?;
                    if s.bytes().any(|b| b < 0x20 || b == 0x7f)
                        || s.trim().is_empty()
                        || s.trim().len() > 512
                    {
                        return Err(McpToolError::invalid_params(
                            "INVALID_PARAMS",
                            "optional argument `expectedConversationId` must be a non-empty string without control characters (max 512 bytes)",
                        ));
                    }
                }
                Ok(())
            }),
        "ferryx_terminal_read_snapshot" | "ferryx_terminal_close" => {
            require_non_empty_str(&args, "sessionId").map(|_| ())
        }
        "ferryx_terminal_resize" => require_non_empty_str(&args, "sessionId")
            .and_then(|_| {
                let cols = args.get("cols").and_then(Value::as_u64).unwrap_or(0);
                let rows = args.get("rows").and_then(Value::as_u64).unwrap_or(0);
                if cols == 0 || cols > u16::MAX as u64 || rows == 0 || rows > u16::MAX as u64 {
                    return Err(McpToolError::invalid_params(
                        "INVALID_PARAMS",
                        "cols and rows must be integers in 1..=65535",
                    ));
                }
                Ok(())
            }),
        "ferryx_terminal_signal" => require_non_empty_str(&args, "sessionId")
            .and_then(|_| require_non_empty_str(&args, "signal"))
            .map(|_| ()),
        "ferryx_browser_create" => {
            let result = require_non_empty_str(&args, "url").and_then(|raw| {
                sanitize_url(raw).map_err(|err| {
                    McpToolError::invalid_params("INVALID_URL", format!("rejected URL: {err}"))
                })
            });
            result.map(|clean| {
                args["url"] = Value::String(clean);
            })
        }
        "ferryx_browser_navigate" => {
            let result = require_non_empty_str(&args, "browserId")
                .and_then(|_| require_non_empty_str(&args, "url"))
                .and_then(|raw| {
                    sanitize_url(raw).map_err(|err| {
                        McpToolError::invalid_params("INVALID_URL", format!("rejected URL: {err}"))
                    })
                });
            result.map(|clean| {
                args["url"] = Value::String(clean);
            })
        }
        "ferryx_browser_snapshot" | "ferryx_browser_close" => {
            require_non_empty_str(&args, "browserId").map(|_| ())
        }
        "ferryx_browser_act" => require_non_empty_str(&args, "browserId").and_then(|_| {
            if !args.get("action").is_some_and(Value::is_object) {
                return Err(McpToolError::invalid_params(
                    "INVALID_PARAMS",
                    "missing required object argument `action`",
                ));
            }
            require_generation(&args).map(|_| ())
        }),
        "ferryx_notification_send" => require_non_empty_str(&args, "title").map(|_| ()),
        crate::tools_ask_user::TOOL_NAME => {
            crate::tools_ask_user::parse_and_validate_args(&args).map(|_| ())
        }
        crate::tools_quota::TOOL_AGENT_ACCOUNTS_QUOTA => {
            crate::tools_quota::validate_args(&args).map(|_| ())
        }
        other => {
            if let Some(res) = crate::tools_agent::validate_agent_tool_call(other, &args) {
                res
            } else if let Some(res) =
                crate::tools_browser_handoff::validate_browser_handoff_tool(other, &args)
            {
                res
            } else if let Some(res) = crate::tools_rd::validate_rd_tool_call(other, &args) {
                res
            } else {
                Err(McpToolError::not_found(other))
            }
        }
    };

    if let Err(err) = validation {
        return Box::pin(async move { Err(err) });
    }

    backend.execute_tool(name, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The error code of a call: `BACKEND_UNAVAILABLE` when it passed validation.
    async fn error_code(name: &str, args: Value) -> String {
        dispatch_tool_call(&UnavailableMcpBackend, name, args)
            .await
            .expect_err("no backend answers")
            .error_code
    }

    fn schema(name: &str) -> Value {
        tool_definitions()
            .into_iter()
            .find(|tool| tool.name == name)
            .expect("tool")
            .input_schema
    }

    #[tokio::test]
    async fn terminal_spawn_requires_the_workspace_its_schema_names() {
        assert_eq!(
            schema("ferryx_terminal_spawn")["required"],
            json!(["workspaceId"])
        );
        for bad in [json!({ "cwd": "/tmp" }), json!({ "workspaceId": " " })] {
            let code = error_code("ferryx_terminal_spawn", bad).await;
            assert_eq!(code, "INVALID_PARAMS");
        }
        let args = json!({ "workspaceId": "ws-1" });
        let code = error_code("ferryx_terminal_spawn", args).await;
        assert_eq!(code, "BACKEND_UNAVAILABLE");
    }

    #[test]
    fn worktree_create_offers_only_arguments_the_backend_reads() {
        let schema = schema("ferryx_worktree_create");
        let mut offered: Vec<&String> = schema["properties"].as_object().unwrap().keys().collect();
        offered.sort();
        assert_eq!(offered, ["baseRef", "branch", "workspaceId"]);
    }

    #[tokio::test]
    async fn browser_act_requires_the_generation_its_schema_names() {
        let required = schema("ferryx_browser_act")["required"].clone();
        assert!(required.as_array().unwrap().contains(&json!("generation")));

        let call = |generation: Value| {
            json!({
                "browserId": "b-1",
                "generation": generation,
                "action": { "type": "click" }
            })
        };
        for bad in [Value::Null, json!(0), json!(-1), json!("1")] {
            let code = error_code("ferryx_browser_act", call(bad.clone())).await;
            assert_eq!(code, "INVALID_PARAMS", "{bad}");
        }
        let code = error_code("ferryx_browser_act", call(json!(1))).await;
        assert_eq!(code, "BACKEND_UNAVAILABLE");
    }

    #[tokio::test]
    async fn conversation_guard_terminal_write_schema_validation_and_guarded_dispatch() {
        use std::sync::{Arc, Mutex};

        let s = schema("ferryx_terminal_write");
        assert_eq!(s["required"], json!(["sessionId", "data"]));
        assert_eq!(
            s["properties"]["expectedConversationId"]["type"],
            json!("string")
        );

        // Malformed expectedConversationId is rejected before reaching the backend.
        for bad in [
            json!(""),
            json!("   "),
            json!("conv\nA"),
            json!("conv\x00A"),
            json!(123),
            json!("x".repeat(513)),
        ] {
            let err = dispatch_tool_call(
                &UnavailableMcpBackend,
                "ferryx_terminal_write",
                json!({
                    "sessionId": "s-1",
                    "data": "hi\n",
                    "expectedConversationId": bad
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(err.error_code, "INVALID_PARAMS");
        }

        // Mock guarded backend simulating active conversation rotation conv-A -> conv-B.
        struct GuardedMock {
            active: Arc<Mutex<Option<String>>>,
            written: Arc<Mutex<Vec<String>>>,
        }
        impl McpBackend for GuardedMock {
            fn execute_tool<'a>(&'a self, _name: &'a str, args: Value) -> McpToolFuture<'a> {
                let active = Arc::clone(&self.active);
                let written = Arc::clone(&self.written);
                Box::pin(async move {
                    let expected = args
                        .get("expectedConversationId")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string());
                    if let Some(expected) = expected {
                        let current = active.lock().unwrap().clone();
                        match current {
                            None => {
                                return Err(McpToolError::internal(
                                    "CONVERSATION_IDENTITY_UNKNOWN",
                                    "active conversation unknown",
                                )
                                .with_details(
                                    json!({ "expected": expected, "actual": Value::Null }),
                                ));
                            }
                            Some(actual) if actual != expected => {
                                return Err(McpToolError::internal(
                                    "CONVERSATION_MISMATCH",
                                    format!("expected {expected}, actual {actual}"),
                                )
                                .with_details(json!({ "expected": expected, "actual": actual })));
                            }
                            Some(_) => {}
                        }
                    }
                    let data = args["data"].as_str().unwrap().to_string();
                    written.lock().unwrap().push(data);
                    Ok(McpToolCallResult::ok_json(&json!({ "ok": true })))
                })
            }
        }

        let mock = GuardedMock {
            active: Arc::new(Mutex::new(Some("conv-A".into()))),
            written: Arc::new(Mutex::new(Vec::new())),
        };

        // Matching expectedConversationId succeeds and writes bytes.
        let ok = dispatch_tool_call(
            &mock,
            "ferryx_terminal_write",
            json!({
                "sessionId": "s-1",
                "data": "hello\n",
                "expectedConversationId": "conv-A"
            }),
        )
        .await
        .unwrap();
        assert!(!ok.is_error);
        assert_eq!(*mock.written.lock().unwrap(), vec!["hello\n".to_string()]);

        // Rotate conv-A -> conv-B; sending with expectedConversationId="conv-A" writes 0 bytes.
        *mock.active.lock().unwrap() = Some("conv-B".into());
        let err = dispatch_tool_call(
            &mock,
            "ferryx_terminal_write",
            json!({
                "sessionId": "s-1",
                "data": "must-not-write\n",
                "expectedConversationId": "conv-A"
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.error_code, "CONVERSATION_MISMATCH");
        assert_eq!(
            err.details,
            Some(json!({ "expected": "conv-A", "actual": "conv-B" }))
        );
        assert_eq!(
            *mock.written.lock().unwrap(),
            vec!["hello\n".to_string()],
            "0 bytes written on mismatch"
        );

        // Omitting expectedConversationId still succeeds (backward compatibility).
        let unguarded = dispatch_tool_call(
            &mock,
            "ferryx_terminal_write",
            json!({
                "sessionId": "s-1",
                "data": "unguarded\n"
            }),
        )
        .await
        .unwrap();
        assert!(!unguarded.is_error);
        assert_eq!(
            *mock.written.lock().unwrap(),
            vec!["hello\n".to_string(), "unguarded\n".to_string()]
        );
    }
}
