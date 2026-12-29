//! Structured child-result reporting and 3-way exit-without-report classification.
//!
//! Delegated child sessions (`agents spawn` and hub lanes) return a typed [`ChildResultReport`]
//! rather than relying on raw screen scraping. When a child exits without submitting a report,
//! [`classify_exit_without_report`] classifies the exit into one of three mutually exclusive
//! reasons ([`ExitWithoutReportReason`]) across local, paired remote, and Windows hosts.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Capability string advertised alongside [`crate::AGENT_CONTROL_SPAWN_CAPABILITY`] when a host
/// supports structured [`ChildResultReport`] forwarding and 3-way exit-without-report
/// classification. Advertised on macOS, Linux, and Windows alike (never Unix-only).
pub const AGENT_CONTROL_CHILD_RESULT_CAPABILITY: &str = "agentControlChildResultV1";

/// Maximum characters allowed in [`ChildResultReport::summary`].
pub const MAX_CHILD_RESULT_SUMMARY_CHARS: usize = 4_000;

/// Maximum artifact entries allowed in [`ChildResultReport::artifacts`].
pub const MAX_CHILD_RESULT_ARTIFACTS: usize = 32;

/// Maximum characters allowed in one artifact entry.
pub const MAX_CHILD_RESULT_ARTIFACT_CHARS: usize = 512;

/// Maximum characters allowed in a session identifier inside a result report.
pub const MAX_CHILD_RESULT_ID_CHARS: usize = 256;

/// Why a delegated child session exited without submitting a structured [`ChildResultReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitWithoutReportReason {
    /// The child received its instruction, then crashed, was signalled/killed, exited with a
    /// non-zero status, or vanished mid-turn before finishing.
    ProcessExit,
    /// The parent's instruction was never confirmed received by the child (e.g.
    /// `TURN_NOT_OBSERVED`, `PANE_NOT_READY`, `FOREIGN_INPUT`, or an unconfirmed/refused send)
    /// before the child exited.
    InstructionNotReceived,
    /// The child received its instruction and exited cleanly without ever submitting a structured
    /// [`ChildResultReport`].
    SilentExit,
}

impl ExitWithoutReportReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProcessExit => "process_exit",
            Self::InstructionNotReceived => "instruction_not_received",
            Self::SilentExit => "silent_exit",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "process_exit" => Some(Self::ProcessExit),
            "instruction_not_received" => Some(Self::InstructionNotReceived),
            "silent_exit" => Some(Self::SilentExit),
            _ => None,
        }
    }
}

