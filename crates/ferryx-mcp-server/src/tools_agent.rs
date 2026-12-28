#![allow(clippy::result_large_err)]

use crate::protocol::McpToolDefinition;
use crate::tools::McpToolError;
use serde_json::{json, Value};

const VALID_UNTIL: &[&str] = &["working", "blocked", "idle", "prompt", "any"];
const VALID_QUEUE_MODES: &[&str] = &[
    "afterTurn",
    "after-turn",
    "interrupt",
    "nextWake",
    "next-wake",
    "atMs",
    "at-ms",
];

fn tool_def(name: &str, description: &str, input_schema: Value) -> McpToolDefinition {
    McpToolDefinition {
        name: name.to_string(),
        description: description.to_string(),
        input_schema,
    }
}

/// MCP tool definitions for multi-session agent orchestration (`deliver`, `queue`, `wait-any`,
/// `wait-all`, and unified `follow` with `nextAction` hints).
pub fn agent_tool_definitions() -> Vec<McpToolDefinition> {
    vec![
        tool_def(
            "ferryx_agent_deliver",
            "Deliver a prompt to an agent session with causal turn-start receipt and optional conversation-identity guard.",
            json!({
                "type": "object",
                "properties": {
                    "sessionId": { "type": "string" },
                    "text": { "type": "string" },
                    "observeMs": { "type": "integer", "minimum": 0 },
                    "requestId": { "type": "string" },
                    "expectedConversationId": {
                        "type": "string",
                        "description": "Optional active conversation/provider session ID precondition. Refuses delivery with 0 bytes written if the active conversation differs or is unknown."
                    },
                    "hostId": { "type": "string" }
                },
                "required": ["sessionId", "text"]
            }),
        ),
        tool_def(
            "ferryx_agent_queue",
            "Schedule a durable send to an agent session (afterTurn, interrupt, nextWake, or atMs) with optional conversation-identity guard.",
            json!({
                "type": "object",
                "properties": {
                    "sessionId": { "type": "string" },
                    "text": { "type": "string" },
                    "mode": {
                        "type": "string",
                        "enum": ["afterTurn", "interrupt", "nextWake", "atMs"]
                    },
                    "atMs": { "type": "integer", "minimum": 0 },
                    "requestId": { "type": "string" },
                    "expectedConversationId": {
                        "type": "string",
                        "description": "Optional active conversation/provider session ID precondition."
                    },
                    "hostId": { "type": "string" }
                },
                "required": ["sessionId", "text"]
            }),
        ),
        tool_def(
            "ferryx_agent_wait_any",
            "Wait across multiple agent sessions until ANY session reaches the requested state (or exits/fails), returning the waking session and structured nextAction hint.",
            json!({
                "type": "object",
                "properties": {
                    "sessionIds": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1
                    },
                    "until": {
                        "type": "string",
                        "enum": ["working", "blocked", "idle", "prompt", "any"]
                    },
                    "timeoutMs": { "type": "integer", "minimum": 1 },
                    "hostId": { "type": "string" }
                },
                "required": ["sessionIds"]
            }),
        ),
        tool_def(
            "ferryx_agent_wait_all",
            "Wait across multiple agent sessions until ALL sessions reach the requested state (or exit/fail), returning per-session outcomes and structured nextAction hint.",
            json!({
                "type": "object",
                "properties": {
                    "sessionIds": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1
                    },
                    "until": {
                        "type": "string",
                        "enum": ["working", "blocked", "idle", "prompt", "any"]
                    },
                    "timeoutMs": { "type": "integer", "minimum": 1 },
                    "hostId": { "type": "string" }
                },
                "required": ["sessionIds"]
            }),
        ),
        tool_def(
            "ferryx_agent_follow",
            "Unified send-when-ready + wait on an agent session, returning delivery receipt, observation, childResult summary, and structured nextAction hint.",
            json!({
                "type": "object",
                "properties": {
                    "sessionId": { "type": "string" },
                    "text": { "type": "string" },
                    "until": {
                        "type": "string",
                        "enum": ["working", "blocked", "idle", "prompt", "any"]
                    },
                    "observeMs": { "type": "integer", "minimum": 0 },
                    "timeoutMs": { "type": "integer", "minimum": 1 },
                    "requestId": { "type": "string" },
                    "expectedConversationId": {
                        "type": "string",
                        "description": "Optional active conversation/provider session ID precondition."
                    },
                    "hostId": { "type": "string" }
                },
                "required": ["sessionId"]
            }),
        ),
    ]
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

