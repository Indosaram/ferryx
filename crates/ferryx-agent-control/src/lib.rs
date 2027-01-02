//! Agent-neutral control surface over every live PTY session the daemon owns.
//!
//! One contract serves every agent: list / read / send / answer / stop. Each session reports
//! where its state came from (`stateSource`) and how faithful the control is (`tier`), so a
//! supervisor can apply policy without knowing which agent runs in the pane. The daemon side
//! lives in `remote::server::agent_control_service` because it reuses the reference-chat screen,
//! prompt and ordered-input transactions; this module owns the wire types, the pure status
//! derivation, and the connect-only `ferryx-cli agents` client.
//!
//! Exit codes match the omon-gateway session-control contract: 0 ok, 2 invalid request,
//! 3 not found / not running / no daemon, 4 refused, 5 other or unknown outcome.

use ferryx_remote_chat::types::ReferencePromptAnswer;
use serde::Serialize;
use serde_json::Value;

pub use observer_timing::ObserverTiming;

pub use ferryx_agent_control_proto::{
    capability_advertised, classify_exit_without_report, required_capability, spawn_child_depth,
    validate_expected_conversation_id, AgentControlOp, AgentControlState, AgentStateSource,
    AgentTier, AskHold, AskPayload, AskSecretRequest, ChildExitContext, ChildResultReport,
    ChildResultStatus, ClearUnknownDraftPayload, ExitWithoutReportReason, HostResourcesPayload,
    InboxAnswerPayload, InboxCancelPayload, Lineage, NextActionHint, ScheduledSendPayload,
    SendMode, TeamMachineOp, TriagePayload, TriageState, TurnResult, TurnResultEvent,
    TurnResultNotice, WaitMode, AGENT_CONTROL_ACK_CAPABILITY, AGENT_CONTROL_CAPABILITY,
    AGENT_CONTROL_CHILD_RESULT_CAPABILITY, AGENT_CONTROL_CLOSE_REQUEST_CAPABILITY,
    AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY, AGENT_CONTROL_EPISODE_ACK_CAPABILITY,
    AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY, AGENT_CONTROL_RECEIPTS_CAPABILITY,
    AGENT_CONTROL_REMOTE_CAPABILITY, AGENT_CONTROL_SPAWN_CAPABILITY,
    AGENT_CONTROL_TURN_RESULT_CAPABILITY, AGENT_CONTROL_WAIT_MULTI_CAPABILITY,
    AGENT_NOT_INSTALLED_CODE, CAPABILITY_UNSUPPORTED_CODE, CONVERSATION_IDENTITY_UNKNOWN_CODE,
    CONVERSATION_MISMATCH_CODE, SPAWN_LIMIT_CODE, SPAWN_MAX_CHILDREN, SPAWN_MAX_DEPTH,
    TURN_RESULT_AGENT_EXITED_CODE, TURN_RESULT_PROVIDER_ERROR_CODE,
    TURN_RESULT_QUOTA_EXCEEDED_CODE,
};

pub mod delivery;
pub mod events;
pub mod fence;
pub mod inbox;
pub mod model_readback;
pub mod observer_timing;
pub mod outcome;
pub mod parent_watch;
pub mod pending_input;
pub mod policy;
pub mod resume_hold;
pub mod secret_seal;
pub mod send_queue;
pub mod turn_result;

#[cfg(test)]
mod inbox_tests;
#[cfg(test)]
mod send_queue_table_tests;

pub const EXIT_OK: i32 = 0;
pub const EXIT_INVALID: i32 = 2;
pub const EXIT_NOT_FOUND: i32 = 3;
pub const EXIT_REFUSED: i32 = 4;
pub const EXIT_OTHER: i32 = 5;

/// What the agent extension last reported for a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderReport {
    pub agent: Option<String>,
    pub state: String,
    /// The frame came from the program itself (its extension or an OSC 7501 report), not from a
    /// daemon release or a manual reset.
    pub self_reported: bool,
    pub detail: Option<String>,
    /// How the reported turn ended, when the report says.
    pub outcome: Option<ferryx_daemon_client::daemon::protocol::AgentOutcome>,
}

/// The derived status of one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DerivedStatus {
    pub tier: AgentTier,
    pub state: AgentControlState,
    pub source: AgentStateSource,
}

fn provider_state(word: &str) -> Option<AgentControlState> {
    use ferryx_core::protocol_kernels::AgentStateWord;
    Some(match AgentStateWord::parse(word)? {
        AgentStateWord::Working => AgentControlState::Working,
        AgentStateWord::Blocked => AgentControlState::Blocked,
        AgentStateWord::Idle => AgentControlState::Idle,
    })
}

/// Combine the provider report, the screen detection and a detected pending prompt.
///
/// A self-reported provider state wins; a released or reset report says nothing about the agent
/// and falls through to the screen. A prompt the screen holds is always `blocked`: the pane is
/// waiting for an answer whatever the last report said.
pub fn derive_status(
    provider: Option<&ProviderReport>,
    screen: Option<ferryx_agent_detect::AgentActivity>,
    pending_prompt: bool,
) -> DerivedStatus {
    use ferryx_agent_detect::AgentActivity;
    let native = provider.filter(|report| report.self_reported);
    if let Some(state) = native.and_then(|report| provider_state(&report.state)) {
        // Unless the provider itself said it is blocked, the prompt on the screen is the source.
        if pending_prompt && state != AgentControlState::Blocked {
            return DerivedStatus {
                tier: AgentTier::Native,
                state: AgentControlState::Blocked,
                source: AgentStateSource::Screen,
            };
        }
        return DerivedStatus {
            tier: AgentTier::Native,
            state,
            source: AgentStateSource::Provider,
        };
    }
    let tier = if native.is_some() {
        AgentTier::Native
    } else {
        AgentTier::Screen
    };
    if pending_prompt {
        return DerivedStatus {
            tier,
            state: AgentControlState::Blocked,
            source: AgentStateSource::Screen,
        };
    }
    match screen {
        Some(activity) => DerivedStatus {
            tier,
            state: match activity {
                AgentActivity::Working => AgentControlState::Working,
                AgentActivity::Blocked => AgentControlState::Blocked,
                AgentActivity::Idle => AgentControlState::Idle,
            },
            source: AgentStateSource::Screen,
        },
        None => DerivedStatus {
            tier,
            state: AgentControlState::Unknown,
            source: AgentStateSource::None,
        },
    }
}

/// The exit code a daemon error code maps to.
pub fn exit_code_for(code: &str) -> i32 {
    match code {
        "INVALID_REQUEST" | "PAYLOAD_TOO_LARGE" => EXIT_INVALID,
        "NOT_FOUND" | "TARGET_EXPIRED" => EXIT_NOT_FOUND,
        "UNAUTHORIZED"
        | "FORBIDDEN"
        | "CONTROL_CONFLICT"
        | "REQUEST_CONFLICT"
        | "PROVIDER_OWNED"
        | "UNSUPPORTED"
        | "CAPABILITY_UNSUPPORTED"
        | "CONVERSATION_MISMATCH"
        | "CONVERSATION_IDENTITY_UNKNOWN"
        | "CAPTURE_UNSUPPORTED"
        | "SPAWN_LIMIT"
        | "AGENT_NOT_INSTALLED"
        | "DAEMON_DRAINING"
        | "DAEMON_RETIRING"
        | "HANDOVER_BUSY"
        | ferryx_foundation::constants::AMBIGUOUS_HOST => EXIT_REFUSED,
        _ => EXIT_OTHER,
    }
}

