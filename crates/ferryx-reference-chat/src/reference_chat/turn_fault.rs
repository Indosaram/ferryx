//! Why an agent's newest turn failed, read from the failure record the agent itself writes.
//!
//! Each reader keys on a typed field of one agent's own transcript, never on what the pane shows:
//!
//! - claude: an `assistant` row with `isApiErrorMessage`, classified by `error` and
//!   `apiErrorStatus`; a usage limit's reset is `quotaLimits.resetsAt` (epoch seconds).
//! - codex: an `event_msg` `task_complete` whose `error.codex_error_info` names the fault.
//! - mhc, omo and pi: a `message` row whose assistant `stopReason` is `error`, classified by the
//!   HTTP status `errorMessage` opens with.
//! - omp: the same row, classified by its `errorStatus` and the flags of its `errorId`; its
//!   `errorMessage` is the provider's text and carries no status.
//!
//! Only faults a later retry can clear are reported as [`HealthKind::UpstreamError`] or
//! [`HealthKind::Quota`]. A rejected login, model or request is [`HealthKind::Failed`]: sending
//! the turn again cannot help, so it is the owner's.
use std::path::Path;

use ferryx_agent_control::turn_result::{TurnEnd, CLAUDE_INTERRUPT_MARKER};
use ferryx_hub_proto::supervisor::panel_contract::HealthKind;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::history::read_reference_history_tail_file;
use super::types::ReferenceNativeHistoryKind;

/// How much of a transcript's end is searched. A failure record closes its turn, so it is among
/// the last rows; a turn that ends without one is healthy.
const TAIL_BYTES: usize = 512 * 1024;
/// The longest failure reason a session entry carries.
const REASON_MAX_CHARS: usize = 200;

/// The bits of omp's `errorId` that a later retry can clear (`Flag` in its `pi-ai` package).
const OMP_USAGE_LIMIT: i64 = 0x0008_0000;
const OMP_TRANSIENT: i64 = 0x0002_0000;
const OMP_TIMEOUT: i64 = 0x0004_0000;

/// A failed turn and the identity of the failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnFault {
    pub health: HealthKind,
    /// A hash of the record that names the failure. Transcripts are only appended to and every
    /// agent stamps its rows, so a failure keeps its id on each read and no other one has it.
    pub id: String,
    /// When the record was written (epoch ms), as the agent stamped it.
    pub at_ms: Option<i64>,
}

/// What one transcript row says about the turn it belongs to.
enum Row {
    /// The turn is running again or ended well: any earlier failure is over.
    Clear,
    Fault(HealthKind),
    /// Says nothing about how a turn ended.
    Silent,
}

/// The fault the newest turn in `path` ended with, or `None` when it did not fail, the agent has
/// no failure record this reads, or the store cannot be read. Synchronous: callers run it through
/// [`ferryx_foundation::blocking::run_blocking`].
pub fn read_turn_fault(kind: ReferenceNativeHistoryKind, path: &Path) -> Option<TurnFault> {
    let bytes = read_reference_history_tail_file(path, TAIL_BYTES).ok()?;
    turn_fault(kind, &bytes)
}

/// How the newest turn in `bytes` closed, as the agent's own records say.
pub fn turn_end(kind: ReferenceNativeHistoryKind, bytes: &[u8]) -> Option<TurnEnd> {
    let read: fn(&Value) -> Option<TurnEnd> = match kind {
        ReferenceNativeHistoryKind::Claude => claude_end,
        ReferenceNativeHistoryKind::Codex => codex_end,
        ReferenceNativeHistoryKind::Omo
        | ReferenceNativeHistoryKind::Omp
        | ReferenceNativeHistoryKind::Pi => pi_end,
        _ => return None,
    };
    bytes
        .rsplit(|byte| *byte == b'\n')
        .find_map(|line| read(&serde_json::from_slice::<Value>(line).ok()?))
}