fn validate_optional_text(args: &Value, key: &str, required: bool) -> Result<(), McpToolError> {
    match args.get(key).filter(|v| !v.is_null()) {
        None if required => Err(McpToolError::invalid_params(
            "INVALID_PARAMS",
            format!("missing required string argument `{key}`"),
        )),
        None => Ok(()),
        Some(raw) => {
            let text = raw.as_str().ok_or_else(|| {
                McpToolError::invalid_params(
                    "INVALID_PARAMS",
                    format!("argument `{key}` must be a string"),
                )
            })?;
            if text.trim().is_empty() || text.contains('\0') {
                return Err(McpToolError::invalid_params(
                    "INVALID_PARAMS",
                    format!("argument `{key}` must not be empty or contain NUL"),
                ));
            }
            Ok(())
        }
    }
}

fn validate_optional_expected_conversation_id(args: &Value) -> Result<(), McpToolError> {
    if let Some(raw) = args.get("expectedConversationId").filter(|v| !v.is_null()) {
        let s = raw.as_str().ok_or_else(|| {
            McpToolError::invalid_params(
                "INVALID_PARAMS",
                "optional argument `expectedConversationId` must be a string",
            )
        })?;
        if s.bytes().any(|b| b < 0x20 || b == 0x7f) || s.trim().is_empty() || s.trim().len() > 512
        {
            return Err(McpToolError::invalid_params(
                "INVALID_PARAMS",
                "optional argument `expectedConversationId` must be a non-empty string without control characters (max 512 bytes)",
            ));
        }
    }
    Ok(())
}

fn validate_optional_until(args: &Value) -> Result<(), McpToolError> {
    if let Some(raw) = args.get("until").filter(|v| !v.is_null()) {
        let s = raw.as_str().ok_or_else(|| {
            McpToolError::invalid_params("INVALID_PARAMS", "`until` must be a string")
        })?;
        if !VALID_UNTIL.contains(&s) {
            return Err(McpToolError::invalid_params(
                "INVALID_PARAMS",
                "`until` must be one of working, blocked, idle, prompt, or any",
            ));
        }
    }
    Ok(())
}

fn validate_optional_positive_timeout(args: &Value) -> Result<(), McpToolError> {
    if let Some(raw) = args.get("timeoutMs").filter(|v| !v.is_null()) {
        let ms = raw.as_u64().ok_or_else(|| {
            McpToolError::invalid_params(
                "INVALID_PARAMS",
                "`timeoutMs` must be a positive integer",
            )
        })?;
        if ms == 0 {
            return Err(McpToolError::invalid_params(
                "INVALID_PARAMS",
                "`timeoutMs` must be greater than 0",
            ));
        }
    }
    Ok(())
}

fn validate_optional_non_negative_u64(args: &Value, key: &str) -> Result<(), McpToolError> {
    if let Some(raw) = args.get(key).filter(|v| !v.is_null()) {
        if raw.as_u64().is_none() {
            return Err(McpToolError::invalid_params(
                "INVALID_PARAMS",
                format!("`{key}` must be a non-negative integer"),
            ));
        }
    }
    Ok(())
}

