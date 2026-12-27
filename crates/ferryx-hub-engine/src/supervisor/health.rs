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

#[cfg(test)]
mod tests {
    use super::super::panel_contract::{default_rules, PendingPrompt, PromptOrigin, SessionRef};
    use super::*;

    /// 2023-11-14 22:13:20 UTC.
    const NOW: i64 = 1_700_000_000_000;

    fn session(state: &str, source: &str, typed: bool) -> FleetSession {
        FleetSession {
            session_ref: SessionRef::new("mac", "s1"),
            host_id: "mac".into(),
            host_label: "This Mac".into(),
            title: "t".into(),
            cwd: "/work".into(),
            agent: "claude".into(),
            state: state.into(),
            state_source: source.into(),
            screen_readable: true,
            event_sequence: typed.then_some(7),
            fault_id: None,
            fault_at_ms: None,
            conversation_id: None,
            agent_reported_at_ms: None,
            agent_released: None,
            agent_present: None,
            output_at_ms: None,
            screen_working: None,
            state_since_ms: None,
            screen_changed_at_ms: Some(NOW - 3_600_000),
            pending_prompt: None,
            last_assistant_line: Some("API Error: 429 rate limit exceeded".into()),
            updated_at_ms: NOW,
            stale: false,
            health: None,
            attention: None,
            reason: Some("502 Bad Gateway".into()),
            branch: None,
            episode_id: None,
            completed_at_ms: None,
            turn_duration_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
            outcome: None,
            workspace_id: None,
            settled_at_ms: None,
            snooze_until_ms: None,
            triage_revision: None,
            last_action: None,
            summary_text: None,
            summary_updated_at_ms: None,
            summary_stale: None,
            account_id: None,
            account_label: None,
            host_resource_ref: None,
            delivery_state: None,
            draft_held: None,
            unsupervised: None,
        }
    }

    fn quiet(ago_secs: i64) -> TypedReading {
        TypedReading {
            fresh_fault: false,
            quiet_since_ms: Some(NOW - ago_secs * 1000),
        }
    }

    fn classify(session: &FleetSession, typed: TypedReading) -> HealthKind {
        SessionHealthClassifier.classify(session, &typed, &default_rules(), NOW)
    }

    #[test]
    fn stall_needs_typed_provider_working_and_the_threshold() {
        let cases = [
            ("working", "provider", true, 300, true),
            ("working", "provider", true, 301, true),
            ("working", "provider", true, 240, false),
            ("working", "screen", true, 3600, false),
            ("working", "provider", false, 3600, false),
            ("idle", "provider", true, 3600, false),
            ("blocked", "provider", true, 3600, false),
        ];
        for (state, source, typed, ago, stalled) in cases {
            let got = classify(&session(state, source, typed), quiet(ago));
            let want = if stalled {
                HealthKind::Stalled {
                    since_ms: NOW - ago * 1000,
                }
            } else {
                HealthKind::Healthy
            };
            assert_eq!(got, want, "{state}/{source}/{typed}/{ago}s");
        }
        assert_eq!(
            classify(
                &session("working", "provider", true),
                TypedReading::default()
            ),
            HealthKind::Healthy,
            "no typed clock yet"
        );
    }

    #[test]
    fn stall_threshold_comes_from_the_rule() {
        let mut rules = default_rules();
        let rule = rules
            .iter_mut()
            .find(|rule| rule.kind == RuleKind::StallRestart)
            .unwrap();
        rule.params = serde_json::json!({ "thresholdSecs": 60, "maxRestarts": 1 });
        let working = session("working", "provider", true);
        assert_eq!(
            SessionHealthClassifier.classify(&working, &quiet(90), &rules, NOW),
            HealthKind::Stalled {
                since_ms: NOW - 90_000
            }
        );
        assert_eq!(
            SessionHealthClassifier.classify(&working, &quiet(90), &[], NOW),
            HealthKind::Healthy
        );
    }