pub const AGENTS_USAGE: &str = "usage: ferryx-cli agents list [--host <id>] [--json]\n       ferryx-cli agents read <session> [--host <id>] [--json]\n       ferryx-cli agents send <session> <text> [--request-id <id>] [--expect-conversation <id>] [--host <id>] [--json]\n       ferryx-cli agents deliver <session> <text> [--observe-ms <ms>] [--request-id <id>] [--expect-conversation <id>] [--host <id>] [--json]\n       ferryx-cli agents queue <session> <text> [--mode <after-turn|interrupt|next-wake|at-ms>] [--at-ms <ms>] [--request-id <id>] [--expect-conversation <id>] [--host <id>] [--json]\n       ferryx-cli agents answer <session> --prompt <id> --revision <rev> (--option <n> | --options <n,m> | --text <t>) [--request-id <id>] [--host <id>] [--json]\n       ferryx-cli agents stop <session> [--request-id <id>] [--host <id>] [--json]\n       ferryx-cli agents wait <session> --until <working|blocked|idle|prompt|any> [--instance <id>] [--after <seq>] [--revision <rev>] [--timeout-ms <ms>] [--host <id>] [--json]\n       ferryx-cli agents wait-any <session>... [--until <working|blocked|idle|prompt|any>] [--timeout-ms <ms>] [--host <id>] [--json]\n       ferryx-cli agents wait-all <session>... [--until <working|blocked|idle|prompt|any>] [--timeout-ms <ms>] [--host <id>] [--json]\n       ferryx-cli agents follow <session> [<text>] [--until <working|blocked|idle|prompt|any>] [--observe-ms <ms>] [--timeout-ms <ms>] [--request-id <id>] [--expect-conversation <id>] [--host <id>] [--json]\n       ferryx-cli agents events [--instance <id>] [--after <seq>] [--host <id>] [--json]\n       ferryx-cli agents ack <session> [--host <id>] [--json]\n       ferryx-cli agents spawn --agent <id> --cwd <dir> [--parent <session>] [--workspace <id>] [--name <n>] [--prompt <text>] [--command <cmd> [--arg <a>]...] [--request-id <id>] [--host <id>] [--json]";

/// A CLI usage error: always exit 2, never contacts the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageError(pub String);

fn take_flag(args: &mut Vec<String>, name: &str) -> Result<Option<String>, UsageError> {
    let Some(index) = args.iter().position(|arg| arg == name) else {
        return Ok(None);
    };
    if index + 1 >= args.len() {
        return Err(UsageError(format!("{name} needs a value")));
    }
    let value = args.remove(index + 1);
    args.remove(index);
    Ok(Some(value))
}

fn session_arg(args: &[String]) -> Result<String, UsageError> {
    let session = args
        .first()
        .ok_or_else(|| UsageError("a session id is required".into()))?;
    if !ferryx_daemon_client::agent_transcript::is_valid_session_id(session) {
        return Err(UsageError(format!("not a session id: {session}")));
    }
    Ok(session.clone())
}

/// One parsed `ferryx-cli agents` invocation producing a single [`AgentControlOp`].
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedAgents {
    pub op: AgentControlOp,
    pub host_id: Option<String>,
}

/// Unified `ferryx-cli agents follow` plan: optional ready-send (`Deliver`) followed by
/// waiting for the session to reach `until` (or exit/report) with structured `nextAction`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowPlan {
    pub session_id: String,
    pub text: Option<String>,
    pub until: String,
    pub observe_ms: u64,
    pub timeout_ms: u64,
    pub request_id: String,
    pub expected_conversation_id: Option<String>,
    pub host_id: Option<String>,
}

/// One parsed `ferryx-cli agents` command (either a single op or a unified `follow` workflow).
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedAgentsCommand {
    Op(ParsedAgents),
    Follow(FollowPlan),
}

fn parse_expected_conversation_flag(rest: &mut Vec<String>) -> Result<Option<String>, UsageError> {
    let Some(raw) = take_flag(rest, "--expect-conversation")? else {
        return Ok(None);
    };
    let clean = validate_expected_conversation_id(&raw).map_err(|msg| UsageError(msg.into()))?;
    Ok(Some(clean.to_string()))
}

fn parse_session_list(rest: &[String]) -> Result<Vec<String>, UsageError> {
    let mut sessions = Vec::new();
    for item in rest {
        for part in item.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !ferryx_daemon_client::agent_transcript::is_valid_session_id(trimmed) {
                return Err(UsageError(format!("not a session id: {trimmed}")));
            }
            if !sessions.iter().any(|existing| existing == trimmed) {
                sessions.push(trimmed.to_string());
            }
        }
    }
    if sessions.is_empty() {
        return Err(UsageError("at least one session id is required".into()));
    }
    Ok(sessions)
}

fn parse_send_mode(mode: Option<String>, at_ms: Option<String>) -> Result<SendMode, UsageError> {
    let parsed_at_ms = match at_ms {
        Some(value) => Some(
            value
                .parse::<u64>()
                .map_err(|_| UsageError("--at-ms must be a number".into()))?,
        ),
        None => None,
    };
    match mode.as_deref() {
        None => Ok(match parsed_at_ms {
            Some(ms) => SendMode::AtMs(ms),
            None => SendMode::AfterTurn,
        }),
        Some("after-turn" | "afterTurn" | "after_turn") => {
            if parsed_at_ms.is_some() {
                return Err(UsageError("--at-ms only applies to --mode at-ms".into()));
            }
            Ok(SendMode::AfterTurn)
        }
        Some("interrupt") => {
            if parsed_at_ms.is_some() {
                return Err(UsageError("--at-ms only applies to --mode at-ms".into()));
            }
            Ok(SendMode::Interrupt)
        }
        Some("next-wake" | "nextWake" | "next_wake") => {
            if parsed_at_ms.is_some() {
                return Err(UsageError("--at-ms only applies to --mode at-ms".into()));
            }
            Ok(SendMode::NextWake)
        }
        Some("at-ms" | "atMs" | "at_ms") => {
            let ms = parsed_at_ms
                .ok_or_else(|| UsageError("--at-ms is required when --mode is at-ms".into()))?;
            Ok(SendMode::AtMs(ms))
        }
        Some(_) => Err(UsageError(
            "--mode must be after-turn, interrupt, next-wake or at-ms".into(),
        )),
    }
}