fn claude_end(row: &Value) -> Option<TurnEnd> {
    if row["isSidechain"] == true || row["isMeta"] == true || row["isCompactSummary"] == true {
        return None;
    }
    let message = &row["message"];
    match row["type"].as_str()? {
        "user" => {
            let text = message["content"]
                .as_str()
                .or_else(|| message["content"][0]["text"].as_str());
            Some(match text {
                Some(text) if text.starts_with(CLAUDE_INTERRUPT_MARKER) => TurnEnd::Interrupted,
                _ => TurnEnd::Open,
            })
        }
        "assistant" => Some(match message["stop_reason"].as_str() {
            Some("end_turn" | "stop_sequence" | "refusal") if row["isApiErrorMessage"] != true => {
                TurnEnd::Completed
            }
            _ => TurnEnd::Open,
        }),
        _ => None,
    }
}

fn codex_end(row: &Value) -> Option<TurnEnd> {
    let payload = &row["payload"];
    if row["type"] != "event_msg" {
        return None;
    }
    match payload["type"].as_str()? {
        "task_complete" if payload["error"].is_null() => Some(TurnEnd::Completed),
        "turn_aborted" => Some(TurnEnd::Interrupted),
        "task_complete" | "task_started" | "user_message" => Some(TurnEnd::Open),
        _ => None,
    }
}

fn pi_end(row: &Value) -> Option<TurnEnd> {
    if row["type"] != "message" {
        return None;
    }
    let message = &row["message"];
    match message["role"].as_str()? {
        "user" | "toolResult" => Some(TurnEnd::Open),
        "assistant" => Some(match message["stopReason"].as_str() {
            Some("stop") => TurnEnd::Completed,
            Some("aborted") => TurnEnd::Interrupted,
            _ => TurnEnd::Open,
        }),
        _ => None,
    }
}

pub fn turn_fault(kind: ReferenceNativeHistoryKind, bytes: &[u8]) -> Option<TurnFault> {
    let read: fn(&Value) -> Row = match kind {
        ReferenceNativeHistoryKind::Claude => claude_row,
        ReferenceNativeHistoryKind::Codex => codex_row,
        ReferenceNativeHistoryKind::Omo
        | ReferenceNativeHistoryKind::Omp
        | ReferenceNativeHistoryKind::Pi => pi_row,
        _ => return None,
    };
    // Newest first. The first line may be cut by the tail window; it does not parse and is passed.
    bytes
        .rsplit(|byte| *byte == b'\n')
        .filter_map(|line| Some((line, serde_json::from_slice::<Value>(line).ok()?)))
        .find_map(|(line, row)| match read(&row) {
            Row::Clear => Some(None),
            Row::Fault(health) => Some(Some(TurnFault {
                health,
                id: format!("{:x}", Sha256::digest(line)),
                at_ms: row["timestamp"].as_str().and_then(epoch_ms),
            })),
            Row::Silent => None,
        })
        .flatten()
}

fn epoch_ms(stamp: &str) -> Option<i64> {
    let at = time::OffsetDateTime::parse(stamp, &time::format_description::well_known::Rfc3339);
    i64::try_from(at.ok()?.unix_timestamp_nanos() / 1_000_000).ok()
}

fn failed(reason: &str) -> HealthKind {
    HealthKind::Failed {
        reason: reason.chars().take(REASON_MAX_CHARS).collect(),
    }
}

fn claude_row(row: &Value) -> Row {
    // A subagent's rows share the file; its failure is its parent's to handle.
    if row["isSidechain"] == true {
        return Row::Silent;
    }
    match row["type"].as_str() {
        Some("user") => return Row::Clear,
        Some("assistant") => {}
        _ => return Row::Silent,
    }
    if row["isApiErrorMessage"] != true {
        return Row::Clear;
    }
    let status = row["apiErrorStatus"]
        .as_u64()
        .and_then(|status| u16::try_from(status).ok());
    Row::Fault(match row["error"].as_str().unwrap_or("unknown") {
        "rate_limit" => HealthKind::Quota {
            reset_at_ms: row["quotaLimits"]["resetsAt"]
                .as_i64()
                .and_then(|secs| secs.checked_mul(1000)),
        },
        "server_error" | "overloaded" => HealthKind::UpstreamError { status },
        // A dropped connection has no error class of its own; a 5xx status names it upstream.
        "unknown" if status.is_none_or(|status| status >= 500) => {
            HealthKind::UpstreamError { status }
        }
        error => failed(error),
    })
}

