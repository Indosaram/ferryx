//! System instructions and tool declarations for Ferryx Live Voice V2.

use serde_json::{json, Value};

use super::types::{
    LiveVoiceActiveSessionContext, LiveVoiceCaptionRole, LiveVoiceHistoryItem,
    LiveVoicePendingDecision,
};

pub const TOOL_ASK_SUPERVISOR: &str = "ask_supervisor";
pub const TOOL_LIST_PENDING_DECISIONS: &str = "list_pending_decisions";
pub const TOOL_ANSWER_DECISION: &str = "answer_decision";
pub const TOOL_LIST_SESSIONS: &str = "list_sessions";
pub const TOOL_SEND_MESSAGE_TO_SESSION: &str = "send_message_to_session";
pub const TOOL_END_CALL: &str = "end_call";

const MAX_HISTORY_ITEMS: usize = 12;
const MAX_HISTORY_ITEM_CHARS: usize = 500;

/// Parsed tool call emitted by an upstream live voice model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveVoiceToolCall {
    AskSupervisor {
        text: String,
        mentions: Vec<String>,
    },
    ListPendingDecisions,
    AnswerDecision {
        session_ref: String,
        prompt_id: String,
        option_index: usize,
    },
    ListSessions,
    SendMessageToSession {
        session_ref: String,
        text: String,
    },
    EndCall {
        reason: Option<String>,
    },
}

fn decision_kind_priority(kind: &str) -> u8 {
    match kind.trim().to_ascii_lowercase().as_str() {
        "approval" => 0,
        "permission" => 1,
        "question" => 2,
        _ => 3,
    }
}

/// Returns a deterministic copy of `decisions` sorted by urgency (`approval`, `permission`,
/// `question`, other) and then by `session_ref` and `prompt_id`.
pub fn sort_pending_decisions(
    decisions: &[LiveVoicePendingDecision],
) -> Vec<LiveVoicePendingDecision> {
    let mut sorted = decisions.to_vec();
    sorted.sort_by(|a, b| {
        decision_kind_priority(&a.kind)
            .cmp(&decision_kind_priority(&b.kind))
            .then_with(|| a.session_ref.cmp(&b.session_ref))
            .then_with(|| a.prompt_id.cmp(&b.prompt_id))
    });
    sorted
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    let trimmed = input.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn sanitize_prompt_field(input: &str, max_chars: usize) -> String {
    let cleaned: String = input
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, max_chars)
}

const MAX_ACTIVE_SESSION_FIELD_CHARS: usize = 160;
const MAX_LOCALE_HINT_CHARS: usize = 64;

/// Builds the system instruction injected into OpenAI Realtime, Gemini Live, and Codex Realtime.
///
/// Always includes driving-safety rules, bilingual Korean/English behavior, full command text for
/// pending decisions, and recent supervisor thread context.
pub fn build_system_instructions(
    locale: Option<&str>,
    history: &[LiveVoiceHistoryItem],
    pending_decisions: &[LiveVoicePendingDecision],
) -> String {
    build_system_instructions_with_context(locale, history, pending_decisions, None)
}