/// Parse `ferryx-cli agents ...` (`args[0]` is the binary, `args[1]` is `agents`) into either a
/// single [`AgentControlOp`] or a unified [`FollowPlan`].
pub fn parse_agents_command(args: &[String]) -> Result<ParsedAgentsCommand, UsageError> {
    if args.get(1).map(String::as_str) != Some("agents") {
        return Err(UsageError(AGENTS_USAGE.into()));
    }
    let command = args
        .get(2)
        .cloned()
        .ok_or_else(|| UsageError(AGENTS_USAGE.into()))?;
    // JSON is the only output format; --json is accepted so callers can state it explicitly.
    let mut rest: Vec<String> = args
        .iter()
        .skip(3)
        .filter(|arg| *arg != "--json")
        .cloned()
        .collect();
    let request_id = take_flag(&mut rest, "--request-id")?;
    let host_id = take_flag(&mut rest, "--host")?;
    let expected_conversation_id = parse_expected_conversation_flag(&mut rest)?;
    if let Some(host_id) = host_id.as_deref() {
        if host_id.trim().is_empty() {
            return Err(UsageError("--host needs a host id".into()));
        }
    }
    if expected_conversation_id.is_some()
        && !matches!(command.as_str(), "send" | "deliver" | "queue" | "follow")
    {
        return Err(UsageError(
            "--expect-conversation applies to send, deliver, queue and follow only".into(),
        ));
    }

    if command == "follow" {
        let until = take_flag(&mut rest, "--until")?.unwrap_or_else(|| "idle".into());
        if !events::until_is_known(&until) {
            return Err(UsageError(
                "--until must be working, blocked, idle, prompt or any".into(),
            ));
        }
        let observe_ms = match take_flag(&mut rest, "--observe-ms")? {
            Some(value) => value
                .parse::<u64>()
                .map_err(|_| UsageError("--observe-ms must be a number".into()))?,
            None => 0,
        };
        let timeout_ms = match take_flag(&mut rest, "--timeout-ms")? {
            Some(value) => {
                let ms = value
                    .parse::<u64>()
                    .map_err(|_| UsageError("--timeout-ms must be a number".into()))?;
                if ms == 0 {
                    return Err(UsageError("--timeout-ms must be greater than 0".into()));
                }
                ms
            }
            None => 30_000,
        };
        let session_id = session_arg(&rest)?;
        let text = if rest.len() > 1 {
            let joined = rest[1..].join(" ");
            if joined.trim().is_empty() || joined.contains('\0') {
                return Err(UsageError("text must not be empty or contain NUL".into()));
            }
            Some(joined)
        } else {
            None
        };
        return Ok(ParsedAgentsCommand::Follow(FollowPlan {
            session_id,
            text,
            until,
            observe_ms,
            timeout_ms,
            request_id: request_id
                .unwrap_or_else(|| format!("agent-follow-{}", uuid::Uuid::new_v4())),
            expected_conversation_id,
            host_id,
        }));
    }

    let op = match command.as_str() {
        "list" => AgentControlOp::List,
        "read" => AgentControlOp::Read {
            session_id: session_arg(&rest)?,
        },
        "ack" => AgentControlOp::Acknowledge {
            session_id: session_arg(&rest)?,
            expected_episode: None,
        },
        "send" => {
            let session_id = session_arg(&rest)?;
            let text = rest
                .get(1..)
                .map(|words| words.join(" "))
                .unwrap_or_default();
            if text.trim().is_empty() || text.contains('\0') {
                return Err(UsageError("text must not be empty or contain NUL".into()));
            }
            AgentControlOp::Send {
                session_id,
                text,
                request_id: request_id.clone(),
                expected_conversation_id,
                receipt: false,
            }
        }
        "deliver" => {
            let observe_ms = match take_flag(&mut rest, "--observe-ms")? {
                Some(value) => value
                    .parse::<u64>()
                    .map_err(|_| UsageError("--observe-ms must be a number".into()))?,
                None => 0,
            };
            let session_id = session_arg(&rest)?;
            let text = rest
                .get(1..)
                .map(|words| words.join(" "))
                .unwrap_or_default();
            if text.trim().is_empty() || text.contains('\0') {
                return Err(UsageError("text must not be empty or contain NUL".into()));
            }
            AgentControlOp::Deliver {
                session_id,
                text,
                request_id: request_id
                    .clone()
                    .unwrap_or_else(|| format!("agent-deliver-{}", uuid::Uuid::new_v4())),
                observe_ms,
                expected_conversation_id,
            }
        }
        "queue" => {
            let mode_raw = take_flag(&mut rest, "--mode")?;
            let at_ms_raw = take_flag(&mut rest, "--at-ms")?;
            let mode = parse_send_mode(mode_raw, at_ms_raw)?;
            let session_id = session_arg(&rest)?;
            let text = rest
                .get(1..)
                .map(|words| words.join(" "))
                .unwrap_or_default();
            if text.trim().is_empty() || text.contains('\0') {
                return Err(UsageError("text must not be empty or contain NUL".into()));
            }
            AgentControlOp::ScheduledSend(ScheduledSendPayload {
                request_id: request_id
                    .clone()
                    .unwrap_or_else(|| format!("agent-queue-{}", uuid::Uuid::new_v4())),
                session_id,
                text,
                mode,
                expected_conversation_id,
                receipt: false,
            })
        }
        "answer" => {
            let prompt_id = take_flag(&mut rest, "--prompt")?
                .ok_or_else(|| UsageError("--prompt is required".into()))?;
            let screen_revision = take_flag(&mut rest, "--revision")?
                .ok_or_else(|| UsageError("--revision is required".into()))?;
            let option = take_flag(&mut rest, "--option")?;
            let options = take_flag(&mut rest, "--options")?;
            let text = take_flag(&mut rest, "--text")?;
            let answer = match (option, options, text) {
                (Some(index), None, None) => ReferencePromptAnswer {
                    option_index: Some(
                        index
                            .parse()
                            .map_err(|_| UsageError("--option must be a number".into()))?,
                    ),
                    ..Default::default()
                },
                (None, Some(list), None) => ReferencePromptAnswer {
                    option_indices: Some(
                        list.split(',')
                            .map(|item| item.trim().parse::<u32>())
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(|_| {
                                UsageError("--options must be comma-separated numbers".into())
                            })?,
                    ),
                    ..Default::default()
                },
                (None, None, Some(text)) if !text.trim().is_empty() => ReferencePromptAnswer {
                    custom_text: Some(text),
                    ..Default::default()
                },
                _ => {
                    return Err(UsageError(
                        "give exactly one of --option, --options or a non-empty --text".into(),
                    ))
                }
            };
            let session_id = session_arg(&rest)?;
            ferryx_foundation::scoped_contracts::refuse_own_prompt(
                &session_id,
                std::env::var("FERRYX_SESSION_ID").ok().as_deref(),
            )
            .map_err(UsageError)?;
            AgentControlOp::Answer {
                session_id,
                prompt_id,
                screen_revision,
                answer,
                request_id: request_id.clone(),
            }
        }
        "stop" => AgentControlOp::Stop {
            session_id: session_arg(&rest)?,
            request_id: request_id.clone(),
        },
        "wait" => {
            let until = take_flag(&mut rest, "--until")?
                .ok_or_else(|| UsageError("--until is required".into()))?;
            if !events::until_is_known(&until) {
                return Err(UsageError(
                    "--until must be working, blocked, idle, prompt or any".into(),
                ));
            }
            let instance = take_flag(&mut rest, "--instance")?;
            let after = match take_flag(&mut rest, "--after")? {
                Some(value) => value
                    .parse::<u64>()
                    .map_err(|_| UsageError("--after must be a number".into()))?,
                None => 0,
            };
            let after_revision = take_flag(&mut rest, "--revision")?;
            let timeout_ms = match take_flag(&mut rest, "--timeout-ms")? {
                Some(value) => value
                    .parse::<u64>()
                    .map_err(|_| UsageError("--timeout-ms must be a number".into()))?,
                None => 30_000,
            };
            AgentControlOp::Wait {
                session_id: session_arg(&rest)?,
                until,
                instance,
                after_revision,
                after,
                timeout_ms,
            }
        }
        "wait-any" | "wait-all" => {
            let mode = if command == "wait-any" {
                WaitMode::Any
            } else {
                WaitMode::All
            };
            let until = take_flag(&mut rest, "--until")?.unwrap_or_else(|| "idle".into());
            if !events::until_is_known(&until) {
                return Err(UsageError(
                    "--until must be working, blocked, idle, prompt or any".into(),
                ));
            }
            let timeout_ms = match take_flag(&mut rest, "--timeout-ms")? {
                Some(value) => {
                    let ms = value
                        .parse::<u64>()
                        .map_err(|_| UsageError("--timeout-ms must be a number".into()))?;
                    if ms == 0 {
                        return Err(UsageError("--timeout-ms must be greater than 0".into()));
                    }
                    ms
                }
                None => 30_000,
            };
            let session_ids = parse_session_list(&rest)?;
            AgentControlOp::WaitMulti {
                session_ids,
                mode,
                until,
                timeout_ms,
            }
        }
        "events" => {
            let instance = take_flag(&mut rest, "--instance")?;
            let after = match take_flag(&mut rest, "--after")? {
                Some(value) => value
                    .parse::<u64>()
                    .map_err(|_| UsageError("--after must be a number".into()))?,
                None => 0,
            };
            if !rest.is_empty() {
                return Err(UsageError(AGENTS_USAGE.into()));
            }
            AgentControlOp::Events { instance, after }
        }
        "spawn" => {
            let agent = take_flag(&mut rest, "--agent")?
                .filter(|agent| !agent.trim().is_empty())
                .ok_or_else(|| UsageError("--agent is required".into()))?;
            let cwd = take_flag(&mut rest, "--cwd")?
                .filter(|cwd| !cwd.trim().is_empty())
                .ok_or_else(|| UsageError("--cwd is required".into()))?;
            let parent_session_id = take_flag(&mut rest, "--parent")?;
            if let Some(parent) = &parent_session_id {
                if !ferryx_daemon_client::agent_transcript::is_valid_session_id(parent) {
                    return Err(UsageError(format!("not a session id: {parent}")));
                }
            }
            let workspace_id = take_flag(&mut rest, "--workspace")?;
            let name = take_flag(&mut rest, "--name")?;
            let prompt = take_flag(&mut rest, "--prompt")?;
            if prompt
                .as_deref()
                .is_some_and(|text| text.trim().is_empty() || text.contains('\0'))
            {
                return Err(UsageError(
                    "--prompt must not be empty or contain NUL".into(),
                ));
            }
            let command = take_flag(&mut rest, "--command")?;
            let mut args = Vec::new();
            while let Some(arg) = take_flag(&mut rest, "--arg")? {
                args.push(arg);
            }
            if command.is_none() && !args.is_empty() {
                return Err(UsageError("--arg needs --command".into()));
            }
            if !rest.is_empty() {
                return Err(UsageError(AGENTS_USAGE.into()));
            }
            AgentControlOp::Spawn {
                agent,
                cwd,
                workspace_id,
                parent_session_id,
                name,
                prompt,
                command,
                args,
                request_id: request_id
                    .clone()
                    .unwrap_or_else(|| format!("agent-spawn-{}", uuid::Uuid::new_v4())),
                profile: None,
            }
        }
        _ => return Err(UsageError(AGENTS_USAGE.into())),
    };
    if request_id.is_some() && !op.is_input_mutation() {
        return Err(UsageError(
            "--request-id applies to send, deliver, queue, answer, stop, spawn and follow only"
                .into(),
        ));
    }
    Ok(ParsedAgentsCommand::Op(ParsedAgents { op, host_id }))
}

