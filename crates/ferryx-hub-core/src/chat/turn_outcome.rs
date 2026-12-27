//! What one agent turn was asked, how it ended and what the owner reads about it: silence,
//! success, failure or unknown outcome, and whether it may be retried. Independent of whatever
//! runs the turn.
use std::time::Duration;

use crate::error::{HubError, Result};

/// A harness's prompt rejection while a compaction owns admission; the prompt was not taken.
pub const COMPACTION_IN_PROGRESS: &str = "while compaction is in progress";

pub const TURN_START_ACK_TIMEOUT: &str =
    "timeout waiting for the prompt acknowledgement; submission outcome unknown, do not resubmit";
/// Leads the error of an ACK timeout that happened while the turn's memory agent had a live
/// reflection (or dream) run holding its lock. mhc 2026.1124.1 admitted no prompt of that agent
/// until such a run ended; the error still carries [`TURN_START_ACK_TIMEOUT`], so it classifies
/// like any other ACK timeout.
pub const REFLECTION_BUSY: &str = "REFLECTION_BUSY";
/// The error of a turn whose transport died after the prompt was sent: the engine may already
/// have run tools, so the outcome is unknown. Carries `OPERATION_OUTCOME_UNKNOWN` upward.
pub const TRANSPORT_LOST_MID_TURN: &str =
    "OPERATION_OUTCOME_UNKNOWN: the harness stream closed before completing the turn";

/// The three outcomes of one turn attempt. `Ambiguous` is neither a success nor a definite
/// failure: the provider may have performed side effects, so it is never retried or resumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptOutcome {
    Succeeded,
    Failed(String),
    Ambiguous(String),
}

/// True when a failure's outcome is unknown (`OPERATION_OUTCOME_UNKNOWN` or an ACK timeout).
pub fn is_ambiguous_failure(error: &str) -> bool {
    error.contains(crate::agent_control::OPERATION_OUTCOME_UNKNOWN)
        || error.contains(TURN_START_ACK_TIMEOUT)
}

/// The total-timeout error of a turn.
pub const TURN_TIMED_OUT: &str = "timed out waiting for the turn to finish";

/// Classifies an attempt; see `attempt_failure` for what counts as a failure.
pub fn classify_attempt(result: &Result<TurnOutcome>) -> AttemptOutcome {
    match attempt_failure(result) {
        None => AttemptOutcome::Succeeded,
        Some(error) if is_ambiguous_failure(&error) => AttemptOutcome::Ambiguous(error),
        Some(error) => AttemptOutcome::Failed(error),
    }
}
/// Dedup tag for an ACK-timeout notice.
pub const ACK_TIMEOUT_DEDUP_TAG: &str = "ack_timeout";

#[derive(Debug, Clone, Default)]
pub struct TurnRequest {
    /// The harness thread to continue.
    pub thread_id: Option<String>,
    pub system_prompt: Option<String>,
    pub model: Option<String>,
    pub toolsets: Option<Vec<String>>,
    pub text: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOutcome {
    pub thread_id: String,
    pub resumed: bool,
    pub turn_id: String,
    /// Why a guest turn did not run; its text only says that there is no answer.
    pub held: Option<String>,
    pub text: String,
    pub approvals_allowed: u32,
    pub approvals_denied: u32,
    pub messages_delivered: usize,
    pub tool_calls: usize,
}

pub const INTERIM_REPORT_INTERVAL: Duration = Duration::from_secs(180);

/// omo-gateway's rule: the first narration is the acknowledgement, later ones only when the
/// previous one is old enough.
pub fn should_relay_interim(
    delivered: usize,
    last_relay_at: Option<tokio::time::Instant>,
    now: tokio::time::Instant,
) -> bool {
    delivered == 0
        || last_relay_at.is_none_or(|at| now.duration_since(at) >= INTERIM_REPORT_INTERVAL)
}

/// Removes `<think>`, `<thought>` and `<reasoning>` blocks, as omo-gateway does before posting.
pub fn filter_reasoning(text: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r"(?is)<\s*(?:think|thought|reasoning)\b[^>]*>.*?(?:<\s*/\s*(?:think|thought|reasoning)\s*>|$)",
        )
        .expect("valid reasoning regex")
    });
    re.replace_all(text, "").trim().to_owned()
}

