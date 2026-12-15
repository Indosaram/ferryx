//! One owned mhc stdio JSONL RPC process per hub turn.
use super::protocol;
use crate::effect::Effect;
use crate::error::{HubError, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{mpsc, oneshot, watch};

pub const APPROVAL_DENIAL_TURN_LIMIT: u32 = 5;
const DENIAL_REASON: &str =
    "denied by gateway policy - do not retry this tool; ask the user for the information instead";
pub const TURN_START_ACK_WINDOW: Duration = Duration::from_secs(30);
/// How long a turn the engine aborted on its own (a stream rule remediation) may take to start
/// its continuation after it settles, before the hub ends the turn with what it has.
pub const SYSTEM_ABORT_CONTINUE_WINDOW: Duration = Duration::from_secs(60);
/// mhc's prompt rejection while a compaction owns admission; the prompt was not taken.
const COMPACTION_IN_PROGRESS: &str = "while compaction is in progress";
/// Prompt resubmissions after a compaction rejection, per turn.
const MAX_COMPACTION_RESUBMITS: u32 = 8;
/// How long a compaction-rejected prompt waits for `compaction_end` before it is resubmitted.
const COMPACTION_RESUBMIT_AFTER: Duration = Duration::from_secs(15);
/// mhc's manual-continue shortcut: resumes the session's most recent intent without a visible
/// user message.
pub const CONTINUE_PROMPT: &str = ".";
/// Continue prompts the hub sends when an aborted run was not continued by the engine, per turn.
const MAX_CONTINUES: u32 = 2;
/// Default quota/overload fallback model when a turn's primary/background model is exhausted.
pub const DEFAULT_QUOTA_FALLBACK_MODEL: &str = "mahoquot/gemini-4-neon-xhigh";
/// The models an opus 5.5 turn falls back to, in order.
pub const OPUS_FALLBACK_MODELS: &[&str] = &[
    "mahoquot/gpt-6-astra",
    DEFAULT_QUOTA_FALLBACK_MODEL,
    "mahoquot/gemini-4-argon-high",
];
/// How long a successful turn's engine gets to exit on its own after stdin closes. A SIGKILL
/// right after a good turn makes mhc record the session as interrupted on the next resume.
const GRACEFUL_EXIT_WINDOW: Duration = Duration::from_secs(5);
/// How long after a turn's final `agent_end` mhc gets to record whether the session settled or
/// is waiting on background work (it records that about a second after the reply).
const LIFECYCLE_SETTLE_WINDOW: Duration = Duration::from_secs(10);
/// Progressive poll intervals while waiting for the session lifecycle record to settle.
const LIFECYCLE_POLL_STEPS: [Duration; 3] = [
    Duration::from_millis(200),
    Duration::from_millis(500),
    Duration::from_secs(1),
];
/// Maximum concurrent held background `mhc` engines kept alive across sessions.
/// When a new holder exceeds this cap, the oldest holder is evicted and gracefully
/// closed so idle background subprocesses cannot accumulate unboundedly in RAM.
const MAX_HELD_ENGINES: usize = 6;
/// How often a held engine re-reads the session lifecycle while it waits for a wake.
const BACKGROUND_RECHECK: Duration = Duration::from_secs(60);
/// The tail of the session file searched for the latest lifecycle record.
const LIFECYCLE_TAIL_BYTES: u64 = 256 * 1024;
pub const BACKGROUND_MAX_DEFAULT: Duration = Duration::from_secs(6 * 3600);
/// mhc's tool permission dialog arrives as a `select` with this title prefix.
const PERMISSION_TITLE_PREFIX: &str = "Permission required:";
const PERMISSION_ALLOW: &str = "Allow once";
const PERMISSION_DENY: &str = "Deny";
/// Real mhc tool ids `--tools` may name. Anything else (notably the legacy omo-gateway
/// toolsets `terminal`, `browser`, `file`) would leave the model with zero tools.
const MHC_TOOL_IDS: &[&str] = &[
    "read",
    "write",
    "edit",
    "bash",
    "eval",
    "todo",
    "web_search",
    "webfetch",
];
pub const TURN_START_ACK_TIMEOUT: &str =
    "timeout waiting for mhc prompt acknowledgement; submission outcome unknown, do not resubmit";
/// Leads the error of an ACK timeout that happened while the turn's memory agent had a live
/// reflection (or dream) run holding its lock. mhc 2026.1124.1 admitted no prompt of that agent
/// until such a run ended; the error still carries [`TURN_START_ACK_TIMEOUT`], so it classifies
/// like any other ACK timeout.
pub const REFLECTION_BUSY: &str = "REFLECTION_BUSY";
/// The error of a turn whose transport died after the prompt was sent: the engine may already
/// have run tools, so the outcome is unknown. Carries `OPERATION_OUTCOME_UNKNOWN` upward.
pub const TRANSPORT_LOST_MID_TURN: &str =
    "OPERATION_OUTCOME_UNKNOWN: mhc RPC stdout closed before completing the turn";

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

/// The error of a transport, I/O, timeout or parse failure, given the attempt's engagement.
/// An attempt is engaged once the prompt write began (it may be partially written), which
/// precedes any acknowledgement or turn output. Engaged, the engine may already have run, so
/// the error carries `OPERATION_OUTCOME_UNKNOWN` and classifies `Ambiguous`; before that it
/// stays a definite, retryable failure.
pub fn transport_failure(engaged: bool, error: impl Into<String>) -> HubError {
    let error = error.into();
    if engaged && !is_ambiguous_failure(&error) {
        HubError::message(format!(
            "{}: {error}",
            crate::agent_control::OPERATION_OUTCOME_UNKNOWN
        ))
    } else {
        HubError::message(error)
    }
}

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

/// Parses `FERRYX_HUB_ACK_WINDOW_MS`: absent, empty, unparseable, zero or negative values give
/// the default; values above 180000 ms are capped there.
fn parse_ack_window_ms(raw: Option<&str>) -> Duration {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .map(|ms| Duration::from_millis(ms.min(180_000)))
        .unwrap_or(TURN_START_ACK_WINDOW)
}

/// The initial wait for a prompt ACK before any output: the shorter of the ACK window and the idle timeout.
fn initial_ack_wait(ack_window: Duration, idle_timeout: Duration) -> Duration {
    ack_window.min(idle_timeout)
}
#[derive(Debug, Clone)]
pub struct OmoClientConfig {
    pub binary: String,
    pub idle_timeout: Duration,
    pub total_timeout: Duration,
    pub connect_timeout: Duration,
    pub workspace: Option<protocol::Workspace>,
    pub ack_window: Duration,
    pub continue_window: Duration,
    /// How long an engine stays up after its turn for background work (senpi-task children)
    /// it started; the work is stopped and the owner told when it runs longer.
    pub background_max: Duration,
}
impl Default for OmoClientConfig {
    fn default() -> Self {
        Self::new(super::supervisor::mhc_bin())
    }
}
impl OmoClientConfig {
    pub fn new(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
            idle_timeout: Duration::from_secs(1800),
            total_timeout: Duration::from_secs(3600),
            connect_timeout: Duration::from_secs(15),
            workspace: None,
            ack_window: TURN_START_ACK_WINDOW,
            continue_window: SYSTEM_ABORT_CONTINUE_WINDOW,
            background_max: BACKGROUND_MAX_DEFAULT,
        }
    }
    pub fn with_env_timeouts(mut self) -> Self {
        let secs = |name: &str| {
            crate::hub_env::var(name)
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|v| *v > 0)
                .map(Duration::from_secs)
        };
        if let Some(v) = secs("OMON_OMO_TURN_TIMEOUT_SECS") {
            self.idle_timeout = v;
        }
        if let Some(v) = secs("OMON_OMO_TURN_TOTAL_TIMEOUT_SECS") {
            self.total_timeout = v;
        }
        if let Some(v) = secs("OMON_OMO_BACKGROUND_MAX_SECS") {
            self.background_max = v;
        }
        self.ack_window = parse_ack_window_ms(
            crate::hub_env::var("FERRYX_HUB_ACK_WINDOW_MS")
                .ok()
                .as_deref(),
        );
        self
    }
}
#[derive(Debug, Clone, Default)]
pub struct TurnRequest {
    /// Opaque mhc sessionFile path, stored in legacy omo_thread_id metadata.
    pub thread_id: Option<String>,
    pub system_prompt: Option<String>,
    pub model: Option<String>,
    pub toolsets: Option<Vec<String>>,
    pub text: String,
    pub pin_model: bool,
    /// Where replies of runs the engine starts after this turn (background completion wakes)
    /// go. With a sink the engine stays up while the session waits on background work.
    pub followups: Option<UnboundedSender<String>>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOutcome {
    pub thread_id: String,
    pub resumed: bool,
    pub turn_id: String,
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

pub use crate::chat::reply::is_explicit_silence;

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
                "omo turn ended with no content (likely upstream LLM failure)",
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

fn same_model(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

/// The fallback chain of `primary`, before availability is applied. `default` (the owner's
/// `OMON_DEFAULT_MODEL`) joins the end of the chain when `primary` is the background model, so
/// a background-model turn always has a model on another pool when one is configured. Never
/// includes `primary`; never names a model twice.
fn build_fallback_models(
    primary: &str,
    background: Option<String>,
    configured: Vec<String>,
    default: Option<String>,
) -> Vec<String> {
    let primary_is_background = background
        .as_deref()
        .is_some_and(|background| !primary.trim().is_empty() && same_model(primary, background));
    let mut chain: Vec<String> = Vec::new();
    let mut push_unique = |candidate: String| {
        let candidate = candidate.trim().to_owned();
        if !candidate.is_empty()
            && !same_model(&candidate, primary)
            && !chain.iter().any(|m| same_model(m, &candidate))
        {
            chain.push(candidate);
        }
    };
    if primary.rsplit('/').next() == Some("claude-opus-5-5") {
        for model in OPUS_FALLBACK_MODELS {
            push_unique((*model).to_owned());
        }
        for model in configured {
            push_unique(model);
        }
    } else {
        if let Some(bg) = background {
            push_unique(bg);
        }
        for model in configured {
            push_unique(model);
        }
        push_unique(DEFAULT_QUOTA_FALLBACK_MODEL.to_owned());
    }
    if primary_is_background {
        if let Some(default) = default {
            push_unique(default);
        }
    }
    chain
}

/// The models a failed turn on `primary` is retried on, in order: astra, gemini-4-neon-xhigh, then
/// argon for opus 5.5; the hub's background/configured fallback models and then
/// [`DEFAULT_QUOTA_FALLBACK_MODEL`] (`mahoquot/gemini-4-neon-xhigh`) for every other model, and
/// the owner's default model last when `primary` is the background model. Never includes
/// `primary` itself, and skips every model the availability breaker
/// ([`crate::model_health`]) has marked unavailable.
pub fn fallback_models(primary: &str) -> Vec<String> {
    build_fallback_models(
        primary,
        crate::model_policy::background_model(),
        crate::model_policy::configured_fallback_models(),
        crate::model_policy::default_model(),
    )
    .into_iter()
    .filter(|model| crate::model_health::is_available(model))
    .collect()
}

/// Preferred single fallback model for retrying a failed turn on `primary`: the first available
/// model of its chain, else the background model when it is neither `primary` nor unavailable.
pub fn fallback_model_for(primary: Option<&str>) -> Option<String> {
    let primary = primary.unwrap_or("");
    fallback_models(primary).into_iter().next().or_else(|| {
        fallback_model()
            .filter(|model| !same_model(model, primary) && crate::model_health::is_available(model))
    })
}

/// The typed error of a turn whose model is marked unavailable, or `None` when it may run. A
/// background turn (`pin_model`) gets a plain `MODEL_UNAVAILABLE` error, which no fallback chain
/// takes up; an owner turn's error is fallback eligible, so its chain moves on at once. Either
/// way no request is sent.
fn unavailable_model_error(request: &TurnRequest) -> Option<HubError> {
    let model = request
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())?;
    let unavailable = crate::model_health::unavailable(model)?;
    let message = unavailable.message();
    tracing::debug!(
        model,
        background = request.pin_model,
        "turn skipped: model is marked unavailable"
    );
    Some(HubError::message(if request.pin_model {
        message
    } else {
        format!("mhc fallback eligible: {message}")
    }))
}

/// How a failed turn is retried on a fallback model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackRetry {
    /// Nothing ran: the same request runs again.
    Resend,
    /// Work already ran in the session: the fallback model continues it.
    Continue,
}

/// The model a failed turn is retried on: the hub's background model, or `None` to retry on
/// the turn's own model.
pub fn fallback_model() -> Option<String> {
    crate::model_policy::background_model()
}

/// omo-gateway's `fallback_eligible`: a turn that failed before any side effect, by producing
/// nothing at all or by a quota/overload/model rejection, runs again on the fallback model; a
/// quota/overload failure after side effects continues the session on the fallback model.
pub fn fallback_retry(result: &Result<TurnOutcome>) -> Option<FallbackRetry> {
    match result {
        Ok(outcome) => {
            (outcome.text.is_empty() && outcome.tool_calls == 0 && outcome.messages_delivered == 0)
                .then_some(FallbackRetry::Resend)
        }
        Err(error) => {
            let error = error.to_string();
            if error.contains("mhc fallback eligible:") {
                Some(FallbackRetry::Resend)
            } else if error.contains("mhc fallback continue:") {
                Some(FallbackRetry::Continue)
            } else {
                None
            }
        }
    }
}

pub fn fallback_eligible(result: &Result<TurnOutcome>) -> bool {
    fallback_retry(result).is_some()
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
pub const DENIAL_LIMIT: &str = "mhc approval denial limit reached";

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
/// the attempt's engine session and runs on `fallback` (the background model) when one is
/// configured, else on the turn's own model. A turn that ran tools but wrote nothing is asked
/// for its final answer; a failure after side effects is told to continue without repeating
/// finished actions; a failure before any side effect replays the request unchanged.
pub fn retry_request(
    request: &TurnRequest,
    first: &Result<TurnOutcome>,
    fallback: Option<String>,
) -> TurnRequest {
    let text = if needs_final_answer(first) {
        FINAL_ANSWER_PROMPT.to_owned()
    } else if fallback_eligible(first) {
        request.text.clone()
    } else {
        format!("{RETRY_PREAMBLE}\n\n{}", request.text)
    };
    TurnRequest {
        thread_id: match first {
            Ok(outcome) => Some(outcome.thread_id.clone()),
            Err(_) => request.thread_id.clone(),
        },
        model: fallback.or_else(|| request.model.clone()),
        text,
        ..request.clone()
    }
}

/// The owner-facing line for a turn that failed with no automatic resume left (the raw error
/// stays in the logs). It never asks the owner to resend.
pub fn owner_failure_text(error: &str) -> String {
    if let Some(pos) = error.find("엔진이 재시작되어 작업이 중단됐습니다") {
        return error[pos..].to_string();
    }
    let reason = owner_failure_reason(error);
    if crate::locale::current().is_korean() {
        format!("⚠️ 응답을 만들지 못했어요 ({reason}). 원인은 hub 로그에 남겼어요.")
    } else {
        format!("⚠️ I couldn't produce an answer ({reason}). The cause is in the hub log.")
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
        "model_unavailable",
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
        "대화 기록을 압축하는 중이라 메시지를 넣지 못했어요"
    } else if lower.contains("prompt acknowledgement") {
        "엔진이 메시지를 받았는지 확인하지 못했어요"
    } else if lower.contains("operation was aborted") {
        "엔진이 응답 생성을 중단했어요"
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

#[cfg(test)]
tokio::task_local! {
    /// Lets a test run a turn with full access off without touching the process environment.
    pub static FULL_ACCESS_TEST: bool;
}

fn full_access() -> bool {
    #[cfg(test)]
    if let Ok(value) = FULL_ACCESS_TEST.try_with(|value| *value) {
        return value;
    }
    crate::hub_env::var("OMON_FULL_ACCESS").map_or(true, |value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}

/// omo-gateway is retired: the ferryx hub replaced it, and a second gateway means a second
/// Slack Socket Mode consumer, double replies and a second lane dispatcher. Engine turns have
/// restarted it on their own (`launchctl enable/bootstrap ai.omon.gateway`), so any tool
/// request that would start it is declined outright, without an owner card and regardless of
/// full access. Reading its state (`launchctl print/list`, logs) stays allowed.
pub const RETIRED_GATEWAY_REASON: &str = "omo-gateway is intentionally retired and replaced by the ferryx hub; it must never be started, enabled, kickstarted or loaded again. Do not retry; report instead.";

pub fn starts_retired_gateway(frame: &Value) -> bool {
    static PATTERNS: std::sync::OnceLock<[regex::Regex; 3]> = std::sync::OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        [
            regex::Regex::new(
                r"(?i)launchctl.{0,40}?\b(bootstrap|enable|kickstart|load|start|submit)\b.{0,160}?ai\.omon\.gateway",
            )
            .expect("valid regex"),
            regex::Regex::new(r"omo-gateway-launch").expect("valid regex"),
            regex::Regex::new(r#"omo-gateway[\\"',\s\]]{1,8}run\b"#).expect("valid regex"),
        ]
    });
    let text = frame.to_string();
    patterns.iter().any(|pattern| pattern.is_match(&text))
}

/// The decline reason of a destructive or external request ([`crate::security::destructive_frame`])
/// that no owner card can answer (a background, cron or lane turn) or that waits for one.
pub fn destructive_reason(why: &str) -> String {
    format!("this is a destructive or external action ({why}); it needs the owner's one-time approval in chat and was not run. Do not retry it: ask the owner in your reply instead.")
}

/// Approval verdict for one engine approval frame: `None` approves, `Some(reason)` declines.
/// A destructive or external request is declined whatever full access says, so it always
/// reaches the owner's card, or is refused where there is no card.
pub fn approval_verdict(frame: &Value, cwd: Option<&str>) -> Option<String> {
    if let Some(why) = crate::security::destructive_frame(frame, cwd) {
        return Some(destructive_reason(why));
    }
    let full_access = full_access();
    if full_access {
        return None;
    }
    let always = crate::hub_env::var("APPROVAL_MODE")
        .or_else(|_| crate::hub_env::var("APPROVAL_POLICY"))
        .is_ok_and(|value| value.trim() == "always");
    if always {
        return Some(DENIAL_REASON.into());
    }
    let classification = crate::effect::classify_frame(frame, cwd);
    match classification.effect {
        Effect::Read | Effect::Draft | Effect::WriteLocal | Effect::VcsLocal => None,
        other => Some(format!(
            "{DENIAL_REASON} ({other}: {})",
            classification.summary
        )),
    }
}

/// The owner's answer to an approval card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerAnswer {
    Approve,
    Deny,
    /// No answer before the card expired (or the turn ended).
    Unanswered,
}

/// Asks the owner about a tool request policy would decline (omo-gateway's approval card).
#[async_trait::async_trait]
pub trait Approver: Send + Sync {
    async fn ask(&self, frame: &Value, cwd: Option<&str>, reason: &str) -> OwnerAnswer;
}

tokio::task_local! {
    static APPROVER: std::sync::Arc<dyn Approver>;
}

/// Runs `future` (a turn) with `approver` answering requests full access would not allow.
pub async fn with_approver<F: std::future::Future>(
    approver: std::sync::Arc<dyn Approver>,
    future: F,
) -> F::Output {
    APPROVER.scope(approver, future).await
}

/// omo's reply when the owner did not answer in time.
pub const UNANSWERED_REASON: &str =
    "owner has not answered yet; continue with other work and mention the pending approval in your report";

pub const STOPPED: &str = "omo turn stopped by /omo-stop";
struct Guidance {
    text: String,
    reply: oneshot::Sender<bool>,
}
type ActiveKey = (String, String);
fn active() -> &'static Mutex<HashMap<ActiveKey, UnboundedSender<Guidance>>> {
    static ACTIVE: OnceLock<Mutex<HashMap<ActiveKey, UnboundedSender<Guidance>>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(HashMap::new()))
}
struct ActiveGuard(ActiveKey);
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        active()
            .lock()
            .expect("mhc active registry")
            .remove(&self.0);
    }
}
pub async fn steer(_: &OmoClientConfig, thread: &str, turn: &str, text: &str) -> Result<bool> {
    let sender = active()
        .lock()
        .expect("mhc active registry")
        .get(&(thread.into(), turn.into()))
        .cloned();
    let Some(sender) = sender else {
        return Ok(false);
    };
    let (reply, rx) = oneshot::channel();
    if sender
        .send(Guidance {
            text: text.into(),
            reply,
        })
        .is_err()
    {
        return Ok(false);
    }
    Ok(tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(false))
}
/// Recovery belongs exclusively to the consumer's single fallback-model attempt.
pub async fn run_turn_recovering(
    c: &OmoClientConfig,
    r: &TurnRequest,
    p: Option<UnboundedSender<String>>,
) -> Result<TurnOutcome> {
    run_turn(c, r, p).await
}