/// Parse `ferryx-cli agents ...` (`args[0]` is the binary, `args[1]` is `agents`) for single-op
/// subcommands. For unified `follow`, use [`parse_agents_command`].
pub fn parse_agents_cli(args: &[String]) -> Result<ParsedAgents, UsageError> {
    match parse_agents_command(args)? {
        ParsedAgentsCommand::Op(parsed) => Ok(parsed),
        ParsedAgentsCommand::Follow(_) => Err(UsageError(
            "follow is a multi-step command; use parse_agents_command".into(),
        )),
    }
}

fn cli_timeout(op: &AgentControlOp, remote: bool) -> std::time::Duration {
    // A remote call is a capability check (up to 30s) and then the forwarded request (60s for a
    // mutation, wait + 15s for a wait). The CLI must outlast that so the daemon, which knows
    // whether the request left, reports the outcome instead of a bare local timeout.
    let slack = if remote { 40_000 } else { 5_000 };
    let budget = match op {
        AgentControlOp::Wait { timeout_ms, .. } | AgentControlOp::WaitMulti { timeout_ms, .. } => {
            std::time::Duration::from_millis(
                (*timeout_ms)
                    .min(policy::AGENT_CONTROL_TIMEOUT_MAX_MS)
                    .saturating_add(slack),
            )
        }
        AgentControlOp::Deliver { observe_ms, .. } => {
            delivery::PANE_READY_WAIT
                + delivery::observe_deadline(*observe_ms)
                + std::time::Duration::from_millis(slack + 30_000)
        }
        _ => std::time::Duration::from_secs(60) + std::time::Duration::from_millis(slack - 5_000),
    };
    budget
        .max(std::time::Duration::from_secs(60))
        .min(std::time::Duration::from_secs(if remote {
            360
        } else {
            310
        }))
}

/// The JSON a failed command prints, and its exit code.
pub fn failure(code: &str, message: &str) -> (Value, i32) {
    (
        serde_json::json!({ "ok": false, "code": code, "message": message }),
        exit_code_for(code),
    )
}

#[cfg(unix)]
async fn connect_daemon() -> Result<tokio::net::UnixStream, (Value, i32)> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    // A daemon from before the rename serves only the legacy socket.
    let path = ferryx_daemon_client::daemon::runtime_fs::legacy_owner_socket_path()
        .unwrap_or_else(ferryx_foundation::runtime_paths::get_socket_path);
    let not_running = || {
        let (value, _) = failure(
            "NOT_FOUND",
            &format!("no Ferryx daemon is listening at {}", path.display()),
        );
        (value, EXIT_NOT_FOUND)
    };
    let metadata = std::fs::symlink_metadata(&path).map_err(|_| not_running())?;
    // SAFETY: getuid takes no arguments, dereferences nothing and cannot fail.
    let uid = unsafe { libc::getuid() };
    if !metadata.file_type().is_socket() || metadata.uid() != uid {
        return Err(failure(
            "FORBIDDEN",
            "the daemon socket is not a socket owned by this user",
        ));
    }
    tokio::net::UnixStream::connect(&path)
        .await
        .map_err(|_| not_running())
}

#[cfg(not(unix))]
async fn connect_daemon() -> Result<tokio::net::TcpStream, (Value, i32)> {
    let path = ferryx_foundation::runtime_paths::get_socket_path();
    let not_running = || {
        let (value, _) = failure("NOT_FOUND", "no Ferryx daemon is listening");
        (value, EXIT_NOT_FOUND)
    };
    let port: u16 = tokio::fs::read_to_string(&path)
        .await
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .ok_or_else(not_running)?;
    tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|_| not_running())
}

/// Send one operation to the running daemon. Connect-only: never spawns, upgrades or retries.
///
/// A lost answer is `OPERATION_OUTCOME_UNKNOWN` and is not sent again. A peer that lacks the
/// capability required by `op` is refused before the request is written.
pub async fn request_daemon(op: AgentControlOp, host_id: Option<String>) -> (Value, i32) {
    let required = required_capability(&op, host_id.as_deref());
    let request = ferryx_daemon_client::daemon::protocol::DaemonRequest::AgentControl {
        request: op,
        host_id,
        supervisor_fence: None,
        supervisor_account: None,
        supervisor_id: None,
    };
    match serde_json::to_value(&request) {
        Ok(request) => request_daemon_value(request, required).await,
        Err(error) => failure("INTERNAL", &error.to_string()),
    }
}

/// [`request_daemon`] for an `agentControl` request already rendered to JSON. `required` gates it
/// exactly as the typed path does.
pub async fn request_daemon_value(request: Value, required: &str) -> (Value, i32) {
    use ferryx_daemon_client::daemon::protocol::{
        DaemonRequest, DaemonResponse, DAEMON_PROTOCOL_VERSION,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let stream = match connect_daemon().await {
        Ok(stream) => stream,
        Err(failed) => return failed,
    };
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    async fn exchange<R, W>(
        reader: &mut BufReader<R>,
        writer: &mut W,
        request: &impl Serialize,
    ) -> Result<DaemonResponse, String>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let mut line = serde_json::to_string(request).map_err(|error| error.to_string())?;
        line.push('\n');
        writer
            .write_all(line.as_bytes())
            .await
            .map_err(|error| error.to_string())?;
        writer.flush().await.map_err(|error| error.to_string())?;
        let mut response = String::new();
        if reader
            .read_line(&mut response)
            .await
            .map_err(|error| error.to_string())?
            == 0
        {
            return Err("the daemon closed the connection".into());
        }
        serde_json::from_str(response.trim())
            .map_err(|error| format!("unreadable daemon response: {error}"))
    }
    let handshake = DaemonRequest::Handshake {
        version: DAEMON_PROTOCOL_VERSION,
        token: ferryx_daemon_client::daemon::client::read_transport_token(),
    };
    match exchange(&mut reader, &mut write_half, &handshake).await {
        Ok(DaemonResponse::HandshakeOk { .. }) => {}
        Ok(DaemonResponse::ProtocolMismatch { .. }) => {
            return failure("UNSUPPORTED", "the daemon speaks another protocol version")
        }
        Ok(other) => {
            return failure(
                "UNSUPPORTED",
                &format!("unexpected handshake response: {other:?}"),
            )
        }
        Err(message) => return failure("INTERNAL", &message),
    }
    // Gate on the advertised capability: an older daemon never sees a request it cannot parse.
    match exchange(
        &mut reader,
        &mut write_half,
        &DaemonRequest::GetCapabilities,
    )
    .await
    {
        Ok(DaemonResponse::CapabilitiesOk { capabilities })
            if capability_advertised(&capabilities, required) => {}
        Ok(DaemonResponse::CapabilitiesOk { .. }) => {
            return failure(
                "UNSUPPORTED",
                &format!("this daemon does not advertise {required}"),
            )
        }
        Ok(other) => {
            return failure(
                "INTERNAL",
                &format!("unexpected capabilities response: {other:?}"),
            )
        }
        Err(message) => return failure("INTERNAL", &message),
    }
    match exchange(&mut reader, &mut write_half, &request).await {
        Ok(DaemonResponse::AgentControlOk { result }) => {
            let mut value = serde_json::json!({ "ok": true });
            if let (Some(out), Value::Object(fields)) = (value.as_object_mut(), result) {
                out.extend(fields);
            }
            (value, EXIT_OK)
        }
        Ok(DaemonResponse::Error { message, code, .. }) => {
            let code = code.unwrap_or_default();
            failure(if code.is_empty() { "INTERNAL" } else { &code }, &message)
        }
        Ok(other) => failure(
            "INTERNAL",
            &format!("unexpected daemon response: {other:?}"),
        ),
        Err(message) => failure("OPERATION_OUTCOME_UNKNOWN", &message),
    }
}

