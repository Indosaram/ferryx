//! The one settlement gate every path that can mark a lane done goes through.
//!
//! A done claim is a *claim*, not a verdict. [`claim_done`] records the evidence and the claim
//! time, opens an objection window ([`OBJECTION_WINDOW_SECS`]), tells the lead once, and tells
//! the lane the UTC instant it will close unless the lead objects. [`settle_claim`] runs only
//! after that window and re-checks the world live, in this order:
//!
//! 1. **No unsent work** — [`super::settle_worktree::worktree_reasons`], hardened: `GIT_*`
//!    overrides cleared, `LC_ALL=C`, and an unreadable git state counts as unsent work.
//! 2. **Every done signal passes now** — [`super::signals::check_signals_for_host`], never a
//!    cached reading from claim time.
//! 3. **No undelivered accepted message** — a lane event the lead never received, or an
//!    instruction a worker took but never started.
//!
//! Any failure is an automatic objection: the lane goes `NotDone` naming the reasons. A pass
//! records the close intent ([`settle_close::record_close_intent`]) *before* the lane closes, so
//! a crash between the checks and the close resumes the same close instead of re-running the
//! checks to a different outcome.
//!
//! A supervisor goal's lane settles here too ([`crate::supervisor::settlement`]): its converged
//! grading is a done claim through [`claim_done`], and when the window closes the checks are its
//! live contract's typed requirement checks, a pass completes the goal and records the close
//! intent in one transaction, and a failure or an objection sends the goal back to its worker.
//! Model grading is advisory input and never a settlement by itself.
//!
//! The window is durable on the lane row (`claim_objection_until`, migration 0064). Goal windows
//! and any other lane's are closed by the hub's watchdog through [`settle_due`].
use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

pub use super::settle_checks::live_reasons;
use super::settle_close::{announce, CLAIM_EVENT, OBJECTION_EVENT};
use super::settle_stop::SessionStopper;
use super::signals::parse_signals;
use super::state::{transition, LaneStatus};
use crate::error::{HubError, Result};
use crate::storage::now_rfc3339;

/// The close half of the gate, re-exported where callers already look for the settlement.
pub use super::settle_close::{
    close_intent, close_intent_json_for, finish_close, record_close_intent, CloseRequest,
};

/// How long the lead may object to a done claim before it settles: five minutes.
pub const OBJECTION_WINDOW_SECS: i64 = 300;

/// Transition reasons of a claim, an objection and a settlement.
pub const CLAIM_REASON: &str = "claim";
pub const OBJECTION_REASON: &str = "claim objected";
pub const SETTLED_REASON: &str = "settlement_started";

/// The lane a settlement acts on: its key and the working directory to check.
#[derive(Debug, Clone, Copy)]
pub struct SettleTarget<'a> {
    pub key: &'a str,
    pub cwd: &'a str,
}

/// A done claim as the lane runner read it. `advisory` is the model's opinion of the evidence:
/// recorded for the lead, never a reason to settle.
#[derive(Debug, Clone, Copy)]
pub struct ClaimRequest<'a> {
    pub target: SettleTarget<'a>,
    pub evidence: &'a str,
    pub advisory: Option<&'a str>,
}

/// What [`claim_done`] recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    /// The UTC instant the lane closes unless the lead objects.
    pub close_at: DateTime<Utc>,
    /// False when the claim (and its notice) was already recorded: the lead hears it once.
    pub announced: bool,
}

/// What one settlement pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settlement {
    /// The objection window is still open; nothing was written.
    Pending { close_at: DateTime<Utc> },
    /// Closed: `resumed` when a recorded close intent finished a close a crash interrupted.
    Settled {
        close_at: DateTime<Utc>,
        resumed: bool,
    },
    /// Refused, with the reasons the lane was told. The lane is `not_done`.
    Objected { reasons: Vec<String> },
}

impl Settlement {
    pub fn passed(&self) -> bool {
        matches!(self, Settlement::Settled { .. })
    }

    pub fn detail(&self) -> String {
        match self {
            Settlement::Pending { close_at } => {
                format!("objection window open until {}", close_at.to_rfc3339())
            }
            Settlement::Settled { .. } => "settled".to_owned(),
            Settlement::Objected { reasons } => reasons.join("; "),
        }
    }
}