struct Rpc {
    input: ChildStdin,
    lines: tokio::io::Lines<BufReader<ChildStdout>>,
    allowed: u32,
    denied: u32,
    eof: bool,
    /// Set right before the prompt write begins; see `transport_failure`.
    engaged: bool,
}
impl Rpc {
    async fn send(&mut self, value: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value).map_err(|e| HubError::message(e.to_string()))?;
        bytes.push(b'\n');
        let engaged = self.engaged;
        self.input
            .write_all(&bytes)
            .await
            .map_err(|e| transport_failure(engaged, e.to_string()))?;
        self.input
            .flush()
            .await
            .map_err(|e| transport_failure(engaged, e.to_string()))?;
        Ok(())
    }
    async fn read(&mut self) -> Result<Value> {
        loop {
            let engaged = self.engaged;
            let Some(line) = self
                .lines
                .next_line()
                .await
                .map_err(|e| transport_failure(engaged, e.to_string()))?
            else {
                self.eof = true;
                return Err(if engaged {
                    HubError::message(TRANSPORT_LOST_MID_TURN)
                } else {
                    HubError::message("mhc RPC stdout closed before the prompt was sent")
                });
            };
            if !line.trim().is_empty() {
                return serde_json::from_str(&line).map_err(|e| {
                    transport_failure(engaged, format!("invalid mhc RPC JSONL: {e}"))
                });
            }
        }
    }
    /// The one approval decision for confirm and permission-select dialogs: the retired
    /// gateway is always declined, otherwise policy decides and the owner is asked about
    /// anything policy would decline. Updates the turn's approval counters.
    async fn decide(&mut self, policy_frame: &Value, cwd: Option<&str>) -> bool {
        let retired = starts_retired_gateway(policy_frame);
        let mut verdict = if retired {
            Some(RETIRED_GATEWAY_REASON.into())
        } else {
            approval_verdict(policy_frame, cwd)
        };
        if !retired {
            if let Some(reason) = verdict.clone() {
                if let Ok(approver) = APPROVER.try_with(std::sync::Arc::clone) {
                    verdict = match approver.ask(policy_frame, cwd, &reason).await {
                        OwnerAnswer::Approve => None,
                        OwnerAnswer::Deny => Some("denied by the owner".into()),
                        OwnerAnswer::Unanswered => Some(UNANSWERED_REASON.into()),
                    };
                }
            }
        }
        if verdict.is_none() {
            self.allowed += 1;
        } else if verdict.as_deref() != Some(UNANSWERED_REASON) {
            tracing::info!(reason = ?verdict, "engine tool request declined");
            self.denied += 1;
        }
        verdict.is_none()
    }
    fn denial_limit(&self) -> Result<()> {
        if self.denied >= APPROVAL_DENIAL_TURN_LIMIT {
            return Err(HubError::message(DENIAL_LIMIT));
        }
        Ok(())
    }
    async fn ui(&mut self, frame: &Value, cwd: Option<&str>) -> Result<()> {
        if frame["type"] != "extension_ui_request" {
            return Ok(());
        }
        let permission = frame["method"] == "select"
            && frame["title"]
                .as_str()
                .is_some_and(|title| title.starts_with(PERMISSION_TITLE_PREFIX));
        if permission {
            let id = frame
                .get("id")
                .ok_or_else(|| HubError::message("mhc permission select missing id"))?;
            // The title carries the tool, its detail line and patterns; keep the raw frame
            // for the effect classifier and the owner's approval card.
            let policy_frame = json!({"method":"item/tool/requestApproval","id":id,"params":{"command":frame["title"].as_str().unwrap_or(""),"request":frame}});
            let approved = self.decide(&policy_frame, cwd).await;
            let value = if approved {
                PERMISSION_ALLOW
            } else {
                PERMISSION_DENY
            };
            self.send(json!({"type":"extension_ui_response","id":id,"value":value}))
                .await?;
            return self.denial_limit();
        }
        if matches!(frame["method"].as_str(), Some("select" | "input")) {
            // Approval cards provide a binary decision, not arbitrary text. Never fabricate
            // a selection or input from that decision; close the native dialog explicitly.
            return self
                .send(json!({"type":"extension_ui_response","id":frame["id"],"cancelled":true}))
                .await;
        }
        if let Some(response) = protocol::user_input_cancellation(frame) {
            let response: Value =
                serde_json::from_str(&response).map_err(|e| HubError::message(e.to_string()))?;
            return self.send(response).await;
        }
        if frame["method"] != "confirm" {
            return Ok(());
        }
        let id = frame
            .get("id")
            .ok_or_else(|| HubError::message("mhc confirm missing id"))?;
        // Keep the raw title/message in the effect classifier and owner's approval card.
        let policy_frame = json!({"method":"item/tool/requestApproval","id":id,"params":{"command":frame["message"].as_str().unwrap_or(""),"request":frame}});
        let approved = self.decide(&policy_frame, cwd).await;
        self.send(json!({"type":"extension_ui_response","id":id,"confirmed":approved}))
            .await?;
        self.denial_limit()
    }
    async fn request(&mut self, value: Value, cwd: Option<&str>) -> Result<Value> {
        let id = value["id"].clone();
        self.send(value).await?;
        loop {
            let f = self.read().await?;
            if f["type"] == "response" && f["id"] == id {
                if f["success"] != true {
                    return Err(HubError::message(format!(
                        "{}: {}",
                        f["command"], f["error"]
                    )));
                }
                return Ok(f["data"].clone());
            }
            self.ui(&f, cwd).await?;
        }
    }
}

/// Stale paths and legacy IDs start a fresh session.
fn resume_path(id: Option<&str>) -> Option<String> {
    let path = std::path::Path::new(id?);
    path.is_file().then(|| path.to_string_lossy().into_owned())
}
fn message_text(message: &Value) -> String {
    if message["role"] != "assistant" {
        return String::new();
    }
    let raw = match message.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|p| p["type"] == "text")
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    };
    filter_reasoning(&raw)
}
fn message_error(message: &Value) -> Option<String> {
    // An aborted message is not a failure by itself: agent_end says who aborted it.
    if message["role"] == "assistant" && message["stopReason"] == "error" {
        Some(
            message["errorMessage"]
                .as_str()
                .unwrap_or("mhc turn failed")
                .to_owned(),
        )
    } else {
        None
    }
}
fn failure(error: String, side_effects: bool) -> HubError {
    let lower = error.to_ascii_lowercase();
    let transient = [
        "503",
        "overload",
        "429",
        "quota",
        "no available accounts",
        "daily-exhausted",
        "rate limit",
        "rate-limit",
        "retry delay",
        "model not found",
        "unknown model",
        "unsupported model",
        "invalid model",
    ]
    .iter()
    .any(|s| lower.contains(s));
    HubError::message(if !side_effects && transient {
        format!("mhc fallback eligible: {error}")
    } else if transient {
        format!("mhc fallback continue: {error}")
    } else {
        format!("mhc turn failed: {error}")
    })
}

/// The `--tools` value for the requested names, or `None` (mhc's default tool set) unless
/// every name is a real mhc tool id. Never an empty list.
fn mhc_tools(requested: &[String]) -> Option<String> {
    if requested.is_empty() {
        return None;
    }
    let dropped: Vec<&str> = requested
        .iter()
        .map(String::as_str)
        .filter(|name| !MHC_TOOL_IDS.contains(name))
        .collect();
    if !dropped.is_empty() {
        tracing::warn!(
            dropped = %dropped.join(","),
            "requested toolsets are not mhc tool ids; launching mhc with its default tools"
        );
        return None;
    }
    Some(requested.join(","))
}

struct GuardDirectory(PathBuf);
impl Drop for GuardDirectory {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!(%error,"mhc temporary launchctl guard cleanup failed");
        }
    }
}

/// One owned mhc RPC process. The launchctl guard directory sits on its PATH, so it lives
/// exactly as long as the process; `group` kills the private process group if the
/// engine is dropped without a reap (a hub shutdown while it is held).
struct Engine {
    child: Child,
    rpc: Rpc,
    group: GroupKill,
    _launch: GuardDirectory,
    _tracked: crate::engine_children::Tracked,
}
struct GroupKill(Option<u32>);
impl GroupKill {
    fn kill(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.take() {
            // Tool subprocesses inherit the private group; stop them with their owned engine.
            let result = unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
            if result != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
                tracing::warn!(error=%std::io::Error::last_os_error(), "mhc RPC process group kill failed");
            }
        }
        #[cfg(not(unix))]
        let _ = self.0.take();
    }
}
impl Drop for GroupKill {
    fn drop(&mut self) {
        self.kill();
    }
}

