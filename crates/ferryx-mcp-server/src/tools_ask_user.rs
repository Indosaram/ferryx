//! Universal agent-facing `ferryx_agent_ask_user` MCP tool backed by `AgentControlOp::Ask`.
//!
//! Keeps MCP ask-user validation, schema definition, and reply/error normalization isolated from
//! the core tool router in `tools.rs`.

#![allow(clippy::result_large_err)]

use crate::protocol::McpToolDefinition;
use crate::tools::McpToolError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const TOOL_NAME: &str = "ferryx_agent_ask_user";
pub const ASK_USER_TIMEOUT_CODE: &str = "ASK_USER_TIMEOUT";
pub const ASK_USER_CANCELLED_CODE: &str = "ASK_USER_CANCELLED";

pub const DEFAULT_TIMEOUT_MS: u64 = 300_000;
pub const MIN_TIMEOUT_MS: u64 = 100;
pub const MAX_TIMEOUT_MS: u64 = 3_600_000;
pub const MAX_OPTIONS: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskUserOption {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAskUserArgs {
    pub session_id: String,
    pub question: String,
    pub options: Vec<AskUserOption>,
    pub allow_free_text: bool,
    pub timeout_ms: u64,
    pub blocking: bool,
    pub deliver_to_session: bool,
    pub expected_conversation_id: Option<String>,
    pub replace_key: Option<String>,
}

impl ParsedAskUserArgs {
    /// Wire option labels carried by `AgentControlOp::Ask(AskPayload)`.
    pub fn wire_option_labels(&self) -> Vec<String> {
        self.options.iter().map(|opt| opt.label.clone()).collect()
    }
}

pub fn tool_definition() -> McpToolDefinition {
    McpToolDefinition {
        name: TOOL_NAME.to_string(),
        description: "Ask the user a structured question (with optional quick-select buttons and/or free-text input) via Ferryx's universal inbox ask card and await their answer.".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "sessionId": {
                    "type": "string",
                    "description": "Target Ferryx session ID that owns this question."
                },
                "question": {
                    "type": "string",
                    "description": "Question prompt displayed to the user on desktop and mobile."
                },
                "options": {
                    "type": "array",
                    "maxItems": MAX_OPTIONS,
                    "description": "Optional quick-select choices. Required to be non-empty when allowFreeText is false.",
                    "items": {
                        "oneOf": [
                            { "type": "string" },
                            {
                                "type": "object",
                                "properties": {
                                    "id": { "type": "string" },
                                    "label": { "type": "string" },
                                    "description": { "type": "string" }
                                },
                                "required": ["label"]
                            }
                        ]
                    }
                },
                "allowFreeText": {
                    "type": "boolean",
                    "default": true,
                    "description": "Whether the user can type a custom free-text response."
                },
                "timeoutMs": {
                    "type": "integer",
                    "minimum": MIN_TIMEOUT_MS,
                    "maximum": MAX_TIMEOUT_MS,
                    "default": DEFAULT_TIMEOUT_MS,
                    "description": "Maximum milliseconds to wait for an answer before returning ASK_USER_TIMEOUT."
                },
                "blocking": {
                    "type": "boolean",
                    "default": true,
                    "description": "When true (default), hold the tool call until the user answers or timeoutMs elapses."
                },
                "deliverToSession": {
                    "type": "boolean",
                    "default": false,
                    "description": "When true, also deliver the user's answer into the target session's PTY (subject to full agent-control write policy and conversation guard)."
                },
                "expectedConversationId": {
                    "type": "string",
                    "description": "Optional active conversation/provider session ID precondition."
                },
                "replaceKey": {
                    "type": "string",
                    "description": "Optional key to supersede an earlier open ask on the same session."
                }
            },
            "required": ["sessionId", "question"]
        }),
    }
}

fn get_field<'a>(args: &'a Value, camel: &str, snake: &str) -> Option<&'a Value> {
    args.get(camel).or_else(|| args.get(snake))
}

fn require_non_empty_string(
    args: &Value,
    camel: &str,
    snake: &str,
) -> Result<String, McpToolError> {
    get_field(args, camel, snake)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            McpToolError::invalid_params(
                "INVALID_PARAMS",
                format!("missing or empty required string argument `{camel}`"),
            )
        })
}

fn optional_bool(
    args: &Value,
    camel: &str,
    snake: &str,
    default: bool,
) -> Result<bool, McpToolError> {
    match get_field(args, camel, snake) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(v)) => Ok(*v),
        Some(_) => Err(McpToolError::invalid_params(
            "INVALID_PARAMS",
            format!("optional argument `{camel}` must be a boolean"),
        )),
    }
}

