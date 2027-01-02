use super::*;
use crate::supervisor::{work_apply, RunState};
use ferryx_hub_work::BlockKind;

/// The owner's own words that hand a session to the supervisor; matched case-insensitively.
pub(super) const HANDOVER_PHRASES: [&str; 2] = ["이 세션 맡아", "take this session"];

/// Every phrase [`asks_for_handover`] honours, so the contract the engine reads can be pinned
/// against the matcher instead of drifting from it.
pub fn handover_phrases() -> impl Iterator<Item = &'static str> {
    HANDOVER_PHRASES.into_iter()
}

/// The turn budget of a handed-over goal: the owner keeps paying for the pane, so the supervisor
/// stops after the same small budget an app request gets.
pub(super) const HANDOVER_TURN_LIMIT: u32 = 5;

/// Whether the owner's own words hand a session to the supervisor.
pub(super) fn asks_for_handover(owner_text: &str) -> bool {
    let lowered = owner_text.to_lowercase();
    HANDOVER_PHRASES
        .iter()
        .any(|phrase| lowered.contains(phrase))
}

/// The owner's own words that pause or resume a session the supervisor already owns; matched
/// case-insensitively like [`HANDOVER_PHRASES`].
pub(super) const PAUSE_PHRASES: [&str; 2] = ["이 세션 멈춰", "pause this session"];

pub(super) const RESUME_PHRASES: [&str; 2] = ["이 세션 계속", "resume this session"];

/// Every pause/resume phrase [`OwnershipCommand::of`] honours, for the same pin as
/// [`handover_phrases`].
pub fn ownership_phrases() -> impl Iterator<Item = &'static str> {
    PAUSE_PHRASES.into_iter().chain(RESUME_PHRASES)
}

/// What the owner asked of an owned session's ownership loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OwnershipCommand {
    Pause,
    Resume,
}

impl OwnershipCommand {
    /// The wired command, `None` when the owner's text asks for neither.
    pub(super) fn of(owner_text: &str) -> Option<Self> {
        let lowered = owner_text.to_lowercase();
        let said = |phrases: &[&str; 2]| phrases.iter().any(|phrase| lowered.contains(phrase));
        if said(&PAUSE_PHRASES) {
            Some(Self::Pause)
        } else if said(&RESUME_PHRASES) {
            Some(Self::Resume)
        } else {
            None
        }
    }
}

/// Pauses or resumes the goal of exactly the session the owner addressed, as the owner's own
/// pause or resume request does: the goal whose execution binding names that pane, a running one
/// before one that merely still names it (a pane the owner kept after its goal ended is not owned
/// again, as in admission). Zero or several addressed sessions ask the owner which one instead of
/// guessing, and a session no live goal is bound to is refused, because only a session the
/// supervisor already owns has a goal to pause.
pub(super) async fn ownership_turn(
    pool: &SqlitePool,
    rt: &Arc<SupervisorRuntime>,
    actor: &ActorContext,
    command: OwnershipCommand,
    turn: Option<u64>,
) -> Result<SubmitOutcome, AdmissionError> {
    let mentions = rt.turns().mentions(turn);
    let session = match mentions.as_slice() {
        [only] => only.clone(),
        [] => {
            return Ok(SubmitOutcome::NeedsChoice {
                missing: "session".into(),
                detail: "the request pauses or resumes a session but names none; address exactly one session with @".into(),
            })
        }
        several => {
            return Ok(SubmitOutcome::NeedsChoice {
                missing: "session".into(),
                detail: format!(
                    "the request names {} sessions; name exactly one",
                    several.len()
                ),
            })
        }
    };
    let bound: Option<String> = sqlx::query_scalar(
        "SELECT b.goal_id FROM supervisor_execution_bindings b
           JOIN supervisor_goals g ON g.goal_id = b.goal_id
          WHERE b.kind = 'pty' AND b.host_id = ? AND b.provider_session_id = ?
            AND g.owner_principal = ? AND g.run_state NOT IN ('completed','cancelled')
          ORDER BY (g.run_state = 'running') DESC, b.goal_id LIMIT 1",
    )
    .bind(session.host_id())
    .bind(session.backend_session_id())
    .bind(&actor.principal)
    .fetch_optional(pool)
    .await?;
    let Some(goal_id) = bound else {
        return Err(AdmissionError::Refused {
            code: "SUPERVISOR_SESSION_NOT_OWNED",
            message: format!("session {session} is not a session the supervisor owns"),
        });
    };
    let goal = super::goal_of(pool, &goal_id)
        .await
        .map_err(|error| AdmissionError::Refused {
            code: error.code(),
            message: error.to_string(),
        })?
        .ok_or_else(|| AdmissionError::Refused {
            code: "SUPERVISOR_SESSION_NOT_OWNED",
            message: format!("goal {goal_id} of session {session} is gone"),
        })?;
    let (action, done) = match command {
        OwnershipCommand::Pause => {
            let work = work_apply::load(pool, &goal_id).await.map_err(|error| {
                AdmissionError::Refused {
                    code: error.code(),
                    message: error.to_string(),
                }
            })?;
            if work.has_block(BlockKind::OwnerPause) {
                return Ok(SubmitOutcome::Conversational {
                    reason: format!("Goal {goal_id} of session {session} is already paused."),
                });
            }
            (
                "pause",
                "paused: nothing is sent or checked until you resume it",
            )
        }
        OwnershipCommand::Resume => {
            if goal.run_state != RunState::Paused {
                return Ok(SubmitOutcome::Conversational {
                    reason: format!("Goal {goal_id} of session {session} is not paused."),
                });
            }
            ("resume", "resumed")
        }
    };
    let context = super::request::RequestContext {
        principal: actor.principal.clone(),
        adapter: actor.source_adapter,
        channel_binding_id: actor.channel_binding_id.clone(),
        control: None,
        memory: None,
        runtime: Arc::clone(rt),
    };
    let request_id: String = format!("{action}:{}:{goal_id}", actor.source_message_id)
        .chars()
        .filter(|c| !c.is_control())
        .take(256)
        .collect();
    let envelope = serde_json::json!({
        "requestId": request_id.trim(),
        "goalId": goal_id,
        "expectedRevision": goal.revision,
        "action": action,
        "payload": {},
    });
    super::request::handle(pool, &context, envelope)
        .await
        .map_err(|failure| AdmissionError::Refused {
            code: "SUPERVISOR_REQUEST_REFUSED",
            message: format!("{}: {}", failure.code, failure.message),
        })?;
    Ok(SubmitOutcome::Conversational {
        reason: format!("Goal {goal_id} of session {session} is {done}."),
    })
}