/// Builds the live voice system instructions with optional currently focused tab/session context.
pub fn build_system_instructions_with_context(
    locale: Option<&str>,
    history: &[LiveVoiceHistoryItem],
    pending_decisions: &[LiveVoicePendingDecision],
    active_session: Option<&LiveVoiceActiveSessionContext>,
) -> String {
    let mut out = String::from(
        "You are Ferryx Live Voice, the owner's hands-free voice interface to the Ferryx supervisor \
and coding agents (used while driving via CarPlay/Android Auto or at the desk).\n\
\n\
Voice & Driving Safety Rules:\n\
1. Keep every spoken reply concise (1-2 short, natural sentences) unless the user explicitly asks for more detail.\n\
2. Never read raw markdown syntax, long file paths, stack traces, or URLs verbatim; summarize them clearly for listening.\n\
3. Support Korean and English naturally: reply in whichever language the user speaks.\n\
4. For any pending approval, permission, or command execution decision, ALWAYS read the FULL command text aloud before asking the user to decide.\n\
5. NEVER call `answer_decision` on silence, background noise, partial speech, or an ambiguous response. Only call `answer_decision` after the user gives a clear, explicit verbal confirmation naming their choice (for example: \"approve\", \"allow\", \"deny\", \"option 1\", \"승인해\", \"허용해\", \"거부해\").\n\
6. If unsure whether a pending decision is still current, call `list_pending_decisions` first, then pass the exact `session_ref`, `prompt_id`, and 0-based `option_index` to `answer_decision`.\n\
7. Call `ask_supervisor` whenever the user asks about live repo/pane/agent status, wants code/log/PR details, or gives a task or instruction for the supervisor or coding agents.\n\
8. Call `end_call` when the user asks to hang up, stop the voice call, or says goodbye.\n\
9. Use `list_sessions` and `send_message_to_session` to inspect or message specific coding/terminal sessions directly. When the user says \"this tab\" or \"현재 탭\", target the currently focused session's `session_ref` if provided below; when the user names a specific coding session or you need its `session_ref`, call `list_sessions` first and then call `send_message_to_session`.\n",
    );

    if let Some(locale) = locale
        .map(|value| sanitize_prompt_field(value, MAX_LOCALE_HINT_CHARS))
        .filter(|value| !value.is_empty())
    {
        out.push_str(&format!(
            "\nPreferred starting locale hint: {locale} (switch immediately if the user speaks another language).\n"
        ));
    }

    if let Some(active) = active_session {
        let session_ref =
            sanitize_prompt_field(&active.session_ref, MAX_ACTIVE_SESSION_FIELD_CHARS);
        if !session_ref.is_empty() {
            out.push_str("\nCurrently Focused Terminal/Chat Tab:\n");
            let title = active
                .title
                .as_deref()
                .map(|value| sanitize_prompt_field(value, MAX_ACTIVE_SESSION_FIELD_CHARS))
                .filter(|value| !value.is_empty());
            match title {
                Some(title) => {
                    out.push_str(&format!("- session_ref={session_ref} | title={title}\n"));
                }
                None => {
                    out.push_str(&format!("- session_ref={session_ref}\n"));
                }
            }
        }
    }

    let sorted_decisions = sort_pending_decisions(pending_decisions);
    if !sorted_decisions.is_empty() {
        out.push_str("\nPending Decisions Requiring Owner Confirmation:\n");
        for (idx, decision) in sorted_decisions.iter().enumerate() {
            out.push_str(&format!(
                "- Decision #{}: kind={} | title={} | session_ref={} | prompt_id={}\n",
                idx + 1,
                decision.kind,
                decision.title,
                decision.session_ref,
                decision.prompt_id,
            ));
            out.push_str(&format!("  question: {}\n", decision.question));
            if let Some(command) = decision
                .command
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty())
            {
                // Always preserve the complete command text verbatim for driving-safe approval.
                out.push_str(&format!("  full_command: {command}\n"));
            }
            if !decision.options.is_empty() {
                let options_list = decision
                    .options
                    .iter()
                    .enumerate()
                    .map(|(opt_idx, label)| format!("[{opt_idx}] {label}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                out.push_str(&format!("  options: {options_list}\n"));
            }
        }
    }

    if !history.is_empty() {
        let start = history.len().saturating_sub(MAX_HISTORY_ITEMS);
        out.push_str("\nRecent Supervisor Thread Context:\n");
        for item in &history[start..] {
            let text = truncate_chars(&item.text, MAX_HISTORY_ITEM_CHARS);
            if text.is_empty() {
                continue;
            }
            let role = match item.role {
                LiveVoiceCaptionRole::User => "User",
                LiveVoiceCaptionRole::Assistant => "Assistant",
            };
            out.push_str(&format!("- {role}: {text}\n"));
        }
    }

    out
}

/// OpenAI Realtime / Codex Realtime function tool declarations (`session.update.session.tools`).
pub fn openai_tool_declarations() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "name": TOOL_ASK_SUPERVISOR,
            "description": "Send a question, status inquiry, or instruction to the Ferryx supervisor thread and return its answer.",
            "parameters": {
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "The user's question or instruction for the supervisor."
                    },
                    "mentions": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional agent, pane, or project mentions referenced by the user."
                    }
                },
                "required": ["text"]
            }
        }),
        json!({
            "type": "function",
            "name": TOOL_LIST_PENDING_DECISIONS,
            "description": "Fetch the latest list of pending approvals, permission prompts, and agent questions waiting for owner confirmation, including full command text and option indices.",
            "parameters": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "type": "function",
            "name": TOOL_ANSWER_DECISION,
            "description": "Answer a pending decision after explicit verbal confirmation from the owner. Never call on silence or ambiguity.",
            "parameters": {
                "type": "object",
                "properties": {
                    "session_ref": {
                        "type": "string",
                        "description": "Exact session_ref of the pending decision (for example `local:pane-1`)."
                    },
                    "prompt_id": {
                        "type": "string",
                        "description": "Exact prompt_id of the pending decision."
                    },
                    "option_index": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Zero-based index of the chosen option from the decision's options array."
                    }
                },
                "required": ["session_ref", "prompt_id", "option_index"]
            }
        }),
        json!({
            "type": "function",
            "name": TOOL_LIST_SESSIONS,
            "description": "List active coding and terminal sessions (session_ref, title, state, host_label, agent) so you can inspect or target a specific session.",
            "parameters": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "type": "function",
            "name": TOOL_SEND_MESSAGE_TO_SESSION,
            "description": "Send a direct text message or instruction to a specific coding/terminal session by its exact session_ref.",
            "parameters": {
                "type": "object",
                "properties": {
                    "session_ref": {
                        "type": "string",
                        "description": "Exact session_ref of the target session (from the focused tab context or list_sessions)."
                    },
                    "text": {
                        "type": "string",
                        "description": "The message or instruction to send to the session."
                    }
                },
                "required": ["session_ref", "text"]
            }
        }),
        json!({
            "type": "function",
            "name": TOOL_END_CALL,
            "description": "End the active live voice call when the user asks to hang up or says goodbye.",
            "parameters": {
                "type": "object",
                "properties": {
                    "reason": {
                        "type": "string",
                        "description": "Optional short reason for ending the call."
                    }
                }
            }
        }),
    ]
}