/// What a chat posts when the turn completes: nothing for a silence token or a reply that was
/// only agent scaffolding (see [`crate::outbound_redact::strip_scaffolding`]); the text without
/// its scaffolding; a line saying the work ran but no answer was written when tools ran and the user has seen nothing
/// (a bare "✅ Done." told the owner nothing about what happened); an error for a turn that
/// produced no text, no tool call and no interim message.
pub fn final_reply(outcome: &TurnOutcome) -> Result<Option<String>> {
    if is_explicit_silence(&outcome.text) {
        return Ok(None);
    }
    let text = crate::outbound_redact::strip_scaffolding(&outcome.text);
    if text.trim().is_empty() {
        if !outcome.text.trim().is_empty() {
            return Ok(None);
        }
        if outcome.tool_calls == 0 && outcome.messages_delivered == 0 {
            return Err(HubError::message(
                "the turn ended with no content (likely upstream LLM failure)",
            ));
        }
        if outcome.messages_delivered > 0 {
            return Ok(None);
        }
        let tools = outcome.tool_calls;
        return Ok(Some(if crate::locale::current().is_korean() {
            format!("⚠️ 작업은 실행됐지만(도구 {tools}회) 최종 답변을 만들지 못했어요.")
        } else {
            format!("⚠️ The work ran ({tools} tool calls), but no final answer was written.")
        }));
    }
    Ok(Some(text))
}

/// Compatibility constant for consumers; this transport never submits a hidden follow-up.
pub const FINAL_ANSWER_PROMPT: &str = "You ran tools but did not write a reply. Reply now with the final answer for the user's last message: what you did, the result, and anything left. Do not run more tools unless the answer needs them.";

/// A turn that ran tools, wrote nothing and relayed nothing: the user has seen no answer.
pub fn needs_final_answer(result: &Result<TurnOutcome>) -> bool {
    matches!(result, Ok(outcome) if outcome.text.trim().is_empty()
        && outcome.tool_calls > 0
        && outcome.messages_delivered == 0
        && !is_explicit_silence(&outcome.text))
}

/// The engine refused the requested model because the thread's live context does not fit
/// that model's window ("Model ... cannot switch: target context window ... short").
/// Kept for consumer compatibility; the transport never retries the model.
pub fn is_model_switch_rejection(result: &Result<TurnOutcome>) -> bool {
    matches!(result, Err(error) if {
        let lower = error.to_string().to_lowercase();
        lower.contains("cannot switch") && lower.contains("context window")
    })
}

/// Prefix of a provider failure (quota, overload, an unknown or refused model) that mhc's own
/// retry and model fallback did not recover, raised before the turn had any side effect.
pub const PROVIDER_FAILURE_BEFORE_EFFECTS: &str = "provider failure before side effects:";

/// True when a failed attempt had no side effect, so its retry replays the request unchanged:
/// it produced nothing at all, or mhc reported a provider failure before any tool ran.
pub fn replays_unchanged(result: &Result<TurnOutcome>) -> bool {
    match result {
        Ok(outcome) => {
            outcome.text.is_empty() && outcome.tool_calls == 0 && outcome.messages_delivered == 0
        }
        Err(error) => error.to_string().contains(PROVIDER_FAILURE_BEFORE_EFFECTS),
    }
}