fn optional_guarded_string(
    args: &Value,
    camel: &str,
    snake: &str,
    max_bytes: usize,
) -> Result<Option<String>, McpToolError> {
    let Some(raw) = get_field(args, camel, snake).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let s = raw.as_str().ok_or_else(|| {
        McpToolError::invalid_params(
            "INVALID_PARAMS",
            format!("optional argument `{camel}` must be a string"),
        )
    })?;
    let trimmed = s.trim();
    if s.bytes().any(|b| b < 0x20 || b == 0x7f) || trimmed.is_empty() || trimmed.len() > max_bytes {
        return Err(McpToolError::invalid_params(
            "INVALID_PARAMS",
            format!(
                "optional argument `{camel}` must be a non-empty string without control characters (max {max_bytes} bytes)"
            ),
        ));
    }
    Ok(Some(trimmed.to_string()))
}

fn parse_options(args: &Value) -> Result<Vec<AskUserOption>, McpToolError> {
    let Some(raw) = args.get("options").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let arr = raw.as_array().ok_or_else(|| {
        McpToolError::invalid_params(
            "INVALID_PARAMS",
            "optional argument `options` must be an array",
        )
    })?;
    if arr.len() > MAX_OPTIONS {
        return Err(McpToolError::invalid_params(
            "INVALID_PARAMS",
            format!("`options` cannot contain more than {MAX_OPTIONS} items"),
        ));
    }
    let mut parsed = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        match item {
            Value::String(s) => {
                let label = s.trim();
                if label.is_empty() {
                    return Err(McpToolError::invalid_params(
                        "INVALID_PARAMS",
                        format!("options[{idx}] must be a non-empty string"),
                    ));
                }
                parsed.push(AskUserOption {
                    id: None,
                    label: label.to_string(),
                    description: None,
                });
            }
            Value::Object(map) => {
                let label = map
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        McpToolError::invalid_params(
                            "INVALID_PARAMS",
                            format!("options[{idx}].label must be a non-empty string"),
                        )
                    })?
                    .to_string();
                let id = match map.get("id") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => {
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed.to_string())
                        }
                    }
                    Some(_) => {
                        return Err(McpToolError::invalid_params(
                            "INVALID_PARAMS",
                            format!("options[{idx}].id must be a string"),
                        ))
                    }
                };
                let description = match map.get("description") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => {
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed.to_string())
                        }
                    }
                    Some(_) => {
                        return Err(McpToolError::invalid_params(
                            "INVALID_PARAMS",
                            format!("options[{idx}].description must be a string"),
                        ))
                    }
                };
                parsed.push(AskUserOption {
                    id,
                    label,
                    description,
                });
            }
            _ => {
                return Err(McpToolError::invalid_params(
                    "INVALID_PARAMS",
                    format!("options[{idx}] must be a string or an object with a `label`"),
                ));
            }
        }
    }
    Ok(parsed)
}

/// Parse and validate `ferryx_agent_ask_user` arguments.
pub fn parse_and_validate_args(args: &Value) -> Result<ParsedAskUserArgs, McpToolError> {
    let session_id = require_non_empty_string(args, "sessionId", "session_id")?;
    let question = require_non_empty_string(args, "question", "question")?;
    let options = parse_options(args)?;
    let allow_free_text = optional_bool(args, "allowFreeText", "allow_free_text", true)?;

    if options.is_empty() && !allow_free_text {
        return Err(McpToolError::invalid_params(
            "INVALID_PARAMS",
            "`options` cannot be empty when `allowFreeText` is false",
        ));
    }

    let timeout_ms = match get_field(args, "timeoutMs", "timeout_ms") {
        None | Some(Value::Null) => DEFAULT_TIMEOUT_MS,
        Some(v) => {
            let ms = v.as_u64().ok_or_else(|| {
                McpToolError::invalid_params(
                    "INVALID_PARAMS",
                    format!(
                        "`timeoutMs` must be an integer between {MIN_TIMEOUT_MS} and {MAX_TIMEOUT_MS}"
                    ),
                )
            })?;
            if !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&ms) {
                return Err(McpToolError::invalid_params(
                    "INVALID_PARAMS",
                    format!("`timeoutMs` must be between {MIN_TIMEOUT_MS} and {MAX_TIMEOUT_MS} ms"),
                ));
            }
            ms
        }
    };

    let blocking = optional_bool(args, "blocking", "blocking", true)?;
    let deliver_to_session = optional_bool(args, "deliverToSession", "deliver_to_session", false)?;
    let expected_conversation_id = optional_guarded_string(
        args,
        "expectedConversationId",
        "expected_conversation_id",
        512,
    )?;
    let replace_key = optional_guarded_string(args, "replaceKey", "replace_key", 256)?;

    Ok(ParsedAskUserArgs {
        session_id,
        question,
        options,
        allow_free_text,
        timeout_ms,
        blocking,
        deliver_to_session,
        expected_conversation_id,
        replace_key,
    })
}