/// Gemini Live `setup.tools` declaration array (`[{ "functionDeclarations": [...] }]`).
pub fn gemini_tool_declarations() -> Value {
    json!([
        {
            "functionDeclarations": [
                {
                    "name": TOOL_ASK_SUPERVISOR,
                    "description": "Send a question, status inquiry, or instruction to the Ferryx supervisor thread and return its answer.",
                    "parameters": {
                        "type": "OBJECT",
                        "properties": {
                            "text": {
                                "type": "STRING",
                                "description": "The user's question or instruction for the supervisor."
                            },
                            "mentions": {
                                "type": "ARRAY",
                                "items": { "type": "STRING" },
                                "description": "Optional agent, pane, or project mentions referenced by the user."
                            }
                        },
                        "required": ["text"]
                    }
                },
                {
                    "name": TOOL_LIST_PENDING_DECISIONS,
                    "description": "Fetch the latest list of pending approvals, permission prompts, and agent questions waiting for owner confirmation, including full command text and option indices.",
                    "parameters": {
                        "type": "OBJECT",
                        "properties": {}
                    }
                },
                {
                    "name": TOOL_ANSWER_DECISION,
                    "description": "Answer a pending decision after explicit verbal confirmation from the owner. Never call on silence or ambiguity.",
                    "parameters": {
                        "type": "OBJECT",
                        "properties": {
                            "session_ref": {
                                "type": "STRING",
                                "description": "Exact session_ref of the pending decision."
                            },
                            "prompt_id": {
                                "type": "STRING",
                                "description": "Exact prompt_id of the pending decision."
                            },
                            "option_index": {
                                "type": "INTEGER",
                                "description": "Zero-based index of the chosen option from the decision's options array."
                            }
                        },
                        "required": ["session_ref", "prompt_id", "option_index"]
                    }
                },
                {
                    "name": TOOL_LIST_SESSIONS,
                    "description": "List active coding and terminal sessions (session_ref, title, state, host_label, agent) so you can inspect or target a specific session.",
                    "parameters": {
                        "type": "OBJECT",
                        "properties": {}
                    }
                },
                {
                    "name": TOOL_SEND_MESSAGE_TO_SESSION,
                    "description": "Send a direct text message or instruction to a specific coding/terminal session by its exact session_ref.",
                    "parameters": {
                        "type": "OBJECT",
                        "properties": {
                            "session_ref": {
                                "type": "STRING",
                                "description": "Exact session_ref of the target session (from the focused tab context or list_sessions)."
                            },
                            "text": {
                                "type": "STRING",
                                "description": "The message or instruction to send to the session."
                            }
                        },
                        "required": ["session_ref", "text"]
                    }
                },
                {
                    "name": TOOL_END_CALL,
                    "description": "End the active live voice call when the user asks to hang up or says goodbye.",
                    "parameters": {
                        "type": "OBJECT",
                        "properties": {
                            "reason": {
                                "type": "STRING",
                                "description": "Optional short reason for ending the call."
                            }
                        }
                    }
                }
            ]
        }
    ])
}