/// omo-gateway's owner-facing Korean line for a failed turn; the raw error stays in the logs.
/// Why an attempt of a turn did not produce an answer, or `None` when it did (or was stopped
/// by the owner, which is not a failure to retry): an error, an empty outcome, or a turn that
/// ran tools but wrote and relayed nothing.
pub fn attempt_failure(result: &Result<TurnOutcome>) -> Option<String> {
    match result {
        Err(error) if error.to_string().contains(STOPPED) => None,
        Err(error) => Some(error.to_string()),
        Ok(_) if needs_final_answer(result) => Some("turn ran tools but wrote no answer".into()),
        Ok(outcome) => final_reply(outcome).err().map(|error| error.to_string()),
    }
}

/// The error of a turn ended because the owner or policy declined too many tool requests.
pub const DENIAL_LIMIT: &str = "approval denial limit reached";

/// True when a failed attempt is retried: every definite failure except one that ended on
/// declined approvals, which a retry would only put to the owner again. An ACK timeout or any
/// other ambiguous outcome is never retried: the first attempt may already have run.
pub fn retry_eligible(result: &Result<TurnOutcome>) -> bool {
    match classify_attempt(result) {
        AttemptOutcome::Failed(error) => {
            !error.contains(DENIAL_LIMIT) && !error.contains(TURN_START_ACK_TIMEOUT)
        }
        AttemptOutcome::Succeeded | AttemptOutcome::Ambiguous(_) => false,
    }
}

/// Sentinel the retry of an attempt that failed after it started work begins with.
pub const RETRY_PREAMBLE: &str = "[hub retry] The previous attempt at the message below stopped with an error after it had started work. Continue from where it stopped and answer the message; do not repeat actions that already completed.";

/// The one automatic retry of a failed attempt, so the owner never has to resend. It resumes
/// the attempt's engine session on the turn's own model (none: mhc's default), and mhc's own
/// retry fallback picks another model when that one keeps failing. A turn that ran tools but wrote nothing is asked
/// for its final answer; a failure after side effects is told to continue without repeating
/// finished actions; a failure before any side effect replays the request unchanged.
pub fn retry_request(request: &TurnRequest, first: &Result<TurnOutcome>) -> TurnRequest {
    let text = if needs_final_answer(first) {
        FINAL_ANSWER_PROMPT.to_owned()
    } else if replays_unchanged(first) {
        request.text.clone()
    } else {
        format!("{RETRY_PREAMBLE}\n\n{}", request.text)
    };
    TurnRequest {
        thread_id: match first {
            Ok(outcome) => Some(outcome.thread_id.clone()),
            Err(_) => request.thread_id.clone(),
        },
        text,
        ..request.clone()
    }
}

const ENGINE_RESTARTED_PREFIX_KO: &str = "엔진이 재시작되어 작업이 중단됐습니다";
pub const ENGINE_RESTARTED_PREFIX_EN: &str = "The engine restarted and interrupted the work";

/// The owner-facing line for a turn that failed with no automatic resume left (the raw error
/// stays in the logs). It never asks the owner to resend. A refusal of the supervisor core is
/// written for the owner, so he also reads what is missing and where to set it.
pub fn owner_failure_text(error: &str) -> String {
    for prefix in [ENGINE_RESTARTED_PREFIX_KO, ENGINE_RESTARTED_PREFIX_EN] {
        if let Some(pos) = error.find(prefix) {
            return error[pos..].to_string();
        }
    }
    let reason = owner_failure_reason(error);
    let line = if crate::locale::current().is_korean() {
        format!("⚠️ 응답을 만들지 못했어요 ({reason}). 원인은 hub 로그에 남겼어요.")
    } else {
        format!("⚠️ I couldn't produce an answer ({reason}). The cause is in the hub log.")
    };
    match error.split_once(':') {
        Some((code, detail))
            if code.starts_with("CORE_")
                && code.chars().all(|c| c.is_ascii_uppercase() || c == '_')
                && !detail.trim().is_empty() =>
        {
            format!("{line}\n{}", detail.trim())
        }
        _ => line,
    }
}