async fn spawn_engine(
    config: &OmoClientConfig,
    request: &TurnRequest,
) -> Result<(Engine, Option<String>)> {
    let stored_id = request.thread_id.clone();
    let configured = config.binary.clone();
    let (binary, child_path, guard, session_path) =
        tokio::task::spawn_blocking(move || -> Result<_> {
            // Resolved per turn: an mhc hub setup installed after this config was built is used.
            let binary = PathBuf::from(super::supervisor::current_mhc_bin(&configured));
            let path = crate::child_env::child_path().to_owned();
            // A private guard must never write into the running user's ~/.ferryx/hub.
            let dir =
                std::env::temp_dir().join(format!("ferryx-mhc-guard-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&dir)?;
            let guard = GuardDirectory(dir);
            let bin = super::supervisor::install_launchctl_guard(&guard.0)?;
            let path = super::supervisor::mhc_child_path(&binary, vec![bin], &path)
                .map_err(|e| HubError::message(e.to_string()))?;
            Ok((binary, path, guard, resume_path(stored_id.as_deref())))
        })
        .await
        .map_err(|e| HubError::message(format!("mhc launch preparation failed: {e}")))??;
    let mut cmd = crate::child_env::command(&binary);
    cmd.env("PATH", child_path);
    cmd.args(["--mode", "rpc", "--no-model-fallback"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.as_std_mut().process_group(0);
    }
    if let Some(dir) = super::supervisor::agent_dir() {
        cmd.env("MAHO_CODING_AGENT_DIR", dir);
    }

    cmd.env("NO_FALLBACK", "1");
    if let Some(path) = session_path.as_deref() {
        cmd.arg("--session").arg(path);
    }
    // Launch flags select model and thinking for this process only; the matching RPC
    // commands persist into the global agent settings and hot-reload mhc mid-turn.
    if let Some(model) = request
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cmd.arg("--model").arg(model);
    }
    cmd.arg("--thinking").arg(protocol::default_effort());
    let mut instructions = request.system_prompt.clone().unwrap_or_default();
    if let Some(w) = &config.workspace {
        cmd.current_dir(&w.cwd);
        instructions.push_str("\nAdditional workspace roots:\n");
        instructions.push_str(&w.roots.join("\n"));
    }
    if !instructions.is_empty() {
        cmd.arg("--append-system-prompt").arg(instructions);
    }
    if let Some(tools) = request.toolsets.as_deref().and_then(mhc_tools) {
        cmd.arg("--tools").arg(tools);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| HubError::message(format!("spawn mhc RPC: {e}")))?;
    let rpc = Rpc {
        input: child.stdin.take().expect("piped mhc stdin"),
        lines: BufReader::new(child.stdout.take().expect("piped mhc stdout")).lines(),
        allowed: 0,
        denied: 0,
        eof: false,
        engaged: false,
    };
    let group = GroupKill(child.id());
    let tracked = crate::engine_children::track(child.id()).await;
    Ok((
        Engine {
            child,
            rpc,
            group,
            _launch: guard,
            _tracked: tracked,
        },
        session_path,
    ))
}

pub async fn run_turn(
    config: &OmoClientConfig,
    request: &TurnRequest,
    progress: Option<UnboundedSender<String>>,
) -> Result<TurnOutcome> {
    if let Some(error) = unavailable_model_error(request) {
        return Err(error);
    }
    let result = run_turn_on_engine(config, request, progress).await;
    if let Err(error) = &result {
        crate::model_health::record_failure(request.model.as_deref(), &error.to_string());
    }
    result
}

async fn run_turn_on_engine(
    config: &OmoClientConfig,
    request: &TurnRequest,
    progress: Option<UnboundedSender<String>>,
) -> Result<TurnOutcome> {
    // A session whose last turn left background work running still has its engine: the turn
    // runs there, because a second process on the same session would restore the background
    // children without their running state.
    let (mut engine, session_path) = match take_held(request.thread_id.as_deref()).await {
        Some(engine) => {
            tracing::info!(session = ?request.thread_id, "turn runs on the session's held mhc engine");
            (engine, request.thread_id.clone())
        }
        None => spawn_engine(config, request).await?,
    };
    engine.rpc.allowed = 0;
    engine.rpc.denied = 0;
    let key = crate::chat::turns::current_key();
    let mut cancel = key.as_deref().and_then(crate::chat::turns::cancelled);
    let work = run_owned(
        &mut engine.rpc,
        config,
        request,
        progress,
        key.as_deref(),
        session_path,
    );
    let mut result = tokio::select! {
        result = tokio::time::timeout(config.total_timeout,work) => result.unwrap_or_else(|_|Err(HubError::message(TURN_TIMED_OUT))),
        _ = async {
            match cancel.as_mut() {
                Some(rx) => { if !*rx.borrow() { let _ = rx.changed().await; } }
                None => std::future::pending::<()>().await,
            }
        } => Err(HubError::message(STOPPED)),
    };
    if engine.rpc.engaged && matches!(&result, Err(error) if error.to_string() == TURN_TIMED_OUT) {
        result = Err(transport_failure(true, TURN_TIMED_OUT));
    }
    if engine.rpc.eof {
        // Only inspect exit after stdout is drained: racing wait() against reads can hide
        // a successful final boundary already buffered in the pipe.
        let status = match tokio::time::timeout(Duration::from_secs(1), engine.child.wait()).await {
            Ok(Ok(status)) => status.to_string(),
            Ok(Err(error)) => format!("status unavailable: {error}"),
            Err(_) => "process still running after stdout EOF".to_owned(),
        };
        // Keep the engagement marker: an exit after the prompt write is an unknown outcome.
        result = Err(transport_failure(
            engine.rpc.engaged,
            format!("mhc RPC process exited before completing the turn ({status})"),
        ));
    }
    // Background work the turn started (senpi-task children) lives inside this process:
    // closing it now would kill that work. A holder keeps the engine until the session settles,
    // so a completion wake runs as a follow-up turn whose reply reaches the owner. It registers
    // before the reply is posted, so the session's next turn always finds it.
    if let (Ok(outcome), Some(followups)) = (&result, request.followups.as_ref()) {
        let holder = hold(
            Box::new(engine),
            config.clone(),
            register_held(&outcome.thread_id),
            followups.clone(),
        );
        let _holder = match APPROVER.try_with(std::sync::Arc::clone) {
            Ok(approver) => tokio::spawn(APPROVER.scope(approver, holder)),
            Err(_) => tokio::spawn(holder),
        };
        return result;
    }
    close(engine, result.is_ok()).await;
    result
}

/// Ends an engine. No path may orphan it: closing stdin first lets the host observe EOF;
/// kill + wait bounds cleanup even when an extension or provider refuses cancellation.
async fn close(engine: Engine, succeeded: bool) {
    let Engine {
        mut child,
        mut rpc,
        mut group,
        _launch,
        _tracked,
    } = engine;
    if !succeeded {
        let abort = protocol::command("abort", "abort");
        match tokio::time::timeout(Duration::from_secs(1), rpc.send(abort)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error,"mhc abort write failed"),
            Err(error) => tracing::warn!(%error,"mhc abort write timed out"),
        }
    }
    drop(rpc);
    if succeeded {
        // Closed stdin asks mhc to finish and record the session cleanly. reap still runs
        // afterwards: it kills tool subprocesses left in the private group and is the
        // fallback for an engine that does not exit in time.
        match tokio::time::timeout(GRACEFUL_EXIT_WINDOW, child.wait()).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => tracing::warn!(%error, "mhc RPC graceful exit wait failed"),
            Err(_) => tracing::warn!("mhc RPC did not exit after stdin close; killing it"),
        }
    }
    reap(&mut child, &mut group).await;
}
async fn reap(child: &mut Child, group: &mut GroupKill) {
    group.kill();
    match child.try_wait() {
        Ok(Some(_)) => {}
        Ok(None) => {
            if let Err(e) = child.kill().await {
                tracing::warn!(error=%e,"mhc RPC child kill failed");
            }
        }
        Err(e) => {
            tracing::warn!(error=%e,"mhc RPC child status failed");
            if let Err(error) = child.start_kill() {
                tracing::warn!(%error,"mhc RPC child fallback kill failed");
            }
        }
    }
    if let Err(e) = child.wait().await {
        tracing::warn!(error=%e,"mhc RPC child reap failed");
    }
}

/// The last `session-lifecycle` record mhc wrote to the session file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lifecycle {
    state: String,
    run_active: bool,
    pub(crate) waiting_on_human_kinds: Vec<String>,
    /// Background sources and children the session still waits on; a session waiting on the
    /// owner (`waiting_human`) can have them too.
    pending_work: bool,
}
impl Lifecycle {
    pub(crate) fn unsettled(&self) -> bool {
        self.waiting_on_human_kinds
            .iter()
            .any(|kind| kind == "interrupted_run")
            || (self.state == "running" && !self.waiting())
    }

    fn waiting(&self) -> bool {
        self.pending_work
            || matches!(
                self.state.as_str(),
                "waiting_background" | "waiting_children"
            )
    }
}
pub(crate) async fn latest_lifecycle(path: &str) -> Option<Lifecycle> {
    use std::io::SeekFrom;
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let len = file.metadata().await.ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(LIFECYCLE_TAIL_BYTES)))
        .await
        .ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).await.ok()?;
    String::from_utf8_lossy(&bytes)
        .lines()
        .rev()
        .filter(|line| line.contains("\"session-lifecycle\""))
        .find_map(|line| {
            let entry: Value = serde_json::from_str(line).ok()?;
            if entry["customType"] != "session-lifecycle" {
                return None;
            }
            let data = &entry["data"];
            let waits = &data["waitingOn"];
            let background = waits["background"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|source| source["activeCount"].as_u64().unwrap_or(1) > 0);
            Some(Lifecycle {
                state: data["state"].as_str()?.to_owned(),
                run_active: data["runActive"].as_bool().unwrap_or(false),
                waiting_on_human_kinds: waits["human"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|wait| wait["kind"].as_str().map(str::to_owned))
                    .collect(),
                pending_work: background || waits["children"].as_u64().unwrap_or(0) > 0,
            })
        })
}

fn settle_poll_delay(attempt: usize) -> Duration {
    LIFECYCLE_POLL_STEPS[attempt.min(LIFECYCLE_POLL_STEPS.len() - 1)]
}

async fn lifecycle_file_sig(path: &str) -> Option<(u64, Option<std::time::SystemTime>)> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    Some((meta.len(), meta.modified().ok()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settle {
    /// Nothing the session waits on: the engine can close.
    Done,
    /// The session waits on background work or children it started.
    Waiting,
    /// A follow-up run (a completion wake) already started.
    Started,
}
/// What the session waits on once its run ended. mhc records it shortly after the final
/// `agent_end`; stdout is drained meanwhile so the engine never blocks on a full pipe. A
/// session file without lifecycle records (an older mhc) settles at once.
async fn settle(rpc: &mut Rpc, thread: &str, cwd: Option<&str>) -> Result<Settle> {
    let until = tokio::time::Instant::now() + LIFECYCLE_SETTLE_WINDOW;
    let mut poll_step = 0usize;
    let mut last_sig: Option<(u64, Option<std::time::SystemTime>)> = None;
    loop {
        let wait = settle_poll_delay(poll_step)
            .min(until.saturating_duration_since(tokio::time::Instant::now()));
        // Frames the engine already wrote come before the record: a completion wake that ran to
        // its own end leaves a 'done' record while its reply is still unread in the pipe, and
        // closing on that record would drop the reply the holder exists to deliver. Draining
        // first makes such a wake this holder's follow-up turn instead.
        tokio::select! {
            frame = rpc.read() => {
                let frame = frame?;
                rpc.ui(&frame, cwd).await?;
                if frame["type"] == "agent_start" {
                    return Ok(Settle::Started);
                }
            }
            _ = tokio::time::sleep(wait) => {
                poll_step = poll_step.saturating_add(1);
            }
        }
        // Stat before reading the 256 KiB tail: if `(len, mtime)` is unchanged from the last
        // check (which already saw `run_active == true`), skip re-reading and re-parsing.
        let Some(sig) = lifecycle_file_sig(thread).await else {
            return Ok(Settle::Done);
        };
        if last_sig.as_ref() == Some(&sig) {
            if tokio::time::Instant::now() >= until {
                return Ok(Settle::Done);
            }
            continue;
        }
        last_sig = Some(sig);
        match latest_lifecycle(thread).await {
            None => return Ok(Settle::Done),
            Some(lifecycle) if !lifecycle.run_active => {
                return Ok(if lifecycle.waiting() {
                    Settle::Waiting
                } else {
                    Settle::Done
                })
            }
            Some(_) if tokio::time::Instant::now() >= until => return Ok(Settle::Done),
            Some(_) => {}
        }
    }
}

/// A turn that wants a held engine: the holder answers between follow-up runs.
type Handover = oneshot::Sender<Box<Engine>>;
struct HeldEntry {
    id: String,
    order: u64,
    sender: UnboundedSender<Handover>,
    evict: watch::Sender<bool>,
}
#[derive(Default)]
struct HeldRegistry {
    next_order: u64,
    entries: HashMap<String, HeldEntry>,
}
impl HeldRegistry {
    fn register(&mut self, thread: &str, max_held: usize) -> (HeldSlot, Vec<String>) {
        let id = uuid::Uuid::new_v4().to_string();
        self.next_order = self.next_order.saturating_add(1);
        let order = self.next_order;
        let (sender, handovers) = mpsc::unbounded_channel::<Handover>();
        let (evict_tx, evicted) = watch::channel(false);
        if let Some(replaced) = self.entries.insert(
            thread.to_owned(),
            HeldEntry {
                id: id.clone(),
                order,
                sender: sender.clone(),
                evict: evict_tx.clone(),
            },
        ) {
            let _ = replaced.evict.send_replace(true);
        }
        let evicted_threads = self.enforce_cap(max_held, Some(thread));
        let slot = HeldSlot {
            guard: HeldGuard {
                thread: thread.to_owned(),
                id,
            },
            order,
            sender,
            handovers,
            evict_tx,
            evicted,
        };
        (slot, evicted_threads)
    }

    fn reinsert(&mut self, thread: String, entry: HeldEntry, max_held: usize) -> Vec<String> {
        let protect = thread.clone();
        self.entries.insert(thread, entry);
        self.enforce_cap(max_held, Some(&protect))
    }

    fn enforce_cap(&mut self, max_held: usize, keep: Option<&str>) -> Vec<String> {
        let mut evicted = Vec::new();
        while self.entries.len() > max_held {
            let oldest = self
                .entries
                .iter()
                .filter(|(k, _)| keep != Some(k.as_str()))
                .min_by_key(|(_, entry)| entry.order)
                .or_else(|| self.entries.iter().min_by_key(|(_, entry)| entry.order))
                .map(|(k, _)| k.clone());
            let Some(oldest_key) = oldest else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest_key) {
                let _ = entry.evict.send_replace(true);
                evicted.push(oldest_key);
            }
        }
        evicted
    }

    fn unregister(&mut self, thread: &str, id: &str) {
        if self.entries.get(thread).is_some_and(|entry| entry.id == id) {
            self.entries.remove(thread);
        }
    }

    fn get_sender(&self, thread: &str) -> Option<UnboundedSender<Handover>> {
        self.entries.get(thread).map(|entry| entry.sender.clone())
    }
}
fn held() -> &'static Mutex<HeldRegistry> {
    static HELD: OnceLock<Mutex<HeldRegistry>> = OnceLock::new();
    HELD.get_or_init(|| Mutex::new(HeldRegistry::default()))
}
/// True while this hub still holds the thread's engine (settling its last run or waiting on
/// background work): the session has a live owner, whatever its last lifecycle record says.
pub(crate) fn is_held(thread: &str) -> bool {
    held()
        .lock()
        .expect("mhc held registry")
        .entries
        .contains_key(thread)
}
fn unregister_held(thread: &str, id: &str) {
    held()
        .lock()
        .expect("mhc held registry")
        .unregister(thread, id);
}
struct HeldGuard {
    thread: String,
    id: String,
}
impl Drop for HeldGuard {
    fn drop(&mut self) {
        unregister_held(&self.thread, &self.id);
    }
}
async fn take_held(thread: Option<&str>) -> Option<Engine> {
    let sender = held()
        .lock()
        .expect("mhc held registry")
        .get_sender(thread?)?;
    let (reply, engine) = oneshot::channel();
    sender.send(reply).ok()?;
    // A holder that ended first drops the request; the turn then starts a fresh engine.
    engine.await.ok().map(|engine| *engine)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldEnd {
    Settled,
    Expired,
    Evicted,
    Exited,
    Failed,
}
pub const BACKGROUND_EXPIRED: &str =
    "⚠️ 백그라운드 작업이 최대 대기 시간을 넘겨 중단됐어요. 필요하면 다시 시켜 주세요.";
pub const BACKGROUND_LOST: &str = "⚠️ 백그라운드 작업을 실행하던 엔진이 끝나 버려 결과를 받지 못했어요. 필요하면 다시 시켜 주세요.";

/// A registered holder: the session's next turn asks it for the engine.
struct HeldSlot {
    guard: HeldGuard,
    order: u64,
    sender: UnboundedSender<Handover>,
    handovers: mpsc::UnboundedReceiver<Handover>,
    evict_tx: watch::Sender<bool>,
    evicted: watch::Receiver<bool>,
}
fn register_held(thread: &str) -> HeldSlot {
    let (slot, evicted) = held()
        .lock()
        .expect("mhc held registry")
        .register(thread, MAX_HELD_ENGINES);
    for session in evicted {
        tracing::warn!(
            session = %session,
            max_held = MAX_HELD_ENGINES,
            "evicting oldest held mhc engine to enforce concurrency cap"
        );
    }
    slot
}
impl HeldSlot {
    /// Gives the engine to a waiting turn; hands it back when that turn is gone.
    fn hand_over(
        &self,
        reply: Handover,
        engine: Box<Engine>,
    ) -> std::result::Result<(), Box<Engine>> {
        unregister_held(&self.guard.thread, &self.guard.id);
        reply.send(engine).inspect_err(|_| {
            if !*self.evicted.borrow() {
                let evicted = held().lock().expect("mhc held registry").reinsert(
                    self.guard.thread.clone(),
                    HeldEntry {
                        id: self.guard.id.clone(),
                        order: self.order,
                        sender: self.sender.clone(),
                        evict: self.evict_tx.clone(),
                    },
                    MAX_HELD_ENGINES,
                );
                for session in evicted {
                    tracing::warn!(
                        session = %session,
                        max_held = MAX_HELD_ENGINES,
                        "evicting oldest held mhc engine to enforce concurrency cap"
                    );
                }
            }
        })
    }
}

async fn wait_evicted(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await
}

/// Keeps a finished turn's engine while its session waits on background work: completion
/// wakes run as follow-up turns whose replies go to `followups`, the session's next turn takes
/// the engine over, and `background_max` bounds the whole hold. A session that waits on
/// nothing closes its engine as before.
async fn hold(
    mut engine: Box<Engine>,
    config: OmoClientConfig,
    mut slot: HeldSlot,
    followups: UnboundedSender<String>,
) {
    let thread = slot.guard.thread.clone();
    let cwd = config.workspace.as_ref().map(|w| w.cwd.clone());
    let cwd = cwd.as_deref();
    let deadline = tokio::time::Instant::now() + config.background_max;
    let mut announced = false;
    let end = 'hold: loop {
        let state = tokio::select! {
            _ = wait_evicted(&mut slot.evicted) => break 'hold HoldEnd::Evicted,
            res = tokio::time::timeout_at(deadline, settle(&mut engine.rpc, &thread, cwd)) => match res {
                Err(_) => break HoldEnd::Expired,
                Ok(Err(_)) => break HoldEnd::Exited,
                Ok(Ok(state)) => state,
            }
        };
        match state {
            // A turn that asked meanwhile gets no engine and starts its own once this one is
            // closed.
            Settle::Done => break HoldEnd::Settled,
            Settle::Started => {
                let run = follow_up(&mut engine.rpc, cwd, config.idle_timeout, &followups);
                match tokio::time::timeout_at(deadline, run).await {
                    Err(_) => break HoldEnd::Expired,
                    Ok(Err(error)) => {
                        tracing::warn!(session = %thread, %error, "background follow-up turn failed");
                        let _ = followups.send(owner_failure_text(&error.to_string()));
                        break HoldEnd::Failed;
                    }
                    Ok(Ok(())) => continue,
                }
            }
            Settle::Waiting => {}
        }
        if !announced {
            announced = true;
            tracing::info!(session = %thread, "mhc engine kept for its session's background work");
        }
        loop {
            let recheck = tokio::time::Instant::now() + BACKGROUND_RECHECK;
            tokio::select! {
                _ = wait_evicted(&mut slot.evicted) => break 'hold HoldEnd::Evicted,
                _ = tokio::time::sleep_until(deadline) => break 'hold HoldEnd::Expired,
                Some(reply) = slot.handovers.recv() => match slot.hand_over(reply, engine) {
                    Ok(()) => {
                        tracing::info!(session = %thread, "held mhc engine handed to the session's next turn");
                        return;
                    }
                    Err(back) => engine = back,
                },
                frame = engine.rpc.read() => match frame {
                    Err(_) => break 'hold HoldEnd::Exited,
                    Ok(frame) => {
                        if let Err(error) = engine.rpc.ui(&frame, cwd).await {
                            tracing::warn!(session = %thread, %error, "held mhc engine request failed");
                            break 'hold HoldEnd::Failed;
                        }
                        if frame["type"] == "agent_start" {
                            let run = follow_up(&mut engine.rpc, cwd, config.idle_timeout, &followups);
                            match tokio::time::timeout_at(deadline, run).await {
                                Err(_) => break 'hold HoldEnd::Expired,
                                Ok(Err(error)) => {
                                    tracing::warn!(session = %thread, %error, "background follow-up turn failed");
                                    let _ = followups.send(owner_failure_text(&error.to_string()));
                                    break 'hold HoldEnd::Failed;
                                }
                                Ok(Ok(())) => continue 'hold,
                            }
                        }
                    }
                },
                _ = tokio::time::sleep_until(recheck) => continue 'hold,
            }
        }
    };
    match end {
        HoldEnd::Expired => {
            tracing::warn!(session = %thread, limit_secs = config.background_max.as_secs(), "background work outlived its limit; stopping its engine");
            let _ = followups.send(BACKGROUND_EXPIRED.to_owned());
        }
        HoldEnd::Evicted => {
            tracing::warn!(session = %thread, max_held = MAX_HELD_ENGINES, "held mhc engine evicted by concurrency cap; closing it");
            if announced {
                let _ = followups.send(BACKGROUND_LOST.to_owned());
            }
        }
        HoldEnd::Exited => {
            tracing::warn!(session = %thread, "held mhc engine exited before its background work settled");
            let _ = followups.send(BACKGROUND_LOST.to_owned());
        }
        HoldEnd::Settled if announced => {
            tracing::info!(session = %thread, "background work settled; closing its mhc engine")
        }
        HoldEnd::Settled | HoldEnd::Failed => {}
    }
    close(*engine, matches!(end, HoldEnd::Settled | HoldEnd::Evicted)).await;
    // Only now does a turn that asked for this engine hear there is none and start its own,
    // so two engines never run the same session file.
    drop(slot);
    drop(followups);
}