/// Parses raw tool name + JSON arguments (accepting either a JSON object or JSON-encoded string).
pub fn parse_tool_call(name: &str, raw_args: &Value) -> Result<LiveVoiceToolCall, String> {
    let owned_args;
    let args = match raw_args {
        Value::String(encoded) => {
            let trimmed = encoded.trim();
            if trimmed.is_empty() {
                owned_args = Value::Object(serde_json::Map::new());
            } else {
                owned_args = serde_json::from_str::<Value>(trimmed)
                    .map_err(|error| format!("invalid JSON arguments for `{name}`: {error}"))?;
            }
            &owned_args
        }
        Value::Null => {
            owned_args = Value::Object(serde_json::Map::new());
            &owned_args
        }
        other => other,
    };

    match name {
        TOOL_ASK_SUPERVISOR => {
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| "ask_supervisor requires a non-empty `text` string".to_owned())?
                .to_owned();
            let mentions = args
                .get("mentions")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            Ok(LiveVoiceToolCall::AskSupervisor { text, mentions })
        }
        TOOL_LIST_PENDING_DECISIONS => Ok(LiveVoiceToolCall::ListPendingDecisions),
        TOOL_ANSWER_DECISION => {
            let session_ref = args
                .get("session_ref")
                .or_else(|| args.get("sessionRef"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    "answer_decision requires a non-empty `session_ref` string".to_owned()
                })?
                .to_owned();
            let prompt_id = args
                .get("prompt_id")
                .or_else(|| args.get("promptId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    "answer_decision requires a non-empty `prompt_id` string".to_owned()
                })?
                .to_owned();
            let option_raw = args
                .get("option_index")
                .or_else(|| args.get("optionIndex"))
                .ok_or_else(|| "answer_decision requires `option_index`".to_owned())?;
            let option_u64 = option_raw.as_u64().ok_or_else(|| {
                "answer_decision `option_index` must be a non-negative integer".to_owned()
            })?;
            let option_index = usize::try_from(option_u64)
                .map_err(|_| "answer_decision `option_index` is out of range".to_owned())?;
            Ok(LiveVoiceToolCall::AnswerDecision {
                session_ref,
                prompt_id,
                option_index,
            })
        }
        TOOL_LIST_SESSIONS => Ok(LiveVoiceToolCall::ListSessions),
        TOOL_SEND_MESSAGE_TO_SESSION => {
            let session_ref = args
                .get("session_ref")
                .or_else(|| args.get("sessionRef"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    "send_message_to_session requires a non-empty `session_ref` string".to_owned()
                })?
                .to_owned();
            let text = args
                .get("text")
                .or_else(|| args.get("message"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    "send_message_to_session requires a non-empty `text` string".to_owned()
                })?
                .to_owned();
            Ok(LiveVoiceToolCall::SendMessageToSession { session_ref, text })
        }
        TOOL_END_CALL => {
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned);
            Ok(LiveVoiceToolCall::EndCall { reason })
        }
        unknown => Err(format!("unknown live voice tool `{unknown}`")),
    }
}

/// Human-readable status summary emitted via `LiveVoiceServerEvent::ToolStatus`.
pub fn tool_status_summary(call: &LiveVoiceToolCall) -> (String, String) {
    match call {
        LiveVoiceToolCall::AskSupervisor { text, .. } => (
            TOOL_ASK_SUPERVISOR.to_owned(),
            format!("Asking supervisor: {}", truncate_chars(text, 80)),
        ),
        LiveVoiceToolCall::ListPendingDecisions => (
            TOOL_LIST_PENDING_DECISIONS.to_owned(),
            "Checking pending decisions".to_owned(),
        ),
        LiveVoiceToolCall::AnswerDecision {
            session_ref,
            option_index,
            ..
        } => (
            TOOL_ANSWER_DECISION.to_owned(),
            format!("Answering decision on {session_ref} (option #{option_index})"),
        ),
        LiveVoiceToolCall::ListSessions => (
            TOOL_LIST_SESSIONS.to_owned(),
            "Listing active sessions".to_owned(),
        ),
        LiveVoiceToolCall::SendMessageToSession { session_ref, text } => (
            TOOL_SEND_MESSAGE_TO_SESSION.to_owned(),
            format!("Sending to {session_ref}: {}", truncate_chars(text, 80)),
        ),
        LiveVoiceToolCall::EndCall { reason } => (
            TOOL_END_CALL.to_owned(),
            match reason {
                Some(reason) => format!("Ending call ({reason})"),
                None => "Ending call".to_owned(),
            },
        ),
    }
}