/// Records a done claim: evidence, claim time, the objection deadline, the lead's one notice
/// and the lane's own notice of the UTC instant it closes unless objected. A second claim on
/// the same open window is the same claim and writes nothing.
pub async fn claim_done(
    pool: &SqlitePool,
    request: ClaimRequest<'_>,
    now: DateTime<Utc>,
) -> Result<Claim> {
    let key = request.target.key;
    let existing: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT status, claim_objection_until FROM lanes WHERE key = ?")
            .bind(key)
            .fetch_optional(pool)
            .await?;
    let Some((status, open_until)) = existing else {
        return Err(HubError::message(format!("lane {key} not found")));
    };
    let open_until = open_until
        .as_deref()
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|at| at.with_timezone(&Utc));
    if let (Some(until), true) = (open_until, status == LaneStatus::DoneClaimed.as_str()) {
        return Ok(Claim {
            close_at: until,
            announced: false,
        });
    }
    // One part of a split command has nobody to object: its parent checks the combined result and
    // has its own window, so the parts after it must not wait for this one.
    let part: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_goal_parts p
           JOIN supervisor_goals g ON g.goal_id = p.child_goal_id WHERE g.lane_key = ?)",
    )
    .bind(key)
    .fetch_one(pool)
    .await?;
    let window = if part { 0 } else { OBJECTION_WINDOW_SECS };
    let close_at = now + chrono::Duration::seconds(window);
    let stamp = now.to_rfc3339();
    sqlx::query(
        "UPDATE lanes SET claim_evidence = ?, claim_at = ?, claim_objection_until = ?,
             close_intent_json = NULL, updated_at = ?
           WHERE key = ?",
    )
    .bind(request.evidence)
    .bind(&stamp)
    .bind(close_at.to_rfc3339())
    .bind(now_rfc3339())
    .bind(key)
    .execute(pool)
    .await?;
    if status != LaneStatus::DoneClaimed.as_str() {
        transition(pool, key, LaneStatus::DoneClaimed, Some(CLAIM_REASON)).await?;
    }
    announce_claim(pool, key, request.evidence, close_at, request.advisory).await?;
    Ok(Claim {
        close_at,
        announced: true,
    })
}

/// Tells the lead and the lane, once per window, that a done claim closes at `close_at`.
pub async fn announce_claim(
    pool: &SqlitePool,
    key: &str,
    evidence: &str,
    close_at: DateTime<Utc>,
    advisory: Option<&str>,
) -> Result<()> {
    let mut body = format!(
        "done claimed: {evidence}\ncloses at {} unless objected; stay idle until then",
        close_at.to_rfc3339()
    );
    if let Some(advisory) = advisory {
        body.push_str(&format!(
            "\nadvisory grading (not a settlement): {advisory}"
        ));
    }
    let event = format!("claim:{key}:{}", close_at.to_rfc3339());
    announce(pool, key, CLAIM_EVENT, &body, Some(&event)).await
}

/// The lead objects inside the window: the lane returns to `not_done` with the reasons and is
/// told them. An objection after the close intent is recorded is refused: the close already
/// happened or is finishing, and re-running the checks after that would be a second outcome.
///
/// The lane of a live goal shows its goal: the lane row is not written here, the goal is sent
/// back (the claim is rejected) and the lane follows in that commit.
pub async fn object_claim(
    pool: &SqlitePool,
    rt: &crate::supervisor::SupervisorRuntime,
    key: &str,
    reasons: &[String],
) -> Result<bool> {
    if close_intent(pool, key).await?.is_some() {
        return Ok(false);
    }
    let status = super::state::status_of(pool, key).await?;
    let detail = if reasons.is_empty() {
        "the lead objected".to_owned()
    } else {
        reasons.join("; ")
    };
    let live_goal: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_goals
          WHERE lane_key = ? AND run_state NOT IN ('completed','cancelled'))",
    )
    .bind(key)
    .fetch_one(pool)
    .await?;
    match status {
        Some(LaneStatus::DoneClaimed) if !live_goal => {
            sqlx::query("UPDATE lanes SET claim_objection_until = NULL WHERE key = ?")
                .bind(key)
                .execute(pool)
                .await?;
            transition(pool, key, LaneStatus::NotDone, Some(OBJECTION_REASON)).await?;
        }
        Some(LaneStatus::DoneClaimed | LaneStatus::Working | LaneStatus::Blocked) => {}
        _ => return Ok(false),
    }
    // A supervisor goal's claim goes back to its worker with the reasons, before anyone is told:
    // an objection that was not recorded is the caller's to repeat.
    if let Some(outcome) =
        Box::pin(crate::ports::ports().reject_claim(pool, rt, key, reasons)).await?
    {
        tracing::info!(
            lane = key,
            ?outcome,
            "a refused goal claim went back to its worker"
        );
    }
    announce(pool, key, OBJECTION_EVENT, &detail, None).await?;
    Ok(true)
}