/// One engine-started run (a completion wake): relays its replies like a turn's interim
/// messages, the last one included.
async fn follow_up(
    rpc: &mut Rpc,
    cwd: Option<&str>,
    idle: Duration,
    sink: &UnboundedSender<String>,
) -> Result<()> {
    let progress = Some(sink.clone());
    let mut pending = String::new();
    let mut delivered = 0;
    let mut seen = std::collections::HashSet::new();
    loop {
        let f = tokio::time::timeout(idle, rpc.read())
            .await
            .map_err(|_| HubError::message("mhc no output within idle timeout"))??;
        rpc.ui(&f, cwd).await?;
        match f["type"].as_str().unwrap_or("") {
            "message_end" => {
                let message = &f["message"];
                if let Some(error) = message_error(message) {
                    return Err(failure(error, true));
                }
                if message["role"] != "assistant" {
                    continue;
                }
                let identity = message
                    .get("id")
                    .filter(|v| !v.is_null())
                    .map(Value::to_string)
                    .unwrap_or_else(|| message.to_string());
                if !seen.insert(identity) {
                    continue;
                }
                let text = message_text(message);
                if !text.is_empty() {
                    relay(&mut pending, &progress, &mut delivered);
                    pending = text;
                }
            }
            "tool_execution_start" => relay(&mut pending, &progress, &mut delivered),
            "agent_end" => {
                if f["willRetry"].as_bool().is_none() || f["willRetry"] == true {
                    continue;
                }
                if f["aborted"] == true {
                    return Err(HubError::message("mhc turn interrupted"));
                }
                for message in f["messages"].as_array().into_iter().flatten() {
                    if let Some(error) = message_error(message) {
                        return Err(failure(error, true));
                    }
                }
                relay(&mut pending, &progress, &mut delivered);
                return Ok(());
            }
            "error" => {
                return Err(failure(
                    f["error"].as_str().unwrap_or("mhc RPC error").to_owned(),
                    true,
                ))
            }
            _ => {}
        }
    }
}

async fn run_owned(
    rpc: &mut Rpc,
    config: &OmoClientConfig,
    request: &TurnRequest,
    progress: Option<UnboundedSender<String>>,
    key: Option<&str>,
    path: Option<String>,
) -> Result<TurnOutcome> {
    let cwd = config.workspace.as_ref().map(|w| w.cwd.as_str());
    let data = tokio::time::timeout(
        config.connect_timeout,
        rpc.request(protocol::command("state", "get_state"), cwd),
    )
    .await
    .map_err(|_| HubError::message("timeout opening mhc session"))??;
    let thread = data["sessionFile"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HubError::message("mhc get_state missing sessionFile"))?
        .to_owned();
    // Model and thinking come from launch flags (run_turn). The set_model,
    // set_thinking_level and set_auto_retry RPCs rewrite the global agent settings, which
    // hot-reloads mhc and makes the next prompt fail with a stale extension context.
    let turn = uuid::Uuid::new_v4().to_string();
    let (sender, mut guidance) = mpsc::unbounded_channel();
    let active_key = (thread.clone(), turn.clone());
    active()
        .lock()
        .expect("mhc active registry")
        .insert(active_key.clone(), sender);
    let _guard = ActiveGuard(active_key);
    if let Some(key) = key {
        crate::chat::turns::started(key, &thread, &turn);
    }
    let mut prompt = protocol::command("3", "prompt");
    prompt["message"] = json!(request.text);
    rpc.engaged = true;
    rpc.send(prompt.clone()).await?;
    let mut acked = false;
    let mut started = false;
    let mut ack_until =
        tokio::time::Instant::now() + initial_ack_wait(config.ack_window, config.idle_timeout);
    let mut idle_until = tokio::time::Instant::now() + config.idle_timeout;
    // A compaction rejected the prompt: resubmit once it ends (or after a bounded wait).
    let mut compaction_resubmits = 0u32;
    let mut awaiting_compaction: Option<tokio::time::Instant> = None;
    let mut compaction_ended = false;
    // A run the engine started by itself before admitting the prompt (a resumed session's
    // notification turn); the prompt waits behind it.
    let mut engine_busy = false;
    // The run was aborted by the engine, not the owner: wait for its own continuation, then ask
    // for one with the continue prompt.
    let mut continue_until: Option<tokio::time::Instant> = None;
    let mut continues = 0u32;
    let mut pending = String::new();
    let mut delivered = 0;
    let mut tools = 0;
    let mut seen_messages = std::collections::HashSet::new();
    let mut seen_tools = std::collections::HashSet::new();
    let mut steer_id = 100u64;
    let mut pending_steers: HashMap<String, oneshot::Sender<bool>> = HashMap::new();
    loop {
        let until = match (continue_until, awaiting_compaction) {
            (Some(deadline), _) | (None, Some(deadline)) => deadline.min(idle_until),
            (None, None) if acked || started || engine_busy => idle_until,
            (None, None) => ack_until.min(idle_until),
        };
        let f = tokio::select! {
            f = tokio::time::timeout_at(until,rpc.read()) => match f {
                Ok(f) => f?,
                Err(_) if awaiting_compaction.is_some_and(|deadline| deadline <= tokio::time::Instant::now()) => {
                    awaiting_compaction = None;
                    rpc.send(prompt.clone()).await?;
                    ack_until = tokio::time::Instant::now() + config.ack_window;
                    continue;
                }
                Err(_) if continue_until.is_some_and(|deadline| deadline <= tokio::time::Instant::now()) => {
                    if continues >= MAX_CONTINUES {
                        return Err(HubError::message("mhc turn interrupted"));
                    }
                    // The engine left the aborted run as it was: resume it like the owner's "계속".
                    continues += 1;
                    // Later resubmits (a compaction rejection) send the continue prompt too.
                    prompt["message"] = json!(CONTINUE_PROMPT);
                    rpc.send(prompt.clone()).await?;
                    continue_until = Some(tokio::time::Instant::now() + config.continue_window);
                    continue;
                }
                Err(_) => return Err(if acked || started || engine_busy { transport_failure(true, "mhc no output within idle timeout") } else { ack_timeout_error(cwd, crate::hub_env::home()).await }),
            },
            Some(g) = guidance.recv() => {
                steer_id += 1;
                let id = steer_id.to_string();
                let mut command = protocol::command(&id,"steer"); command["message"]=json!(g.text);
                rpc.send(command).await?;
                pending_steers.insert(id,g.reply);
                continue;
            }
        };
        idle_until = tokio::time::Instant::now() + config.idle_timeout;
        if f["type"] == "response" {
            if let Some(id) = f["id"].as_str() {
                if let Some(reply) = pending_steers.remove(id) {
                    let _ = reply.send(f["success"] == true);
                    continue;
                }
            }
            if f["id"] == "3" {
                if f["success"] != true {
                    let error = f["error"].as_str().unwrap_or("prompt rejected").to_owned();
                    if error.contains(COMPACTION_IN_PROGRESS)
                        && compaction_resubmits < MAX_COMPACTION_RESUBMITS
                    {
                        compaction_resubmits += 1;
                        if compaction_ended {
                            compaction_ended = false;
                            rpc.send(prompt.clone()).await?;
                        } else {
                            awaiting_compaction =
                                Some(tokio::time::Instant::now() + COMPACTION_RESUBMIT_AFTER);
                        }
                        continue;
                    }
                    return Err(failure(
                        error,
                        tools > 0 || delivered > 0 || !pending.is_empty(),
                    ));
                }
                acked = true;
            }
            continue;
        }
        rpc.ui(&f, cwd).await?;
        if f["type"] == "compaction_end" {
            if awaiting_compaction.take().is_some() {
                rpc.send(prompt.clone()).await?;
                ack_until = tokio::time::Instant::now() + config.ack_window;
            } else {
                compaction_ended = true;
            }
            continue;
        }
        // Events before the prompt is accepted belong to a run the engine started by itself;
        // the prompt is admitted once that run settles, so the ack wait restarts then.
        if !acked {
            // Any frame before the prompt is accepted is evidence of a run the engine started
            // by itself (a resumed session's notification turn reports through message and
            // tool frames, not through agent_start). The prompt is admitted once that run
            // settles, so the ack wait starts over then; until it does, the run's own output
            // is the only deadline that applies.
            if f["type"] == "agent_settled" {
                engine_busy = false;
                ack_until = tokio::time::Instant::now() + config.ack_window;
            } else {
                engine_busy = true;
            }
            continue;
        }
        match f["type"].as_str().unwrap_or("") {
            "agent_start" => {
                started = true;
                continue_until = None;
            }
            "message_end" if started => {
                let message = &f["message"];
                if let Some(error) = message_error(message) {
                    return Err(failure(
                        error,
                        tools > 0 || delivered > 0 || !pending.is_empty(),
                    ));
                }
                if message["role"] != "assistant" || message["stopReason"] == "aborted" {
                    continue;
                }
                let identity = message
                    .get("id")
                    .filter(|v| !v.is_null())
                    .map(Value::to_string)
                    .unwrap_or_else(|| message.to_string());
                if !seen_messages.insert(identity) {
                    continue;
                }
                let text = message_text(message);
                if !text.is_empty() {
                    relay(&mut pending, &progress, &mut delivered);
                    pending = text;
                }
            }
            "tool_execution_start" if started => {
                let id = f["toolCallId"]
                    .as_str()
                    .ok_or_else(|| HubError::message("mhc tool start missing toolCallId"))?;
                if seen_tools.insert(id.to_owned()) {
                    tools += 1;
                    relay(&mut pending, &progress, &mut delivered);
                }
            }
            "agent_end" if started => {
                // mhc emits a raw boundary before its enriched retry decision.
                if f["willRetry"].as_bool().is_none() {
                    continue;
                }
                if f["aborted"] == true {
                    if f["abortSource"] != "user" {
                        // The engine aborted its own run (a stream rule remediation or a
                        // provider abort); it usually continues by itself.
                        continue_until = Some(tokio::time::Instant::now() + config.continue_window);
                        continue;
                    }
                    return Err(HubError::message("mhc turn interrupted"));
                }
                if f["willRetry"] == true {
                    continue;
                }
                if let Some(messages) = f["messages"].as_array() {
                    for message in messages {
                        if let Some(error) = message_error(message) {
                            return Err(failure(
                                error,
                                tools > 0 || delivered > 0 || !pending.is_empty(),
                            ));
                        }
                    }
                }
                return Ok(TurnOutcome {
                    thread_id: thread,
                    resumed: path.is_some(),
                    turn_id: turn,
                    text: pending,
                    approvals_allowed: rpc.allowed,
                    approvals_denied: rpc.denied,
                    messages_delivered: delivered,
                    tool_calls: tools,
                });
            }
            "error" => {
                return Err(failure(
                    f["error"].as_str().unwrap_or("mhc RPC error").to_owned(),
                    tools > 0 || delivered > 0 || !pending.is_empty(),
                ))
            }
            _ => {}
        }
    }
}
fn relay(pending: &mut String, progress: &Option<UnboundedSender<String>>, delivered: &mut usize) {
    if pending.is_empty() || is_explicit_silence(pending) {
        pending.clear();
        return;
    }
    if let Some(sender) = progress {
        let text = std::mem::take(pending);
        if sender.send(text).is_ok() {
            *delivered += 1;
        }
    } else {
        pending.clear();
    }
}
/// The workspace omo-gateway gives Slack turns: `<root>/agents/bot-<persona>` plus
/// `<root>/shared`, where root is [`workspace_root`] and the persona is
/// `OMON_SLACK_PERSONA_FROM`. Without a configured persona whose directory exists, the turn
/// runs in the root itself (a configured persona whose directory is missing is logged), so
/// every Slack bot session lies under the hub-owned root (the owner-memory seed skips sessions
/// there). The root is created when missing (mode 0700 on unix). Absent only when no root
/// resolves or it cannot be created. Blocking file IO.
pub fn slack_workspace() -> Option<protocol::Workspace> {
    let home = crate::hub_env::home();
    let root = workspace_root(home.as_deref())?;
    workspace_in(
        &root,
        crate::hub_env::var("OMON_SLACK_PERSONA_FROM")
            .ok()
            .as_deref(),
    )
}