/// Map a daemon or agent-control error code into a structured `McpToolError`.
pub fn map_ask_user_error(code: &str, message: impl Into<String>) -> McpToolError {
    let message = message.into();
    let upper = code.trim().to_ascii_uppercase();
    match upper.as_str() {
        "TIMEOUT" | "EXPIRED" | "ASK_USER_TIMEOUT" => {
            McpToolError::internal(ASK_USER_TIMEOUT_CODE, message)
        }
        "CANCELLED" | "ASK_USER_CANCELLED" => {
            McpToolError::internal(ASK_USER_CANCELLED_CODE, message)
        }
        "INVALID_REQUEST" | "INVALID_PARAMS" => {
            McpToolError::invalid_params("INVALID_PARAMS", message)
        }
        "" => McpToolError::internal("DAEMON_ERROR", message),
        _ => McpToolError::internal(upper, message),
    }
}

/// Convert the raw `AgentControlOp::Ask` daemon reply JSON into the structured MCP tool result.
pub fn format_ask_user_reply(
    parsed: &ParsedAskUserArgs,
    daemon_reply: &Value,
) -> Result<Value, McpToolError> {
    let inbox = daemon_reply.get("inbox").ok_or_else(|| {
        McpToolError::internal("INTERNAL", "daemon ask reply did not include an inbox item")
    })?;
    let status = inbox
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");

    match status {
        "expired" | "timeout" => {
            return Err(McpToolError::internal(
                ASK_USER_TIMEOUT_CODE,
                "ask-user timed out before the user answered",
            ));
        }
        "cancelled" => {
            return Err(McpToolError::internal(
                ASK_USER_CANCELLED_CODE,
                "ask-user was cancelled before the user answered",
            ));
        }
        "open" if parsed.blocking => {
            return Err(McpToolError::internal(
                ASK_USER_TIMEOUT_CODE,
                "ask-user remained open without an answer before returning",
            ));
        }
        _ => {}
    }

    let item_id = inbox
        .get("itemId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let session_id = inbox
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or(&parsed.session_id);
    let selected_index = inbox
        .get("selectedOption")
        .or_else(|| inbox.get("optionIndex"))
        .and_then(Value::as_u64)
        .map(|v| v as usize);
    let selected_option = selected_index.and_then(|idx| parsed.options.get(idx));
    let selected_option_id = selected_option.and_then(|opt| opt.id.clone());
    let answer = inbox
        .get("answer")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| selected_option.map(|opt| opt.label.clone()));
    let label = selected_option
        .map(|opt| opt.label.clone())
        .or_else(|| answer.clone());
    let delivered = inbox
        .get("delivered")
        .or_else(|| daemon_reply.get("delivered"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut out = json!({
        "itemId": item_id,
        "sessionId": session_id,
        "status": status,
        "answer": answer,
        "selectedOptionIndex": selected_index,
        "selectedOptionId": selected_option_id,
        "label": label,
        "allowFreeText": parsed.allow_free_text,
        "deliverToSession": parsed.deliver_to_session,
        "delivered": delivered,
    });
    if let Some(delivery) = inbox
        .get("delivery")
        .filter(|v| !v.is_null())
        .or_else(|| daemon_reply.get("delivery").filter(|v| !v.is_null()))
    {
        out["delivery"] = delivery.clone();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::McpToolCallResult;
    use crate::tools::{dispatch_tool_call, tool_definitions, McpBackend, McpToolFuture};

    struct MockAskBackend {
        daemon_reply: Result<Value, (&'static str, &'static str)>,
    }

    impl McpBackend for MockAskBackend {
        fn execute_tool<'a>(&'a self, name: &'a str, args: Value) -> McpToolFuture<'a> {
            let name = name.to_string();
            let reply = self.daemon_reply.clone();
            Box::pin(async move {
                assert_eq!(name, TOOL_NAME);
                let parsed = parse_and_validate_args(&args)?;
                match reply {
                    Ok(raw) => {
                        let formatted = format_ask_user_reply(&parsed, &raw)?;
                        Ok(McpToolCallResult::ok_json(&formatted))
                    }
                    Err((code, msg)) => Err(map_ask_user_error(code, msg)),
                }
            })
        }
    }

    #[test]
    fn ask_user_tool_is_registered_in_tool_definitions() {
        let def = tool_definitions()
            .into_iter()
            .find(|tool| tool.name == TOOL_NAME)
            .expect("ferryx_agent_ask_user must be registered in tool_definitions");
        assert_eq!(
            def.input_schema["required"],
            json!(["sessionId", "question"])
        );
        let props = def.input_schema["properties"].as_object().unwrap();
        for key in [
            "sessionId",
            "question",
            "options",
            "allowFreeText",
            "timeoutMs",
            "blocking",
            "deliverToSession",
            "expectedConversationId",
            "replaceKey",
        ] {
            assert!(props.contains_key(key), "missing schema property `{key}`");
        }
    }

    #[tokio::test]
    async fn ask_user_rejects_empty_options_when_allow_free_text_is_false() {
        let backend = MockAskBackend {
            daemon_reply: Ok(json!({})),
        };
        let err = dispatch_tool_call(
            &backend,
            TOOL_NAME,
            json!({
                "sessionId": "sess-1",
                "question": "Pick one",
                "options": [],
                "allowFreeText": false
            }),
        )
        .await
        .expect_err("empty options with allowFreeText=false must fail");
        assert_eq!(err.error_code, "INVALID_PARAMS");
        assert_eq!(err.rpc_code, crate::protocol::INVALID_PARAMS);

        // Omitted options with allowFreeText=false must also fail.
        let err = dispatch_tool_call(
            &backend,
            TOOL_NAME,
            json!({
                "sessionId": "sess-1",
                "question": "Pick one",
                "allowFreeText": false
            }),
        )
        .await
        .expect_err("omitted options with allowFreeText=false must fail");
        assert_eq!(err.error_code, "INVALID_PARAMS");
    }

    #[tokio::test]
    async fn ask_user_resolves_three_option_choice_via_dispatch_tool_call() {
        let backend = MockAskBackend {
            daemon_reply: Ok(json!({
                "inbox": {
                    "itemId": "inbox-v1:abc",
                    "sessionId": "sess-1",
                    "status": "answered",
                    "repeatCount": 1,
                    "selectedOption": 1,
                    "answer": "Staging"
                }
            })),
        };
        let res = dispatch_tool_call(
            &backend,
            TOOL_NAME,
            json!({
                "sessionId": "sess-1",
                "question": "Which environment?",
                "options": [
                    { "id": "opt-dev", "label": "Dev" },
                    { "id": "opt-stg", "label": "Staging", "description": "Pre-prod cluster" },
                    { "id": "opt-prod", "label": "Production" }
                ],
                "allowFreeText": false,
                "timeoutMs": 30000
            }),
        )
        .await
        .expect("option #2 should resolve cleanly");
        let body: Value = serde_json::from_str(&res.content[0].text).unwrap();
        assert_eq!(body["itemId"], "inbox-v1:abc");
        assert_eq!(body["status"], "answered");
        assert_eq!(body["selectedOptionIndex"], 1);
        assert_eq!(body["selectedOptionId"], "opt-stg");
        assert_eq!(body["label"], "Staging");
        assert_eq!(body["answer"], "Staging");
        assert_eq!(body["delivered"], false);
        assert!(body.get("delivery").is_none());
    }

    #[tokio::test]
    async fn ask_user_surfaces_nested_inbox_delivery_fields_from_team_ask_authorized() {
        let backend = MockAskBackend {
            daemon_reply: Ok(json!({
                "inbox": {
                    "itemId": "inbox-v1:deliv",
                    "sessionId": "sess-1",
                    "status": "answered",
                    "repeatCount": 1,
                    "selectedOption": 1,
                    "answer": "Staging",
                    "delivered": true,
                    "delivery": {
                        "requestId": "req-1:deliver",
                        "sessionId": "sess-1",
                        "delivered": true
                    }
                }
            })),
        };
        let res = dispatch_tool_call(
            &backend,
            TOOL_NAME,
            json!({
                "sessionId": "sess-1",
                "question": "Which environment?",
                "options": [
                    { "id": "opt-dev", "label": "Dev" },
                    { "id": "opt-stg", "label": "Staging" },
                    { "id": "opt-prod", "label": "Production" }
                ],
                "deliverToSession": true,
                "expectedConversationId": "conv-42"
            }),
        )
        .await
        .expect("deliverToSession reply should resolve cleanly");
        let body: Value = serde_json::from_str(&res.content[0].text).unwrap();
        assert_eq!(body["itemId"], "inbox-v1:deliv");
        assert_eq!(body["status"], "answered");
        assert_eq!(body["selectedOptionIndex"], 1);
        assert_eq!(body["selectedOptionId"], "opt-stg");
        assert_eq!(body["label"], "Staging");
        assert_eq!(body["answer"], "Staging");
        assert_eq!(body["deliverToSession"], true);
        assert_eq!(body["delivered"], true);
        assert_eq!(body["delivery"]["requestId"], "req-1:deliver");
        assert_eq!(body["delivery"]["delivered"], true);
    }

    #[test]
    fn ask_user_format_reply_supports_legacy_option_index_and_top_level_delivery_fallback() {
        let parsed = parse_and_validate_args(&json!({
            "sessionId": "sess-1",
            "question": "Which environment?",
            "options": [
                { "id": "opt-dev", "label": "Dev" },
                { "id": "opt-stg", "label": "Staging" }
            ],
            "deliverToSession": true
        }))
        .unwrap();
        let body = format_ask_user_reply(
            &parsed,
            &json!({
                "inbox": {
                    "itemId": "inbox-v1:legacy",
                    "sessionId": "sess-1",
                    "status": "answered",
                    "optionIndex": 1,
                    "answer": "Staging"
                },
                "delivered": true,
                "delivery": { "requestId": "legacy-req" }
            }),
        )
        .unwrap();
        assert_eq!(body["selectedOptionIndex"], 1);
        assert_eq!(body["selectedOptionId"], "opt-stg");
        assert_eq!(body["delivered"], true);
        assert_eq!(body["delivery"]["requestId"], "legacy-req");
    }

    #[tokio::test]
    async fn ask_user_maps_timeout_to_ask_user_timeout_error_code() {
        let expired_backend = MockAskBackend {
            daemon_reply: Ok(json!({
                "inbox": {
                    "itemId": "inbox-v1:exp",
                    "sessionId": "sess-1",
                    "status": "expired"
                }
            })),
        };
        let err = dispatch_tool_call(
            &expired_backend,
            TOOL_NAME,
            json!({
                "sessionId": "sess-1",
                "question": "Continue?",
                "options": ["Yes", "No"],
                "timeoutMs": 500
            }),
        )
        .await
        .expect_err("expired inbox ask must map to ASK_USER_TIMEOUT");
        assert_eq!(err.error_code, ASK_USER_TIMEOUT_CODE);

        let timeout_err_backend = MockAskBackend {
            daemon_reply: Err(("TIMEOUT", "timed out waiting for user")),
        };
        let err = dispatch_tool_call(
            &timeout_err_backend,
            TOOL_NAME,
            json!({
                "sessionId": "sess-1",
                "question": "Continue?",
                "allowFreeText": true
            }),
        )
        .await
        .expect_err("daemon TIMEOUT must map to ASK_USER_TIMEOUT");
        assert_eq!(err.error_code, ASK_USER_TIMEOUT_CODE);
    }

    #[test]
    fn ask_user_validates_deliver_to_session_and_expected_conversation_id() {
        let parsed = parse_and_validate_args(&json!({
            "session_id": "sess-9",
            "question": "Deploy?",
            "options": ["Yes", "No"],
            "deliver_to_session": true,
            "expected_conversation_id": "conv-42",
            "replace_key": "deploy-gate"
        }))
        .expect("snake_case aliases and valid guard fields should parse");
        assert!(parsed.deliver_to_session);
        assert_eq!(parsed.expected_conversation_id.as_deref(), Some("conv-42"));
        assert_eq!(parsed.replace_key.as_deref(), Some("deploy-gate"));

        let bad_conv = parse_and_validate_args(&json!({
            "sessionId": "sess-9",
            "question": "Deploy?",
            "expectedConversationId": "bad\nconv"
        }))
        .expect_err("control characters in expectedConversationId must fail");
        assert_eq!(bad_conv.error_code, "INVALID_PARAMS");
    }
}