/// A lane (row `lanes`) whose live goal has an open block besides its objection window, a pause
/// among them. Its claim waits for that to be released.
const HELD_GOAL_CLAIM: &str =
    "EXISTS(SELECT 1 FROM supervisor_goals g JOIN work_blocks b ON b.goal_id = g.goal_id
      WHERE g.lane_key = lanes.key AND g.phase NOT IN ('done','cancelled')
        AND b.closed_at_ms IS NULL AND b.kind <> 'objection_window')";

/// The claim path: settle `target` at `now`, after its window, on live checks.
pub async fn settle_claim(
    pool: &SqlitePool,
    rt: &crate::supervisor::SupervisorRuntime,
    target: SettleTarget<'_>,
    now: DateTime<Utc>,
) -> Result<Settlement> {
    Settler {
        pool,
        runtime: rt,
        stopper: None,
    }
    .settle_claim(target, now)
    .await
}

/// The claim path with a session stopper: the close stops the lane's session before its
/// worktree is removed.
#[derive(Clone, Copy)]
pub struct Settler<'a> {
    pub pool: &'a SqlitePool,
    /// The hub generation the settlement runs in: a reopened goal pokes its wakes.
    pub runtime: &'a crate::supervisor::SupervisorRuntime,
    pub stopper: Option<&'a dyn SessionStopper>,
}

impl Settler<'_> {
    /// Settles `target` at `now`, after its window, on live checks.
    pub async fn settle_claim(
        &self,
        target: SettleTarget<'_>,
        now: DateTime<Utc>,
    ) -> Result<Settlement> {
        let pool = self.pool;
        let rt = self.runtime;
        let key = target.key;
        let intent = close_intent(pool, key).await?;
        let row: Option<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT status, done_signals, claim_objection_until FROM lanes WHERE key = ?",
        )
        .bind(key)
        .fetch_optional(pool)
        .await?;
        let Some((status, done_signals, open_until)) = row else {
            return Err(HubError::message(format!("lane {key} not found")));
        };
        let recorded = open_until
            .as_deref()
            .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
            .map(|at| at.with_timezone(&Utc));
        if intent.is_some() {
            // A recorded close intent is finished, never re-decided.
            self.finish(key, true).await?;
            return Ok(Settlement::Settled {
                close_at: recorded.unwrap_or(now),
                resumed: true,
            });
        }
        if status != LaneStatus::DoneClaimed.as_str() {
            return Ok(Settlement::Objected {
                reasons: vec![format!("lane is {status}, not done_claimed")],
            });
        }
        // A claim recorded without a window (a crash between the status write and the claim, or an
        // older writer) gets its full window now: a claim never closes on the instant it arrived.
        let Some(close_at) = recorded else {
            let evidence: Option<String> =
                sqlx::query_scalar("SELECT claim_evidence FROM lanes WHERE key = ?")
                    .bind(key)
                    .fetch_optional(pool)
                    .await?
                    .flatten();
            let claim = claim_done(
                pool,
                ClaimRequest {
                    target,
                    evidence: evidence.as_deref().unwrap_or("a done claim"),
                    advisory: None,
                },
                now,
            )
            .await?;
            return Ok(Settlement::Pending {
                close_at: claim.close_at,
            });
        };
        let sql = format!("SELECT {HELD_GOAL_CLAIM} FROM lanes WHERE key = ?");
        let held: bool = sqlx::query_scalar(&sql).bind(key).fetch_one(pool).await?;
        if now < close_at || held {
            return Ok(Settlement::Pending { close_at });
        }
        // A goal lane settles on its live contract (an owner correction may have changed it since
        // admission); any other lane on its admitted done signals.
        let (signals, mut reasons) =
            match crate::supervisor::settlement::contract_checks(pool, key).await? {
                Some(checks) => checks,
                None => match parse_signals(&done_signals) {
                    Ok(signals) => (signals, Vec::new()),
                    Err(error) => {
                        return object(
                            pool,
                            rt,
                            key,
                            vec![format!("done signals unreadable: {error}")],
                        )
                        .await;
                    }
                },
            };
        reasons.extend(live_reasons(pool, target, &signals).await?);
        if !reasons.is_empty() {
            return object(pool, rt, key, reasons).await;
        }
        match crate::ports::ports()
            .complete_claim(pool, rt, key, close_at)
            .await?
        {
            crate::supervisor::settlement::ClaimClose::NotGoal => {
                record_close_intent(pool, key, "done claim", close_at).await?;
            }
            crate::supervisor::settlement::ClaimClose::Completed => {}
            crate::supervisor::settlement::ClaimClose::Stale(reason) => {
                return object(pool, rt, key, vec![reason]).await;
            }
        }
        self.finish(key, false).await?;
        Ok(Settlement::Settled {
            close_at,
            resumed: false,
        })
    }

    async fn finish(&self, key: &str, resumed: bool) -> Result<()> {
        let request = CloseRequest {
            key,
            reason: SETTLED_REASON,
            resumed,
            stopper: self.stopper,
        };
        finish_close(self.pool, request).await
    }
}