/// The hub workspace root Slack turns run under: `OMON_WORKSPACE_ROOT` from hub config, else
/// `<home>/.ferryx/hub/workspace`.
pub fn workspace_root(home: Option<&std::path::Path>) -> Option<PathBuf> {
    workspace_root_from(crate::hub_env::var("OMON_WORKSPACE_ROOT").ok(), home)
}

/// [`workspace_root`] with the configured `OMON_WORKSPACE_ROOT` value given; a blank value
/// counts as unset. The rule itself is ungated in [`crate::hub_env`] so headless builds resolve it.
pub use crate::hub_env::workspace_root_from;

fn workspace_in(root: &std::path::Path, persona: Option<&str>) -> Option<protocol::Workspace> {
    let persona_dir = persona
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|persona| root.join("agents").join(format!("bot-{persona}")))
        .filter(|cwd| {
            let present = cwd.is_dir();
            if !present {
                tracing::warn!(persona_dir = %cwd.display(), "the configured Slack persona directory is missing; Slack turns run in the workspace root");
            }
            present
        });
    if let Some(cwd) = persona_dir {
        if let Err(error) = disable_bot_dream(&cwd) {
            tracing::warn!(%error, workspace = %cwd.display(), "the bot workspace memory config was not updated; its memory agent may still dream and block prompts");
        }
        return Some(protocol::Workspace {
            cwd: cwd.display().to_string(),
            roots: vec![
                cwd.display().to_string(),
                root.join("shared").display().to_string(),
            ],
        });
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if let Err(error) = builder.create(root) {
        tracing::warn!(%error, root = %root.display(), "the hub workspace root was not created; Slack turns run in the engine's default directory");
        return None;
    }
    Some(protocol::Workspace {
        cwd: root.display().to_string(),
        roots: vec![root.display().to_string()],
    })
}

/// Turns dreaming off for the memory agent of a bot workspace: `memory.dream.enabled: false`
/// in `<cwd>/.omo/omo.json`, every other key kept, the file created when missing. Every Slack
/// turn ends its mhc process, and each exit started a shutdown dream of the bot's memory agent
/// that held its reflection lock (measured with the pinned mhc); under mhc 2026.1124.1 the next
/// prompt went unacknowledged for over 60 s while it ran. With this key no shutdown or idle
/// dream starts. Step-count and compaction reflection stay on.
/// `Ok(false)` when the file already says so; a file that is not a JSON object is an error and
/// stays untouched. Blocking file IO.
fn disable_bot_dream(cwd: &std::path::Path) -> std::io::Result<bool> {
    let path = cwd.join(".omo").join("omo.json");
    let mut config = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str::<Value>(&text)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(error),
    };
    let not_an_object = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} is not a JSON object at memory.dream", path.display()),
        )
    };
    let dream = config
        .as_object_mut()
        .ok_or_else(not_an_object)?
        .entry("memory")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(not_an_object)?
        .entry("dream")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(not_an_object)?;
    if dream.get("enabled") == Some(&Value::Bool(false)) {
        return Ok(false);
    }
    dream.insert("enabled".into(), Value::Bool(false));
    std::fs::create_dir_all(cwd.join(".omo"))?;
    let staged = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
    std::fs::write(
        &staged,
        format!("{}\n", serde_json::to_string_pretty(&config)?),
    )?;
    std::fs::rename(&staged, &path).inspect_err(|_| {
        let _ = std::fs::remove_file(&staged);
    })?;
    Ok(true)
}

/// The error of a prompt the engine never acknowledged. When the turn's workspace pins a memory
/// agent whose reflection lock is held, the cause is logged as [`REFLECTION_BUSY`] and leads the
/// error, so the owner hears it instead of a bare timeout. `home` holds the mhc memory agents.
async fn ack_timeout_error(cwd: Option<&str>, home: Option<PathBuf>) -> HubError {
    let (Some(cwd), Some(home)) = (cwd.map(PathBuf::from), home) else {
        return HubError::message(TURN_START_ACK_TIMEOUT);
    };
    let lock = tokio::task::spawn_blocking(move || held_reflection_lock(&cwd, &home))
        .await
        .ok()
        .flatten();
    let Some(lock) = lock else {
        return HubError::message(TURN_START_ACK_TIMEOUT);
    };
    tracing::warn!(
        reason = REFLECTION_BUSY,
        lock = %lock.display(),
        "mhc did not acknowledge the prompt while the memory agent's reflection run holds its lock"
    );
    HubError::message(format!("{REFLECTION_BUSY}: {TURN_START_ACK_TIMEOUT}"))
}

/// `runtime/reflection/active.lock` of the memory agent `<cwd>/.omo/omo.json` pins
/// (`memory.agent`) under `<home>/.omo/memory/agents`, when that lock is held. mhc keeps an agent
/// in `<agent>`, or in the older `<agent>-<sha256 prefix>` directory when that one exists, so
/// both are checked. A lock whose `launcherPid` no longer runs is stale (mhc admits prompts past
/// it, measured), so it is not held; a lock without a readable pid counts as held. `None` for a
/// workspace without a readable config, a missing agent, or one that is not a single path
/// component. Blocking file IO.
fn held_reflection_lock(cwd: &std::path::Path, home: &std::path::Path) -> Option<PathBuf> {
    let path = cwd.join(".omo").join("omo.json");
    let config: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let agent = config["memory"]["agent"].as_str()?;
    if std::path::Path::new(agent).file_name() != Some(std::ffi::OsStr::new(agent)) {
        return None;
    }
    let agents = home.join(".omo").join("memory").join("agents");
    [
        agents.join(agent),
        crate::checkpoint::memory_agent_dir(&agents, agent),
    ]
    .into_iter()
    .map(|dir| dir.join("runtime").join("reflection").join("active.lock"))
    .find(|lock| lock.is_file() && launcher_alive(lock))
}

/// False only for a reflection lock that names a launcher pid which is no longer running.
fn launcher_alive(lock: &std::path::Path) -> bool {
    std::fs::read(lock)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|lock| lock["launcherPid"].as_u64())
        .and_then(|pid| u32::try_from(pid).ok())
        .is_none_or(crate::schedule::process_alive)
}