impl fmt::Display for ExitWithoutReportReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Terminal or attention status carried by a [`ChildResultReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildResultStatus {
    Completed,
    Failed,
    Blocked,
    ExitedWithoutReport,
}

impl ChildResultStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::ExitedWithoutReport => "exited_without_report",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "blocked" => Some(Self::Blocked),
            "exited_without_report" => Some(Self::ExitedWithoutReport),
            _ => None,
        }
    }
}

impl fmt::Display for ChildResultStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured result envelope returned from a delegated child session to its parent.
///
/// Primary report channel for `agents spawn` and hub lanes across local, paired remote, and
/// Windows hosts — never falls back to raw screen scraping as the primary channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildResultReport {
    pub session_id: String,
    pub parent_session_id: String,
    pub status: ChildResultStatus,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_classification: Option<ExitWithoutReportReason>,
}

impl ChildResultReport {
    /// Construct a structured completion report (`status = Completed`, no exit classification).
    pub fn completed(
        session_id: impl Into<String>,
        parent_session_id: impl Into<String>,
        summary: impl Into<String>,
        artifacts: Vec<String>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            parent_session_id: parent_session_id.into(),
            status: ChildResultStatus::Completed,
            summary: summary.into(),
            artifacts,
            exit_classification: None,
        }
    }

    /// Construct a structured failure report (`status = Failed`).
    pub fn failed(
        session_id: impl Into<String>,
        parent_session_id: impl Into<String>,
        summary: impl Into<String>,
        artifacts: Vec<String>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            parent_session_id: parent_session_id.into(),
            status: ChildResultStatus::Failed,
            summary: summary.into(),
            artifacts,
            exit_classification: None,
        }
    }

    /// Construct a structured report-less exit report (`status = ExitedWithoutReport`).
    pub fn exited_without_report(
        session_id: impl Into<String>,
        parent_session_id: impl Into<String>,
        reason: ExitWithoutReportReason,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            parent_session_id: parent_session_id.into(),
            status: ChildResultStatus::ExitedWithoutReport,
            summary: summary.into(),
            artifacts: Vec::new(),
            exit_classification: Some(reason),
        }
    }

    /// Validate structural invariants to reject malformed or self-contradictory reports.
    pub fn validate(&self) -> Result<(), String> {
        validate_id("session_id", &self.session_id)?;
        validate_id("parent_session_id", &self.parent_session_id)?;
        if self.session_id == self.parent_session_id {
            return Err("session_id and parent_session_id must differ".into());
        }
        if self.summary.contains('\0') {
            return Err("summary must not contain NUL bytes".into());
        }
        if self.summary.chars().count() > MAX_CHILD_RESULT_SUMMARY_CHARS {
            return Err(format!(
                "summary exceeds {MAX_CHILD_RESULT_SUMMARY_CHARS} characters"
            ));
        }
        if self.artifacts.len() > MAX_CHILD_RESULT_ARTIFACTS {
            return Err(format!(
                "artifacts exceeds {MAX_CHILD_RESULT_ARTIFACTS} entries"
            ));
        }
        for artifact in &self.artifacts {
            if artifact.trim().is_empty() {
                return Err("artifact entry must not be empty".into());
            }
            if artifact.chars().any(char::is_control) {
                return Err("artifact entry must not contain control characters".into());
            }
            if artifact.chars().count() > MAX_CHILD_RESULT_ARTIFACT_CHARS {
                return Err(format!(
                    "artifact entry exceeds {MAX_CHILD_RESULT_ARTIFACT_CHARS} characters"
                ));
            }
        }
        match (self.status, self.exit_classification) {
            (ChildResultStatus::ExitedWithoutReport, None) => {
                return Err("exited_without_report requires exit_classification".into());
            }
            (
                ChildResultStatus::Completed
                | ChildResultStatus::Failed
                | ChildResultStatus::Blocked,
                Some(_),
            ) => {
                return Err(format!(
                    "{} report must not carry exit_classification",
                    self.status
                ));
            }
            _ => {}
        }
        Ok(())
    }
}

fn validate_id(field: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("{field} must not contain control characters"));
    }
    if value.chars().count() > MAX_CHILD_RESULT_ID_CHARS {
        return Err(format!(
            "{field} exceeds {MAX_CHILD_RESULT_ID_CHARS} characters"
        ));
    }
    Ok(())
}

/// Signals observed when a delegated child exits without submitting a structured report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildExitContext {
    /// Whether the delegated instruction was confirmed received / started by the child
    /// (e.g. `DeliveryReport::Started` or `SendOutcome::Started`).
    #[serde(default)]
    pub instruction_confirmed: bool,
    /// Optional delivery refusal / uncertain code (`TURN_NOT_OBSERVED`, `PANE_NOT_READY`,
    /// `FOREIGN_INPUT`, `START_RECEIPT_MISSING`, `OPERATION_OUTCOME_UNKNOWN`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_code: Option<String>,
    /// Process exit status code when available (`Some(0)` = clean exit; non-zero = abnormal).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// True when terminated by signal (Unix) or abnormal kill / forced termination (Windows).
    #[serde(default)]
    pub terminated_by_signal: bool,
    /// True when the child was still mid-turn (`Working` or `Blocked`) when it exited.
    #[serde(default)]
    pub exited_mid_turn: bool,
}

/// Classify a report-less child exit into one of the three [`ExitWithoutReportReason`] buckets.
///
/// Invariant order:
/// 1. Any unconfirmed/refused delivery (`!instruction_confirmed` or a non-empty `delivery_code`
///    such as `TURN_NOT_OBSERVED` / `PANE_NOT_READY`) ALWAYS maps to
///    [`ExitWithoutReportReason::InstructionNotReceived`] — never `SilentExit`.
/// 2. After confirmed instruction receipt, any abnormal termination (`terminated_by_signal`,
///    non-zero `exit_code`, or `exited_mid_turn`) maps to [`ExitWithoutReportReason::ProcessExit`].
/// 3. Otherwise (instruction confirmed and clean exit without a report) maps to
///    [`ExitWithoutReportReason::SilentExit`].
pub fn classify_exit_without_report(ctx: &ChildExitContext) -> ExitWithoutReportReason {
    let has_delivery_failure = ctx
        .delivery_code
        .as_deref()
        .is_some_and(|code| !code.trim().is_empty());
    if !ctx.instruction_confirmed || has_delivery_failure {
        return ExitWithoutReportReason::InstructionNotReceived;
    }
    if ctx.terminated_by_signal
        || ctx.exit_code.is_some_and(|code| code != 0)
        || ctx.exited_mid_turn
    {
        return ExitWithoutReportReason::ProcessExit;
    }
    ExitWithoutReportReason::SilentExit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_without_report_reason_serializes_in_snake_case() {
        for (reason, wire) in [
            (ExitWithoutReportReason::ProcessExit, "process_exit"),
            (
                ExitWithoutReportReason::InstructionNotReceived,
                "instruction_not_received",
            ),
            (ExitWithoutReportReason::SilentExit, "silent_exit"),
        ] {
            assert_eq!(reason.as_str(), wire);
            assert_eq!(reason.to_string(), wire);
            assert_eq!(ExitWithoutReportReason::parse(wire), Some(reason));
            let json = serde_json::to_value(reason).unwrap();
            assert_eq!(json, serde_json::json!(wire));
            assert_eq!(
                serde_json::from_value::<ExitWithoutReportReason>(json).unwrap(),
                reason
            );
        }
        assert_eq!(ExitWithoutReportReason::parse("unknown"), None);
        assert!(
            serde_json::from_value::<ExitWithoutReportReason>(serde_json::json!("unknown"))
                .is_err()
        );
    }

    #[test]
    fn child_result_report_round_trips_and_validates() {
        let report = ChildResultReport::completed(
            "child-1",
            "parent-1",
            "Implemented parser and tests",
            vec!["src/parser.rs".into(), "commit:abc1234".into()],
        );
        assert_eq!(report.validate(), Ok(()));
        let wire = serde_json::to_value(&report).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "sessionId": "child-1",
                "parentSessionId": "parent-1",
                "status": "completed",
                "summary": "Implemented parser and tests",
                "artifacts": ["src/parser.rs", "commit:abc1234"]
            })
        );
        assert_eq!(
            serde_json::from_value::<ChildResultReport>(wire).unwrap(),
            report
        );

        let exited = ChildResultReport::exited_without_report(
            "child-2",
            "parent-1",
            ExitWithoutReportReason::InstructionNotReceived,
            "TURN_NOT_OBSERVED before child exited",
        );
        assert_eq!(exited.validate(), Ok(()));
        let wire_exited = serde_json::to_value(&exited).unwrap();
        assert_eq!(wire_exited["status"], "exited_without_report");
        assert_eq!(
            wire_exited["exitClassification"],
            "instruction_not_received"
        );
    }

    #[test]
    fn malformed_child_result_reports_are_rejected() {
        // Self-parenting
        let self_parent = ChildResultReport::completed("s1", "s1", "ok", vec![]);
        assert!(self_parent.validate().is_err());

        // Empty session or parent
        assert!(ChildResultReport::completed("", "p1", "ok", vec![])
            .validate()
            .is_err());
        assert!(ChildResultReport::completed("c1", "  ", "ok", vec![])
            .validate()
            .is_err());

        // NUL byte in summary
        assert!(
            ChildResultReport::completed("c1", "p1", "bad\0text", vec![])
                .validate()
                .is_err()
        );

        // Control char in artifact
        assert!(
            ChildResultReport::completed("c1", "p1", "ok", vec!["a\nb".into()])
                .validate()
                .is_err()
        );

        // ExitedWithoutReport missing classification
        let missing_cls = ChildResultReport {
            session_id: "c1".into(),
            parent_session_id: "p1".into(),
            status: ChildResultStatus::ExitedWithoutReport,
            summary: "gone".into(),
            artifacts: vec![],
            exit_classification: None,
        };
        assert!(missing_cls.validate().is_err());

        // Completed with exit_classification
        let contradictory = ChildResultReport {
            session_id: "c1".into(),
            parent_session_id: "p1".into(),
            status: ChildResultStatus::Completed,
            summary: "done".into(),
            artifacts: vec![],
            exit_classification: Some(ExitWithoutReportReason::SilentExit),
        };
        assert!(contradictory.validate().is_err());
    }

    #[test]
    fn three_way_exit_classifier_enforces_precedence_invariants() {
        // 1. TURN_NOT_OBSERVED + clean exit -> InstructionNotReceived (never SilentExit)
        assert_eq!(
            classify_exit_without_report(&ChildExitContext {
                instruction_confirmed: false,
                delivery_code: Some("TURN_NOT_OBSERVED".into()),
                exit_code: Some(0),
                terminated_by_signal: false,
                exited_mid_turn: false,
            }),
            ExitWithoutReportReason::InstructionNotReceived
        );

        // Even if caller mistakenly sets instruction_confirmed=true alongside TURN_NOT_OBSERVED,
        // delivery_code still wins.
        assert_eq!(
            classify_exit_without_report(&ChildExitContext {
                instruction_confirmed: true,
                delivery_code: Some("TURN_NOT_OBSERVED".into()),
                exit_code: Some(0),
                terminated_by_signal: false,
                exited_mid_turn: false,
            }),
            ExitWithoutReportReason::InstructionNotReceived
        );

        // PANE_NOT_READY -> InstructionNotReceived
        assert_eq!(
            classify_exit_without_report(&ChildExitContext {
                instruction_confirmed: false,
                delivery_code: Some("PANE_NOT_READY".into()),
                exit_code: None,
                terminated_by_signal: false,
                exited_mid_turn: false,
            }),
            ExitWithoutReportReason::InstructionNotReceived
        );

        // 2. Confirmed instruction + non-zero exit / signal / mid-turn -> ProcessExit
        assert_eq!(
            classify_exit_without_report(&ChildExitContext {
                instruction_confirmed: true,
                delivery_code: None,
                exit_code: Some(137),
                terminated_by_signal: false,
                exited_mid_turn: false,
            }),
            ExitWithoutReportReason::ProcessExit
        );
        assert_eq!(
            classify_exit_without_report(&ChildExitContext {
                instruction_confirmed: true,
                delivery_code: None,
                exit_code: None,
                terminated_by_signal: true,
                exited_mid_turn: false,
            }),
            ExitWithoutReportReason::ProcessExit
        );
        assert_eq!(
            classify_exit_without_report(&ChildExitContext {
                instruction_confirmed: true,
                delivery_code: None,
                exit_code: Some(0),
                terminated_by_signal: false,
                exited_mid_turn: true,
            }),
            ExitWithoutReportReason::ProcessExit
        );

        // 3. Confirmed instruction + clean exit + not mid-turn -> SilentExit
        assert_eq!(
            classify_exit_without_report(&ChildExitContext {
                instruction_confirmed: true,
                delivery_code: None,
                exit_code: Some(0),
                terminated_by_signal: false,
                exited_mid_turn: false,
            }),
            ExitWithoutReportReason::SilentExit
        );
    }
}
