//! High-level CarPlay / Android Auto client over [`CarTransport`].
//!
//! Handles status checks, supervisor chat turns (thread discovery/creation, driving system
//! context, idempotent `REFERENCE_OUTCOME_UNKNOWN` resend, `404` thread recovery, `409
//! SUPERVISOR_STANDBY` holder redirect, UTF-8-safe spoken reply capping), recent turn listing,
//! pending decision triage, and unambiguous Korean + English voice decision resolution.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock, PoisonError};

use hyper::Method;
use rand::RngCore;
use serde::{Deserialize, Serialize};

use super::credentials::CarStore;
use super::transport::{encode_path_segment, CarTransport};
use super::{CarError, CarErrorCode};

const DEFAULT_THREAD_TITLE: &str = "Car";
const LEGACY_CARPLAY_THREAD_TITLE: &str = "CarPlay";
const THREADS_PATH: &str = "/api/v1/supervisor/chat/threads";
const THREAD_LIST_QUERY: &str = "topLevelOnly=true&limit=200";
const PANEL_PATH: &str = "/api/v1/supervisor/panel";
const LIVE_CAPABILITIES_PATH: &str = "/api/v1/voice/live/capabilities";
const MAX_SPOKEN_SENTENCES: usize = 3;
const MAX_SPOKEN_CHARS: usize = 220;
const MORE_ON_PHONE_EN: &str = "More on your phone.";
const MORE_ON_PHONE_KO: &str = "더 자세한 내용은 폰에서 확인하세요.";

/// Process-local thread id memoization keyed by `(host_cache_key, requested_title)`.
static THREAD_ID_CACHE: OnceLock<Mutex<HashMap<(String, String), String>>> = OnceLock::new();

fn thread_cache() -> &'static Mutex<HashMap<(String, String), String>> {
    THREAD_ID_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Bridge status returned to CarPlay / Android Auto surfaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CarBridgeStatus {
    pub signed_in: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_label: Option<String>,
    pub live_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_provider: Option<String>,
    pub pending_decision_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<CarErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

/// Request payload for `send_turn` (and FFI/JNI `sendTurn`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CarTurnRequest {
    pub prompt: String,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub thread_title: Option<String>,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub mentions: Vec<String>,
    /// When true (e.g. Android Auto voice reply), attempt unambiguous pending-decision resolution
    /// before falling back to supervisor chat.
    #[serde(default)]
    pub resolve_pending_decision: bool,
}

/// Details when a voice utterance unambiguously answered a pending decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CarResolvedDecision {
    pub session_ref: String,
    pub prompt_id: String,
    pub option_index: usize,
    pub option_label: String,
}

/// Response payload for `send_turn` and `resolve_utterance_and_act`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CarTurnResponse {
    pub status: String,
    pub reply: String,
    pub spoken_reply: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_decision: Option<CarResolvedDecision>,
}

/// Optional request payload for `list_recent_messages`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CarRecentMessagesRequest {
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub thread_title: Option<String>,
}

/// One recent turn from the car chat thread for Android Auto `ConversationItem`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CarRecentMessage {
    pub turn_id: String,
    pub thread_id: String,
    pub role: String,
    pub content: String,
    pub created_at: String,
    pub timestamp_ms: i64,
}

/// Pending escalation card from `/api/v1/supervisor/panel`, sorted by risk priority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CarDecision {
    pub session_ref: String,
    pub title: String,
    pub kind: String,
    pub question: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub prompt_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_revision: Option<String>,
    pub options: Vec<String>,
}