fn validate_session_ids(args: &Value) -> Result<(), McpToolError> {
    let arr = args
        .get("sessionIds")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            McpToolError::invalid_params(
                "INVALID_PARAMS",
                "missing required array argument `sessionIds`",
            )
        })?;
    if arr.is_empty() {
        return Err(McpToolError::invalid_params(
            "INVALID_PARAMS",
            "`sessionIds` must contain at least one session id",
        ));
    }
    for entry in arr {
        let valid = entry
            .as_str()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty() && !s.contains('\0'));
        if !valid {
            return Err(McpToolError::invalid_params(
                "INVALID_PARAMS",
                "every entry in `sessionIds` must be a non-empty string",
            ));
        }
    }
    Ok(())
}

/// Validates parameters for the 5 agent-orchestration MCP tools. Returns `None` if `name` is not
/// handled by this submodule.
pub fn validate_agent_tool_call(name: &str, args: &Value) -> Option<Result<(), McpToolError>> {
    match name {
        "ferryx_agent_deliver" => Some(
            require_non_empty_str(args, "sessionId")
                .and_then(|_| validate_optional_text(args, "text", true))
                .and_then(|_| validate_optional_non_negative_u64(args, "observeMs"))
                .and_then(|_| validate_optional_expected_conversation_id(args)),
        ),
        "ferryx_agent_queue" => Some(
            require_non_empty_str(args, "sessionId")
                .and_then(|_| validate_optional_text(args, "text", true))
                .and_then(|_| validate_optional_expected_conversation_id(args))
                .and_then(|_| validate_optional_non_negative_u64(args, "atMs"))
                .and_then(|_| {
                    if let Some(raw) = args.get("mode").filter(|v| !v.is_null()) {
                        let mode = raw.as_str().ok_or_else(|| {
                            McpToolError::invalid_params(
                                "INVALID_PARAMS",
                                "`mode` must be a string",
                            )
                        })?;
                        if !VALID_QUEUE_MODES.contains(&mode) {
                            return Err(McpToolError::invalid_params(
                                "INVALID_PARAMS",
                                "`mode` must be afterTurn, interrupt, nextWake, or atMs",
                            ));
                        }
                        if matches!(mode, "atMs" | "at-ms")
                            && args.get("atMs").and_then(Value::as_u64).is_none()
                        {
                            return Err(McpToolError::invalid_params(
                                "INVALID_PARAMS",
                                "`atMs` is required when `mode` is atMs",
                            ));
                        }
                    }
                    Ok(())
                }),
        ),
        "ferryx_agent_wait_any" | "ferryx_agent_wait_all" => Some(
            validate_session_ids(args)
                .and_then(|_| validate_optional_until(args))
                .and_then(|_| validate_optional_positive_timeout(args)),
        ),
        "ferryx_agent_follow" => Some(
            require_non_empty_str(args, "sessionId")
                .and_then(|_| validate_optional_text(args, "text", false))
                .and_then(|_| validate_optional_until(args))
                .and_then(|_| validate_optional_non_negative_u64(args, "observeMs"))
                .and_then(|_| validate_optional_positive_timeout(args))
                .and_then(|_| validate_optional_expected_conversation_id(args)),
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::McpToolCallResult;
    use crate::tools::{
        dispatch_tool_call, tool_definitions, McpBackend, McpToolFuture, UnavailableMcpBackend,
    };

    fn schema(name: &str) -> Value {
        tool_definitions()
            .into_iter()
            .find(|t| t.name == name)
            .expect("agent MCP tool must be registered")
            .input_schema
    }

    #[test]
    fn multi_wait_follow_registers_all_five_agent_mcp_tool_schemas() {
        let deliver = schema("ferryx_agent_deliver");
        assert_eq!(deliver["required"], json!(["sessionId", "text"]));
        assert_eq!(
            deliver["properties"]["expectedConversationId"]["type"],
            "string"
        );

        let queue = schema("ferryx_agent_queue");
        assert_eq!(queue["required"], json!(["sessionId", "text"]));
        assert_eq!(
            queue["properties"]["mode"]["enum"],
            json!(["afterTurn", "interrupt", "nextWake", "atMs"])
        );

        for wait_tool in ["ferryx_agent_wait_any", "ferryx_agent_wait_all"] {
            let s = schema(wait_tool);
            assert_eq!(s["required"], json!(["sessionIds"]));
            assert_eq!(s["properties"]["sessionIds"]["type"], "array");
            assert_eq!(
                s["properties"]["until"]["enum"],
                json!(["working", "blocked", "idle", "prompt", "any"])
            );
        }

        let follow = schema("ferryx_agent_follow");
        assert_eq!(follow["required"], json!(["sessionId"]));
        assert_eq!(
            follow["properties"]["expectedConversationId"]["type"],
            "string"
        );
    }

    #[tokio::test]
    async fn multi_wait_follow_validates_inputs_and_dispatches_to_backend() {
        // Invalid params rejected before backend invocation.
        for (tool, bad_args) in [
            (
                "ferryx_agent_deliver",
                json!({ "sessionId": "s-1", "text": "   " }),
            ),
            (
                "ferryx_agent_deliver",
                json!({ "sessionId": "s-1", "text": "hi", "expectedConversationId": "bad\nid" }),
            ),
            (
                "ferryx_agent_queue",
                json!({ "sessionId": "s-1", "text": "hi", "mode": "atMs" }),
            ),
            (
                "ferryx_agent_queue",
                json!({ "sessionId": "s-1", "text": "hi", "mode": "bogus" }),
            ),
            ("ferryx_agent_wait_any", json!({ "sessionIds": [] })),
            (
                "ferryx_agent_wait_any",
                json!({ "sessionIds": ["s-1"], "until": "bogus" }),
            ),
            (
                "ferryx_agent_wait_all",
                json!({ "sessionIds": ["s-1"], "timeoutMs": 0 }),
            ),
            (
                "ferryx_agent_follow",
                json!({ "sessionId": "s-1", "text": "" }),
            ),
        ] {
            let err = dispatch_tool_call(&UnavailableMcpBackend, tool, bad_args.clone())
                .await
                .expect_err("invalid args must fail");
            assert_eq!(
                err.error_code, "INVALID_PARAMS",
                "tool={tool} args={bad_args}"
            );
        }

        // Valid calls reach the backend cleanly.
        struct EchoBackend;
        impl McpBackend for EchoBackend {
            fn execute_tool<'a>(&'a self, name: &'a str, args: Value) -> McpToolFuture<'a> {
                let name = name.to_string();
                Box::pin(async move {
                    Ok(McpToolCallResult::ok_json(&json!({
                        "tool": name,
                        "args": args,
                        "nextAction": {
                            "action": "collect_result",
                            "reason": "ok"
                        }
                    })))
                })
            }
        }

        for (tool, good_args) in [
            (
                "ferryx_agent_deliver",
                json!({ "sessionId": "s-1", "text": "run tests", "expectedConversationId": "conv-1" }),
            ),
            (
                "ferryx_agent_queue",
                json!({ "sessionId": "s-1", "text": "next step", "mode": "afterTurn" }),
            ),
            (
                "ferryx_agent_wait_any",
                json!({ "sessionIds": ["s-1", "s-2"], "until": "idle", "timeoutMs": 5000 }),
            ),
            (
                "ferryx_agent_wait_all",
                json!({ "sessionIds": ["s-1", "s-2"], "until": "idle", "timeoutMs": 5000 }),
            ),
            (
                "ferryx_agent_follow",
                json!({ "sessionId": "s-1", "text": "finish", "until": "idle", "expectedConversationId": "conv-1" }),
            ),
        ] {
            let res = dispatch_tool_call(&EchoBackend, tool, good_args)
                .await
                .expect("valid call must succeed");
            assert!(!res.is_error);
        }
    }
}
