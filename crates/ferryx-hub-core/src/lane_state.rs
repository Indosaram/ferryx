//! Pure lane lifecycle status vocabulary and transition error lifted to the core layer so
//! [`crate::error::HubError`] and all upper hub crates share one canonical definition.
use std::str::FromStr;

use thiserror::Error;

/// Wire code of a drive, reopen or send refused because the lane is legacy history.
pub const LEGACY_LANE_HISTORICAL: &str = "LEGACY_LANE_HISTORICAL";

/// Lane lifecycle. `verified_done` is reachable only from `done_claimed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneStatus {
    Queued,
    Working,
    Blocked,
    DoneClaimed,
    NotDone,
    VerifiedDone,
    Closed,
    Failed,
}

impl LaneStatus {
    pub const ALL: [LaneStatus; 8] = [
        LaneStatus::Queued,
        LaneStatus::Working,
        LaneStatus::Blocked,
        LaneStatus::DoneClaimed,
        LaneStatus::NotDone,
        LaneStatus::VerifiedDone,
        LaneStatus::Closed,
        LaneStatus::Failed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LaneStatus::Queued => "queued",
            LaneStatus::Working => "working",
            LaneStatus::Blocked => "blocked",
            LaneStatus::DoneClaimed => "done_claimed",
            LaneStatus::NotDone => "not_done",
            LaneStatus::VerifiedDone => "verified_done",
            LaneStatus::Closed => "closed",
            LaneStatus::Failed => "failed",
        }
    }

    pub fn allowed_from(self, reason: Option<&str>) -> &'static [LaneStatus] {
        match self {
            LaneStatus::Queued => &[],
            LaneStatus::Working => &[
                LaneStatus::Queued,
                LaneStatus::Blocked,
                LaneStatus::NotDone,
                LaneStatus::Closed,
                LaneStatus::Failed,
            ],
            LaneStatus::Blocked => {
                if reason == Some("needs a verifiable done check") {
                    &[LaneStatus::Queued, LaneStatus::Working, LaneStatus::NotDone]
                } else {
                    &[LaneStatus::Working]
                }
            }
            LaneStatus::DoneClaimed => &[
                LaneStatus::Working,
                LaneStatus::Blocked,
                // A rejected claim can be settled again when new evidence arrives.
                LaneStatus::NotDone,
            ],
            LaneStatus::NotDone => &[LaneStatus::DoneClaimed],
            LaneStatus::VerifiedDone => {
                // A goal contract's blind convergence check is itself the verification, and a
                // queued lane is one whose goal completed before it ever started: migration 0067
                // repairs such a lane the same way.
                if reason == Some(GOAL_CONVERGED_REASON) {
                    &[
                        LaneStatus::Queued,
                        LaneStatus::DoneClaimed,
                        LaneStatus::Working,
                        LaneStatus::Blocked,
                        LaneStatus::NotDone,
                    ]
                } else {
                    &[LaneStatus::DoneClaimed]
                }
            }
            LaneStatus::Closed => {
                if reason.is_some_and(|reason| reason.starts_with("forced:")) {
                    &[LaneStatus::Working, LaneStatus::VerifiedDone]
                } else {
                    &[LaneStatus::VerifiedDone]
                }
            }
            LaneStatus::Failed => {
                // An owner stop is the goal's cancel: it ends the lane wherever the lane was.
                if reason == Some(GOAL_CANCELLED_REASON) {
                    &[
                        LaneStatus::Queued,
                        LaneStatus::Working,
                        LaneStatus::Blocked,
                        LaneStatus::DoneClaimed,
                        LaneStatus::NotDone,
                    ]
                } else {
                    &[LaneStatus::Queued, LaneStatus::Working, LaneStatus::Blocked]
                }
            }
        }
    }

    pub fn can_transition_to(self, to: LaneStatus, reason: Option<&str>) -> bool {
        to.allowed_from(reason).contains(&self)
    }
}

impl std::fmt::Display for LaneStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("unknown lane status: {0}")]
pub struct UnknownLaneStatus(pub String);

/// Transition reason of a lane whose goal contract converged on Ferryx-attested evidence.
pub const GOAL_CONVERGED_REASON: &str = "goal_converged";

/// Transition reason of a lane ended by its supervisor goal's cancel: the owner stopped the goal,
/// so the lane ends as failed wherever it was in the table.
pub const GOAL_CANCELLED_REASON: &str = "goal_cancelled";

impl FromStr for LaneStatus {
    type Err = UnknownLaneStatus;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "queued" => Ok(LaneStatus::Queued),
            "working" => Ok(LaneStatus::Working),
            "blocked" => Ok(LaneStatus::Blocked),
            "done_claimed" => Ok(LaneStatus::DoneClaimed),
            "not_done" => Ok(LaneStatus::NotDone),
            "verified_done" => Ok(LaneStatus::VerifiedDone),
            "closed" => Ok(LaneStatus::Closed),
            "failed" => Ok(LaneStatus::Failed),
            other => Err(UnknownLaneStatus(other.to_owned())),
        }
    }
}

#[derive(Debug, Error)]
pub enum LaneTransitionError {
    #[error("illegal lane transition from {from:?} to {to:?} (reason: {reason:?})")]
    IllegalTransition {
        from: Option<LaneStatus>,
        to: LaneStatus,
        reason: Option<String>,
    },
    #[error("lane not found: {0}")]
    LaneNotFound(String),
    #[error("storage error: {0}")]
    Storage(String),
}

/// Free text must never equal a reason that settlement bookkeeping matches on.
pub fn safe_reason(text: &str) -> String {
    match text {
        "reopened" | "settlement_started" | "escalated" => format!("note: {text}"),
        _ => text.to_owned(),
    }
}

/// Stops the clocks of `lane`'s run at `now_ms`: a run that is held spends none of its time. Nothing is due meanwhile, so `deadline_at_ms` holds the time of the stop as a negative
/// number until [`restart_clocks`]; it goes with the row to a restarted hub or another computer.
pub async fn stop_clocks_in(
    conn: &mut sqlx::SqliteConnection,
    lane: &str,
    now_ms: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE lane_oversight SET deadline_at_ms = -?
          WHERE lane_key = ? AND ended = 0 AND (deadline_at_ms IS NULL OR deadline_at_ms >= 0)",
    )
    .bind(now_ms)
    .bind(lane)
    .execute(conn)
    .await?;
    Ok(())
}