/// Request payload for FFI/JNI `answerDecision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CarAnswerDecisionRequest {
    pub session_ref: String,
    pub prompt_id: String,
    #[serde(default)]
    pub screen_revision: Option<String>,
    pub option_index: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WirePanelSnapshot {
    #[serde(default)]
    decisions: Vec<WireEscalation>,
    #[serde(default)]
    sessions: Vec<WireSession>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireEscalation {
    session_ref: String,
    prompt: WirePendingPrompt,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WirePendingPrompt {
    prompt_id: String,
    kind: String,
    question: String,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    options: Vec<String>,
    #[serde(default)]
    screen_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireSession {
    session_ref: String,
    title: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireLiveCapabilities {
    #[serde(default)]
    available: bool,
    #[serde(default)]
    default_provider: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireThread {
    thread_id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    parent_thread_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireThreadList {
    #[serde(default)]
    threads: Vec<WireThread>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireThreadDetail {
    #[serde(default)]
    turns: Vec<WireTurnDetail>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireTurnDetail {
    turn_id: String,
    thread_id: String,
    role: String,
    content: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    failure_note: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireTurnAnswer {
    status: String,
    #[serde(default)]
    assistant_turn: Option<WireAssistantTurn>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireAssistantTurn {
    #[serde(default)]
    content: String,
}

#[derive(Deserialize)]
struct WireErrorEnvelope {
    error: WireErrorBody,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireErrorBody {
    code: String,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    details: Option<WireErrorDetails>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireErrorDetails {
    #[serde(default)]
    holder_machine_id: Option<String>,
    #[serde(default)]
    holder_label: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WireAnswerPayload<'a> {
    prompt_id: &'a str,
    screen_revision: Option<&'a str>,
    option_index: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WireCreateThreadPayload<'a> {
    title: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WireSendTurnPayload<'a> {
    prompt: &'a str,
    request_id: &'a str,
    system_context: &'a str,
}

struct WireRefusal {
    code: String,
    message: Option<String>,
    holder_machine_id: Option<String>,
    holder_label: Option<String>,
}

fn parse_wire_refusal(body: &[u8]) -> Option<WireRefusal> {
    let env: WireErrorEnvelope = serde_json::from_slice(body).ok()?;
    Some(WireRefusal {
        code: env.error.code,
        message: env.error.message,
        holder_machine_id: env
            .error
            .details
            .as_ref()
            .and_then(|d| d.holder_machine_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        holder_label: env
            .error
            .details
            .as_ref()
            .and_then(|d| d.holder_label.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    })
}

fn is_korean_locale(locale: Option<&str>) -> bool {
    locale
        .map(str::trim)
        .is_some_and(|l| l.to_ascii_lowercase().starts_with("ko"))
}

fn generate_request_id() -> String {
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

fn with_bot_query(path_and_query: &str, bot_id: Option<&str>) -> String {
    let Some(bot_id) = bot_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return path_and_query.to_owned();
    };
    let encoded = encode_path_segment(bot_id);
    if path_and_query.contains('?') {
        format!("{path_and_query}&supervisorId={encoded}")
    } else {
        format!("{path_and_query}?supervisorId={encoded}")
    }
}

fn driving_system_context(locale: Option<&str>, mentions: &[String]) -> String {
    let mut context = if is_korean_locale(locale) {
        "The person is driving and hears the answer read aloud in the car. Answer concisely in Korean in one or two short sentences.".to_owned()
    } else {
        "The person is driving and hears the answer read aloud in the car. Answer in one or two short sentences.".to_owned()
    };
    let clean_mentions: Vec<&str> = mentions
        .iter()
        .map(|m| m.trim())
        .filter(|m| !m.is_empty())
        .collect();
    if !clean_mentions.is_empty() {
        context.push_str(" They are asking about Ferryx session ");
        context.push_str(&clean_mentions.join(", "));
        context.push('.');
    }
    context
}

fn localized_queued_speech(locale: Option<&str>) -> String {
    if is_korean_locale(locale) {
        "대기열에 등록했습니다. 메인 컴퓨터가 연결되면 처리합니다.".into()
    } else {
        "Queued. Your supervisor will run this when the main computer is reachable.".into()
    }
}

fn localized_running_speech(locale: Option<&str>) -> String {
    if is_korean_locale(locale) {
        "슈퍼바이저가 처리 중입니다. 완료되면 폰으로 알림이 옵니다.".into()
    } else {
        "Your supervisor is working on it. The answer will reach your phone.".into()
    }
}

fn localized_failed_speech(locale: Option<&str>) -> String {
    if is_korean_locale(locale) {
        "슈퍼바이저가 응답하지 못했습니다.".into()
    } else {
        "Your supervisor could not answer that.".into()
    }
}

fn localized_empty_speech(locale: Option<&str>) -> String {
    if is_korean_locale(locale) {
        "응답 내용이 없습니다.".into()
    } else {
        "The supervisor had nothing to say.".into()
    }
}

fn localized_stale_speech(locale: Option<&str>) -> String {
    if is_korean_locale(locale) {
        "해당 요청은 이미 변경되었습니다.".into()
    } else {
        "That question already changed.".into()
    }
}

fn localized_decision_answered_speech(locale: Option<&str>, option_label: &str) -> String {
    if is_korean_locale(locale) {
        if option_label.trim().is_empty() {
            "처리했습니다.".into()
        } else {
            format!("{} 처리했습니다.", option_label.trim())
        }
    } else if option_label.trim().is_empty() {
        "Done.".into()
    } else {
        format!("Done: {}.", option_label.trim())
    }
}

fn decision_risk_rank(kind: &str) -> u8 {
    match kind.trim().to_ascii_lowercase().as_str() {
        "permission" => 0,
        "approval" => 1,
        "question" => 2,
        _ => 3,
    }
}

/// Sorts pending decisions by risk (`permission -> approval -> question`), then title, then ref.
pub fn sort_decisions(decisions: &mut [CarDecision]) {
    decisions.sort_by(|lhs, rhs| {
        decision_risk_rank(&lhs.kind)
            .cmp(&decision_risk_rank(&rhs.kind))
            .then_with(|| lhs.title.to_lowercase().cmp(&rhs.title.to_lowercase()))
            .then_with(|| lhs.session_ref.cmp(&rhs.session_ref))
    });
}

fn ensure_sentence_ending(text: &str) -> String {
    let trimmed = text.trim();
    match trimmed.chars().last() {
        None => String::new(),
        Some('.' | '!' | '?' | '。' | '！' | '？') => trimmed.to_owned(),
        Some(_) => format!("{trimmed}."),
    }
}

fn split_sentences(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut sentences = Vec::new();
    let mut current = String::new();
    for (i, &ch) in chars.iter().enumerate() {
        current.push(ch);
        let is_term = matches!(ch, '.' | '!' | '?' | '。' | '！' | '？');
        let next_is_boundary = i + 1 == chars.len() || chars[i + 1].is_whitespace();
        if is_term && next_is_boundary {
            let piece = current.trim();
            if !piece.is_empty() {
                sentences.push(piece.to_owned());
            }
            current.clear();
        }
    }
    let remainder = current.trim();
    if !remainder.is_empty() {
        sentences.push(remainder.to_owned());
    }
    sentences
}

fn truncate_at_word_boundary(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_owned();
    }
    let prefix: String = chars[..max_chars].iter().collect();
    let cut = if !chars[max_chars].is_whitespace() {
        match prefix.rfind(char::is_whitespace) {
            Some(idx) if idx > 0 => prefix[..idx].to_owned(),
            _ => prefix,
        }
    } else {
        prefix
    };
    cut.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':'))
        .to_owned()
}

/// Caps spoken replies cleanly at 3 sentences / 220 chars, appending a localized suffix when
/// truncated (`"더 자세한 내용은 폰에서 확인하세요."` for `ko*`, else `"More on your phone."`).
pub fn cap_spoken_reply(text: &str, locale: Option<&str>) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return String::new();
    }

    let sentences = split_sentences(&collapsed);
    let collapsed_chars = collapsed.chars().count();
    if sentences.len() <= MAX_SPOKEN_SENTENCES && collapsed_chars <= MAX_SPOKEN_CHARS {
        return collapsed;
    }

    let suffix = if is_korean_locale(locale) {
        MORE_ON_PHONE_KO
    } else {
        MORE_ON_PHONE_EN
    };
    let suffix_chars = suffix.chars().count();
    let candidate = sentences
        .iter()
        .take(MAX_SPOKEN_SENTENCES)
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");

    let budget = MAX_SPOKEN_CHARS.saturating_sub(suffix_chars + 1);
    if candidate.chars().count() <= budget {
        let excerpt = ensure_sentence_ending(&candidate);
        if excerpt.chars().count() + 1 + suffix_chars <= MAX_SPOKEN_CHARS {
            return format!("{excerpt} {suffix}");
        }
    }

    let trimmed = truncate_at_word_boundary(&candidate, budget.saturating_sub(1));
    if trimmed.is_empty() {
        return suffix.to_owned();
    }
    format!("{} {suffix}", ensure_sentence_ending(&trimmed))
}

fn normalize_utterance(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.to_lowercase().chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
        } else if ch.is_whitespace() || ch == '-' || ch == '/' {
            out.push(' ');
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

const AFFIRMATIVE_FAMILY: &[&str] = &[
    // English
    "approve",
    "allow",
    "yes",
    "accept",
    "confirm",
    "proceed",
    "ok",
    "okay",
    "sure",
    "go ahead",
    // Korean
    "승인",
    "승인해",
    "승인해줘",
    "승인합니다",
    "허용",
    "허용해",
    "허용해줘",
    "허락",
    "예",
    "네",
    "응",
    "수락",
    "수락해",
    "수락해줘",
    "진행",
    "진행해",
    "진행해줘",
    "확인",
    "좋아",
    "그래",
];

const NEGATIVE_FAMILY: &[&str] = &[
    // English
    "deny",
    "reject",
    "no",
    "decline",
    "refuse",
    "cancel",
    "nope",
    // Korean
    "거부",
    "거부해",
    "거부해줘",
    "거부합니다",
    "거절",
    "거절해",
    "거절해줘",
    "아니",
    "아니오",
    "아니요",
    "취소",
    "취소해",
    "취소해줘",
    "중단",
    "안돼",
    "하지마",
    "하지 마",
];

const NEGATION_MODIFIERS: &[&str] = &[
    "not",
    "dont",
    "do",
    "never",
    "cannot",
    "cant",
    "안",
    "않",
    "마",
    "말",
    "하지마",
];

fn match_option_family(
    positive: &HashSet<&str>,
    opposite: &HashSet<&str>,
    is_affirmative: bool,
    normalized_options: &[String],
    two_option_fallback: usize,
) -> Option<usize> {
    let negations: HashSet<&str> = NEGATION_MODIFIERS.iter().copied().collect();

    let exact: Vec<usize> = normalized_options
        .iter()
        .enumerate()
        .filter_map(|(i, label)| positive.contains(label.as_str()).then_some(i))
        .collect();
    if exact.len() == 1 {
        return Some(exact[0]);
    }
    if exact.len() > 1 {
        return None;
    }

    let token_matches: Vec<usize> = normalized_options
        .iter()
        .enumerate()
        .filter_map(|(i, label)| {
            let tokens: HashSet<&str> = label.split_whitespace().collect();
            if tokens.is_disjoint(positive) {
                return None;
            }
            if !tokens.is_disjoint(opposite) {
                return None;
            }
            if is_affirmative && !tokens.is_disjoint(&negations) {
                return None;
            }
            Some(i)
        })
        .collect();
    if token_matches.len() == 1 {
        return Some(token_matches[0]);
    }
    if token_matches.len() > 1 {
        return None;
    }

    if normalized_options.len() == 2 {
        return Some(two_option_fallback);
    }
    None
}

/// Resolves a driver voice utterance against a pending decision's option labels.
///
/// Matches exact normalized option labels or unambiguous Korean + English affirmative/negative
/// families. Returns `None` for ambiguous or conversational utterances (never guesses).
pub fn resolve_utterance_option(raw: &str, options: &[String]) -> Option<usize> {
    if options.is_empty() {
        return None;
    }
    let normalized = normalize_utterance(raw);
    if normalized.is_empty() {
        return None;
    }

    let normalized_options: Vec<String> = options.iter().map(|o| normalize_utterance(o)).collect();
    let exact_label: Vec<usize> = normalized_options
        .iter()
        .enumerate()
        .filter_map(|(i, label)| (!label.is_empty() && label == &normalized).then_some(i))
        .collect();
    if exact_label.len() == 1 {
        return Some(exact_label[0]);
    }
    if exact_label.len() > 1 {
        return None;
    }

    let aff: HashSet<&str> = AFFIRMATIVE_FAMILY.iter().copied().collect();
    let neg: HashSet<&str> = NEGATIVE_FAMILY.iter().copied().collect();

    if aff.contains(normalized.as_str()) {
        return match_option_family(&aff, &neg, true, &normalized_options, 0);
    }
    if neg.contains(normalized.as_str()) {
        return match_option_family(&neg, &aff, false, &normalized_options, 1);
    }

    None
}

/// Minimal dependency-free RFC3339 timestamp parser returning Unix epoch milliseconds.
fn parse_rfc3339_ms(raw: &str) -> i64 {
    let s = raw.trim();
    if s.len() < 19 {
        return 0;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !(bytes[10] == b'T' || bytes[10] == b't' || bytes[10] == b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return 0;
    }
    let Ok(year) = s[0..4].parse::<i64>() else {
        return 0;
    };
    let Ok(month) = s[5..7].parse::<i64>() else {
        return 0;
    };
    let Ok(day) = s[8..10].parse::<i64>() else {
        return 0;
    };
    let Ok(hour) = s[11..13].parse::<i64>() else {
        return 0;
    };
    let Ok(min) = s[14..16].parse::<i64>() else {
        return 0;
    };
    let Ok(sec) = s[17..19].parse::<i64>() else {
        return 0;
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return 0;
    }

    let mut rest = &s[19..];
    let mut millis = 0i64;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        let frac = &after_dot[..digits_len];
        let mut scaled = 0i64;
        for i in 0..3 {
            let d = frac
                .as_bytes()
                .get(i)
                .map(|b| (b - b'0') as i64)
                .unwrap_or(0);
            scaled = scaled * 10 + d;
        }
        millis = scaled;
        rest = &after_dot[digits_len..];
    }

    let mut tz_offset_secs = 0i64;
    if !rest.is_empty() && !rest.eq_ignore_ascii_case("Z") {
        let sign = match rest.as_bytes().first() {
            Some(b'+') => 1i64,
            Some(b'-') => -1i64,
            _ => return 0,
        };
        let tz = &rest[1..];
        let (tz_h, tz_m) = if tz.len() == 5 && tz.as_bytes()[2] == b':' {
            (tz[0..2].parse::<i64>(), tz[3..5].parse::<i64>())
        } else if tz.len() == 4 {
            (tz[0..2].parse::<i64>(), tz[2..4].parse::<i64>())
        } else {
            return 0;
        };
        if let (Ok(h), Ok(m)) = (tz_h, tz_m) {
            tz_offset_secs = sign * (h * 3600 + m * 60);
        }
    }

    // Howard Hinnant's civil-to-days algorithm relative to 1970-01-01.
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;

    let total_secs = days * 86_400 + hour * 3_600 + min * 60 + sec - tz_offset_secs;
    total_secs.saturating_mul(1_000).saturating_add(millis)
}

/// High-level Car Bridge client backed by a [`CarStore`].
#[derive(Clone)]
pub struct CarClient {
    store: CarStore,
}

impl CarClient {
    pub fn new(store: CarStore) -> Self {
        Self { store }
    }

    async fn transport(&self) -> Result<CarTransport, CarError> {
        CarTransport::from_store_async(self.store.clone()).await
    }

    /// Computes live status (signed-in state, mode, host label, Live Voice capability, pending count).
    pub async fn status(&self) -> CarBridgeStatus {
        let store = self.store.clone();
        let creds = match tokio::task::spawn_blocking(move || store.load_credentials()).await {
            Ok(Ok(Some(creds))) => creds,
            Ok(Ok(None)) => {
                return CarBridgeStatus {
                    signed_in: false,
                    mode: None,
                    host_label: None,
                    live_available: false,
                    live_provider: None,
                    pending_decision_count: 0,
                    error_code: Some(CarErrorCode::NotSignedIn),
                    error_message: Some(
                        "Sign in to Ferryx on your phone to use this screen.".into(),
                    ),
                };
            }
            Ok(Err(err)) => {
                return CarBridgeStatus {
                    signed_in: false,
                    mode: None,
                    host_label: None,
                    live_available: false,
                    live_provider: None,
                    pending_decision_count: 0,
                    error_code: Some(err.code),
                    error_message: Some(err.message),
                };
            }
            Err(err) => {
                return CarBridgeStatus {
                    signed_in: false,
                    mode: None,
                    host_label: None,
                    live_available: false,
                    live_provider: None,
                    pending_decision_count: 0,
                    error_code: Some(CarErrorCode::StoreFailed),
                    error_message: Some(format!("credentials load failed: {err}")),
                };
            }
        };

        let transport = match CarTransport::new(self.store.clone(), creds) {
            Ok(t) => t,
            Err(err) => {
                return CarBridgeStatus {
                    signed_in: false,
                    mode: None,
                    host_label: None,
                    live_available: false,
                    live_provider: None,
                    pending_decision_count: 0,
                    error_code: Some(err.code),
                    error_message: Some(err.message),
                };
            }
        };

        let mode = Some(transport.mode_name().to_owned());
        let host_label = transport.host_label();

        let pending_decision_count = match list_decisions_with_transport(&transport).await {
            Ok(decisions) => decisions.len(),
            Err(err) => {
                return CarBridgeStatus {
                    signed_in: true,
                    mode,
                    host_label,
                    live_available: false,
                    live_provider: None,
                    pending_decision_count: 0,
                    error_code: Some(err.code),
                    error_message: Some(err.message),
                };
            }
        };

        let (live_available, live_provider) = match transport
            .http_request(Method::GET, LIVE_CAPABILITIES_PATH, None)
            .await
        {
            Ok(resp) if (200..300).contains(&resp.status) => {
                match serde_json::from_slice::<WireLiveCapabilities>(&resp.body) {
                    Ok(cap) => (cap.available, cap.default_provider),
                    Err(_) => (false, None),
                }
            }
            _ => (false, None),
        };

        CarBridgeStatus {
            signed_in: true,
            mode,
            host_label,
            live_available,
            live_provider,
            pending_decision_count,
            error_code: None,
            error_message: None,
        }
    }

    /// Fetches `/api/v1/supervisor/panel` and returns pending decisions sorted by priority.
    pub async fn list_decisions(&self) -> Result<Vec<CarDecision>, CarError> {
        let transport = self.transport().await?;
        list_decisions_with_transport(&transport).await
    }

    /// Answers a pending decision via `POST /api/v1/supervisor/decisions/{sessionRef}/answer`.
    pub async fn answer_decision(
        &self,
        session_ref: &str,
        prompt_id: &str,
        screen_revision: Option<&str>,
        option_index: usize,
    ) -> Result<(), CarError> {
        let session_ref = session_ref.trim();
        let prompt_id = prompt_id.trim();
        if session_ref.is_empty() || prompt_id.is_empty() {
            return Err(CarError::invalid_request(
                "sessionRef and promptId are required",
            ));
        }
        let transport = self.transport().await?;
        answer_decision_with_transport(
            &transport,
            session_ref,
            prompt_id,
            screen_revision,
            option_index,
        )
        .await
    }

    /// Lists up to `limit` (default 6) recent turns from the `"Car"` / `"CarPlay"` thread
    /// (or an explicit `thread_id` when supplied).
    pub async fn list_recent_messages(
        &self,
        limit: Option<usize>,
        thread_title: Option<&str>,
    ) -> Result<Vec<CarRecentMessage>, CarError> {
        self.list_recent_messages_in_thread(limit, None, thread_title)
            .await
    }

    pub async fn list_recent_messages_in_thread(
        &self,
        limit: Option<usize>,
        explicit_thread_id: Option<&str>,
        thread_title: Option<&str>,
    ) -> Result<Vec<CarRecentMessage>, CarError> {
        let transport = self.transport().await?;
        let limit = limit.unwrap_or(6).clamp(1, 50);
        let requested_title = thread_title.map(str::trim).filter(|s| !s.is_empty());

        let thread_id = if let Some(tid) =
            explicit_thread_id.map(str::trim).filter(|s| !s.is_empty())
        {
            tid.to_owned()
        } else {
            let Some(found) = find_existing_thread_id(&transport, requested_title).await? else {
                return Ok(Vec::new());
            };
            found
        };

        let path = with_bot_query(
            &format!("{THREADS_PATH}/{}", encode_path_segment(&thread_id)),
            transport.bot_id(),
        );
        let resp = transport.http_request(Method::GET, &path, None).await?;
        if resp.status == 404 {
            return Ok(Vec::new());
        }
        if resp.status == 401 || resp.status == 403 {
            return Err(CarError::not_permitted(
                "Not permitted to read chat history.",
            ));
        }
        if !(200..300).contains(&resp.status) {
            return Err(CarError::bad_reply(
                resp.status,
                format!("Failed to read thread history ({})", resp.status),
            ));
        }

        let detail: WireThreadDetail = serde_json::from_slice(&resp.body)
            .map_err(|_| CarError::bad_reply(resp.status, "Invalid thread detail JSON"))?;
        let mut messages: Vec<CarRecentMessage> = detail
            .turns
            .into_iter()
            .filter(|t| !t.failure_note && !t.content.trim().is_empty())
            .map(|t| {
                let ts = parse_rfc3339_ms(&t.created_at);
                CarRecentMessage {
                    turn_id: t.turn_id,
                    thread_id: t.thread_id,
                    role: t.role,
                    content: t.content,
                    created_at: t.created_at,
                    timestamp_ms: ts,
                }
            })
            .collect();
        if messages.len() > limit {
            let drain_count = messages.len() - limit;
            messages.drain(0..drain_count);
        }
        Ok(messages)
    }

    /// Sends one turn to the car supervisor chat thread.
    pub async fn send_turn(&self, req: CarTurnRequest) -> Result<CarTurnResponse, CarError> {
        let prompt = req.prompt.trim().to_owned();
        if prompt.is_empty() {
            return Err(CarError::invalid_request("prompt must not be empty"));
        }
        if req.resolve_pending_decision {
            return self
                .resolve_utterance_and_act(
                    &prompt,
                    req.locale.as_deref(),
                    req.thread_title.as_deref(),
                )
                .await;
        }
        self.send_turn_direct(req).await
    }

    async fn send_turn_direct(&self, req: CarTurnRequest) -> Result<CarTurnResponse, CarError> {
        let prompt = req.prompt.trim().to_owned();
        if prompt.is_empty() {
            return Err(CarError::invalid_request("prompt must not be empty"));
        }
        let transport = self.transport().await?;
        let request_id = req
            .request_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(generate_request_id);
        let explicit_thread_id = req
            .thread_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let requested_title = req
            .thread_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        match send_turn_with_transport(
            &transport,
            &prompt,
            &request_id,
            explicit_thread_id,
            requested_title,
            req.locale.as_deref(),
            &req.mentions,
        )
        .await
        {
            Ok(answer) => Ok(answer),
            Err(err) if err.code == CarErrorCode::Standby => {
                let Some(holder_id) = err.holder_machine_id.as_deref() else {
                    return Err(err);
                };
                let Some(holder_transport) = transport.retarget_holder(holder_id) else {
                    return Err(err);
                };
                send_turn_with_transport(
                    &holder_transport,
                    &prompt,
                    &request_id,
                    explicit_thread_id,
                    requested_title,
                    req.locale.as_deref(),
                    &req.mentions,
                )
                .await
            }
            Err(err) => Err(err),
        }
    }

    /// Resolves a voice utterance against the highest-priority pending decision when unambiguous;
    /// falls back to [`Self::send_turn`] whenever the utterance is ambiguous or conversational.
    pub async fn resolve_utterance_and_act(
        &self,
        prompt: &str,
        locale: Option<&str>,
        thread_title: Option<&str>,
    ) -> Result<CarTurnResponse, CarError> {
        let cleaned = prompt.trim();
        if cleaned.is_empty() {
            return Err(CarError::invalid_request("prompt must not be empty"));
        }
        let transport = self.transport().await?;
        let decisions = list_decisions_with_transport(&transport).await?;
        let mut mentions = Vec::new();

        if let Some(top) = decisions.first() {
            if let Some(option_index) = resolve_utterance_option(cleaned, &top.options) {
                let request_id = generate_request_id();
                let option_label = top.options.get(option_index).cloned().unwrap_or_default();
                match answer_decision_with_transport(
                    &transport,
                    &top.session_ref,
                    &top.prompt_id,
                    top.screen_revision.as_deref(),
                    option_index,
                )
                .await
                {
                    Ok(()) => {
                        let spoken = localized_decision_answered_speech(locale, &option_label);
                        return Ok(CarTurnResponse {
                            status: "decision_answered".into(),
                            reply: spoken.clone(),
                            spoken_reply: spoken,
                            thread_id: None,
                            request_id,
                            resolved_decision: Some(CarResolvedDecision {
                                session_ref: top.session_ref.clone(),
                                prompt_id: top.prompt_id.clone(),
                                option_index,
                                option_label,
                            }),
                        });
                    }
                    Err(err) if err.code == CarErrorCode::Stale => {
                        let spoken = localized_stale_speech(locale);
                        return Ok(CarTurnResponse {
                            status: "stale".into(),
                            reply: spoken.clone(),
                            spoken_reply: spoken,
                            thread_id: None,
                            request_id,
                            resolved_decision: None,
                        });
                    }
                    Err(err) => return Err(err),
                }
            }
            mentions.push(top.session_ref.clone());
        }

        self.send_turn_direct(CarTurnRequest {
            prompt: cleaned.to_owned(),
            request_id: None,
            thread_id: None,
            thread_title: thread_title.map(str::to_owned),
            locale: locale.map(str::to_owned),
            mentions,
            resolve_pending_decision: false,
        })
        .await
    }
}

async fn list_decisions_with_transport(
    transport: &CarTransport,
) -> Result<Vec<CarDecision>, CarError> {
    let path = with_bot_query(PANEL_PATH, transport.bot_id());
    let resp = transport.http_request(Method::GET, &path, None).await?;
    if resp.status == 401 || resp.status == 403 {
        return Err(CarError::not_permitted(
            "This phone can no longer act on Ferryx. Open the app to sign in again.",
        ));
    }
    if !(200..300).contains(&resp.status) {
        if let Some(refusal) = parse_wire_refusal(&resp.body) {
            if refusal.code == "SUPERVISOR_STANDBY" {
                return Err(CarError::standby(
                    refusal.holder_machine_id,
                    refusal.holder_label,
                ));
            }
        }
        return Err(CarError::bad_reply(
            resp.status,
            format!("Supervisor panel request failed ({})", resp.status),
        ));
    }

    let snapshot: WirePanelSnapshot = serde_json::from_slice(&resp.body)
        .map_err(|_| CarError::bad_reply(resp.status, "Invalid supervisor panel JSON"))?;
    let titles: HashMap<String, String> = snapshot
        .sessions
        .into_iter()
        .map(|s| (s.session_ref, s.title))
        .collect();

    let mut decisions: Vec<CarDecision> = snapshot
        .decisions
        .into_iter()
        .map(|esc| {
            let title = titles
                .get(&esc.session_ref)
                .map(|t| t.trim())
                .filter(|t| !t.is_empty())
                .unwrap_or(&esc.session_ref)
                .to_owned();
            CarDecision {
                session_ref: esc.session_ref,
                title,
                kind: esc.prompt.kind,
                question: esc.prompt.question,
                command: esc.prompt.command,
                prompt_id: esc.prompt.prompt_id,
                screen_revision: esc.prompt.screen_revision,
                options: esc.prompt.options,
            }
        })
        .collect();
    sort_decisions(&mut decisions);
    Ok(decisions)
}

async fn answer_decision_with_transport(
    transport: &CarTransport,
    session_ref: &str,
    prompt_id: &str,
    screen_revision: Option<&str>,
    option_index: usize,
) -> Result<(), CarError> {
    let encoded_ref = encode_path_segment(session_ref);
    let path = format!("/api/v1/supervisor/decisions/{encoded_ref}/answer");
    let body = serde_json::to_vec(&WireAnswerPayload {
        prompt_id,
        screen_revision,
        option_index,
    })
    .map_err(|_| CarError::invalid_request("failed to encode decision answer"))?;

    let resp = transport
        .http_request(Method::POST, &path, Some(body))
        .await?;
    match resp.status {
        200..=299 => Ok(()),
        401 | 403 => Err(CarError::not_permitted(
            "This phone can no longer act on Ferryx. Open the app to sign in again.",
        )),
        409 => Err(CarError::new(
            CarErrorCode::Stale,
            "That question already changed.",
        )),
        status => Err(CarError::bad_reply(
            status,
            format!("Decision answer failed ({status})"),
        )),
    }
}

async fn find_existing_thread_id(
    transport: &CarTransport,
    requested_title: Option<&str>,
) -> Result<Option<String>, CarError> {
    let cache_title = requested_title.unwrap_or(DEFAULT_THREAD_TITLE).to_owned();
    let cache_key = (transport.host_cache_key(), cache_title.clone());
    if let Some(remembered) = thread_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&cache_key)
        .cloned()
    {
        return Ok(Some(remembered));
    }

    let list_path = with_bot_query(
        &format!("{THREADS_PATH}?{THREAD_LIST_QUERY}"),
        transport.bot_id(),
    );
    let resp = transport
        .http_request(Method::GET, &list_path, None)
        .await?;
    if !(200..300).contains(&resp.status) {
        return Err(map_chat_http_error(resp.status, &resp.body));
    }

    let list: WireThreadList = serde_json::from_slice(&resp.body)
        .map_err(|_| CarError::bad_reply(resp.status, "Invalid thread list JSON"))?;
    let found = if let Some(explicit) = requested_title {
        list.threads
            .iter()
            .find(|t| t.parent_thread_id.is_none() && t.title.as_deref() == Some(explicit))
            .map(|t| t.thread_id.clone())
    } else {
        list.threads
            .iter()
            .find(|t| {
                t.parent_thread_id.is_none() && t.title.as_deref() == Some(DEFAULT_THREAD_TITLE)
            })
            .or_else(|| {
                list.threads.iter().find(|t| {
                    t.parent_thread_id.is_none()
                        && t.title.as_deref() == Some(LEGACY_CARPLAY_THREAD_TITLE)
                })
            })
            .map(|t| t.thread_id.clone())
    };

    if let Some(ref id) = found {
        thread_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(cache_key, id.clone());
    }
    Ok(found)
}

async fn resolve_or_create_thread_id(
    transport: &CarTransport,
    requested_title: Option<&str>,
) -> Result<String, CarError> {
    if let Some(existing) = find_existing_thread_id(transport, requested_title).await? {
        return Ok(existing);
    }

    let title = requested_title.unwrap_or(DEFAULT_THREAD_TITLE);
    let create_path = with_bot_query(THREADS_PATH, transport.bot_id());
    let body = serde_json::to_vec(&WireCreateThreadPayload { title })
        .map_err(|_| CarError::invalid_request("failed to encode create thread body"))?;
    let resp = transport
        .http_request(Method::POST, &create_path, Some(body))
        .await?;
    if !(200..300).contains(&resp.status) {
        return Err(map_chat_http_error(resp.status, &resp.body));
    }
    let created: WireThread = serde_json::from_slice(&resp.body)
        .map_err(|_| CarError::bad_reply(resp.status, "Invalid created thread JSON"))?;
    if created.thread_id.trim().is_empty() {
        return Err(CarError::bad_reply(
            resp.status,
            "Create thread response missing threadId",
        ));
    }
    let cache_key = (transport.host_cache_key(), title.to_owned());
    thread_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(cache_key, created.thread_id.clone());
    Ok(created.thread_id)
}

fn evict_cached_thread(transport: &CarTransport, requested_title: Option<&str>) {
    let title = requested_title.unwrap_or(DEFAULT_THREAD_TITLE).to_owned();
    let cache_key = (transport.host_cache_key(), title);
    thread_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&cache_key);
}

fn map_chat_http_error(status: u16, body: &[u8]) -> CarError {
    if let Some(refusal) = parse_wire_refusal(body) {
        if refusal.code == "SUPERVISOR_STANDBY" {
            return CarError::standby(refusal.holder_machine_id, refusal.holder_label);
        }
        if status == 401 || status == 403 {
            return CarError::not_permitted(
                refusal
                    .message
                    .unwrap_or_else(|| "Not permitted to chat with supervisor.".into()),
            );
        }
        return CarError::bad_reply(
            status,
            refusal
                .message
                .unwrap_or_else(|| format!("Supervisor chat error: {}", refusal.code)),
        );
    }
    if status == 401 || status == 403 {
        CarError::not_permitted("Not permitted to chat with supervisor.")
    } else {
        CarError::bad_reply(status, format!("Supervisor chat failed ({status})"))
    }
}

async fn send_turn_with_transport(
    transport: &CarTransport,
    prompt: &str,
    request_id: &str,
    explicit_thread_id: Option<&str>,
    requested_title: Option<&str>,
    locale: Option<&str>,
    mentions: &[String],
) -> Result<CarTurnResponse, CarError> {
    let system_context = driving_system_context(locale, mentions);
    let body = serde_json::to_vec(&WireSendTurnPayload {
        prompt,
        request_id,
        system_context: &system_context,
    })
    .map_err(|_| CarError::invalid_request("failed to encode send turn body"))?;

    let mut thread_id = match explicit_thread_id {
        Some(tid) => tid.to_owned(),
        None => resolve_or_create_thread_id(transport, requested_title).await?,
    };
    let mut retried_missing_thread = false;

    loop {
        match send_turn_once(transport, &thread_id, &body, request_id, locale, true).await {
            Ok(resp) => return Ok(resp),
            Err(TurnStepError::ThreadGone) if !retried_missing_thread => {
                retried_missing_thread = true;
                evict_cached_thread(transport, requested_title);
                thread_id = resolve_or_create_thread_id(transport, requested_title).await?;
            }
            Err(TurnStepError::ThreadGone) => {
                return Err(CarError::bad_reply(404, "Chat thread not found."));
            }
            Err(TurnStepError::Fatal(err)) => return Err(err),
        }
    }
}

enum TurnStepError {
    ThreadGone,
    Fatal(CarError),
}

async fn send_turn_once(
    transport: &CarTransport,
    thread_id: &str,
    body: &[u8],
    request_id: &str,
    locale: Option<&str>,
    resend_if_unknown: bool,
) -> Result<CarTurnResponse, TurnStepError> {
    let turns_path = with_bot_query(
        &format!("{THREADS_PATH}/{}/turns", encode_path_segment(thread_id)),
        transport.bot_id(),
    );

    let mut allow_resend = resend_if_unknown;
    loop {
        let resp = transport
            .http_request(Method::POST, &turns_path, Some(body.to_vec()))
            .await
            .map_err(TurnStepError::Fatal)?;

        if (200..300).contains(&resp.status) {
            if let Ok(answer) = serde_json::from_slice::<WireTurnAnswer>(&resp.body) {
                match (resp.status, answer.status.as_str()) {
                    (200, "completed") => {
                        let reply = answer.assistant_turn.map(|t| t.content).unwrap_or_default();
                        let capped = cap_spoken_reply(&reply, locale);
                        let spoken = if capped.is_empty() {
                            localized_empty_speech(locale)
                        } else {
                            capped
                        };
                        return Ok(CarTurnResponse {
                            status: "completed".into(),
                            reply,
                            spoken_reply: spoken,
                            thread_id: Some(thread_id.to_owned()),
                            request_id: request_id.to_owned(),
                            resolved_decision: None,
                        });
                    }
                    (200, "error") => {
                        let spoken = localized_failed_speech(locale);
                        return Ok(CarTurnResponse {
                            status: "error".into(),
                            reply: spoken.clone(),
                            spoken_reply: spoken,
                            thread_id: Some(thread_id.to_owned()),
                            request_id: request_id.to_owned(),
                            resolved_decision: None,
                        });
                    }
                    (202, "queued") => {
                        let spoken = localized_queued_speech(locale);
                        return Ok(CarTurnResponse {
                            status: "queued".into(),
                            reply: spoken.clone(),
                            spoken_reply: spoken,
                            thread_id: Some(thread_id.to_owned()),
                            request_id: request_id.to_owned(),
                            resolved_decision: None,
                        });
                    }
                    (202, "running") => {
                        let spoken = localized_running_speech(locale);
                        return Ok(CarTurnResponse {
                            status: "running".into(),
                            reply: spoken.clone(),
                            spoken_reply: spoken,
                            thread_id: Some(thread_id.to_owned()),
                            request_id: request_id.to_owned(),
                            resolved_decision: None,
                        });
                    }
                    _ => {}
                }
            }
        }

        if let Some(refusal) = parse_wire_refusal(&resp.body) {
            match refusal.code.as_str() {
                "TURN_IN_PROGRESS" => {
                    let spoken = localized_running_speech(locale);
                    return Ok(CarTurnResponse {
                        status: "running".into(),
                        reply: spoken.clone(),
                        spoken_reply: spoken,
                        thread_id: Some(thread_id.to_owned()),
                        request_id: request_id.to_owned(),
                        resolved_decision: None,
                    });
                }
                "REFERENCE_OUTCOME_UNKNOWN" => {
                    if allow_resend {
                        allow_resend = false;
                        continue;
                    }
                    let spoken = localized_running_speech(locale);
                    return Ok(CarTurnResponse {
                        status: "running".into(),
                        reply: spoken.clone(),
                        spoken_reply: spoken,
                        thread_id: Some(thread_id.to_owned()),
                        request_id: request_id.to_owned(),
                        resolved_decision: None,
                    });
                }
                "NOT_FOUND" => return Err(TurnStepError::ThreadGone),
                _ => {}
            }
        } else if resp.status == 404 {
            return Err(TurnStepError::ThreadGone);
        }

        return Err(TurnStepError::Fatal(map_chat_http_error(
            resp.status,
            &resp.body,
        )));
    }
}
