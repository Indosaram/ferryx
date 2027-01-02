//! The supervisor's verdict on a goal's settled run, given in its own pane session.
//!
//! [`super::completion`] runs Ferryx's checks and hands their results, with the contract and the
//! worker's report marked as untrusted data, to the supervisor's session as one internal message
//! ([`ask_id`]). The supervisor answers with the `supervisor_goal_verdict` tool ([`record`]):
//! `complete` or `rework` with its reason, for that goal and attempt (the settled dispatch's
//! request id). Only the turn that carries the ask records a verdict, one per attempt: a repeated
//! call, a call for an older attempt and one after the goal left `verifying` are refused.
//!
//! A turn that ends without a verdict (no call, a failure, a stop, a restart or a handover in
//! the middle) is asked once more; when that one ends without a verdict too, or the session cannot
//! be asked at all, [`judgment`] reports it [`Judgment::Missing`] with the reason, and the goal is
//! held for the owner; so is one whose ask waits in a session the owner stopped. No goal closes without a verdict and none waits without a visible reason.
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::admission::OperationClass;
use super::messages::{Messages, Origin, Place, Reply, SenderIn, Submission};
use super::pane_session::{SessionState, SESSION_UNKNOWN};
use super::work_call::WorkToolRejection;
use super::{ChannelProvider, SupervisorError, SupervisorRuntime};

/// Skip code of a goal whose verdict was asked and has not come yet.
pub const VERDICT_PENDING: &str = "VERDICT_PENDING";
/// Hold code: the supervisor gave no verdict when asked twice, or could not be asked.
pub const VERDICT_MISSING: &str = "VERDICT_MISSING";
/// Refusal: the calling turn is not the one Ferryx asked for this goal and attempt.
pub const VERDICT_NOT_ASKED: &str = "SUPERVISOR_VERDICT_NOT_ASKED";
/// Refusal: the attempt is not the goal's newest settled run, or the goal no longer waits.
pub const VERDICT_STALE: &str = "SUPERVISOR_VERDICT_STALE";
/// Refusal: this attempt already has its verdict.
pub const VERDICT_REPEATED: &str = "SUPERVISOR_VERDICT_REPEATED";
/// The internal sender of every ask.
pub const SOURCE: &str = "goal_verdict";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Complete,
    Rework,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Rework => "rework",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "complete" => Some(Self::Complete),
            "rework" => Some(Self::Rework),
            _ => None,
        }
    }
}

/// A verdict as recorded for one attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Given {
    pub verdict: Verdict,
    /// Why; for `rework`, the instruction the worker gets.
    pub reason: String,
    /// What the rework needs the worker to do, checked against the goal's grant.
    pub operations: Vec<OperationClass>,
}

/// Where an attempt's verdict stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Judgment {
    Given(Given),
    Pending,
    /// Never coming: the reason, for the owner.
    Missing(String),
}

/// How far an ask got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskState {
    Running,
    /// Its turn ended: how, for the owner.
    Ended(String),
}

/// Where a verdict is asked: the supervisor's pane session ([`PaneAsker`]) in the hub.
#[async_trait]
pub trait Asker: Send + Sync {
    /// The ask `id`, or `None` when it was never submitted. An error is why the session cannot
    /// be asked.
    async fn state(&self, id: &str) -> Result<Option<AskState>, String>;
    async fn submit(&self, id: &str, goal_id: &str, text: String) -> Result<(), String>;
}

/// Asks through the installed pane message route ([`super::messages::installed`]).
pub struct PaneAsker;

fn route() -> Result<Arc<Messages>, String> {
    super::messages::installed()
        .ok_or_else(|| "the supervisor's pane session is not running".to_owned())
}

impl PaneAsker {
    /// [`Asker::state`] against an explicit message route (tested without the process-wide slot).
    pub(crate) async fn state_on(route: &Messages, id: &str) -> Result<Option<AskState>, String> {
        if let Some(message) = route.message(id).await.map_err(|error| error.to_string())? {
            if message.state.is_final() {
                return Ok(Some(AskState::Ended(match message.detail {
                    Some(detail) => format!("{}: {detail}", message.state.as_str()),
                    None => message.state.as_str().to_owned(),
                })));
            }
            // Nothing but the owner starts a session he stopped, so the ask would wait unseen.
            match route.sessions().load(&message.session).await {
                Ok(session) if session.state == SessionState::Stopped => {
                    return Err(
                        "you stopped the supervisor's session; start it and approve the goal"
                            .to_owned(),
                    );
                }
                // A session with no row yet is opened when the ask is handed over.
                Err(error) if error.code != SESSION_UNKNOWN => return Err(error.to_string()),
                _ => {}
            }
            // An internal verdict ask can only be handed over when one installation owner exists;
            // otherwise `hand()` leaves it waiting forever.
            route.check_owner().await?;
            return Ok(Some(AskState::Running));
        }
        route.check_owner().await?;
        Ok(None)
    }
}