fn codex_row(row: &Value) -> Row {
    let payload = &row["payload"];
    match (row["type"].as_str(), payload["type"].as_str()) {
        (Some("event_msg"), Some("task_started" | "user_message")) => return Row::Clear,
        (Some("event_msg"), Some("task_complete")) => {}
        _ => return Row::Silent,
    }
    let error = &payload["error"];
    if error.is_null() {
        return Row::Clear;
    }
    // A plain class is a string; one with details is an object keyed by the class.
    let info = &error["codex_error_info"];
    let (class, detail) = match info {
        Value::String(class) => (class.as_str(), &Value::Null),
        Value::Object(fields) => fields
            .iter()
            .next()
            .map_or(("other", &Value::Null), |(class, detail)| {
                (class.as_str(), detail)
            }),
        _ => ("other", &Value::Null),
    };
    let status = detail["http_status_code"]
        .as_u64()
        .and_then(|status| u16::try_from(status).ok());
    Row::Fault(match class {
        "usage_limit_exceeded" | "rate_limit_exceeded" => HealthKind::Quota { reset_at_ms: None },
        "server_overloaded"
        | "internal_server_error"
        | "http_connection_failed"
        | "response_stream_connection_failed"
        | "response_stream_disconnected"
        | "response_too_many_failed_attempts" => HealthKind::UpstreamError { status },
        _ => failed(error["message"].as_str().unwrap_or(class)),
    })
}

