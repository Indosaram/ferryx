//! What an owner reads of one turn, on every channel: the model's answer checked against what
//! the hub actually did ([`TurnRecord`]).
use std::sync::OnceLock;

use regex::Regex;
use sqlx::SqlitePool;

use crate::supervisor::admission::SubmitOutcome;
use crate::supervisor::app_work::{RetryStatus, StalledGoal, TurnRecord};
use crate::supervisor::{goal_of, ChannelProvider, RunState, SupervisorGoal};

/// Added to a reply that claims work was accepted, or that follows a tried submit, when
/// nothing was persisted.
pub const NO_GOAL_NOTICE: &str =
    "No work was registered for this message, so nothing was started. Ask again with the task you want done.";

/// The reply of one finished turn: [`render_reply`] after the goals the answer names, and the
/// ones bound to the chat thread `thread`, are looked up.
pub async fn finish_reply(
    pool: &SqlitePool,
    principal: &str,
    model: &str,
    mut record: TurnRecord,
    provider: ChannelProvider,
    thread: Option<(&str, &str)>,
) -> String {
    let cited = owned_goals_cited(pool, principal, model).await;
    record.cites_owned_goal = !cited.is_empty();
    record.stalled = stalled_goal(pool, principal, &cited, provider, thread).await;
    render_reply(model, &record)
}

fn acceptance_claim() -> &'static Regex {
    static CLAIM: OnceLock<Regex> = OnceLock::new();
    CLAIM.get_or_init(|| {
        Regex::new(
            r"(?i)\b(registered|accepted|admitted|queued|submitted|created a goal|kicked (it )?off|started (on |the )?work(ing)?|started on it|working on (it|this|that)|i'?m on it|i'?ll get (it|this|that) done)\b|^\W*on it\b|접수|등록(했|됐|되었|완료|해\s*두)|시작(했|할게|하겠|합니다|됐|되었)|진행\s*(했|할게|하겠|합니다|중(이|입|에))",
        )
        .expect("acceptance pattern compiles")
    })
}

/// True when `text` tells the owner their work was registered, accepted or started.
pub fn claims_acceptance(text: &str) -> bool {
    acceptance_claim().is_match(text)
}

/// The reply the owner sees. Acknowledgments come only from persisted admission outcomes.
/// - A stored backlog item is persisted work too: with one, the notice is neither appended nor
///   substituted.
/// - A submit was tried (answered or refused) and nothing was persisted: a body claiming
///   acceptance is replaced by [`NO_GOAL_NOTICE`]; any other body keeps it appended.
/// - No submit was tried and the body reads as an acceptance: the notice is appended, never
///   substituted (the wording check is a heuristic), unless the turn read an existing goal of
///   this owner or the reply names one (a status answer about earlier work).
/// - A goal the reply names or the thread is bound to is degraded ([`TurnRecord::stalled`]):
///   its failure and retry status are appended, and unless this turn persisted a goal a body
///   claiming acceptance or progress is replaced by that note.
pub fn render_reply(model: &str, record: &TurnRecord) -> String {
    // An explicit silence (`NO_REPLY`) is no body: only what the record must say is shown, and
    // with nothing to say the reply is empty and nothing is posted.
    let model = if super::reply::is_explicit_silence(model) {
        ""
    } else {
        model
    };
    let mut persisted = false;
    let mut notes = Vec::new();
    for outcome in &record.outcomes {
        match outcome {
            SubmitOutcome::Admitted(work) | SubmitOutcome::AwaitingOwner(work) => {
                persisted = true;
                notes.push(work.acknowledgment.clone());
            }
            SubmitOutcome::NeedsChoice { missing, detail } => notes.push(
                crate::supervisor::questions::not_registered_note(missing, detail),
            ),
            SubmitOutcome::Conversational { .. } => {}
        }
    }
    for code in &record.rejected {
        notes.push(format!("The work submission was refused ({code})."));
    }
    notes.extend(record.picked.iter().cloned());
    for (goal_id, revision) in &record.corrected {
        notes.push(format!(
            "Sent to goal {goal_id} as a correction (revision {revision})."
        ));
    }
    let status_answer =
        record.status_used || record.cites_owned_goal || !record.corrected.is_empty();
    let claims = claims_acceptance(model);
    let stored = persisted || record.queued;
    // A degraded goal exists, so the "nothing was registered" notice would be wrong; its own
    // note takes the claim's place.
    let stalled_claim = !stored && record.stalled.is_some() && claims;
    let claim = !stored && !status_answer && record.stalled.is_none() && claims;
    let body = if stalled_claim {
        String::new()
    } else if claim && record.submit_attempted() {
        NO_GOAL_NOTICE.to_owned()
    } else {
        model.trim().to_owned()
    };
    if let Some(stalled) = &record.stalled {
        notes.push(stalled.note());
    }
    if !stored && (record.submit_attempted() || claim) && body != NO_GOAL_NOTICE {
        notes.push(NO_GOAL_NOTICE.to_owned());
    }
    notes.dedup();
    // A receipt or question the model already repeated is not shown twice.
    notes.retain(|note| !note.trim().is_empty() && !body.contains(note.trim()));
    std::iter::once(body)
        .chain(notes)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn goal_id_pattern() -> &'static Regex {
    static ID: OnceLock<Regex> = OnceLock::new();
    ID.get_or_init(|| {
        let uuid =
            r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b";
        Regex::new(uuid).expect("goal id pattern compiles")
    })
}