/// Hand exactly the session the owner addressed to the supervisor: the goal observes the pane
/// the owner already runs, and admission types nothing into it. Zero or several addressed
/// sessions ask the owner which one instead of guessing.
pub(super) async fn handover_turn(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    owner: &str,
    actor: &ActorContext,
    work: &SubmitWork,
    turn: Option<u64>,
    sessions: Option<&SessionTools>,
) -> Result<SubmitOutcome, AdmissionError> {
    let mentions = rt.turns().mentions(turn);
    let session = match mentions.as_slice() {
        [only] => only.clone(),
        [] => {
            return Ok(SubmitOutcome::NeedsChoice {
                missing: "session".into(),
                detail: "the request hands a session over but names none; address exactly one session with @".into(),
            })
        }
        several => {
            return Ok(SubmitOutcome::NeedsChoice {
                missing: "session".into(),
                detail: format!(
                    "the request names {} sessions; hand over exactly one",
                    several.len()
                ),
            })
        }
    };
    let Some(sessions) = sessions else {
        return Err(AdmissionError::Refused {
            code: "SUPERVISOR_SESSIONS_UNAVAILABLE",
            message: "the session tools are not installed".into(),
        });
    };
    let fleet = sessions
        .fleet()
        .await
        .map_err(|error| AdmissionError::Refused {
            code: "SUPERVISOR_FLEET_UNAVAILABLE",
            message: format!("the fleet was not listed: {error}"),
        })?;
    let Some(fleet_session) = fleet
        .iter()
        .find(|session_of_fleet| session_of_fleet.session_ref == session)
    else {
        return Err(AdmissionError::Refused {
            code: "SUPERVISOR_SESSION_UNKNOWN",
            message: format!("the fleet does not know session {session}"),
        });
    };
    let Some(identity) = identity_of(pool, owner).await? else {
        return Err(AdmissionError::Refused {
            code: "SUPERVISOR_IDENTITY_MISSING",
            message: "no supervisor identity for this owner".into(),
        });
    };
    let resolved_project =
        project_of_mentions(pool, &identity.supervisor_id, &mentions, Some(sessions)).await;
    let resolved = match resolved_project {
        Some(project_id) => Some(ProjectResolution {
            host_id: single_host(pool, &project_id).await?,
            project_id,
            inferred: false,
            answers: None,
        }),
        None => None,
    };
    let Some(resolved) = resolved else {
        return Ok(SubmitOutcome::NeedsChoice {
            missing: "project".into(),
            detail: format!(
                "no project of this supervisor checks out the working directory of session {session}"
            ),
        });
    };
    let host_id = session.host_id().to_owned();
    let session_id = session.backend_session_id().to_owned();
    // A session the hub itself dispatched is already the supervisor's, and handover refuses it:
    // the binding names the pane the hub launched.
    let hub_dispatched: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_execution_bindings
                        WHERE host_id = ? AND provider_session_id = ?)",
    )
    .bind(&host_id)
    .bind(&session_id)
    .fetch_one(pool)
    .await?;
    let request = super::AdmitRequest {
        supervisor_id: identity.supervisor_id,
        owner_principal: owner.to_owned(),
        source_adapter: actor.source_adapter,
        source_message_id: super::handover::handover_source_id(&host_id, &session_id),
        body: actor.source_body.clone(),
        project_id: resolved.project_id,
        channel_binding_id: actor.channel_binding_id.clone(),
        target: super::ExecutionTarget {
            kind: ExecutionKind::Pty,
            host_id: host_id.clone(),
        },
        title: work.title.clone(),
        cwd: fleet_session.cwd.clone(),
        instruction: work.instruction.clone(),
        requirements: work.requirements.clone(),
        mode: crate::goals::types::GoalMode::Supervised,
        turn_limit: work.turn_limit.unwrap_or(HANDOVER_TURN_LIMIT),
        operation_grant: OperationClass::BASELINE.to_vec(),
    };
    let admission = super::handover::handover(
        pool,
        rt,
        request,
        super::BoundSession {
            host_id,
            session_id,
        },
        fleet_session.agent.trim().is_empty(),
        hub_dispatched,
    )
    .await
    .map_err(AdmissionError::Store)?;
    Ok(SubmitOutcome::Conversational {
        reason: format!(
            "Session {session} is the supervisor's now: goal {}. It is observed as it runs; nothing was typed into it.",
            admission.receipt.goal_id
        ),
    })
}