fn pi_row(row: &Value) -> Row {
    if row["type"] != "message" {
        return Row::Silent;
    }
    let message = &row["message"];
    match message["role"].as_str() {
        Some("user" | "toolResult") => return Row::Clear,
        Some("assistant") => {}
        _ => return Row::Silent,
    }
    if message["stopReason"] != "error" {
        return Row::Clear;
    }
    let text = message["errorMessage"].as_str().unwrap_or("unknown error");
    // omp ended the turn itself; no request failed, so a retry has nothing to clear.
    if message["errorFromAgentLoop"] == true {
        return Row::Fault(failed(text));
    }
    let flags = message["errorId"].as_i64().unwrap_or(0);
    // Without omp's fields, the engine opens the message with the response's status; one that
    // never got a response opens with `transport error:`.
    let status = message["errorStatus"]
        .as_u64()
        .and_then(|status| u16::try_from(status).ok())
        .or_else(|| text.split_once(':')?.0.trim().parse().ok())
        .filter(|status| (400..600).contains(status));
    Row::Fault(match status {
        _ if flags & OMP_USAGE_LIMIT != 0 => HealthKind::Quota { reset_at_ms: None },
        Some(429) => HealthKind::Quota { reset_at_ms: None },
        Some(408 | 500..) => HealthKind::UpstreamError { status },
        None if flags & (OMP_TRANSIENT | OMP_TIMEOUT) != 0
            || text.starts_with("transport error:") =>
        {
            HealthKind::UpstreamError { status: None }
        }
        _ => failed(text),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(kind: ReferenceNativeHistoryKind, rows: &[Value]) -> Option<HealthKind> {
        let lines: Vec<String> = rows.iter().map(Value::to_string).collect();
        turn_fault(kind, lines.join("\n").as_bytes()).map(|fault| fault.health)
    }

    fn pi(error: &str) -> Value {
        json!({"type": "message", "message": {
            "role": "assistant", "stopReason": "error", "errorMessage": error}})
    }

    #[test]
    fn each_agents_own_record_says_how_the_turn_closed() {
        let end = |kind, rows: &[Value]| {
            let lines: Vec<String> = rows.iter().map(Value::to_string).collect();
            turn_end(kind, lines.join("\n").as_bytes())
        };
        let claude = |stop: &str| {
            json!({"type": "assistant", "message": {"role": "assistant", "stop_reason": stop,
                "content": [{"type": "text", "text": "a"}]}})
        };
        let kind = ReferenceNativeHistoryKind::Claude;
        assert_eq!(end(kind, &[claude("end_turn")]), Some(TurnEnd::Completed));
        assert_eq!(end(kind, &[claude("tool_use")]), Some(TurnEnd::Open));
        let interrupted = json!({"type": "user", "message": {"role": "user",
            "content": [{"type": "text", "text": "[Request interrupted by user]"}]}});
        assert_eq!(
            end(kind, &[claude("tool_use"), interrupted]),
            Some(TurnEnd::Interrupted)
        );
        let event = |kind: &str| json!({"type": "event_msg", "payload": {"type": kind}});
        let kind = ReferenceNativeHistoryKind::Codex;
        assert_eq!(
            end(kind, &[event("task_complete")]),
            Some(TurnEnd::Completed)
        );
        assert_eq!(
            end(kind, &[event("turn_aborted")]),
            Some(TurnEnd::Interrupted)
        );
        let omo = |stop: &str| json!({"type": "message", "message": {"role": "assistant", "stopReason": stop}});
        let kind = ReferenceNativeHistoryKind::Omo;
        assert_eq!(end(kind, &[omo("stop")]), Some(TurnEnd::Completed));
        assert_eq!(end(kind, &[omo("aborted")]), Some(TurnEnd::Interrupted));
        assert_eq!(end(kind, &[omo("toolUse")]), Some(TurnEnd::Open));
    }

    #[test]
    fn claude_failures_are_read_from_their_typed_fields() {
        let kind = ReferenceNativeHistoryKind::Claude;
        let limit = json!({"type": "assistant", "isApiErrorMessage": true, "error": "rate_limit",
            "apiErrorStatus": 429, "quotaLimits": {"resetsAt": 1_796_785_800}});
        assert_eq!(
            read(kind, &[limit.clone(), json!({"type": "system"})]),
            Some(HealthKind::Quota {
                reset_at_ms: Some(1_796_785_800_000)
            })
        );
        let overloaded = json!({"type": "assistant", "isApiErrorMessage": true,
            "error": "server_error", "apiErrorStatus": 529});
        assert_eq!(
            read(kind, &[overloaded]),
            Some(HealthKind::UpstreamError { status: Some(529) })
        );
        let login = json!({"type": "assistant", "isApiErrorMessage": true,
            "error": "authentication_failed"});
        assert_eq!(read(kind, &[login]), Some(failed("authentication_failed")));
        assert_eq!(read(kind, &[limit.clone(), json!({"type": "user"})]), None);
        let mut subagent = limit;
        subagent["isSidechain"] = json!(true);
        assert_eq!(read(kind, &[json!({"type": "assistant"}), subagent]), None);
    }

    #[test]
    fn codex_failures_are_read_from_the_turn_that_completed() {
        let kind = ReferenceNativeHistoryKind::Codex;
        let done = |error: Value| json!({"type": "event_msg", "payload": {"type": "task_complete", "error": error}});
        assert_eq!(
            read(
                kind,
                &[done(
                    json!({"message": "limit", "codex_error_info": "usage_limit_exceeded"})
                )]
            ),
            Some(HealthKind::Quota { reset_at_ms: None })
        );
        assert_eq!(
            read(
                kind,
                &[done(json!({"message": "gone", "codex_error_info": {
                    "response_stream_disconnected": {"http_status_code": 502}}}))]
            ),
            Some(HealthKind::UpstreamError { status: Some(502) })
        );
        assert_eq!(
            read(
                kind,
                &[done(
                    json!({"message": "no such model", "codex_error_info": "model_not_found"})
                )]
            ),
            Some(failed("no such model"))
        );
        assert_eq!(
            read(
                kind,
                &[done(
                    json!({"message": "slow down", "codex_error_info": "rate_limit_exceeded"})
                )]
            ),
            Some(HealthKind::Quota { reset_at_ms: None })
        );
        assert_eq!(read(kind, &[done(Value::Null)]), None);
    }

    #[test]
    fn mhc_and_omp_failures_are_read_from_the_stop_reason() {
        for kind in [
            ReferenceNativeHistoryKind::Omo,
            ReferenceNativeHistoryKind::Omp,
            ReferenceNativeHistoryKind::Pi,
        ] {
            assert_eq!(
                read(kind, &[pi("503: {\"message\":\"no available accounts\"}")]),
                Some(HealthKind::UpstreamError { status: Some(503) })
            );
            assert_eq!(
                read(kind, &[pi("429: {\"message\":\"Too many requests\"}")]),
                Some(HealthKind::Quota { reset_at_ms: None })
            );
            assert_eq!(
                read(kind, &[pi("transport error: error sending request")]),
                Some(HealthKind::UpstreamError { status: None })
            );
            assert_eq!(
                read(kind, &[pi("401: unauthorized")]),
                Some(failed("401: unauthorized"))
            );
            let retried = json!({"type": "message", "message": {"role": "user"}});
            assert_eq!(read(kind, &[pi("503: down"), retried]), None);
            let aborted = json!({"type": "message", "message": {
                "role": "assistant", "stopReason": "aborted", "errorMessage": "stopped"}});
            assert_eq!(read(kind, &[aborted]), None);
        }
    }

    /// The rows omp writes: the status is a field, the message is the provider's own text.
    #[test]
    fn omp_failures_are_read_from_their_typed_fields() {
        let fault = |fields: Value| {
            let mut row = pi("Overloaded");
            for (key, value) in fields.as_object().unwrap() {
                row["message"][key] = value.clone();
            }
            read(ReferenceNativeHistoryKind::Omp, &[row])
        };
        assert_eq!(
            fault(json!({"errorStatus": 529})),
            Some(HealthKind::UpstreamError { status: Some(529) })
        );
        assert_eq!(
            fault(
                json!({"errorStatus": 429, "errorMessage": "rate_limit_error: too many requests"})
            ),
            Some(HealthKind::Quota { reset_at_ms: None })
        );
        assert_eq!(
            fault(json!({"errorStatus": 403, "errorId": 0x0008_1000})),
            Some(HealthKind::Quota { reset_at_ms: None })
        );
        assert_eq!(
            fault(json!({"errorId": 0x0002_1000})),
            Some(HealthKind::UpstreamError { status: None })
        );
        assert_eq!(
            fault(json!({"errorStatus": 413, "errorId": 0x8000_1000_u32})),
            Some(failed("Overloaded"))
        );
        assert_eq!(
            fault(json!({"errorId": 0x0002_1000, "errorFromAgentLoop": true})),
            Some(failed("Overloaded"))
        );
    }

    #[test]
    fn a_failure_keeps_its_id_until_the_next_one() {
        let id = |rows: &[Value]| {
            let lines: Vec<String> = rows.iter().map(Value::to_string).collect();
            turn_fault(ReferenceNativeHistoryKind::Omo, lines.join("\n").as_bytes())
                .map(|fault| (fault.id, fault.at_ms))
        };
        let mut first = pi("503: down");
        first["timestamp"] = json!("2026-12-25T10:00:00Z");
        let mut second = pi("503: down");
        second["timestamp"] = json!("2026-12-25T10:05:00Z");
        let silent = json!({"type": "custom"});
        let known = id(std::slice::from_ref(&first));
        assert_eq!(known.as_ref().unwrap().1, Some(1_798_192_800_000));
        assert_eq!(id(&[first.clone(), silent]), known);
        assert_ne!(id(&[first, second]), known);
    }

    #[test]
    fn a_window_that_opens_inside_a_row_still_reads_the_last_one() {
        let bytes = format!("half\":1}}\n{}\n", pi("502: bad gateway"));
        let fault = turn_fault(ReferenceNativeHistoryKind::Omo, bytes.as_bytes());
        assert_eq!(
            fault.map(|fault| fault.health),
            Some(HealthKind::UpstreamError { status: Some(502) })
        );
    }
}
