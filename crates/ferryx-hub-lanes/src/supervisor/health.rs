//! Pure session health classification (plan task 3, G3, D4) from typed agent events only.
//!
//! No IO and no clock: the caller passes the session, its [`TypedReading`], the standing rules
//! and `now_ms`. Screen text is never an input ("screen text is never evidence"): a 429 or 502
//! printed in a pane is not a fault until the agent itself reports it as a typed event (a
//! Claude `StopFailure` hook, an agent-state error report), which the daemon carries in the
//! session's `health` as `quota` or `upstreamError`.
//!
//! A session without typed provenance (no `eventSequence`, or a `screen`/`none` state source)
//! is observe-only: the recovery scheduler never calls this for it.
//!
//! Precedence: a fresh typed fault (quota, then upstream), then stalled, then failed. A stall is
//! a judgment, not a state (D4): provider-reported `working`, with a running turn on the screen,
//! while neither the agent reported nor its terminal printed anything for the `stallRestart`
//! threshold. A long silent tool call redraws the agent's timer, and a turn the owner interrupted
//! leaves the screen, so neither is a stall. Without that evidence there is no quiet clock.
//!
//! A quota fault without a reset time yields `Quota { reset_at_ms: None }`; the recovery
//! scheduler applies the `quotaResume` fallback, not the classifier.
use std::sync::OnceLock;

use regex::Regex;

use crate::lanes::oversight::Backend;

use super::panel_contract::{
    FleetSession, HealthClassifier, HealthKind, RuleKind, StandingRule, TypedReading, Unsupervised,
};

/// How many trailing lines of a supervisor error text [`reset_at_from_text`] inspects.
const TAIL_LINES: usize = 40;
/// `stallRestart` threshold when no rule sets one (D2 default, seconds).
pub use ferryx_hub_proto::supervisor::DEFAULT_STALL_SECS;
const DAY_MS: i64 = 86_400_000;

/// Whether `session` carries typed agent-event provenance a supervisor decision may act on.
pub fn typed_provenance(session: &FleetSession) -> bool {
    session.event_sequence.is_some() && session.state_source == "provider"
}

/// Why the supervisor cannot act on `session`, or `None` when it can. Prompt answering and
/// recovery refuse for these same reasons, so what the owner is shown is what happens.
pub fn unsupervised(session: &FleetSession) -> Option<Unsupervised> {
    if session.stale {
        Some(Unsupervised::HostUnreachable)
    } else if !Backend::of_pane(&session.agent, true).typed_events() {
        Some(Unsupervised::UnknownAgent)
    } else if !typed_provenance(session) {
        let reports = session.agent_reported_at_ms.is_some();
        if reports && session.state_source == "screen" && session.pending_prompt.is_some() {
            Some(Unsupervised::PromptNotReported)
        } else {
            Some(Unsupervised::NoAgentEvents)
        }
    } else {
        None
    }
}

/// Classifies typed sessions from their typed fault and typed event clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SessionHealthClassifier;

impl HealthClassifier for SessionHealthClassifier {
    fn classify(
        &self,
        session: &FleetSession,
        typed: &TypedReading,
        rules: &[StandingRule],
        now_ms: i64,
    ) -> HealthKind {
        if !typed_provenance(session) {
            return HealthKind::Healthy;
        }
        if typed.fresh_fault {
            if let Some(fault @ (HealthKind::Quota { .. } | HealthKind::UpstreamError { .. })) =
                &session.health
            {
                return fault.clone();
            }
        }
        if session.state == "working" {
            if let Some(since) = typed.quiet_since_ms {
                let threshold_ms = stall_threshold_secs(rules).saturating_mul(1000);
                if now_ms.saturating_sub(since) >= threshold_ms {
                    return HealthKind::Stalled { since_ms: since };
                }
            }
        }
        if let Some(failed @ HealthKind::Failed { .. }) = &session.health {
            return failed.clone();
        }
        HealthKind::Healthy
    }
}

fn stall_threshold_secs(rules: &[StandingRule]) -> i64 {
    rules
        .iter()
        .find(|rule| rule.kind == RuleKind::StallRestart)
        .and_then(|rule| rule.params.get("thresholdSecs"))
        .and_then(serde_json::Value::as_i64)
        .filter(|secs| *secs > 0)
        .unwrap_or(DEFAULT_STALL_SECS)
}

fn cached(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("health regex is valid"))
}

/// Reset instant named anywhere in the last [`TAIL_LINES`] lines of `text` (newest line
/// first), or `None`. Only for the supervisor's own model-call error text (a goal pass deferred
/// by its usage limit), never for a worker's screen.
pub fn reset_at_from_text(text: &str, now_ms: i64) -> Option<i64> {
    text.lines()
        .rev()
        .take(TAIL_LINES)
        .map(str::to_ascii_lowercase)
        .find_map(|line| parse_reset(&line, now_ms))
}

fn parse_reset(line: &str, now_ms: i64) -> Option<i64> {
    static RETRY_AFTER: OnceLock<Regex> = OnceLock::new();
    static RELATIVE: OnceLock<Regex> = OnceLock::new();
    static CLOCK: OnceLock<Regex> = OnceLock::new();
    if let Some(caps) = cached(&RETRY_AFTER, r"retry-after:?\s*(\d+)").captures(line) {
        let secs: i64 = caps[1].parse().ok()?;
        return Some(now_ms.saturating_add(secs.saturating_mul(1000)));
    }
    if let Some(caps) = cached(
        &RELATIVE,
        r"(?:try again|retry|resets?|available again)\s+(?:again\s+)?in\s+(?:about\s+)?(\d+)\s*(seconds?|secs?|minutes?|mins?|hours?|hrs?|s|m|h)\b",
    )
    .captures(line)
    {
        let amount: i64 = caps[1].parse().ok()?;
        let unit_ms: i64 = match caps[2].chars().next()? {
            's' => 1_000,
            'm' => 60_000,
            _ => 3_600_000,
        };
        return Some(now_ms.saturating_add(amount.saturating_mul(unit_ms)));
    }
    let caps = cached(
        &CLOCK,
        r"resets?(?:\s+at)?\s+(\d{1,2})(?::(\d{2}))?\s*(am|pm)?\b",
    )
    .captures(line)?;
    if caps.get(2).is_none() && caps.get(3).is_none() {
        return None;
    }
    let mut hour: i64 = caps[1].parse().ok()?;
    let minute: i64 = caps.get(2).map_or(Some(0), |m| m.as_str().parse().ok())?;
    if let Some(meridiem) = caps.get(3) {
        if !(1..=12).contains(&hour) {
            return None;
        }
        hour %= 12;
        if meridiem.as_str() == "pm" {
            hour += 12;
        }
    }
    if hour > 23 || minute > 59 {
        return None;
    }
    let time_of_day = (hour * 60 + minute) * 60_000;
    let candidate = now_ms.div_euclid(DAY_MS) * DAY_MS + time_of_day;
    Some(if candidate > now_ms {
        candidate
    } else {
        candidate + DAY_MS
    })
}