#[cfg(all(test, unix))]
pub(crate) mod rpc_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    pub(crate) struct Script {
        pub(crate) dir: PathBuf,
        pub(crate) config: OmoClientConfig,
    }
    impl Script {
        pub(crate) fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("hub-mhc-rpc-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let binary = dir.join("mhc");
            std::fs::write(&binary,r#"#!/usr/bin/env python3
import json, os, sys, pathlib, threading, time
root = pathlib.Path(__file__).parent
with (root / 'pids').open('a') as out: out.write(str(os.getpid())+'\n')
session = root / 'session.jsonl'
resumed = '--session' in sys.argv
if not resumed and session.exists(): session = root / 'fresh-session.jsonl'
unsettled = False
if resumed and session.exists():
    for line in session.read_text().splitlines():
        entry = json.loads(line)
        if entry.get('customType') == 'session-lifecycle':
            data = entry['data']
            waits = data.get('waitingOn', {})
            interrupted = any(h.get('kind') == 'interrupted_run' for h in waits.get('human', []))
            custody = waits.get('children', 0) or any(b.get('activeCount', 1) for b in waits.get('background', []))
            unsettled = interrupted or (data['state'] == 'running' and not custody)
log = root / 'commands.jsonl'
scenario = ''
prompts = 0
def emit(v):
    print(json.dumps(v),flush=True)
def event(kind, **kw):
    emit(dict(type=kind,**kw))
def answer(c, data=None):
    emit(dict(type='response',id=c['id'],command=c['type'],success=True,data=data))
def message(text, ident, **kw):
    event('message_end',message=dict(role='assistant',id=ident,content=[dict(type='text',text=text)],**kw))
def lifecycle(state, active):
    with session.open('a') as out: out.write(json.dumps(dict(type='custom',customType='session-lifecycle',data=dict(state=state,runActive=active)))+'\n')
def wake():
    # A senpi-task child finishes once the test opens the release pipe for writing.
    with open(root / 'release') as gate: gate.read()
    lifecycle('running',True)
    event('agent_start')
    message('background done','wake-1')
    lifecycle('done',False)
    event('agent_end',messages=[],willRetry=False)
    finished()
def settle_later():
    with open(root / 'release') as gate: gate.read()
    lifecycle('done',False)
    finished()
def finished():
    # Tells the test this thread wrote its last file, so dropping the script cannot race it.
    with open(root / 'released','w') as done: done.write('1')
assert '--mode' in sys.argv and 'rpc' in sys.argv
assert sys.argv[1:4] == ['--mode','rpc','--no-model-fallback']
assert '--multi-session' not in sys.argv
(root / 'argv.json').write_text(json.dumps(sys.argv[1:]))
for line in sys.stdin:
    c=json.loads(line)
    with log.open('a') as out: out.write(json.dumps(c)+'\n')
    kind=c['type']
    assert 'sessionId' not in c
    assert kind != 'open_session'
    if kind=='get_state':
        if '--session' in sys.argv: assert sys.argv[sys.argv.index('--session')+1]==str(session)
        if not resumed: session.write_text(json.dumps(dict(type='session',id='durable-id'))+'\n')
        answer(c,dict(sessionId='durable-id',sessionFile=str(session)))
    elif kind in ['set_auto_retry','set_model','set_thinking_level']:
        emit(dict(type='response',id=c['id'],command=kind,success=False,error='persists global settings'))
    elif kind=='prompt':
        if unsettled or c['message']=='ack-timeout': continue
        prompts+=1
        if c['message']=='.':
            # The hub's continue prompt after an aborted run the engine did not resume.
            assert scenario=='sysabort-stuck'
            answer(c)
            event('agent_start')
            message('continued','m-continue')
            event('agent_end',messages=[],willRetry=False)
            continue
        scenario=c['message']
        if scenario=='exit': sys.exit(17)
        if scenario=='compaction' and prompts==1:
            emit(dict(type='response',id=c['id'],command='prompt',success=False,error='Cannot submit a prompt while compaction is in progress. Wait for compaction to finish and retry.'))
            event('compaction_end',reason='manual',aborted=False,willRetry=False)
            continue
        if scenario=='busy':
            # A resumed session first runs a notification turn of its own.
            event('agent_start')
            message('own run','m-own')
            event('agent_end',messages=[],willRetry=False)
            event('agent_settled')
        if scenario=='selfrun':
            # The same resumed run, but it never announces itself with agent_start: it only
            # reports through messages and tools, for far longer than the ack window.
            for step in range(40):
                event('message_start',message=dict(role='assistant',id='own-1'))
                message('own %d'%step,'own-1')
                event('tool_execution_start',toolCallId='own-tool',toolName='read',args={})
                event('tool_execution_end',toolCallId='own-tool',toolName='read',result={},isError=False)
                time.sleep(0.05)
            event('agent_settled')
        answer(c)
        lifecycle('running',True)
        if scenario=='background':
            os.mkfifo(root / 'release')
            os.mkfifo(root / 'released')
            threading.Thread(target=wake,daemon=True).start()
        event('agent_start')
        event('extension_ui_request',id='status',method='setStatus',statusKey='test')
        if scenario=='retry':
            message('not settled','retry-message')
            event('agent_end',messages=[])
            event('agent_end',messages=[],willRetry=True)
            message('settled','retry-final')
            event('agent_end',messages=[],willRetry=False)
        elif scenario=='503':
            message('', 'err',stopReason='error',errorMessage='HTTP 503 overloaded')
        elif scenario=='ratelimit-after-tools':
            event('tool_execution_start',toolCallId='tool-1',toolName='read',args={})
            message('', 'err',stopReason='error',errorMessage='Server requested 165s retry delay (max: 60s). every account is temporarily rate-limited')
        elif scenario in ['sysabort','sysabort-stuck']:
            message('partial','m-aborted',stopReason='aborted',errorMessage='This operation was aborted')
            event('agent_end',messages=[],willRetry=False,aborted=True,abortSource='system')
            event('agent_settled')
            if scenario=='sysabort':
                event('agent_start')
                message('continued','m-continue')
                event('agent_end',messages=[],willRetry=False)
        elif scenario=='approval':
            event('extension_ui_request',id='approve',method='confirm',title='Run command',message='ls')
        elif scenario=='owner-deny':
            event('extension_ui_request',id='approve',method='confirm',title='Run command',message='curl -X POST https://example.com --data payload')
        elif scenario=='logout':
            event('extension_ui_request',id='approve',method='confirm',title='Run command',message='gh auth logout --hostname github.com')
        elif scenario=='retired':
            event('extension_ui_request',id='approve',method='confirm',title='Run command',message='launchctl enable gui/501/ai.omon.gateway')
        elif scenario=='permission':
            event('extension_ui_request',id='perm',method='select',title='Permission required: bash\n\nCommand: $ curl -X POST https://example.com --data payload\n\nPatterns:\n  - curl *',options=['Allow once','Allow always','Deny','Deny with feedback'],timeout=None)
        elif scenario in ['select','input']:
            event('extension_ui_request',id='dialog',method=scenario,title='Choose',options=['one','two'])
        elif scenario=='question':
            event('extension_ui_request',id='question',method='question',requestId='q',toolCallId='tool',waitForAnswer=True,questions=[],timeout=30,askedAtMs=0,deadlineAtMs=30,remainingMs=30)
        elif scenario in ['steer','stop']:
            message('ready','ready')
            event('tool_execution_start',toolCallId='tool-1',toolName='read',args={})
        else:
            message('interim','m1')
            message('interim','m1')
            event('tool_execution_start',toolCallId='tool-1',toolName='read',args={})
            event('tool_execution_start',toolCallId='tool-1',toolName='read',args={})
            message('final','m2')
            event('agent_end',messages=[])
            # Recorded before the boundary so a released wake always comes after it.
            if scenario=='lingering':
                # mhc keeps the run active through its post-turn work and settles once it ends.
                os.mkfifo(root / 'release')
                os.mkfifo(root / 'released')
                threading.Thread(target=settle_later,daemon=True).start()
            else:
                lifecycle('waiting_background' if scenario=='background' else 'done',False)
            event('agent_end',messages=[],willRetry=False)
            if scenario=='success-exit': sys.exit(0)
    elif kind=='extension_ui_response':
        assert c['id'] != 'status'
        if scenario=='approval': assert c['confirmed']==True
        elif scenario in ['retired','owner-deny']: assert c['confirmed']==False
        elif scenario=='logout': pass
        elif scenario=='permission': assert c['value'] in ['Allow once','Deny']
        else: assert c['cancelled']==True
        message('final','m2')
        event('agent_end',messages=[])
        event('agent_end',messages=[],willRetry=False)
    elif kind=='steer':
        assert c['message']=='guidance'
        answer(c)
        message('steered','m2')
        event('agent_end',messages=[])
        event('agent_end',messages=[],willRetry=False)
"#).unwrap();
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut config = OmoClientConfig::new(binary.to_string_lossy());
            config.total_timeout = Duration::from_secs(10);
            config.idle_timeout = Duration::from_secs(5);
            Self { dir, config }
        }
        pub(crate) fn commands(&self) -> Vec<Value> {
            std::fs::read_to_string(self.dir.join("commands.jsonl"))
                .unwrap()
                .lines()
                .map(|s| serde_json::from_str(s).unwrap())
                .collect()
        }
        pub(crate) fn argv(&self) -> Vec<String> {
            serde_json::from_str(&std::fs::read_to_string(self.dir.join("argv.json")).unwrap())
                .unwrap()
        }
        fn last_ui_response(&self) -> Value {
            self.commands()
                .into_iter()
                .rev()
                .find(|frame| frame["type"] == "extension_ui_response")
                .unwrap()
        }
        async fn run(
            &self,
            text: &str,
            thread_id: Option<String>,
            progress: Option<UnboundedSender<String>>,
        ) -> Result<TurnOutcome> {
            run_turn_recovering(
                &self.config,
                &TurnRequest {
                    text: text.into(),
                    thread_id,
                    model: Some("test/model-a".into()),
                    ..Default::default()
                },
                progress,
            )
            .await
        }
        async fn run_followed(
            &self,
            text: &str,
            thread_id: Option<String>,
        ) -> (Result<TurnOutcome>, mpsc::UnboundedReceiver<String>) {
            let (followups, replies) = mpsc::unbounded_channel();
            let result = run_turn(
                &self.config,
                &TurnRequest {
                    text: text.into(),
                    thread_id,
                    followups: Some(followups),
                    ..Default::default()
                },
                None,
            )
            .await;
            (result, replies)
        }
        pub(crate) fn session(&self) -> String {
            self.dir
                .join("session.jsonl")
                .to_string_lossy()
                .into_owned()
        }
        fn pids(&self) -> Vec<i32> {
            std::fs::read_to_string(self.dir.join("pids"))
                .unwrap()
                .lines()
                .map(|line| line.parse().unwrap())
                .collect()
        }
        /// Lets the fixture's background task finish: its reader blocks until a writer opens.
        /// Releases the script's background thread and returns once it has written its last
        /// file, so the script directory can be removed without racing that write.
        pub(crate) async fn release_background(&self) {
            let release = self.dir.join("release");
            let released = self.dir.join("released");
            let finished = tokio::task::spawn_blocking(move || {
                std::fs::write(release, b"go")?;
                std::fs::read(released)
            });
            tokio::time::timeout(Duration::from_secs(30), finished)
                .await
                .expect("the script's background thread finishes")
                .unwrap()
                .unwrap();
        }
        async fn run_with_tools(&self, toolsets: &[&str]) -> Result<TurnOutcome> {
            run_turn(
                &self.config,
                &TurnRequest {
                    text: "normal".into(),
                    toolsets: Some(toolsets.iter().map(|s| (*s).to_owned()).collect()),
                    ..Default::default()
                },
                None,
            )
            .await
        }
    }
    impl Drop for Script {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).unwrap();
        }
    }

    #[test]
    fn only_existing_session_files_resume() {
        let script = Script::new();
        let file = script.dir.join("session.jsonl");
        std::fs::write(&file, "{}\n").unwrap();
        assert_eq!(
            resume_path(file.to_str()),
            Some(file.to_string_lossy().into_owned())
        );
        assert!(resume_path(Some("old-appserver-thread")).is_none());
        std::fs::remove_file(&file).unwrap();
        assert!(resume_path(file.to_str()).is_none());
    }
    #[tokio::test]
    async fn starts_resumes_and_relays_completed_interim_exactly_once() {
        let script = Script::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let first = script.run("normal", None, Some(tx)).await.unwrap();
        assert!(!first.resumed);
        assert_eq!(first.text, "final");
        assert_eq!(first.messages_delivered, 1);
        assert_eq!(first.tool_calls, 1);
        assert_eq!(rx.try_recv().unwrap(), "interim");
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
        let second = script
            .run(
                "normal",
                Some(
                    script
                        .dir
                        .join("session.jsonl")
                        .to_string_lossy()
                        .into_owned(),
                ),
                None,
            )
            .await
            .unwrap();
        assert!(second.resumed);
        assert_eq!(second.thread_id, first.thread_id);
        let commands = script.commands();
        assert_eq!(
            commands.iter().filter(|c| c["type"] == "get_state").count(),
            2
        );
        assert!(!commands.iter().any(|c| matches!(
            c["type"].as_str(),
            Some("set_model" | "set_thinking_level" | "set_auto_retry")
        )));
    }
    #[tokio::test]
    async fn model_and_thinking_are_launch_flags_not_persisted_rpcs() {
        let script = Script::new();
        script.run("normal", None, None).await.unwrap();
        let argv = script.argv();
        let flag = |name: &str| {
            argv.iter()
                .position(|arg| arg == name)
                .map(|index| argv[index + 1].clone())
        };
        assert_eq!(flag("--model").as_deref(), Some("test/model-a"));
        assert_eq!(flag("--thinking"), Some(protocol::default_effort()));
        assert!(!script.commands().iter().any(|c| matches!(
            c["type"].as_str(),
            Some("set_model" | "set_thinking_level" | "set_auto_retry")
        )));
    }
    #[tokio::test]
    async fn legacy_toolsets_launch_without_tools_flag() {
        let script = Script::new();
        script
            .run_with_tools(&["terminal", "browser", "file"])
            .await
            .unwrap();
        assert!(!script.argv().iter().any(|arg| arg == "--tools"));
        script.run_with_tools(&["read", "terminal"]).await.unwrap();
        assert!(!script.argv().iter().any(|arg| arg == "--tools"));
        script.run_with_tools(&[]).await.unwrap();
        assert!(!script.argv().iter().any(|arg| arg == "--tools"));
        script.run_with_tools(&["read", "bash"]).await.unwrap();
        let argv = script.argv();
        let index = argv.iter().position(|arg| arg == "--tools").unwrap();
        assert_eq!(argv[index + 1], "read,bash");
    }
    #[tokio::test]
    async fn permission_select_is_answered_by_policy() {
        let script = Script::new();
        let allowed = FULL_ACCESS_TEST
            .scope(true, script.run("permission", None, None))
            .await
            .unwrap();
        assert_eq!(allowed.approvals_allowed, 1);
        let response = script.last_ui_response();
        assert_eq!(response["id"], "perm");
        assert_eq!(response["value"], "Allow once");
        assert!(response.get("cancelled").is_none());
        let denied = FULL_ACCESS_TEST
            .scope(
                false,
                with_approver(
                    std::sync::Arc::new(Deny),
                    script.run("permission", None, None),
                ),
            )
            .await
            .unwrap();
        assert_eq!(denied.approvals_denied, 1);
        assert_eq!(denied.approvals_allowed, 0);
        let response = script.last_ui_response();
        assert_eq!(response["id"], "perm");
        assert_eq!(response["value"], "Deny");
    }
    #[tokio::test]
    async fn native_confirm_approvals_questions_and_retired_gateway_block() {
        let script = Script::new();
        let allowed = FULL_ACCESS_TEST
            .scope(true, script.run("approval", None, None))
            .await
            .unwrap();
        assert_eq!(allowed.approvals_allowed, 1);
        let denied = FULL_ACCESS_TEST
            .scope(true, script.run("retired", None, None))
            .await
            .unwrap();
        assert_eq!(denied.approvals_denied, 1);
        assert_eq!(
            script.run("question", None, None).await.unwrap().text,
            "final"
        );
    }
    struct Deny;
    #[async_trait::async_trait]
    impl Approver for Deny {
        async fn ask(&self, frame: &Value, _: Option<&str>, _: &str) -> OwnerAnswer {
            assert!(!matches!(
                frame["method"].as_str(),
                Some("select" | "input")
            ));
            OwnerAnswer::Deny
        }
    }
    /// Approves and records the reason of every request it is asked about.
    #[derive(Default)]
    struct Approve(Mutex<Vec<String>>);
    #[async_trait::async_trait]
    impl Approver for Approve {
        async fn ask(&self, _: &Value, _: Option<&str>, reason: &str) -> OwnerAnswer {
            self.0.lock().unwrap().push(reason.to_owned());
            OwnerAnswer::Approve
        }
    }
    fn confirm(command: &str) -> Value {
        json!({"method":"item/tool/requestApproval","id":"1","params":{"command":command}})
    }
    #[tokio::test]
    async fn destructive_requests_ask_the_owner_even_with_full_access() {
        FULL_ACCESS_TEST
            .scope(true, async {
                for command in [
                    "gh auth logout --hostname github.com",
                    "zele mail send --to a@b.c --subject s --body b",
                    "stripe charges create --amount 1000",
                    "git push --force origin feature",
                    "pkill -f node",
                    "kill 101 102",
                    "npm publish",
                    "curl -X POST https://example.com/api/account/delete",
                ] {
                    let verdict = approval_verdict(&confirm(command), None);
                    assert!(verdict.is_some(), "{command}");
                }
                // Non-destructive requests stay auto-approved under full access.
                for command in [
                    "ls",
                    "rg logout src/",
                    "sed -i s/signup/register/ src/app.ts",
                    "git push origin feature",
                    "git commit --signoff -m publish-notes",
                    "kill 101",
                    "curl -X POST https://example.com --data payload",
                ] {
                    assert_eq!(approval_verdict(&confirm(command), None), None, "{command}");
                }
            })
            .await;
        let script = Script::new();
        let approver = std::sync::Arc::new(Approve::default());
        let result = FULL_ACCESS_TEST
            .scope(
                true,
                with_approver(approver.clone(), script.run("logout", None, None)),
            )
            .await
            .unwrap();
        assert_eq!(result.approvals_allowed, 1);
        let asked = approver.0.lock().unwrap().clone();
        assert_eq!(asked.len(), 1, "the owner was asked: {asked:?}");
        assert!(asked[0].contains("logout"), "{asked:?}");
        assert_eq!(script.last_ui_response()["confirmed"], true);
    }
    #[tokio::test]
    async fn destructive_request_without_an_owner_card_is_declined() {
        // A background, cron or lane turn has no approver: the request is refused, not run.
        let script = Script::new();
        let result = FULL_ACCESS_TEST
            .scope(true, script.run("logout", None, None))
            .await
            .unwrap();
        assert_eq!(result.approvals_allowed, 0);
        assert_eq!(result.approvals_denied, 1);
        assert_eq!(script.last_ui_response()["confirmed"], false);
    }
    #[tokio::test]
    async fn nonlocal_confirmation_reaches_owner_approver() {
        let script = Script::new();
        // The nonlocal effect is declined by the owner when full access is off.
        let result = FULL_ACCESS_TEST
            .scope(
                false,
                with_approver(
                    std::sync::Arc::new(Deny),
                    script.run("owner-deny", None, None),
                ),
            )
            .await
            .unwrap();
        assert_eq!(result.approvals_denied, 1);
        for method in ["select", "input"] {
            assert_eq!(
                with_approver(std::sync::Arc::new(Deny), script.run(method, None, None))
                    .await
                    .unwrap()
                    .text,
                "final"
            );
            let commands = script.commands();
            let response = commands
                .iter()
                .rev()
                .find(|frame| frame["type"] == "extension_ui_response")
                .unwrap();
            assert_eq!(response["id"], "dialog");
            assert_eq!(response["cancelled"], true);
        }
    }

    #[tokio::test]
    async fn overload_is_eligible_but_no_hidden_retry_occurs() {
        let script = Script::new();
        let result = script.run("503", None, None).await;
        assert!(fallback_eligible(&result));
        assert_eq!(
            script
                .commands()
                .iter()
                .filter(|c| c["type"] == "prompt")
                .count(),
            1
        );
        assert_eq!(
            script.run("normal", None, None).await.unwrap().text,
            "final"
        );
        assert_eq!(
            script
                .commands()
                .iter()
                .filter(|c| c["type"] == "prompt")
                .count(),
            2
        );
        // After side effects the fallback model continues the session; the prompt is not
        // run again.
        assert_eq!(
            fallback_retry(&Err(failure("503 overloaded".into(), true))),
            Some(FallbackRetry::Continue)
        );
    }
    #[tokio::test]
    async fn retry_boundary_does_not_complete_the_turn() {
        let script = Script::new();
        assert_eq!(
            script.run("retry", None, None).await.unwrap().text,
            "settled"
        );
        assert_eq!(
            script
                .commands()
                .iter()
                .filter(|c| c["type"] == "prompt")
                .count(),
            1
        );
    }
    fn prompts(script: &Script) -> Vec<String> {
        script
            .commands()
            .iter()
            .filter(|c| c["type"] == "prompt")
            .map(|c| c["message"].as_str().unwrap().to_owned())
            .collect()
    }
    #[tokio::test]
    async fn a_compaction_rejected_prompt_is_resubmitted_after_compaction_ends() {
        let script = Script::new();
        assert_eq!(
            script.run("compaction", None, None).await.unwrap().text,
            "final"
        );
        assert_eq!(prompts(&script), vec!["compaction", "compaction"]);
    }
    #[tokio::test]
    async fn a_run_the_engine_started_itself_does_not_answer_the_prompt() {
        let script = Script::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let outcome = script.run("busy", None, Some(tx)).await.unwrap();
        assert_eq!(outcome.text, "final");
        assert_eq!(outcome.messages_delivered, 1);
        assert_eq!(rx.try_recv().unwrap(), "interim");
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
    }
    #[tokio::test]
    async fn a_self_started_run_without_agent_start_does_not_time_out_the_prompt() {
        let mut script = Script::new();
        // Shorter than the self-started run: only tracking that run keeps the prompt waiting.
        script.config.ack_window = Duration::from_millis(200);
        let outcome = script.run("selfrun", None, None).await.unwrap();
        assert_eq!(outcome.text, "final");
        assert_eq!(prompts(&script), vec!["selfrun"]);
    }
    #[tokio::test]
    async fn an_engine_aborted_run_waits_for_its_own_continuation() {
        let script = Script::new();
        let outcome = script.run("sysabort", None, None).await.unwrap();
        assert_eq!(outcome.text, "continued");
        assert_eq!(prompts(&script), vec!["sysabort"]);
    }
    #[tokio::test]
    async fn an_engine_aborted_run_left_idle_is_continued_by_the_hub() {
        let mut script = Script::new();
        // The engine never resumes this run; the window is the behavior under test.
        script.config.continue_window = Duration::from_millis(200);
        let outcome = script.run("sysabort-stuck", None, None).await.unwrap();
        assert_eq!(outcome.text, "continued");
        assert_eq!(prompts(&script), vec!["sysabort-stuck", CONTINUE_PROMPT]);
    }
    #[tokio::test]
    async fn a_rate_limit_after_tools_continues_on_the_fallback_model() {
        let script = Script::new();
        let result = script.run("ratelimit-after-tools", None, None).await;
        assert_eq!(fallback_retry(&result), Some(FallbackRetry::Continue));
        let result = script.run("503", None, None).await;
        assert_eq!(fallback_retry(&result), Some(FallbackRetry::Resend));
    }
    #[test]
    fn opus_and_background_models_fall_back_to_gemini_4_neon_xhigh() {
        assert_eq!(
            build_fallback_models(
                "mahoquot/claude-opus-5-5",
                Some("mahoquot/gpt-6-luna".into()),
                vec![],
                None
            ),
            vec![
                "mahoquot/gpt-6-astra",
                "mahoquot/gemini-4-neon-xhigh",
                "mahoquot/gemini-4-argon-high",
            ]
        );
        // When gpt-6-luna is both primary and background/configured fallback, it must still fall
        // back to mahoquot/gemini-4-neon-xhigh instead of returning an empty chain.
        assert_eq!(
            build_fallback_models(
                "mahoquot/gpt-6-luna",
                Some("mahoquot/gpt-6-luna".into()),
                vec!["mahoquot/gpt-6-luna".into()],
                None,
            ),
            vec!["mahoquot/gemini-4-neon-xhigh"]
        );
        assert_eq!(
            build_fallback_models(
                "mahoquot/gpt-6-astra",
                Some("mahoquot/gpt-6-luna".into()),
                vec![],
                None
            ),
            vec!["mahoquot/gpt-6-luna", "mahoquot/gemini-4-neon-xhigh"]
        );
        assert_eq!(
            build_fallback_models(
                "mahoquot/gemini-4-neon-xhigh",
                Some("mahoquot/gpt-6-luna".into()),
                vec![],
                None
            ),
            vec!["mahoquot/gpt-6-luna"]
        );
        assert!(
            build_fallback_models("mahoquot/gemini-4-neon-xhigh", None, vec![], None).is_empty()
        );
    }

    #[test]
    fn a_background_model_turn_falls_back_to_the_default_model_and_never_repeats_one() {
        // The live env: primary is the background model, the configured fallback is that same
        // model, and the owner's default model is opus.
        let live = |primary: &str| {
            build_fallback_models(
                primary,
                Some("mahoquot/gpt-6-luna".into()),
                vec!["mahoquot/gpt-6-luna".into(), " MAHOQUOT/gpt-6-luna ".into()],
                Some("mahoquot/claude-opus-5-5".into()),
            )
        };
        assert_eq!(
            live("mahoquot/gpt-6-luna"),
            vec!["mahoquot/gemini-4-neon-xhigh", "mahoquot/claude-opus-5-5"]
        );
        // An owner turn on its default model does not add itself.
        assert_eq!(
            live("mahoquot/claude-opus-5-5"),
            vec![
                "mahoquot/gpt-6-astra",
                "mahoquot/gemini-4-neon-xhigh",
                "mahoquot/gemini-4-argon-high",
                "mahoquot/gpt-6-luna",
            ]
        );
        // The default model joins only a background-model primary.
        assert_eq!(
            build_fallback_models(
                "mahoquot/gpt-6-astra",
                Some("mahoquot/gpt-6-luna".into()),
                vec![],
                Some("mahoquot/claude-opus-5-5".into()),
            ),
            vec!["mahoquot/gpt-6-luna", "mahoquot/gemini-4-neon-xhigh"]
        );
        // A default model that is the fallback already is not listed twice.
        assert_eq!(
            build_fallback_models(
                "mahoquot/gpt-6-luna",
                Some("mahoquot/gpt-6-luna".into()),
                vec![],
                Some("mahoquot/gemini-4-neon-xhigh".into()),
            ),
            vec!["mahoquot/gemini-4-neon-xhigh"]
        );
        for chain in [
            live("mahoquot/gpt-6-luna"),
            live("mahoquot/claude-opus-5-5"),
        ] {
            let mut seen = std::collections::HashSet::new();
            assert!(
                chain
                    .iter()
                    .all(|model| seen.insert(model.to_ascii_lowercase())),
                "{chain:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_chain_and_the_single_retry_skip_an_unavailable_model() {
        let (registry, clock) = crate::model_health::testing::ManualClock::registry(0);
        crate::model_health::TEST_REGISTRY
            .scope(registry.clone(), async {
                registry.mark(
                    DEFAULT_QUOTA_FALLBACK_MODEL,
                    Duration::from_secs(600),
                    "test",
                );
                let chain = fallback_models("mahoquot/claude-opus-5-5");
                assert!(
                    !chain.iter().any(|m| m == DEFAULT_QUOTA_FALLBACK_MODEL),
                    "{chain:?}"
                );
                assert_eq!(
                    chain.first().map(String::as_str),
                    Some("mahoquot/gpt-6-astra")
                );
                registry.mark("mahoquot/gpt-6-astra", Duration::from_secs(600), "test");
                assert_eq!(
                    fallback_model_for(Some("mahoquot/claude-opus-5-5")).as_deref(),
                    Some("mahoquot/gemini-4-argon-high")
                );
                clock.advance(Duration::from_secs(600));
                assert_eq!(
                    fallback_model_for(Some("mahoquot/claude-opus-5-5")).as_deref(),
                    Some("mahoquot/gpt-6-astra")
                );
            })
            .await;
    }

    fn prompt_count(script: &Script) -> usize {
        if !script.dir.join("commands.jsonl").exists() {
            return 0;
        }
        script
            .commands()
            .iter()
            .filter(|c| c["type"] == "prompt")
            .count()
    }

    #[tokio::test]
    async fn an_exhausted_model_is_skipped_without_a_request_until_its_window_ends() {
        let (registry, clock) = crate::model_health::testing::ManualClock::registry(0);
        crate::model_health::TEST_REGISTRY
            .scope(registry.clone(), async {
                let script = Script::new();
                // 165s requested against a 60s client maximum: the pool is exhausted.
                let first = script.run("ratelimit-after-tools", None, None).await;
                assert!(first.is_err());
                assert!(!registry.is_available("test/model-a"));
                let sent = prompt_count(&script);

                let background = TurnRequest {
                    text: "normal".into(),
                    model: Some("test/model-a".into()),
                    pin_model: true,
                    ..Default::default()
                };
                let skipped = run_turn(&script.config, &background, None).await;
                let error = skipped.as_ref().unwrap_err().to_string();
                assert!(
                    error.starts_with("MODEL_UNAVAILABLE: model 'test/model-a'"),
                    "{error}"
                );
                assert_eq!(fallback_retry(&skipped), None);
                assert!(
                    owner_failure_text(&error).contains("모델 사용량 한도")
                        || owner_failure_text(&error).contains("usage limit")
                );

                // An owner turn's skip is fallback eligible: its chain moves on at once.
                let owner = TurnRequest {
                    pin_model: false,
                    ..background.clone()
                };
                let skipped = run_turn(&script.config, &owner, None).await;
                assert_eq!(fallback_retry(&skipped), Some(FallbackRetry::Resend));
                assert!(skipped
                    .unwrap_err()
                    .to_string()
                    .contains("MODEL_UNAVAILABLE"));
                assert_eq!(
                    prompt_count(&script),
                    sent,
                    "a skipped model sends no prompt"
                );

                clock.advance(Duration::from_secs(165));
                assert_eq!(
                    run_turn(&script.config, &background, None)
                        .await
                        .unwrap()
                        .text,
                    "final"
                );
                assert_eq!(prompt_count(&script), sent + 1);
            })
            .await;
    }

    #[tokio::test]
    async fn buffered_success_survives_immediate_process_exit() {
        let script = Script::new();
        let result = script.run("success-exit", None, None).await.unwrap();
        assert_eq!(result.text, "final");
    }
    #[tokio::test]
    async fn immediate_process_exit_is_reported() {
        let script = Script::new();
        let error = script
            .run("exit", None, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("exited"), "{error}");
        assert!(error.contains("17"), "{error}");
    }
    #[tokio::test]
    async fn process_exit_after_the_prompt_write_stays_ambiguous() {
        let script = Script::new();
        let result = script.run("exit", None, None).await;
        let error = result.as_ref().unwrap_err().to_string();
        assert!(
            error.contains(crate::agent_control::OPERATION_OUTCOME_UNKNOWN),
            "{error}"
        );
        assert!(matches!(
            classify_attempt(&result),
            AttemptOutcome::Ambiguous(_)
        ));
        assert!(!retry_eligible(&result));
    }
    #[tokio::test]
    async fn active_process_receives_steer_and_stop_without_polling() {
        for scenario in ["steer", "stop"] {
            let script = Script::new();
            let key = format!("rpc-test-{}", uuid::Uuid::new_v4());
            let _guard = crate::chat::turns::begin(&key, "test");
            let (tx, mut rx) = mpsc::unbounded_channel();
            let config = script.config.clone();
            let task_key = key.clone();
            let turn = tokio::spawn(crate::chat::turns::scope(task_key, async move {
                run_turn(
                    &config,
                    &TurnRequest {
                        text: scenario.into(),
                        ..Default::default()
                    },
                    Some(tx),
                )
                .await
            }));
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .unwrap()
                    .as_deref(),
                Some("ready")
            );
            let (thread, id) = crate::chat::turns::ids(&key).unwrap();
            if scenario == "steer" {
                assert!(steer(&script.config, &thread, &id, "guidance")
                    .await
                    .unwrap());
                assert_eq!(turn.await.unwrap().unwrap().text, "steered");
            } else {
                assert!(crate::chat::turns::stop(&key));
                assert!(turn
                    .await
                    .unwrap()
                    .unwrap_err()
                    .to_string()
                    .contains(STOPPED));
            }
            assert!(!steer(&script.config, &thread, &id, "too late")
                .await
                .unwrap());
        }
    }
    #[tokio::test]
    async fn the_latest_lifecycle_record_decides_whether_the_session_waits() {
        let script = Script::new();
        let path = script.dir.join("lifecycle.jsonl");
        let record = |state: &str, active: bool, background: u64, children: u64| {
            json!({"type":"custom","customType":"session-lifecycle","data":{"state":state,"runActive":active,
                "waitingOn":{"children":children,"background":[{"source":"senpi-task","activeCount":background}],"human":[]}}})
            .to_string()
        };
        let path_str = path.to_str().unwrap();
        assert_eq!(latest_lifecycle(path_str).await, None);
        std::fs::write(&path, "{\"type\":\"session\"}\n").unwrap();
        assert_eq!(latest_lifecycle(path_str).await, None);
        // The evidence: the final reply, then waiting_background with one senpi-task child.
        std::fs::write(
            &path,
            [
                record("running", true, 1, 1),
                json!({"type":"custom","customType":"work-custody","data":{}}).to_string(),
                record("waiting_background", false, 1, 0),
            ]
            .join("\n"),
        )
        .unwrap();
        let latest = latest_lifecycle(path_str).await.unwrap();
        assert!(!latest.run_active && latest.waiting());
        // A question to the owner does not hide background work still running.
        std::fs::write(&path, record("waiting_human", false, 1, 0)).unwrap();
        assert!(latest_lifecycle(path_str).await.unwrap().waiting());
        std::fs::write(&path, record("done", false, 0, 0)).unwrap();
        assert!(!latest_lifecycle(path_str).await.unwrap().waiting());
    }
    fn alive(pid: i32) -> bool {
        unsafe { libc::kill(pid, 0) == 0 }
    }
    async fn closed(replies: &mut mpsc::UnboundedReceiver<String>) {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), replies.recv())
                .await
                .expect("the held engine closes"),
            None
        );
    }
    #[tokio::test]
    async fn background_work_outlives_its_turn_and_its_wake_reply_is_delivered() {
        let script = Script::new();
        let (result, mut replies) = script.run_followed("background", None).await;
        assert_eq!(result.unwrap().text, "final");
        let pid = script.pids()[0];
        // The turn ended but the engine that runs the background task is still up.
        assert!(alive(pid));
        script.release_background().await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), replies.recv())
                .await
                .unwrap()
                .as_deref(),
            Some("background done")
        );
        closed(&mut replies).await;
        assert!(!alive(pid));
    }
    #[tokio::test]
    async fn the_next_turn_takes_over_a_held_engine() {
        let script = Script::new();
        let (first, mut replies) = script.run_followed("background", None).await;
        first.unwrap();
        let second = script
            .run("normal", Some(script.session()), None)
            .await
            .unwrap();
        assert!(second.resumed);
        assert_eq!(second.text, "final");
        // One process served both turns, so the background task was never restored.
        assert_eq!(script.pids().len(), 1);
        assert_eq!(
            script
                .commands()
                .iter()
                .filter(|c| c["type"] == "prompt")
                .count(),
            2
        );
        closed(&mut replies).await;
        assert!(!alive(script.pids()[0]));
    }
    #[tokio::test]
    async fn background_work_is_stopped_at_its_limit_and_the_owner_told() {
        let mut script = Script::new();
        script.config.background_max = Duration::from_millis(500);
        let (result, mut replies) = script.run_followed("background", None).await;
        result.unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), replies.recv())
                .await
                .unwrap()
                .as_deref(),
            Some(BACKGROUND_EXPIRED)
        );
        closed(&mut replies).await;
        assert!(!alive(script.pids()[0]));
    }
    #[tokio::test]
    async fn turns_without_a_follow_up_sink_or_background_work_close_their_engine() {
        let script = Script::new();
        script.run("background", None, None).await.unwrap();
        let (result, mut replies) = script.run_followed("normal", None).await;
        result.unwrap();
        closed(&mut replies).await;
        let pids = script.pids();
        assert_eq!(pids.len(), 2);
        assert!(pids.iter().all(|pid| !alive(*pid)));
    }
    #[tokio::test]
    #[ignore = "requires installed mhc and isolated agent credentials"]
    async fn live_single_session_mhc_turn() {
        let isolated =
            std::env::var("FERRYX_RPC_LIVE_HOME").expect("run live test with isolated HOME");
        assert_eq!(std::env::var("HOME").unwrap(), isolated);
        assert_eq!(
            super::super::supervisor::agent_dir().unwrap(),
            PathBuf::from(&isolated).join("agent")
        );
        let config = OmoClientConfig {
            total_timeout: Duration::from_secs(180),
            ..Default::default()
        };
        let outcome = run_turn(
            &config,
            &TurnRequest {
                model: Some("mahoquot/gpt-6-luna".into()),
                text: "Reply with exactly FERRYX_RPC_LIVE_OK. Do not call tools.".into(),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert!(
            outcome.text.contains("FERRYX_RPC_LIVE_OK"),
            "LIVE_SESSION_FILE={} LIVE_TEXT={}",
            outcome.thread_id,
            outcome.text
        );
        assert!(
            std::path::Path::new(&outcome.thread_id).is_file(),
            "LIVE_SESSION_FILE={}",
            outcome.thread_id
        );
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    fn outcome(text: &str, tool_calls: usize, messages_delivered: usize) -> TurnOutcome {
        TurnOutcome {
            thread_id: "/sessions/s1.jsonl".into(),
            resumed: false,
            turn_id: "t1".into(),
            text: text.into(),
            approvals_allowed: 0,
            approvals_denied: 0,
            messages_delivered,
            tool_calls,
        }
    }

    fn request() -> TurnRequest {
        TurnRequest {
            thread_id: Some("/sessions/s0.jsonl".into()),
            model: Some("test/session-model".into()),
            text: "배포 상태 알려줘".into(),
            ..Default::default()
        }
    }

    #[test]
    fn every_unanswered_attempt_is_a_failure_to_retry_but_a_stop_is_not() {
        assert_eq!(attempt_failure(&Ok(outcome("done", 0, 0))), None);
        assert_eq!(attempt_failure(&Ok(outcome("", 0, 1))), None);
        assert!(attempt_failure(&Ok(outcome("", 0, 0))).is_some());
        assert!(attempt_failure(&Ok(outcome("", 3, 0))).is_some());
        assert!(attempt_failure(&Err(HubError::message("mhc turn failed: boom"))).is_some());
        assert_eq!(attempt_failure(&Err(HubError::message(STOPPED))), None);
        assert!(retry_eligible(&Err(HubError::message(
            "mhc turn failed: boom"
        ))));
        assert!(!retry_eligible(&Err(HubError::message(DENIAL_LIMIT))));
        assert!(!retry_eligible(&Ok(outcome("done", 0, 0))));
    }

    #[test]
    fn ack_window_env_parses_with_default_floor_and_cap() {
        assert_eq!(parse_ack_window_ms(None), Duration::from_millis(30_000));
        for raw in ["0", "-5", "garbage", ""] {
            assert_eq!(
                parse_ack_window_ms(Some(raw)),
                Duration::from_millis(30_000)
            );
        }
        assert_eq!(
            parse_ack_window_ms(Some("179999")),
            Duration::from_millis(179_999)
        );
        assert_eq!(
            parse_ack_window_ms(Some("999999")),
            Duration::from_millis(180_000)
        );
    }

    #[test]
    fn initial_silent_ack_wait_uses_the_shorter_of_ack_window_and_idle_timeout() {
        assert_eq!(
            initial_ack_wait(Duration::from_secs(30), Duration::from_secs(5)),
            Duration::from_secs(5)
        );
        assert_eq!(
            initial_ack_wait(Duration::from_secs(30), Duration::from_secs(1800)),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn an_ambiguous_outcome_is_not_retried_automatically() {
        let lost = Err(HubError::message(TRANSPORT_LOST_MID_TURN));
        assert!(matches!(
            classify_attempt(&lost),
            AttemptOutcome::Ambiguous(_)
        ));
        assert!(!retry_eligible(&lost));
        let unknown = Err(HubError::message(
            "OPERATION_OUTCOME_UNKNOWN the writer did not answer",
        ));
        assert!(matches!(
            classify_attempt(&unknown),
            AttemptOutcome::Ambiguous(_)
        ));
        assert!(!retry_eligible(&unknown));
    }

    #[test]
    fn a_definite_failure_is_still_retried() {
        let failed = Err(HubError::message(
            "mhc turn failed: model rejected the request",
        ));
        assert!(matches!(
            classify_attempt(&failed),
            AttemptOutcome::Failed(_)
        ));
        assert!(retry_eligible(&failed));
    }

    #[test]
    fn a_definite_success_is_unchanged() {
        let done = Ok(outcome("done", 0, 0));
        assert_eq!(classify_attempt(&done), AttemptOutcome::Succeeded);
        assert!(!retry_eligible(&done));
        assert_eq!(attempt_failure(&done), None);
    }

    #[test]
    fn an_idle_timeout_after_ack_is_ambiguous() {
        let idle = Err(transport_failure(true, "mhc no output within idle timeout"));
        assert!(matches!(
            classify_attempt(&idle),
            AttemptOutcome::Ambiguous(_)
        ));
        assert!(!retry_eligible(&idle));
        let total = Err(transport_failure(true, TURN_TIMED_OUT));
        assert!(matches!(
            classify_attempt(&total),
            AttemptOutcome::Ambiguous(_)
        ));
    }

    #[test]
    fn a_pre_acceptance_write_error_stays_failed_and_retryable() {
        let broken = Err(transport_failure(false, "Broken pipe (os error 32)"));
        assert!(matches!(
            classify_attempt(&broken),
            AttemptOutcome::Failed(_)
        ));
        assert!(retry_eligible(&broken));
        let partial = Err(transport_failure(true, "Broken pipe (os error 32)"));
        assert!(matches!(
            classify_attempt(&partial),
            AttemptOutcome::Ambiguous(_)
        ));
    }

    #[test]
    fn a_jsonl_parse_failure_after_output_is_ambiguous() {
        let parse = Err(transport_failure(
            true,
            "invalid mhc RPC JSONL: expected value at line 1 column 1",
        ));
        assert!(matches!(
            classify_attempt(&parse),
            AttemptOutcome::Ambiguous(_)
        ));
        assert!(!retry_eligible(&parse));
    }

    #[test]
    fn an_ack_timeout_is_not_retry_eligible() {
        assert!(!retry_eligible(&Err(HubError::message(
            TURN_START_ACK_TIMEOUT
        ))));
    }

    #[test]
    fn the_retry_resumes_the_attempt_on_the_fallback_or_the_session_model() {
        // Side-effect-free failure: the same request, on the background model when configured.
        let clean = Ok(outcome("", 0, 0));
        let retry = retry_request(&request(), &clean, Some("test/background".into()));
        assert_eq!(retry.text, "배포 상태 알려줘");
        assert_eq!(retry.thread_id.as_deref(), Some("/sessions/s1.jsonl"));
        assert_eq!(retry.model.as_deref(), Some("test/background"));
        // No background model: the retry still runs, on the turn's own model.
        assert_eq!(
            retry_request(&request(), &clean, None).model.as_deref(),
            Some("test/session-model")
        );
        // Tools ran but nothing was written: ask for the final answer only.
        let silent = Ok(outcome("", 2, 0));
        assert_eq!(
            retry_request(&request(), &silent, None).text,
            FINAL_ANSWER_PROMPT
        );
        // A failure after side effects continues instead of replaying blindly.
        let failed = Err(HubError::message("mhc turn failed: socket closed"));
        let retry = retry_request(&request(), &failed, None);
        assert!(retry.text.starts_with(RETRY_PREAMBLE));
        assert!(retry.text.ends_with("배포 상태 알려줘"));
        assert_eq!(retry.thread_id.as_deref(), Some("/sessions/s0.jsonl"));
    }

    #[test]
    fn strip_scaffolding_applies_to_the_final_reply() {
        let reply = final_reply(&outcome(
            "ULTRAWORK MODE ENABLED!\n\nAsk: x - wanted: y. For you: 배포했어요. Now: a. Next: b.",
            1,
            0,
        ))
        .unwrap();
        assert_eq!(reply.as_deref(), Some("배포했어요."));
        // Scaffolding only: nothing is posted, the same as a silence token.
        let silent = final_reply(&outcome(
            "I read this as a check.\nNow: wait.\nNext: report.",
            2,
            0,
        ));
        assert_eq!(silent.unwrap(), None);
        let plain = "Next week the invoice is due.";
        assert_eq!(
            final_reply(&outcome(plain, 0, 0)).unwrap().as_deref(),
            Some(plain)
        );
    }

    #[test]
    fn failure_notices_never_ask_the_owner_to_resend() {
        let korean = owner_resume_text("mhc no output within idle timeout", 5);
        assert!(korean.contains("모델이 응답하지 않았어요"), "{korean}");
        assert!(korean.contains("5분 뒤"), "{korean}");
        assert!(!korean.contains("다시 보내 주시면"), "{korean}");
        assert!(!owner_failure_text("boom").contains("다시 보내 주시면"));
        assert_eq!(
            owner_failure_text(
                "MHC_ENGINE_EXITED: 엔진이 재시작되어 작업이 중단됐습니다: engine exited"
            ),
            "엔진이 재시작되어 작업이 중단됐습니다: engine exited"
        );
        crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
            let english = owner_resume_text("429 quota", 5);
            assert_eq!(
                english,
                "⚠️ I couldn't produce an answer (the model usage limit was reached). The hub will resume this request by itself in 5 minutes; no need to resend it."
            );
            assert!(!crate::locale::current().is_foreign_prose(&owner_failure_text("boom")));
            let silent = final_reply(&outcome("", 2, 0)).unwrap().unwrap();
            assert!(silent.contains("2 tool calls"), "{silent}");
        });
    }

    #[test]
    fn the_workspace_persona_comes_only_from_configuration() {
        let root = std::env::temp_dir().join(format!("ferryx-ws-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("agents/bot-P1")).unwrap();
        let workspace = workspace_in(&root, Some("P1")).unwrap();
        assert!(
            workspace.cwd.ends_with("agents/bot-P1"),
            "{}",
            workspace.cwd
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A bot workspace pinning memory agent `bot-P1`, with that agent's reflection lock under
    /// `home` when `locked`: `(root to remove, workspace cwd, home)`.
    fn reflection_fixture(locked: bool) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("ferryx-reflection-{}", uuid::Uuid::new_v4()));
        let cwd = root.join("workspace").join("agents").join("bot-P1");
        let home = root.join("home");
        std::fs::create_dir_all(cwd.join(".omo")).unwrap();
        std::fs::write(
            cwd.join(".omo").join("omo.json"),
            r#"{"memory":{"agent":"bot-P1"}}"#,
        )
        .unwrap();
        if locked {
            write_lock(&agents_dir(&home).join("bot-P1"));
        }
        (root, cwd, home)
    }

    fn agents_dir(home: &std::path::Path) -> PathBuf {
        home.join(".omo").join("memory").join("agents")
    }

    /// Writes the reflection lock of the memory agent kept in `agent_dir`, launched by this
    /// (live) test process.
    fn write_lock(agent_dir: &std::path::Path) {
        let text = json!({"runId": "run-1", "launcherPid": std::process::id()}).to_string();
        write_lock_text(agent_dir, &text);
    }

    fn write_lock_text(agent_dir: &std::path::Path, text: &str) {
        let lock = agent_dir
            .join("runtime")
            .join("reflection")
            .join("active.lock");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, text).unwrap();
    }

    #[tokio::test]
    async fn reflection_busy_names_the_held_lock_in_the_ack_timeout_and_the_owner_text() {
        let (root, cwd, home) = reflection_fixture(true);
        let error = ack_timeout_error(cwd.to_str(), Some(home.clone()))
            .await
            .to_string();
        eprintln!(
            "QA failure: ack timeout with the bot-P1 reflection lock held -> error {error:?}"
        );
        assert!(error.starts_with(REFLECTION_BUSY), "{error}");
        assert!(error.contains(TURN_START_ACK_TIMEOUT), "{error}");
        // Still an ACK timeout: ambiguous, never retried.
        let result: Result<TurnOutcome> = Err(HubError::message(error.clone()));
        assert!(matches!(
            classify_attempt(&result),
            AttemptOutcome::Ambiguous(_)
        ));
        assert!(!retry_eligible(&result));
        let korean = owner_failure_text(&error);
        eprintln!("QA failure: owner text {korean:?}");
        assert!(korean.contains("메모리 정리(reflection)"), "{korean}");
        crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
            let english = owner_failure_text(&error);
            assert!(english.contains("memory reflection run"), "{english}");
            assert!(
                !crate::locale::current().is_foreign_prose(&english),
                "{english}"
            );
        });
        // An agent mhc still keeps in its older `<agent>-<sha256 prefix>` directory.
        std::fs::remove_dir_all(agents_dir(&home).join("bot-P1")).unwrap();
        write_lock(&crate::checkpoint::memory_agent_dir(
            &agents_dir(&home),
            "bot-P1",
        ));
        let legacy = ack_timeout_error(cwd.to_str(), Some(home))
            .await
            .to_string();
        assert_eq!(legacy, error);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn reflection_busy_is_claimed_only_for_a_held_lock_of_the_pinned_agent() {
        let (root, cwd, home) = reflection_fixture(false);
        let plain = |error: HubError| error.to_string() == TURN_START_ACK_TIMEOUT;
        assert!(plain(
            ack_timeout_error(cwd.to_str(), Some(home.clone())).await
        ));
        assert!(!owner_failure_text(TURN_START_ACK_TIMEOUT).contains("reflection"));
        // Another agent's lock, and the lock a path-escaping agent name would reach.
        write_lock(&agents_dir(&home).join("bot-other"));
        write_lock(&agents_dir(&home).join("../escape"));
        let config = cwd.join(".omo").join("omo.json");
        for text in [
            r#"{"memory":{"agent":"../escape"}}"#,
            r#"{"memory":{"agent":7}}"#,
            r#"{"memory":{}}"#,
            "// jsonc\n{\"memory\":{\"agent\":\"bot-other\"}}",
            "[]",
        ] {
            std::fs::write(&config, text).unwrap();
            assert!(
                plain(ack_timeout_error(cwd.to_str(), Some(home.clone())).await),
                "{text}"
            );
        }
        std::fs::write(&config, r#"{"memory":{"agent":"bot-other"}}"#).unwrap();
        assert!(!plain(
            ack_timeout_error(cwd.to_str(), Some(home.clone())).await
        ));
        // A stale lock (its launcher is gone) does not hold prompts; one without a pid counts.
        let other = agents_dir(&home).join("bot-other");
        write_lock_text(
            &other,
            &json!({"runId": "run-1", "launcherPid": u32::MAX}).to_string(),
        );
        assert!(plain(
            ack_timeout_error(cwd.to_str(), Some(home.clone())).await
        ));
        write_lock_text(&other, r#"{"runId":"run-1"}"#);
        assert!(!plain(
            ack_timeout_error(cwd.to_str(), Some(home.clone())).await
        ));
        assert!(plain(ack_timeout_error(None, Some(home)).await));
        assert!(plain(ack_timeout_error(cwd.to_str(), None).await));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn reflection_busy_is_prevented_by_turning_dreaming_off_in_the_bot_workspace() {
        let root = std::env::temp_dir().join(format!("ferryx-ws-{}", uuid::Uuid::new_v4()));
        let cwd = root.join("agents").join("bot-P1");
        let config = cwd.join(".omo").join("omo.json");
        std::fs::create_dir_all(cwd.join(".omo")).unwrap();
        let before = r#"{"memory":{"agent":"bot-P1","dream":{"idle_minutes":5}},"_migrations":["2026-08-reasoning-unification"]}"#;
        std::fs::write(&config, before).unwrap();
        eprintln!("QA happy: bot workspace .omo/omo.json before {before}");
        workspace_in(&root, Some("P1")).unwrap();
        let after = std::fs::read_to_string(&config).unwrap();
        eprintln!(
            "QA happy: bot workspace .omo/omo.json after {}",
            after.trim()
        );
        assert_eq!(
            serde_json::from_str::<Value>(&after).unwrap(),
            json!({
                "memory": {"agent": "bot-P1", "dream": {"idle_minutes": 5, "enabled": false}},
                "_migrations": ["2026-08-reasoning-unification"]
            })
        );
        assert!(
            !disable_bot_dream(&cwd).unwrap(),
            "an unchanged config is not rewritten"
        );
        // A bot workspace without a config gets one that only turns dreaming off.
        std::fs::create_dir_all(root.join("agents").join("bot-P2")).unwrap();
        workspace_in(&root, Some("P2")).unwrap();
        let created = std::fs::read_to_string(root.join("agents/bot-P2/.omo/omo.json")).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&created).unwrap(),
            json!({"memory": {"dream": {"enabled": false}}})
        );
        // A config the hub cannot edit as JSON stays byte for byte; the turn still gets its cwd.
        for text in [
            "// jsonc\n{\"memory\":{\"agent\":\"bot-P1\"}}",
            r#"{"memory":"bot-P1"}"#,
            "[]",
        ] {
            std::fs::write(&config, text).unwrap();
            let error = disable_bot_dream(&cwd).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{text}");
            assert_eq!(
                std::path::Path::new(&workspace_in(&root, Some("P1")).unwrap().cwd),
                cwd
            );
            assert_eq!(std::fs::read_to_string(&config).unwrap(), text);
        }
        let leftovers: Vec<_> = std::fs::read_dir(cwd.join(".omo"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("omo.json")]);
        // The shared workspace root is not a bot workspace: no config is written there.
        workspace_in(&root, None).unwrap();
        assert!(!root.join(".omo").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Without a usable persona the Slack bot still runs inside the hub-owned root (created
    /// when missing), never in the daemon's own directory, so its sessions are identifiable.
    #[test]
    fn without_a_persona_slack_turns_run_in_the_workspace_root() {
        let root = std::env::temp_dir()
            .join(format!("ferryx-ws-{}", uuid::Uuid::new_v4()))
            .join("workspace");
        for persona in [None, Some("  "), Some("missing")] {
            let workspace = workspace_in(&root, persona).expect("the root workspace");
            assert_eq!(workspace.cwd, root.display().to_string(), "{persona:?}");
            assert_eq!(workspace.roots, vec![root.display().to_string()]);
            assert!(root.is_dir());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
                    0o700
                );
            }
        }
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_workspace_root_is_the_configured_one_or_under_home() {
        let home = std::path::Path::new("/home/owner");
        assert_eq!(
            workspace_root_from(Some("/srv/hub-ws".into()), Some(home)),
            Some(PathBuf::from("/srv/hub-ws"))
        );
        assert_eq!(
            workspace_root_from(Some("  ".into()), Some(home)),
            Some(home.join(".ferryx").join("hub").join("workspace"))
        );
        assert_eq!(workspace_root_from(None, None), None);
    }

    #[test]
    fn settle_poll_backs_off_from_200ms_to_500ms_to_1s() {
        assert_eq!(settle_poll_delay(0), Duration::from_millis(200));
        assert_eq!(settle_poll_delay(1), Duration::from_millis(500));
        assert_eq!(settle_poll_delay(2), Duration::from_secs(1));
        assert_eq!(settle_poll_delay(10), Duration::from_secs(1));
    }

    #[tokio::test]
    async fn held_registry_caps_concurrency_by_evicting_oldest_holder() {
        let mut registry = HeldRegistry::default();
        let (mut slot1, evicted) = registry.register("s1", 3);
        assert!(evicted.is_empty());
        let (slot2, evicted) = registry.register("s2", 3);
        assert!(evicted.is_empty());
        let (slot3, evicted) = registry.register("s3", 3);
        assert!(evicted.is_empty());
        assert_eq!(registry.entries.len(), 3);
        assert!(!*slot1.evicted.borrow());
        assert!(!*slot2.evicted.borrow());
        assert!(!*slot3.evicted.borrow());

        // Exceeding the cap evicts the oldest holder (s1) and signals its watch channel.
        let (slot4, evicted) = registry.register("s4", 3);
        assert_eq!(evicted, vec!["s1".to_owned()]);
        assert_eq!(registry.entries.len(), 3);
        assert!(*slot1.evicted.borrow());
        assert!(registry.get_sender("s1").is_none());
        assert!(!*slot2.evicted.borrow());
        assert!(!*slot3.evicted.borrow());
        assert!(!*slot4.evicted.borrow());
        tokio::time::timeout(Duration::from_secs(1), wait_evicted(&mut slot1.evicted))
            .await
            .expect("evicted holder wakes immediately");

        // Re-registering an existing session replaces its old slot without evicting others.
        let (slot3_new, evicted) = registry.register("s3", 3);
        assert!(evicted.is_empty());
        assert_eq!(registry.entries.len(), 3);
        assert!(*slot3.evicted.borrow());
        assert!(!*slot2.evicted.borrow());
        assert!(!*slot4.evicted.borrow());
        assert!(!*slot3_new.evicted.borrow());

        // A fifth distinct session now evicts s2 (the oldest remaining holder).
        let (_slot5, evicted) = registry.register("s5", 3);
        assert_eq!(evicted, vec!["s2".to_owned()]);
        assert!(*slot2.evicted.borrow());
        assert!(registry.get_sender("s2").is_none());
        assert_eq!(registry.entries.len(), 3);
    }
}