#[async_trait]
impl Asker for PaneAsker {
    async fn state(&self, id: &str) -> Result<Option<AskState>, String> {
        let route = route()?;
        Self::state_on(&route, id).await
    }

    async fn submit(&self, id: &str, goal_id: &str, text: String) -> Result<(), String> {
        route()?
            .submit(Submission {
                request_id: id.to_owned(),
                sender: SenderIn::Internal {
                    source: SOURCE.to_owned(),
                    goal: Some(goal_id.to_owned()),
                },
                origin: Origin {
                    surface: ChannelProvider::SYSTEM,
                    place: Place::Private,
                    reply: Reply::Silent,
                },
                text,
                session: None,
                cwd: None,
                title: None,
            })
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

/// What every ask about `attempt` of `goal_id` starts with.
fn ask_prefix(goal_id: &str, attempt: &str) -> String {
    format!("goal-verdict:{goal_id}:{attempt}:r")
}

/// The request id of the ask for `attempt` of `goal_id` at goal `revision`; `again` for the
/// second and last one. The revision makes a goal the owner released from a hold ask afresh.
pub fn ask_id(goal_id: &str, revision: i64, attempt: &str, again: bool) -> String {
    let suffix = if again { ":again" } else { "" };
    format!("{}{revision}{suffix}", ask_prefix(goal_id, attempt))
}

/// The verdict recorded for `attempt` of `goal_id`.
pub async fn recorded(
    pool: &SqlitePool,
    goal_id: &str,
    attempt: &str,
) -> Result<Option<Given>, SupervisorError> {
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT verdict, reason, operations_json FROM supervisor_goal_verdicts
          WHERE goal_id = ? AND attempt = ?",
    )
    .bind(goal_id)
    .bind(attempt)
    .fetch_optional(pool)
    .await?;
    let Some((verdict, reason, operations)) = row else {
        return Ok(None);
    };
    let verdict = Verdict::parse(&verdict)
        .ok_or_else(|| SupervisorError::Storage(format!("unknown goal verdict {verdict}")))?;
    let operations = serde_json::from_str(&operations)
        .map_err(|error| SupervisorError::Storage(error.to_string()))?;
    Ok(Some(Given {
        verdict,
        reason,
        operations,
    }))
}

/// Whether an ask about `attempt` is still running with no verdict recorded: nothing changes
/// until it ends, so its checks need not run again meanwhile.
pub async fn awaited(
    pool: &SqlitePool,
    asker: &dyn Asker,
    goal_id: &str,
    revision: i64,
    attempt: &str,
) -> Result<bool, SupervisorError> {
    if recorded(pool, goal_id, attempt).await?.is_some() {
        return Ok(false);
    }
    for again in [false, true] {
        let ask = ask_id(goal_id, revision, attempt, again);
        if let Ok(Some(AskState::Running)) = asker.state(&ask).await {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The verdict on `attempt`, asking for it when it was not asked yet and once more when the first
/// ask ended without one. `text` is the ask; the second one says it is repeated.
pub async fn judgment(
    pool: &SqlitePool,
    asker: &dyn Asker,
    goal_id: &str,
    revision: i64,
    attempt: &str,
    text: impl FnOnce() -> String,
) -> Result<Judgment, SupervisorError> {
    if let Some(given) = recorded(pool, goal_id, attempt).await? {
        return Ok(Judgment::Given(given));
    }
    let first = ask_id(goal_id, revision, attempt, false);
    let (id, text) = match asker.state(&first).await {
        Err(reason) => return Ok(Judgment::Missing(format!("{VERDICT_MISSING}: {reason}"))),
        Ok(Some(AskState::Running)) => return Ok(Judgment::Pending),
        Ok(None) => (first, text()),
        Ok(Some(AskState::Ended(first_end))) => {
            // The turn may have given its verdict and ended since the read above.
            if let Some(given) = recorded(pool, goal_id, attempt).await? {
                return Ok(Judgment::Given(given));
            }
            let again = ask_id(goal_id, revision, attempt, true);
            match asker.state(&again).await {
                Err(reason) => {
                    return Ok(Judgment::Missing(format!(
                        "{VERDICT_MISSING}: the first ask ended without a verdict ({first_end}); {reason}"
                    )))
                }
                Ok(Some(AskState::Running)) => return Ok(Judgment::Pending),
                Ok(Some(AskState::Ended(again_end))) => {
                    if let Some(given) = recorded(pool, goal_id, attempt).await? {
                        return Ok(Judgment::Given(given));
                    }
                    return Ok(Judgment::Missing(format!(
                        "{VERDICT_MISSING}: the supervisor was asked twice and gave no verdict ({first_end}; {again_end})"
                    )))
                }
                Ok(None) => (
                    again,
                    format!(
                        "Your last turn ended without a verdict ({first_end}). This is the last ask: without a verdict the goal goes to the owner.\n\n{}",
                        text()
                    ),
                ),
            }
        }
    };
    if let Err(reason) = asker.submit(&id, goal_id, text).await {
        return Ok(Judgment::Missing(format!("{VERDICT_MISSING}: {reason}")));
    }
    // A supervisor that answered while the ask was handed over has its verdict recorded already.
    Ok(match recorded(pool, goal_id, attempt).await? {
        Some(given) => Judgment::Given(given),
        None => Judgment::Pending,
    })
}

fn rejected(code: &str, message: &str) -> WorkToolRejection {
    WorkToolRejection::new(code, message)
}

fn store(error: impl std::fmt::Display) -> WorkToolRejection {
    rejected("SUPERVISOR_STORE", &error.to_string())
}

/// One `supervisor_goal_verdict` call, from the turn whose message is `turn_request` (the turn's
/// leader). Recorded only when that turn carries the ask for this goal and attempt, the attempt is
/// the goal's newest settled run (a handed-over goal's superseded dispatch), the goal still waits
/// in `verifying` and the attempt has no verdict yet; the wake scheduler then applies it.
#[allow(clippy::too_many_arguments)]
pub async fn record(
    pool: &SqlitePool,
    runtime: &SupervisorRuntime,
    turn_request: Option<&str>,
    goal_id: &str,
    attempt: &str,
    verdict: Verdict,
    reason: &str,
    operations: &[OperationClass],
) -> Result<Value, WorkToolRejection> {
    let Some(turn_request) = turn_request else {
        return Err(not_asked());
    };
    let mut asked = turn_request.starts_with(&ask_prefix(goal_id, attempt));
    if !asked {
        // The ask may have been typed into a turn another message opened.
        if let Some(route) = super::messages::installed() {
            let revision: Option<i64> =
                sqlx::query_scalar("SELECT revision FROM supervisor_goals WHERE goal_id = ?")
                    .bind(goal_id)
                    .fetch_optional(pool)
                    .await
                    .map_err(store)?;
            let asks = revision
                .into_iter()
                .flat_map(|at| [false, true].map(|again| ask_id(goal_id, at, attempt, again)));
            for ask in asks {
                let message = route.message(&ask).await.map_err(store)?;
                if message.and_then(|message| message.joined).as_deref() == Some(turn_request) {
                    asked = true;
                }
            }
        }
    }
    if !asked {
        return Err(not_asked());
    }
    super::require_holder(goal_id).map_err(|error| rejected(error.code(), &error.to_string()))?;
    let current: Option<(String, i64, Option<String>)> = sqlx::query_as(
        "SELECT g.run_state, g.revision,
                (SELECT d.request_id FROM supervisor_dispatches d
                  WHERE d.goal_id = g.goal_id
                    AND (d.state = 'settled' OR (g.observed = 1 AND d.state = 'superseded'))
                  ORDER BY d.id DESC LIMIT 1)
           FROM supervisor_goals g WHERE g.goal_id = ?",
    )
    .bind(goal_id)
    .fetch_optional(pool)
    .await
    .map_err(store)?;
    let Some((run_state, revision, newest)) = current else {
        return Err(rejected(VERDICT_STALE, "no such goal"));
    };
    if newest.as_deref() != Some(attempt) {
        return Err(rejected(
            VERDICT_STALE,
            "that attempt is not the goal's newest run; judge only the attempt you were asked about last",
        ));
    }
    if run_state != "verifying" {
        return Err(rejected(
            VERDICT_STALE,
            &format!("the goal no longer waits for a verdict; it is {run_state}"),
        ));
    }
    let operations_json = serde_json::to_string(operations).map_err(store)?;
    let inserted = sqlx::query(
        "INSERT INTO supervisor_goal_verdicts
             (goal_id, attempt, goal_revision, verdict, reason, operations_json)
         VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(goal_id, attempt) DO NOTHING",
    )
    .bind(goal_id)
    .bind(attempt)
    .bind(revision)
    .bind(verdict.as_str())
    .bind(reason)
    .bind(&operations_json)
    .execute(pool)
    .await
    .map_err(store)?;
    if inserted.rows_affected() == 0 {
        return Err(rejected(
            VERDICT_REPEATED,
            "this attempt already has its verdict; the first one stands",
        ));
    }
    runtime.poke_wakes();
    Ok(json!({
        "recorded": true,
        "goalId": goal_id,
        "attempt": attempt,
        "verdict": verdict.as_str(),
    }))
}

fn not_asked() -> WorkToolRejection {
    rejected(
        VERDICT_NOT_ASKED,
        "give a goal verdict only in the turn Ferryx asked for it, for the goal and attempt it named",
    )
}