/// The persisted goals owned by `principal` that `reply` names.
async fn owned_goals_cited(pool: &SqlitePool, principal: &str, reply: &str) -> Vec<SupervisorGoal> {
    let mut goals = Vec::new();
    for id in goal_id_pattern().find_iter(reply) {
        if let Ok(Some(goal)) = goal_of(pool, id.as_str()).await {
            if goal.owner_principal == principal {
                goals.push(goal);
            }
        }
    }
    goals
}

/// The degraded goal of `principal` the reply cites (`cited`) or, failing that, the latest one
/// bound to the chat thread `thread`: by its lane's thread, its channel binding,
/// or the binding of the request that admitted it. `None` when no such goal is degraded.
pub async fn stalled_goal(
    pool: &SqlitePool,
    principal: &str,
    cited: &[SupervisorGoal],
    provider: ChannelProvider,
    thread: Option<(&str, &str)>,
) -> Option<StalledGoal> {
    let goal = match cited
        .iter()
        .find(|goal| goal.run_state == RunState::Degraded)
    {
        Some(goal) => goal.clone(),
        None => {
            let (channel, thread) = thread?;
            let bound: Option<String> = sqlx::query_scalar(
                "SELECT g.goal_id FROM supervisor_goals g
                  WHERE g.owner_principal = ?1 AND g.run_state = 'degraded' AND (
                        g.lane_key IN (SELECT key FROM lanes WHERE thread_channel_id = ?2)
                     OR g.goal_id IN (SELECT b.goal_id FROM supervisor_channel_bindings b
                         WHERE b.provider = ?5 AND b.channel_id = ?3 AND b.thread_id = ?4
                           AND b.owner_principal = ?1)
                     OR g.goal_id IN (SELECT r.goal_id FROM supervisor_requests r
                         JOIN supervisor_channel_bindings b ON b.binding_id = r.channel_binding_id
                         WHERE b.provider = ?5 AND b.channel_id = ?3 AND b.thread_id = ?4))
                  ORDER BY g.updated_at DESC, g.goal_id LIMIT 1",
            )
            .bind(principal)
            .bind(crate::lanes::threads::thread_ref(channel, thread))
            .bind(channel)
            .bind(thread)
            .bind(provider.as_str())
            .fetch_optional(pool)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "the goals bound to this thread were not read");
                None
            });
            goal_of(pool, &bound?).await.ok().flatten()?
        }
    };
    let detail = goal
        .state_detail
        .clone()
        .unwrap_or_else(|| RunState::Degraded.as_str().to_owned());
    // An unreadable block reads as held by something only the owner releases.
    let on_setup = crate::supervisor::held_on_setup(pool, &goal.goal_id)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, goal_id = %goal.goal_id, "the goal's blocks were not read");
            false
        });
    let retry = if !on_setup {
        RetryStatus::OwnerOnly
    } else {
        // An unreadable retry record lets no retry run, so it reads as used up.
        let count = crate::supervisor::auto_retry_count(pool, &goal.goal_id)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, goal_id = %goal.goal_id, "the goal's retry record was not read");
                crate::supervisor::AUTO_RETRY_LIMIT
            });
        if count < crate::supervisor::AUTO_RETRY_LIMIT {
            RetryStatus::Automatic
        } else {
            RetryStatus::UsedUp
        }
    };
    Some(StalledGoal { detail, retry })
}
