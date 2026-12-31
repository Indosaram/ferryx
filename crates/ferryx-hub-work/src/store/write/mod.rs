//! Each effect as the rows it changes.

mod dispatch;
mod goal;
mod lane;
mod run;

use sqlx::SqliteConnection;

use self::dispatch::{
    claim_dispatch, close_dispatch, create_dispatch, forget_earlier, set_dispatch,
};
use self::goal::{bind, counters, evidence_of, goal_column, notify, open_block, unbind};
use self::lane::write_lane;
use self::run::{end_run, end_wait, open_run, open_wait, record_delivery, record_usage};
use super::codec::{self, int, stamp};
use super::{Context, StoreError};
use crate::{Effect, Work};

pub(super) use self::dispatch::composed;
pub(super) use self::goal::{describe, touched};
pub(super) use self::run::child_refusal;

/// The effects of one goal that are rows. `next` names the goal and the revision the commit
/// leaves behind.
pub(super) async fn effect(
    conn: &mut SqliteConnection,
    context: &Context<'_>,
    next: &Work,
    effect: &Effect,
) -> Result<(), StoreError> {
    let goal = next.goal_id.as_str();
    let at = stamp(context.now_ms)?;
    match effect {
        Effect::Phase(phase) => {
            goal_column(
                conn,
                goal,
                "phase = ?",
                codec::phase_name(*phase).to_owned(),
            )
            .await?;
        }
        Effect::Revision(revision) => {
            goal_column(conn, goal, "revision = ?", int(*revision)).await?;
        }
        Effect::RequestRevision(revision) => {
            goal_column(conn, goal, "request_revision = ?", int(*revision)).await?;
        }
        Effect::AttemptRevision(revision) => {
            goal_column(conn, goal, "attempt_revision = ?", int(*revision)).await?;
        }
        Effect::Generation(generation) => {
            sqlx::query(
                "UPDATE supervisor_execution_bindings SET generation = ?, updated_at = ?
                  WHERE goal_id = ?",
            )
            .bind(int(*generation))
            .bind(&at)
            .bind(goal)
            .execute(conn)
            .await?;
        }
        Effect::Counters {
            refusals,
            rework,
            setup_retries,
        } => counters(conn, goal, (*refusals, *rework, *setup_retries), &at).await?,
        Effect::Deadline(deadline) => {
            goal_column(conn, goal, "phase_deadline_ms = ?", *deadline).await?;
        }
        Effect::RetryNotBefore(not_before) => {
            goal_column(conn, goal, "retry_not_before_ms = ?", *not_before).await?;
        }
        Effect::Evidence(evidence) => evidence_of(conn, goal, evidence).await?,
        Effect::CreateDispatch { request, compose } => {
            create_dispatch(conn, goal, *request, compose, &at).await?;
        }
        Effect::ClaimDispatch {
            request,
            run_id,
            generation,
            earlier: _,
        } => claim_dispatch(conn, goal, *request, (run_id, *generation), &at).await?,
        Effect::SetDispatch { request, to } => {
            set_dispatch(conn, goal, *request, to, &at).await?;
        }
        Effect::ForgetEarlier { request } => forget_earlier(conn, goal, *request, &at).await?,
        Effect::CloseDispatch { request, end } => {
            close_dispatch(conn, goal, *request, end, &at).await?;
        }
        Effect::OpenRun {
            run_id,
            request: _,
            harness_id,
            account_id,
            attempt,
        } => open_run(conn, goal, (run_id, harness_id, account_id, *attempt), &at).await?,
        Effect::StartRun { run_id } => {
            sqlx::query("UPDATE supervisor_goal_runs SET state = 'running' WHERE run_id = ?")
                .bind(run_id)
                .execute(conn)
                .await?;
        }
        Effect::EndRun { run_id, end } => end_run(conn, goal, run_id, end, &at).await?,
        Effect::RecordUsage { request, tokens } => {
            record_usage(conn, goal, *request, *tokens, &at).await?
        }
        Effect::OpenWait(wait) => open_wait(conn, goal, wait, &at).await?,
        Effect::SettleWait { id, failed } => {
            let state = if *failed { "failed" } else { "satisfied" };
            end_wait(conn, *id, state, &at).await?;
        }
        Effect::CancelWait { id } => end_wait(conn, *id, "cancelled", &at).await?,
        Effect::OpenBlock(block) => open_block(conn, next, block).await?,
        Effect::CloseBlock { id } => {
            sqlx::query("UPDATE work_blocks SET closed_at_ms = ? WHERE block_id = ?")
                .bind(context.now_ms)
                .bind(int(*id))
                .execute(conn)
                .await?;
        }
        Effect::Bind(binding) => bind(conn, goal, binding, &at).await?,
        Effect::Unbind => unbind(conn, goal, &at).await?,
        Effect::Lane(lane) => write_lane(conn, next, lane, &at).await?,
        Effect::Notice(notice) => notify(conn, next, notice).await?,
        Effect::RevokeClaim { request } => {
            context
                .revocations
                .revoke([codec::request_id(goal, *request)]);
        }
        Effect::RecordDelivery => record_delivery(conn, goal, context.delivery, &at).await?,
        // Read back from the rows the neighbouring effects write: a run's requests from their
        // dispatches, "ever sent" from a delivered session, told and reminded from the outbox.
        Effect::JoinRun { .. }
        | Effect::EverSent
        | Effect::Chosen(_)
        | Effect::BlockTold { .. }
        | Effect::BlockReminded { .. } => {}
        // What the store runs on other goals or hands back to the caller.
        Effect::CancelPart { .. }
        | Effect::ReleasePartHold { .. }
        | Effect::GoalEnded { .. }
        | Effect::StopWorker { .. }
        | Effect::Answer { .. } => {}
    }
    Ok(())
}