    #[test]
    fn only_a_fresh_typed_fault_is_a_fault() {
        let fresh = TypedReading {
            fresh_fault: true,
            quiet_since_ms: Some(NOW),
        };
        for fault in [
            HealthKind::Quota {
                reset_at_ms: Some(NOW + 180_000),
            },
            HealthKind::Quota { reset_at_ms: None },
            HealthKind::UpstreamError { status: Some(502) },
            HealthKind::UpstreamError { status: None },
        ] {
            let mut typed = session("idle", "provider", true);
            typed.health = Some(fault.clone());
            assert_eq!(classify(&typed, fresh), fault, "{fault:?}");
            // An already-consumed fault is not news.
            assert_eq!(
                classify(&typed, TypedReading::default()),
                HealthKind::Healthy
            );
            // The same report without typed provenance is observe-only.
            let mut blind = typed.clone();
            blind.event_sequence = None;
            assert_eq!(classify(&blind, fresh), HealthKind::Healthy, "{fault:?}");
            let mut screen = typed.clone();
            screen.state_source = "screen".into();
            assert_eq!(classify(&screen, fresh), HealthKind::Healthy, "{fault:?}");
        }
    }

    #[test]
    fn screen_text_alone_is_never_a_fault() {
        // The session's screen-derived lines name a 429 and a 502; nothing typed reported one.
        let typed = session("idle", "provider", true);
        let fresh = TypedReading {
            fresh_fault: true,
            quiet_since_ms: Some(NOW),
        };
        assert_eq!(classify(&typed, fresh), HealthKind::Healthy);
        assert_eq!(
            classify(&session("idle", "screen", false), fresh),
            HealthKind::Healthy
        );
    }

    #[test]
    fn failed_comes_from_daemon_telemetry() {
        let mut failed = session("unknown", "provider", true);
        failed.health = Some(HealthKind::Failed {
            reason: "the agent exited".into(),
        });
        assert_eq!(
            classify(&failed, TypedReading::default()),
            HealthKind::Failed {
                reason: "the agent exited".into()
            }
        );
    }

    #[test]
    fn reset_at_from_text_reads_the_newest_reset_line() {
        assert_eq!(
            reset_at_from_text("Quota hit. Try again in 3 minutes\n", NOW),
            Some(NOW + 180_000)
        );
        assert_eq!(
            reset_at_from_text("retry-after: 120\nTry again in 1 hour", NOW),
            Some(NOW + 3_600_000)
        );
        assert_eq!(
            reset_at_from_text("quota exceeded\nno time given", NOW),
            None
        );
        assert_eq!(reset_at_from_text("", NOW), None);
        // A wall-clock reset is the next such time in UTC.
        assert_eq!(
            reset_at_from_text("Usage limit reached, resets at 11pm", NOW),
            Some(1_699_920_000_000 + 23 * 3_600_000)
        );
    }

    #[test]
    fn every_session_the_supervisor_cannot_act_on_has_a_reason() {
        for agent in ["claude", "codex", "mhc", "omp"] {
            let mut known = session("working", "provider", true);
            known.agent = agent.to_owned();
            assert_eq!(unsupervised(&known), None, "{agent}");
            known.state_source = "screen".to_owned();
            assert_eq!(unsupervised(&known), Some(Unsupervised::NoAgentEvents));
            known.pending_prompt = Some(PendingPrompt {
                prompt_id: "p1".into(),
                kind: "approval".into(),
                question: "Run it?".into(),
                command: None,
                options: vec!["Yes".into(), "No".into()],
                screen_revision: Some("r1".into()),
                origin: PromptOrigin::Screen,
                replace_key: None,
                blocking: false,
                secret_meta: None,
            });
            assert_eq!(unsupervised(&known), Some(Unsupervised::NoAgentEvents));
            // The agent does report; only this prompt was read off its screen.
            known.agent_reported_at_ms = Some(NOW - 1_000);
            assert_eq!(unsupervised(&known), Some(Unsupervised::PromptNotReported));
            known.stale = true;
            assert_eq!(unsupervised(&known), Some(Unsupervised::HostUnreachable));
        }
        let mut other = session("working", "provider", true);
        other.agent = "aider".to_owned();
        assert_eq!(unsupervised(&other), Some(Unsupervised::UnknownAgent));
    }
}