/// Execute a unified `follow` workflow (`Deliver` if text is provided, then `WaitMulti` on the
/// session) using the supplied async dispatcher. Returns a unified JSON envelope carrying
/// `delivery`, `wait`, `observation`, `childResult`, `exitClassification`, and `nextAction`.
pub async fn execute_follow_with<F, Fut>(plan: FollowPlan, mut dispatch: F) -> (Value, i32)
where
    F: FnMut(AgentControlOp, Option<String>) -> Fut,
    Fut: std::future::Future<Output = (Value, i32)>,
{
    let mut delivery_value: Option<Value> = None;
    if let Some(text) = plan.text {
        let deliver_op = AgentControlOp::Deliver {
            session_id: plan.session_id.clone(),
            text,
            request_id: plan.request_id.clone(),
            observe_ms: plan.observe_ms,
            expected_conversation_id: plan.expected_conversation_id.clone(),
        };
        let (mut resp, code) = dispatch(deliver_op, plan.host_id.clone()).await;
        if code != EXIT_OK {
            let err_code = resp
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("DELIVER_FAILED");
            let next_action = match err_code {
                CONVERSATION_MISMATCH_CODE | CONVERSATION_IDENTITY_UNKNOWN_CODE => NextActionHint {
                    action: "recheck_conversation".into(),
                    reason: format!(
                        "delivery refused ({err_code}); conversation inside {} changed or is unknown",
                        plan.session_id
                    ),
                    suggested_command: Some(format!("ferryx-cli agents read {}", plan.session_id)),
                },
                _ => NextActionHint {
                    action: "inspect_or_queue".into(),
                    reason: format!("delivery to {} failed ({err_code})", plan.session_id),
                    suggested_command: Some(format!("ferryx-cli agents read {}", plan.session_id)),
                },
            };
            if let Some(obj) = resp.as_object_mut() {
                obj.insert(
                    "nextAction".into(),
                    serde_json::to_value(next_action).unwrap_or(Value::Null),
                );
            }
            return (resp, code);
        }
        delivery_value = resp.get("delivery").cloned().or(Some(resp));
    }

    let wait_op = AgentControlOp::WaitMulti {
        session_ids: vec![plan.session_id.clone()],
        mode: WaitMode::Any,
        until: plan.until.clone(),
        timeout_ms: plan.timeout_ms,
    };
    let (wait_resp, wait_code) = dispatch(wait_op, plan.host_id.clone()).await;
    if wait_code != EXIT_OK {
        return (wait_resp, wait_code);
    }

    let first_session = wait_resp
        .get("sessions")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .cloned();
    let observation = first_session
        .as_ref()
        .and_then(|s| s.get("observation"))
        .cloned();
    let child_result = first_session
        .as_ref()
        .and_then(|s| s.get("childResult"))
        .cloned();
    let exit_classification = first_session
        .as_ref()
        .and_then(|s| s.get("exitClassification"))
        .cloned();
    let next_action = wait_resp
        .get("nextAction")
        .cloned()
        .or_else(|| {
            first_session
                .as_ref()
                .and_then(|s| s.get("nextAction"))
                .cloned()
        })
        .unwrap_or_else(|| {
            serde_json::to_value(events::derive_next_action_hint(
                &plan.session_id,
                None,
                None,
                None,
                false,
            ))
            .unwrap_or(Value::Null)
        });

    let mut out = serde_json::json!({
        "ok": true,
        "sessionId": plan.session_id,
        "wait": wait_resp,
        "nextAction": next_action,
    });
    if let Some(obj) = out.as_object_mut() {
        if let Some(delivery) = delivery_value {
            obj.insert("delivery".into(), delivery);
        }
        if let Some(obs) = observation {
            obj.insert("observation".into(), obs);
        }
        if let Some(report) = child_result {
            obj.insert("childResult".into(), report);
        }
        if let Some(reason) = exit_classification {
            obj.insert("exitClassification".into(), reason);
        }
    }
    (out, EXIT_OK)
}