/// The owner-facing line for a turn whose automatic retry also failed: the hub resumes the
/// request by itself after `minutes`.
pub fn owner_resume_text(error: &str, minutes: i64) -> String {
    let reason = owner_failure_reason(error);
    if crate::locale::current().is_korean() {
        format!("⚠️ 응답을 만들지 못했어요 ({reason}). {minutes}분 뒤 hub가 이 요청을 직접 이어서 처리할게요. 다시 보내지 않으셔도 돼요.")
    } else {
        format!("⚠️ I couldn't produce an answer ({reason}). The hub will resume this request by itself in {minutes} minutes; no need to resend it.")
    }
}

/// True when a turn failed on the model usage limit (quota, rate limit, no account left).
pub fn is_usage_limit(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    [
        "quota",
        "429",
        "rate limit",
        "rate-limit",
        "retry delay",
        "daily-exhausted",
        "no available accounts",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// The owner-facing cause of a failed turn, one clause in the owner's locale.
pub fn owner_failure_reason(error: &str) -> &'static str {
    let locale = crate::locale::current();
    let lower = error.to_ascii_lowercase();
    if error.contains(REFLECTION_BUSY) {
        locale.pick(
            "봇 메모리 정리(reflection)가 진행 중이라 엔진이 메시지를 받았는지 확인하지 못했어요",
            "the bot's memory reflection run was active and the engine did not confirm the message",
        )
    } else if lower.contains(COMPACTION_IN_PROGRESS) {
        locale.pick(
            "대화 기록을 압축하는 중이라 메시지를 넣지 못했어요",
            "conversation history is being compacted, so the message could not be queued",
        )
    } else if lower.contains("prompt acknowledgement") {
        locale.pick(
            "엔진이 메시지를 받았는지 확인하지 못했어요",
            "the engine did not confirm receipt of the message",
        )
    } else if lower.contains("operation was aborted") {
        locale.pick(
            "엔진이 응답 생성을 중단했어요",
            "the engine aborted generating a response",
        )
    } else if [
        "no output within",
        "turn interrupted",
        "timeout waiting for turn/start",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        locale.pick("모델이 응답하지 않았어요", "the model did not respond")
    } else if lower.contains("timed out waiting for the turn to finish") {
        locale.pick(
            "작업이 턴 시간 제한을 넘겨 중단됐어요",
            "the work hit the turn time limit",
        )
    } else if is_usage_limit(error) {
        locale.pick(
            "모델 사용량 한도에 걸렸어요",
            "the model usage limit was reached",
        )
    } else {
        locale.pick(
            "처리 중 오류가 났어요",
            "an error occurred while processing",
        )
    }
}

pub const STOPPED: &str = "turn stopped by /omo-stop";

/// omo-gateway's intentional silence tokens (`[SILENT]`, `NO_REPLY`, "(no response)", "…").
pub fn is_explicit_silence(text: &str) -> bool {
    static NARRATION: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    const SENTINELS: &[&str] = &["[SILENT]", "SILENT", "NO_REPLY", "NO REPLY"];
    let stripped = text.trim();
    if stripped.is_empty() || stripped.chars().count() > 64 {
        return false;
    }
    let normalize = |value: &str| {
        value
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_uppercase()
    };
    if SENTINELS.contains(&normalize(stripped).as_str()) {
        return true;
    }
    let edge = stripped.trim_matches(|c: char| c.is_ascii_punctuation() && c != '[' && c != ']');
    if !edge.is_empty() && SENTINELS.contains(&normalize(edge).as_str()) {
        return true;
    }
    NARRATION
        .get_or_init(|| {
            regex::Regex::new(
                r"(?i)^[\s*_~`]*\(?\s*(silent|silence|no\s+response|no\s+reply)\s*\.?\)?[\s*_~`]*$|^[\s*_~`]*[\x{1f507}\.\x{2026}]+[\s*_~`]*$",
            )
            .expect("valid silence regex")
        })
        .is_match(stripped)
}