/// Turns a failed check into the automatic objection the lane is told about.
async fn object(
    pool: &SqlitePool,
    rt: &crate::supervisor::SupervisorRuntime,
    key: &str,
    reasons: Vec<String>,
) -> Result<Settlement> {
    object_claim(pool, rt, key, &reasons).await?;
    Ok(Settlement::Objected { reasons })
}

/// Finishes every live lane that holds a current close intent, without re-running any check: a
/// crash between a goal's committed completion and the lane's own transition resumes here, and
/// so does one after a settled goal claim moved its lane `verified_done` in the completing
/// transaction but before its session was stopped and its worktree removed.
/// Returns how many closes were finished; one that fails is logged and left for the next pass.
pub async fn resume_recorded_close_intents(
    pool: &SqlitePool,
    stopper: Option<&dyn SessionStopper>,
) -> Result<u64> {
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT key FROM lanes WHERE close_intent_json IS NOT NULL
            AND (status IN ('working','blocked','not_done','done_claimed')
                 OR (status = 'verified_done' AND EXISTS (
                     SELECT 1 FROM lane_owned_worktrees w
                      WHERE w.lane_key = lanes.key AND w.state = 'registered'
                        AND w.host_id IS NULL)))",
    )
    .fetch_all(pool)
    .await?;
    let mut resumed = 0;
    for key in keys {
        if close_intent(pool, &key).await?.is_none() {
            continue;
        }
        let request = CloseRequest {
            key: &key,
            reason: SETTLED_REASON,
            resumed: true,
            stopper,
        };
        match finish_close(pool, request).await {
            Ok(()) => resumed += 1,
            Err(error) => tracing::warn!(lane = %key, %error, "a recorded close was not resumed"),
        }
    }
    Ok(resumed)
}

/// Settles every lane whose objection window closed by `now` and that nothing holds. False when
/// one could not be settled and has to be tried again.
pub async fn settle_due(settler: Settler<'_>, now: DateTime<Utc>) -> Result<bool> {
    let sql = format!(
        "SELECT key, cwd, claim_objection_until, claim_evidence FROM lanes
          WHERE status = 'done_claimed' AND claim_objection_until IS NOT NULL
            AND close_intent_json IS NULL AND NOT {HELD_GOAL_CLAIM}
          ORDER BY claim_objection_until ASC"
    );
    let rows: Vec<(String, String, String, Option<String>)> =
        sqlx::query_as(&sql).fetch_all(settler.pool).await?;
    let mut all = true;
    for (key, cwd, until, evidence) in rows {
        // An unreadable time is due: a claim never waits for good.
        if let Ok(at) = DateTime::parse_from_rfc3339(&until) {
            let close_at = at.with_timezone(&Utc);
            if close_at > now {
                // A hub that died right after opening the window told nobody; the notice's
                // event key keeps it to one.
                let evidence = evidence.as_deref().unwrap_or("a done claim");
                if let Err(error) =
                    announce_claim(settler.pool, &key, evidence, close_at, None).await
                {
                    all = false;
                    tracing::warn!(lane = %key, %error, "an open claim was not announced");
                }
                continue;
            }
        }
        let target = SettleTarget {
            key: &key,
            cwd: &cwd,
        };
        match settler.settle_claim(target, now).await {
            Ok(settlement) => tracing::info!(
                lane = %key,
                passed = settlement.passed(),
                detail = %settlement.detail(),
                "a claim's objection window closed"
            ),
            Err(error) => {
                all = false;
                tracing::warn!(lane = %key, %error, "a claim was not settled");
            }
        }
    }
    Ok(all)
}