/// Run `ferryx-cli agents ...`: print one JSON value on stdout and return the exit code.
pub fn run_agents_cli(args: &[String]) -> i32 {
    let (value, code) = match parse_agents_command(args) {
        Err(UsageError(message)) => {
            let (value, _) = failure("INVALID_REQUEST", &message);
            (value, EXIT_INVALID)
        }
        Ok(ParsedAgentsCommand::Op(ParsedAgents { op, host_id })) => {
            let timeout = cli_timeout(&op, host_id.is_some());
            let mutates = op.is_input_mutation();
            match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime.block_on(async {
                match tokio::time::timeout(timeout, request_daemon(op, host_id)).await {
                    Ok(result) => result,
                    // A send, answer, or stop may already be applied: say so with the code a
                    // caller retries on (same request id), not a plain timeout.
                    Err(_) if mutates => failure("OPERATION_OUTCOME_UNKNOWN", "the daemon did not answer before the wait budget elapsed; the outcome is unknown, retry with the same request id"),
                    Err(_) => failure("TIMEOUT", "the daemon did not answer before the wait budget elapsed"),
                }
            }),
            Err(error) => failure("INTERNAL", &error.to_string()),
        }
        }
        Ok(ParsedAgentsCommand::Follow(plan)) => {
            let remote = plan.host_id.is_some();
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(execute_follow_with(plan, move |op, host_id| {
                    let timeout = cli_timeout(&op, remote);
                    let mutates = op.is_input_mutation();
                    async move {
                        match tokio::time::timeout(timeout, request_daemon(op, host_id)).await {
                            Ok(result) => result,
                            Err(_) if mutates => failure(
                                "OPERATION_OUTCOME_UNKNOWN",
                                "the daemon did not answer before the wait budget elapsed; the outcome is unknown, retry with the same request id",
                            ),
                            Err(_) => failure(
                                "TIMEOUT",
                                "the daemon did not answer before the wait budget elapsed",
                            ),
                        }
                    }
                })),
                Err(error) => failure("INTERNAL", &error.to_string()),
            }
        }
    };
    println!("{value}");
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_agent_detect::AgentActivity;

    #[test]
    fn remote_cli_budget_outlasts_the_capability_check_and_the_forwarded_request() {
        let send = AgentControlOp::Stop {
            session_id: "s".into(),
            request_id: Some("r".into()),
        };
        assert!(cli_timeout(&send, true) >= std::time::Duration::from_secs(95));
        assert_eq!(
            cli_timeout(&send, false),
            std::time::Duration::from_secs(60)
        );
    }

    fn argv(words: &[&str]) -> Vec<String> {
        std::iter::once("ferryx-cli")
            .chain(words.iter().copied())
            .map(String::from)
            .collect()
    }

    fn report(state: &str, self_reported: bool) -> ProviderReport {
        ProviderReport {
            agent: Some("omo".into()),
            state: state.into(),
            self_reported,
            detail: None,
            outcome: None,
        }
    }

    #[test]
    fn the_request_round_trips_on_the_daemon_wire() {
        let request = ferryx_daemon_client::daemon::protocol::DaemonRequest::AgentControl {
            request: AgentControlOp::Send {
                session_id: "s-1".into(),
                text: "hi".into(),
                request_id: Some("r".into()),
                expected_conversation_id: None,
                receipt: false,
            },
            host_id: None,
            supervisor_fence: None,
            supervisor_account: None,
            supervisor_id: None,
        };
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(
            json,
            r#"{"type":"agentControl","request":{"op":"send","sessionId":"s-1","text":"hi","requestId":"r"}}"#
        );
        let back: ferryx_daemon_client::daemon::protocol::DaemonRequest =
            serde_json::from_str(&json).unwrap();
        assert!(
            matches!(back, ferryx_daemon_client::daemon::protocol::DaemonRequest::AgentControl { request, host_id: None, .. } if request == AgentControlOp::Send { session_id: "s-1".into(), text: "hi".into(), request_id: Some("r".into()), expected_conversation_id: None, receipt: false, })
        );
        let remote: ferryx_daemon_client::daemon::protocol::DaemonRequest = serde_json::from_str(
            r#"{"type":"agentControl","request":{"op":"list"},"hostId":"host-a"}"#,
        )
        .unwrap();
        // An older hub's request carries no fence and is never fenced; a supervisor's carries both.
        assert!(matches!(
            &remote,
            ferryx_daemon_client::daemon::protocol::DaemonRequest::AgentControl {
                supervisor_fence: None,
                supervisor_account: None,
                supervisor_id: None,
                ..
            }
        ));
        assert!(
            matches!(remote, ferryx_daemon_client::daemon::protocol::DaemonRequest::AgentControl { host_id: Some(host), .. } if host == "host-a")
        );
        let fenced = ferryx_daemon_client::daemon::protocol::DaemonRequest::AgentControl {
            request: AgentControlOp::List,
            host_id: None,
            supervisor_fence: Some(3),
            supervisor_account: Some("user-1".into()),
            supervisor_id: None,
        };
        let json = serde_json::to_string(&fenced).unwrap();
        assert_eq!(
            json,
            r#"{"type":"agentControl","request":{"op":"list"},"supervisorFence":3,"supervisorAccount":"user-1"}"#
        );
    }

    #[test]
    fn error_codes_map_to_the_gateway_exit_codes() {
        assert_eq!(exit_code_for("INVALID_REQUEST"), 2);
        assert_eq!(exit_code_for("PAYLOAD_TOO_LARGE"), 2);
        assert_eq!(exit_code_for("NOT_FOUND"), 3);
        assert_eq!(exit_code_for("TARGET_EXPIRED"), 3);
        assert_eq!(exit_code_for("REQUEST_CONFLICT"), 4);
        assert_eq!(exit_code_for("UNSUPPORTED"), 4);
        assert_eq!(exit_code_for("OPERATION_OUTCOME_UNKNOWN"), 5);
        assert_eq!(exit_code_for("TIMEOUT"), 5);
    }

    #[test]
    fn the_cli_refuses_bad_input_before_contacting_a_daemon() {
        assert!(parse_agents_cli(&argv(&["agents", "send", "s-1", "  "])).is_err());
        assert!(parse_agents_cli(&argv(&["agents", "send", "s-1"])).is_err());
        assert!(parse_agents_cli(&argv(&["agents", "read"])).is_err());
        assert!(parse_agents_cli(&argv(&["agents", "read", "../x"])).is_err());
        assert!(parse_agents_cli(&argv(&["agents", "frobnicate"])).is_err());
        assert!(parse_agents_cli(&argv(&["agents", "list", "--request-id", "x"])).is_err());
        assert!(parse_agents_cli(&argv(&[
            "agents",
            "answer",
            "s-1",
            "--prompt",
            "p",
            "--revision",
            "r"
        ]))
        .is_err());
        assert!(parse_agents_cli(&argv(&[
            "agents",
            "answer",
            "s-1",
            "--prompt",
            "p",
            "--revision",
            "r",
            "--option",
            "1",
            "--text",
            "x"
        ]))
        .is_err());
    }

    #[test]
    fn the_cli_parses_every_operation() {
        assert_eq!(
            parse_agents_cli(&argv(&["agents", "list", "--json"]))
                .unwrap()
                .op,
            AgentControlOp::List
        );
        assert_eq!(
            parse_agents_cli(&argv(&[
                "agents",
                "send",
                "s-1",
                "echo",
                "hi",
                "--request-id",
                "r1"
            ]))
            .unwrap()
            .op,
            AgentControlOp::Send {
                session_id: "s-1".into(),
                text: "echo hi".into(),
                request_id: Some("r1".into()),
                expected_conversation_id: None,
                receipt: false,
            }
        );
        assert_eq!(
            parse_agents_cli(&argv(&[
                "agents",
                "answer",
                "s-1",
                "--prompt",
                "p",
                "--revision",
                "r",
                "--options",
                "0,2"
            ]))
            .unwrap()
            .op,
            AgentControlOp::Answer {
                session_id: "s-1".into(),
                prompt_id: "p".into(),
                screen_revision: "r".into(),
                answer: ReferencePromptAnswer {
                    option_indices: Some(vec![0, 2]),
                    ..Default::default()
                },
                request_id: None,
            }
        );
        assert_eq!(
            parse_agents_cli(&argv(&["agents", "stop", "s-1"]))
                .unwrap()
                .op,
            AgentControlOp::Stop {
                session_id: "s-1".into(),
                request_id: None
            }
        );
        let waited = parse_agents_cli(&argv(&[
            "agents",
            "wait",
            "s-1",
            "--until",
            "idle",
            "--instance",
            "epoch-1",
            "--after",
            "4",
            "--timeout-ms",
            "1500",
            "--host",
            "hub",
        ]))
        .unwrap();
        assert_eq!(waited.host_id.as_deref(), Some("hub"));
        assert_eq!(
            waited.op,
            AgentControlOp::Wait {
                session_id: "s-1".into(),
                until: "idle".into(),
                instance: Some("epoch-1".into()),
                after_revision: None,
                after: 4,
                timeout_ms: 1500
            }
        );
        assert_eq!(
            parse_agents_cli(&argv(&[
                "agents",
                "events",
                "--instance",
                "epoch-1",
                "--after",
                "9"
            ]))
            .unwrap()
            .op,
            AgentControlOp::Events {
                instance: Some("epoch-1".into()),
                after: 9
            }
        );
    }

    #[test]
    fn ack_parses_and_needs_the_ack_capability_locally_and_remotely() {
        let parsed = parse_agents_cli(&argv(&["agents", "ack", "s-1", "--host", "hub"])).unwrap();
        assert_eq!(
            parsed.op,
            AgentControlOp::Acknowledge {
                session_id: "s-1".into(),
                expected_episode: None
            }
        );
        assert_eq!(parsed.host_id.as_deref(), Some("hub"));
        assert!(parse_agents_cli(&argv(&["agents", "ack"])).is_err());
        assert!(parse_agents_cli(&argv(&["agents", "ack", "s-1", "--request-id", "r"])).is_err());
        assert!(
            !parsed.op.is_input_mutation(),
            "an ack never types into the pane"
        );
        assert_eq!(
            required_capability(&parsed.op, None),
            AGENT_CONTROL_ACK_CAPABILITY
        );
        assert_eq!(
            required_capability(&parsed.op, Some("hub")),
            AGENT_CONTROL_ACK_CAPABILITY
        );
        let older = vec![
            AGENT_CONTROL_CAPABILITY.to_string(),
            AGENT_CONTROL_REMOTE_CAPABILITY.to_string(),
        ];
        assert!(!capability_advertised(
            &older,
            required_capability(&parsed.op, None)
        ));
        let json = serde_json::to_string(&parsed.op).unwrap();
        assert_eq!(json, r#"{"op":"acknowledge","sessionId":"s-1"}"#);
    }

    #[test]
    fn a_self_reported_provider_state_wins_over_the_screen() {
        let status = derive_status(
            Some(&report("working", true)),
            Some(AgentActivity::Idle),
            false,
        );
        assert_eq!(
            status,
            DerivedStatus {
                tier: AgentTier::Native,
                state: AgentControlState::Working,
                source: AgentStateSource::Provider
            }
        );
        let waiting = derive_status(Some(&report("waiting", true)), None, false);
        assert_eq!(waiting.state, AgentControlState::Blocked);
    }

    #[test]
    fn a_protocol_report_wins_over_the_screen() {
        use ferryx_daemon_client::daemon::protocol::AgentStateOrigin;
        let protocol = report("working", AgentStateOrigin::Protocol.is_provider_report());
        let status = derive_status(Some(&protocol), Some(AgentActivity::Idle), false);
        assert_eq!(
            status,
            DerivedStatus {
                tier: AgentTier::Native,
                state: AgentControlState::Working,
                source: AgentStateSource::Provider
            }
        );
        let released = report(
            "working",
            AgentStateOrigin::ProcessReleased.is_provider_report(),
        );
        assert_eq!(
            derive_status(Some(&released), Some(AgentActivity::Idle), false).source,
            AgentStateSource::Screen
        );
    }

    #[test]
    fn a_released_report_falls_back_to_the_screen() {
        let status = derive_status(
            Some(&report("idle", false)),
            Some(AgentActivity::Working),
            false,
        );
        assert_eq!(
            status,
            DerivedStatus {
                tier: AgentTier::Screen,
                state: AgentControlState::Working,
                source: AgentStateSource::Screen
            }
        );
    }

    #[test]
    fn a_pending_prompt_is_always_blocked() {
        assert_eq!(
            derive_status(Some(&report("working", true)), None, true),
            DerivedStatus {
                tier: AgentTier::Native,
                state: AgentControlState::Blocked,
                source: AgentStateSource::Screen
            },
            "the block was read from the screen, not reported by the provider"
        );
        assert_eq!(
            derive_status(Some(&report("waiting", true)), None, true),
            DerivedStatus {
                tier: AgentTier::Native,
                state: AgentControlState::Blocked,
                source: AgentStateSource::Provider
            },
            "the provider said it waits; the screen only shows what for"
        );
        let screen_only = derive_status(None, Some(AgentActivity::Idle), true);
        assert_eq!(
            (screen_only.state, screen_only.source),
            (AgentControlState::Blocked, AgentStateSource::Screen)
        );
    }

    #[test]
    fn spawn_parses_its_flags_and_mints_a_request_id() {
        let parsed = parse_agents_cli(&argv(&[
            "agents",
            "spawn",
            "--agent",
            "claude",
            "--cwd",
            "/tmp/w",
            "--parent",
            "s-1",
            "--name",
            "helper",
            "--prompt",
            "fix it",
            "--command",
            "claude",
            "--arg",
            "--model",
            "--arg",
            "opus",
            "--json",
        ]))
        .unwrap();
        let AgentControlOp::Spawn {
            agent,
            cwd,
            parent_session_id,
            name,
            prompt,
            command,
            args,
            request_id,
            workspace_id,
            ..
        } = parsed.op
        else {
            panic!("not a spawn");
        };
        assert_eq!((agent.as_str(), cwd.as_str()), ("claude", "/tmp/w"));
        assert_eq!(parent_session_id.as_deref(), Some("s-1"));
        assert_eq!(
            (name.as_deref(), prompt.as_deref()),
            (Some("helper"), Some("fix it"))
        );
        assert_eq!(command.as_deref(), Some("claude"));
        assert_eq!(args, vec!["--model".to_string(), "opus".to_string()]);
        assert!(request_id.starts_with("agent-spawn-"));
        assert_eq!(workspace_id, None);
        let explicit = parse_agents_cli(&argv(&[
            "agents",
            "spawn",
            "--agent",
            "codex",
            "--cwd",
            "/w",
            "--request-id",
            "r9",
        ]))
        .unwrap();
        assert!(
            matches!(explicit.op, AgentControlOp::Spawn { ref request_id, .. } if request_id == "r9")
        );
        assert!(explicit.op.is_input_mutation());
    }

    #[test]
    fn spawn_refuses_bad_flags_before_contacting_a_daemon() {
        assert!(parse_agents_cli(&argv(&["agents", "spawn", "--cwd", "/w"])).is_err());
        assert!(parse_agents_cli(&argv(&["agents", "spawn", "--agent", "claude"])).is_err());
        assert!(parse_agents_cli(&argv(&[
            "agents", "spawn", "--agent", "claude", "--cwd", "/w", "--parent", "../x"
        ]))
        .is_err());
        assert!(parse_agents_cli(&argv(&[
            "agents", "spawn", "--agent", "claude", "--cwd", "/w", "--arg", "x"
        ]))
        .is_err());
        assert!(parse_agents_cli(&argv(&[
            "agents", "spawn", "--agent", "claude", "--cwd", "/w", "--prompt", " "
        ]))
        .is_err());
        assert!(parse_agents_cli(&argv(&[
            "agents", "spawn", "--agent", "claude", "--cwd", "/w", "stray"
        ]))
        .is_err());
    }

    #[test]
    fn spawn_limit_exits_refused() {
        assert_eq!(exit_code_for(SPAWN_LIMIT_CODE), EXIT_REFUSED);
    }

    #[test]
    fn nothing_known_is_unknown_not_idle() {
        assert_eq!(
            derive_status(None, None, false),
            DerivedStatus {
                tier: AgentTier::Screen,
                state: AgentControlState::Unknown,
                source: AgentStateSource::None
            }
        );
    }

    #[test]
    fn host_resources_is_a_read_gated_by_resource_pressure() {
        let op: AgentControlOp =
            serde_json::from_value(serde_json::json!({"op": "hostResources", "requestId": "r-1"}))
                .unwrap();
        assert_eq!(
            op,
            AgentControlOp::HostResources(HostResourcesPayload {
                request_id: "r-1".into()
            })
        );
        assert_eq!(op.team_machine_op(), Some(TeamMachineOp::HostResources));
        assert!(!op.is_input_mutation());
        assert_eq!(op.mutation_request_id(), None);
        assert_eq!(op.team_session_id(), None);
        assert_eq!(
            required_capability(&op, Some("other-host")),
            ferryx_daemon_client::daemon::protocol::RESOURCE_PRESSURE_V1
        );
        assert_eq!(policy::audit_op_name(&op), "hostResources");
        assert_eq!(policy::audit_session(&op), None);
        assert_eq!(policy::audit_text(&op), None);
    }

    fn draft_for(
        session_id: &str,
        state: AgentControlState,
        prompt_id: Option<&str>,
    ) -> events::ObservationDraft {
        events::ObservationDraft {
            session_id: session_id.into(),
            workspace_id: None,
            state,
            state_source: AgentStateSource::Provider,
            tier: AgentTier::Native,
            prompt_id: prompt_id.map(str::to_string),
            kind: None,
            screen_revision: Some("rev-1".into()),
            lease_expires_at_ms: None,
            outcome: None,
            interrupted: false,
        }
    }

    #[test]
    fn multi_wait_follow_cli_parsing_and_single_session_wait_compat() {
        // Existing single-session `agents wait <session>` syntax stays 100% intact.
        let single_wait = parse_agents_cli(&argv(&[
            "agents",
            "wait",
            "s-1",
            "--until",
            "idle",
            "--instance",
            "epoch-1",
            "--after",
            "5",
            "--revision",
            "rev-2",
            "--timeout-ms",
            "4000",
        ]))
        .expect("single-session wait syntax must remain valid");
        assert_eq!(
            single_wait.op,
            AgentControlOp::Wait {
                session_id: "s-1".into(),
                until: "idle".into(),
                instance: Some("epoch-1".into()),
                after_revision: Some("rev-2".into()),
                after: 5,
                timeout_ms: 4000,
            }
        );

        // deliver with --observe-ms, --request-id, --expect-conversation, --host
        let deliver = parse_agents_cli(&argv(&[
            "agents",
            "deliver",
            "s-1",
            "run",
            "tests",
            "--observe-ms",
            "2500",
            "--request-id",
            "req-d1",
            "--expect-conversation",
            "conv-A",
            "--host",
            "remote-1",
        ]))
        .unwrap();
        assert_eq!(deliver.host_id.as_deref(), Some("remote-1"));
        assert_eq!(
            deliver.op,
            AgentControlOp::Deliver {
                session_id: "s-1".into(),
                text: "run tests".into(),
                request_id: "req-d1".into(),
                observe_ms: 2500,
                expected_conversation_id: Some("conv-A".into()),
            }
        );

        // queue default mode (AfterTurn) and explicit modes
        let queued = parse_agents_cli(&argv(&[
            "agents",
            "queue",
            "s-1",
            "follow up",
            "--request-id",
            "req-q1",
            "--expect-conversation",
            "conv-A",
        ]))
        .unwrap();
        assert_eq!(
            queued.op,
            AgentControlOp::ScheduledSend(ScheduledSendPayload {
                request_id: "req-q1".into(),
                session_id: "s-1".into(),
                text: "follow up".into(),
                mode: SendMode::AfterTurn,
                expected_conversation_id: Some("conv-A".into()),
                receipt: false,
            })
        );
        let queued_at = parse_agents_cli(&argv(&[
            "agents",
            "queue",
            "s-1",
            "later",
            "--mode",
            "at-ms",
            "--at-ms",
            "1700000000000",
            "--request-id",
            "req-q2",
        ]))
        .unwrap();
        assert!(matches!(
            queued_at.op,
            AgentControlOp::ScheduledSend(ScheduledSendPayload {
                mode: SendMode::AtMs(1_700_000_000_000),
                ..
                receipt: false,
            })
        ));
        assert!(
            parse_agents_cli(&argv(&["agents", "queue", "s-1", "x", "--mode", "at-ms"])).is_err()
        );

        // wait-any & wait-all
        let wait_any = parse_agents_cli(&argv(&[
            "agents",
            "wait-any",
            "s-1",
            "s-2",
            "s-3",
            "--until",
            "idle",
            "--timeout-ms",
            "5000",
        ]))
        .unwrap();
        assert_eq!(
            wait_any.op,
            AgentControlOp::WaitMulti {
                session_ids: vec!["s-1".into(), "s-2".into(), "s-3".into()],
                mode: WaitMode::Any,
                until: "idle".into(),
                timeout_ms: 5000,
            }
        );

        let wait_all = parse_agents_cli(&argv(&["agents", "wait-all", "s-1,s-2"])).unwrap();
        assert_eq!(
            wait_all.op,
            AgentControlOp::WaitMulti {
                session_ids: vec!["s-1".into(), "s-2".into()],
                mode: WaitMode::All,
                until: "idle".into(),
                timeout_ms: 30_000,
            }
        );
        assert!(parse_agents_cli(&argv(&["agents", "wait-any"])).is_err());
        assert!(
            parse_agents_cli(&argv(&["agents", "wait-all", "s-1", "--timeout-ms", "0"])).is_err()
        );

        // unified follow
        let follow = parse_agents_command(&argv(&[
            "agents",
            "follow",
            "s-2",
            "ship",
            "it",
            "--until",
            "idle",
            "--observe-ms",
            "1500",
            "--timeout-ms",
            "8000",
            "--request-id",
            "req-f1",
            "--expect-conversation",
            "conv-B",
            "--host",
            "host-x",
        ]))
        .unwrap();
        assert_eq!(
            follow,
            ParsedAgentsCommand::Follow(FollowPlan {
                session_id: "s-2".into(),
                text: Some("ship it".into()),
                until: "idle".into(),
                observe_ms: 1500,
                timeout_ms: 8000,
                request_id: "req-f1".into(),
                expected_conversation_id: Some("conv-B".into()),
                host_id: Some("host-x".into()),
            })
        );

        // --expect-conversation rejected on non-send commands
        assert!(parse_agents_command(&argv(&[
            "agents",
            "list",
            "--expect-conversation",
            "conv-A"
        ]))
        .is_err());
    }

    #[tokio::test]
    async fn multi_wait_follow_wait_any_wakes_immediately_on_second_session() {
        let bus = std::sync::Arc::new(events::AgentEventBus::new(64));
        for sid in ["s-1", "s-2", "s-3"] {
            bus.publish(draft_for(sid, AgentControlState::Working, None));
        }

        let writer = std::sync::Arc::clone(&bus);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            writer.publish(draft_for("s-2", AgentControlState::Idle, None));
        });

        let started = tokio::time::Instant::now();
        let outcome = events::wait_multi(
            &bus,
            &["s-1".into(), "s-2".into(), "s-3".into()],
            WaitMode::Any,
            "idle",
            std::time::Duration::from_secs(5),
        )
        .await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "wait-any must wake immediately when session #2 finishes"
        );
        assert!(outcome.completed);
        assert!(!outcome.timed_out);
        assert_eq!(outcome.mode, WaitMode::Any);
        assert_eq!(outcome.wake_session_id.as_deref(), Some("s-2"));
        let s2 = outcome
            .sessions
            .iter()
            .find(|s| s.session_id == "s-2")
            .unwrap();
        assert!(s2.matched);
        assert!(!s2.exited);
        assert_eq!(outcome.next_action.action, "send_or_read");
        assert!(outcome
            .next_action
            .suggested_command
            .as_deref()
            .unwrap_or_default()
            .contains("s-2"));
    }

    #[tokio::test]
    async fn multi_wait_follow_wait_all_waits_for_all_three_sessions() {
        let bus = std::sync::Arc::new(events::AgentEventBus::new(64));
        for sid in ["s-1", "s-2", "s-3"] {
            bus.publish(draft_for(sid, AgentControlState::Working, None));
        }

        let writer = std::sync::Arc::clone(&bus);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            writer.publish(draft_for("s-2", AgentControlState::Idle, None));
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            writer.publish(draft_for("s-1", AgentControlState::Idle, None));
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            writer.publish(draft_for("s-3", AgentControlState::Idle, None));
        });

        let outcome = events::wait_multi(
            &bus,
            &["s-1".into(), "s-2".into(), "s-3".into()],
            WaitMode::All,
            "idle",
            std::time::Duration::from_secs(5),
        )
        .await;
        assert!(outcome.completed);
        assert!(!outcome.timed_out);
        assert_eq!(outcome.mode, WaitMode::All);
        assert!(outcome.sessions.iter().all(|s| s.matched && !s.exited));
        assert_eq!(outcome.next_action.action, "collect_results");
    }

    #[tokio::test]
    async fn multi_wait_follow_wait_all_surfaces_process_exit_without_hanging() {
        let bus = std::sync::Arc::new(events::AgentEventBus::new(64));
        for sid in ["s-1", "s-2", "s-3"] {
            bus.publish(draft_for(sid, AgentControlState::Working, None));
        }

        let writer = std::sync::Arc::clone(&bus);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            writer.publish(draft_for("s-1", AgentControlState::Idle, None));
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            writer.record_child_result(ChildResultReport::exited_without_report(
                "s-2",
                "parent-1",
                ExitWithoutReportReason::ProcessExit,
                "child crashed with SIGKILL",
            ));
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            writer.publish(draft_for("s-3", AgentControlState::Idle, None));
        });

        let started = tokio::time::Instant::now();
        let outcome = events::wait_multi(
            &bus,
            &["s-1".into(), "s-2".into(), "s-3".into()],
            WaitMode::All,
            "idle",
            std::time::Duration::from_secs(5),
        )
        .await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "wait-all must not hang until timeout when 1 of 3 sessions exits with process_exit"
        );
        assert!(outcome.completed);
        assert!(!outcome.timed_out);
        let s2 = outcome
            .sessions
            .iter()
            .find(|s| s.session_id == "s-2")
            .unwrap();
        assert!(s2.exited);
        assert!(!s2.matched);
        assert_eq!(
            s2.exit_classification,
            Some(ExitWithoutReportReason::ProcessExit)
        );
        assert_eq!(outcome.next_action.action, "inspect_or_respawn");
        assert!(outcome.next_action.reason.contains("process_exit"));
    }

    #[tokio::test]
    async fn multi_wait_follow_execute_follow_unified_happy_and_conversation_mismatch() {
        // Happy path: Deliver + WaitMulti returning childResult + nextAction.
        let plan = FollowPlan {
            session_id: "child-1".into(),
            text: Some("implement feature".into()),
            until: "idle".into(),
            observe_ms: 1000,
            timeout_ms: 5000,
            request_id: "req-follow-1".into(),
            expected_conversation_id: Some("conv-A".into()),
            host_id: None,
        };
        let mut seen_ops = Vec::new();
        let (value, code) = execute_follow_with(plan.clone(), |op, _host| {
            seen_ops.push(op.clone());
            async move {
                match op {
                    AgentControlOp::Deliver {
                        expected_conversation_id,
                        ..
                    } => {
                        assert_eq!(expected_conversation_id.as_deref(), Some("conv-A"));
                        (
                            serde_json::json!({
                                "ok": true,
                                "delivery": { "state": "sent", "requestId": "req-follow-1" }
                            }),
                            EXIT_OK,
                        )
                    }
                    AgentControlOp::WaitMulti { .. } => (
                        serde_json::json!({
                            "ok": true,
                            "mode": "any",
                            "completed": true,
                            "timedOut": false,
                            "wakeSessionId": "child-1",
                            "sessions": [{
                                "sessionId": "child-1",
                                "matched": true,
                                "exited": false,
                                "observation": { "sessionId": "child-1", "state": "idle" },
                                "childResult": {
                                    "sessionId": "child-1",
                                    "parentSessionId": "parent-1",
                                    "status": "completed",
                                    "summary": "all green"
                                },
                                "nextAction": {
                                    "action": "collect_result",
                                    "reason": "child completed: all green",
                                    "suggestedCommand": "ferryx-cli agents read child-1"
                                }
                            }],
                            "nextAction": {
                                "action": "collect_result",
                                "reason": "child completed: all green",
                                "suggestedCommand": "ferryx-cli agents read child-1"
                            }
                        }),
                        EXIT_OK,
                    ),
                    other => panic!("unexpected op in follow: {other:?}"),
                }
            }
        })
        .await;
        assert_eq!(code, EXIT_OK);
        assert_eq!(seen_ops.len(), 2);
        assert_eq!(value["ok"], true);
        assert_eq!(value["sessionId"], "child-1");
        assert_eq!(value["childResult"]["summary"], "all green");
        assert_eq!(value["nextAction"]["action"], "collect_result");

        // Failure path: CONVERSATION_MISMATCH stops before WaitMulti and surfaces nextAction.
        let mut mismatch_ops = Vec::new();
        let (err_val, err_code) = execute_follow_with(plan, |op, _host| {
            mismatch_ops.push(op);
            async move { failure(CONVERSATION_MISMATCH_CODE, "conversation switched") }
        })
        .await;
        assert_eq!(err_code, EXIT_REFUSED);
        assert_eq!(mismatch_ops.len(), 1);
        assert_eq!(err_val["code"], CONVERSATION_MISMATCH_CODE);
        assert_eq!(err_val["nextAction"]["action"], "recheck_conversation");
    }
}
