//! The dispatcher's and the settle observers' writes, as commands of the work store: one
//! transaction per step, then the goal's change is announced.

use super::stop_workers::{stop_asked_workers, Stop};
use crate::agent_control::AgentControl;
use ferryx_hub_work::store::{self, pane, Applied, Context, StoreError};
use ferryx_hub_work::{
    Attempt, BlockKind, BlockRef, Command, DispatchState, NotSentReason, Phase, Refusal,
    RunFailure, RunOutcome, Work,
};
use sqlx::{SqliteConnection, SqlitePool};

use super::dispatcher::HUB_RESTARTED;
use super::{SupervisorError, SupervisorRuntime};
use crate::storage::WriteTx;

/// The run id the target named when `request_id` started, while its run lives. A PTY run id
/// carries the pane's start reading, which its settle is ordered against.
pub(super) async fn target_run_of(
    pool: &SqlitePool,
    request_id: &str,
) -> Result<Option<String>, SupervisorError> {
    Ok(sqlx::query_scalar(
        "SELECT r.target_run FROM supervisor_dispatches d
           JOIN supervisor_goal_runs r ON r.run_id = d.run_id
          WHERE d.request_id = ?",
    )
    .bind(request_id)
    .fetch_optional(pool)
    .await?
    .flatten())
}

pub(super) fn store_error(error: StoreError) -> SupervisorError {
    match error {
        StoreError::Supervisor(error) => error,
        StoreError::Sql(error) => SupervisorError::Sql(error),
        StoreError::Refused(refusal) => SupervisorError::Invalid(refusal.to_string()),
    }
}

pub(super) async fn load(pool: &SqlitePool, goal_id: &str) -> Result<Work, SupervisorError> {
    let mut conn = pool.acquire().await?;
    store::load(&mut conn, goal_id).await.map_err(store_error)
}

async fn apply_in(
    conn: &mut SqliteConnection,
    rt: &SupervisorRuntime,
    goal_id: &str,
    command: Command,
) -> Result<Applied, StoreError> {
    let context = Context {
        revocations: rt.revocations(),
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery: None,
    };
    store::apply_in(conn, &context, goal_id, command).await
}

/// The restart script's crash points for the commands one commit carried.
fn crash_points(names: &[&'static str]) {
    for &name in names {
        ferryx_hub_work::crash_point::reached(name, ferryx_hub_work::crash_point::At::Committed);
    }
    for &name in names {
        ferryx_hub_work::crash_point::reached(
            name,
            ferryx_hub_work::crash_point::At::BeforeEffect,
        );
    }
}

/// Announces the committed goals.
fn announce(rt: &SupervisorRuntime, applied: &Applied) {
    for work in &applied.goals {
        rt.changes().announce(&work.goal_id);
    }
    rt.poke_wakes();
}

/// Applies `commands` to one goal in one transaction.
pub(super) async fn apply(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    commands: Vec<Command>,
) -> Result<Applied, StoreError> {
    let mut tx = pool.begin_write().await?;
    let mut all = Applied::default();
    let mut names = Vec::with_capacity(commands.len());
    for command in commands {
        names.push(command.name());
        let claims = matches!(command, Command::Claim { .. });
        let applied = apply_in(&mut tx, rt, goal_id, command).await?;
        // "Stop everything" may have committed since the caller looked.
        if claims
            && sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM supervisor_stop)")
                .fetch_one(&mut *tx)
                .await?
        {
            return Err(StoreError::Refused(Refusal::Blocked));
        }
        all.goals = applied.goals;
        all.stop_workers.extend(applied.stop_workers);
    }
    tx.commit().await?;
    crash_points(&names);
    announce(rt, &all);
    Ok(all)
}

/// Gives back a claim whose instruction was never typed, and opens what now holds the goal.
pub(super) async fn not_sent(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    attempt: &Attempt,
    reason: NotSentReason,
    then: Option<Command>,
    failure: Option<&str>,
) -> Result<Applied, StoreError> {
    let mut tx = pool.begin_write().await?;
    let mut names = Vec::with_capacity(3);
    let command = Command::NotSent {
        attempt: attempt.clone(),
        reason,
    };
    names.push(command.name());
    let mut applied = apply_in(&mut tx, rt, goal_id, command).await?;
    if let Some(then) = then {
        names.push(then.name());
        let next = apply_in(&mut tx, rt, goal_id, then).await?;
        applied.goals = next.goals;
        applied.stop_workers.extend(next.stop_workers);
    }
    // One commit, so a refusal is never counted without the harness that caused it.
    if let Some(failure) = failure {
        pane::record_failure(&mut tx, &attempt.run_id, Some(failure)).await?;
    }
    // An expired claim counts no try, so a launch that is always too slow would repeat unseen:
    // every few of them the owner is asked.
    if failure.is_some_and(|failure| failure.contains(CLAIM_EXPIRED)) {
        let expired: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM supervisor_goal_runs WHERE goal_id = ? AND instr(failure, ?) > 0",
        )
        .bind(goal_id)
        .bind(CLAIM_EXPIRED)
        .fetch_one(&mut *tx)
        .await?;
        if expired % CLAIM_EXPIRIES_BEFORE_ASKING == 0 {
            let block = Command::OpenBlock {
                kind: BlockKind::OwnerDecision,
                reference: None,
                detail: Some(format!(
                    "{CLAIM_EXPIRED}: {expired} sends took longer than ten minutes to be typed"
                )),
            };
            names.push(block.name());
            let next = apply_in(&mut tx, rt, goal_id, block).await?;
            applied.goals = next.goals;
        }
    }
    tx.commit().await?;
    crash_points(&names);
    announce(rt, &applied);
    Ok(applied)
}

/// The target's start receipt: the goal runs, and the target's run id is kept with it.
pub(super) async fn started(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    attempt: &Attempt,
    (target_run, session): (&str, &str),
) -> Result<Applied, StoreError> {
    let mut tx = pool.begin_write().await?;
    let command = Command::Started {
        attempt: attempt.clone(),
        session: session.to_owned(),
    };
    let name = command.name();
    let applied = apply_in(&mut tx, rt, goal_id, command).await?;
    pane::record_target_run(&mut tx, &attempt.run_id, target_run).await?;
    tx.commit().await?;
    crash_points(&[name]);
    announce(rt, &applied);
    Ok(applied)
}

/// How old a claim may be when it is typed. A daemon keeps a closed id far longer than this.
const CLAIM_SENDABLE_MS: i64 = 10 * 60 * 1000;

/// `claim`, with the close of the `capacity` block it ends: one commit, so a claim refused for
/// anything else leaves the wait and its limit as they were.
pub(super) async fn claiming(
    pool: &SqlitePool,
    goal_id: &str,
    claim: Command,
) -> Result<Vec<Command>, SupervisorError> {
    let mut commands = Vec::with_capacity(2);
    if load(pool, goal_id).await?.has_block(BlockKind::Capacity) {
        commands.push(Command::CloseBlock {
            kind: BlockKind::Capacity,
            reference: None,
        });
    }
    commands.push(claim);
    Ok(commands)
}

/// The failure code of a claim given back for being too old.
pub(super) const CLAIM_EXPIRED: &str = "CLAIM_EXPIRED";
const CLAIM_EXPIRIES_BEFORE_ASKING: i64 = 3;

/// Whether the claim of `request_id` is too old to be typed.
pub(super) async fn claim_expired(
    tx: &mut sqlx::SqliteConnection,
    request_id: &str,
) -> Result<bool, sqlx::Error> {
    let claimed: Option<String> =
        sqlx::query_scalar("SELECT claimed_at FROM supervisor_dispatches WHERE request_id = ?")
            .bind(request_id)
            .fetch_optional(tx)
            .await?
            .flatten();
    Ok(claimed
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(&at).ok())
        .is_some_and(|at| {
            chrono::Utc::now().timestamp_millis() - at.timestamp_millis() > CLAIM_SENDABLE_MS
        }))
}

/// The result of a steer, with the request the run's result is now read by.
pub(super) async fn steered(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    result: Command,
    request_id: &str,
) -> Result<(), StoreError> {
    let mut tx = pool.begin_write().await?;
    let run_id = match &result {
        Command::Steered { attempt } | Command::SteerUnknown { attempt, .. } => {
            attempt.run_id.clone()
        }
        _ => {
            return Err(StoreError::Refused(Refusal::InvalidCommand(
                "not a steer result",
            )))
        }
    };
    let name = result.name();
    let applied = apply_in(&mut tx, rt, goal_id, result).await?;
    pane::record_request(&mut tx, &run_id, request_id).await?;
    tx.commit().await?;
    crash_points(&[name]);
    announce(rt, &applied);
    Ok(())
}

/// The pane refused a steered correction: the run ends once its worker stops, and the next one
/// carries both texts.
pub(super) async fn steer_refused(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    attempt: Attempt,
) -> Result<(), StoreError> {
    let mut tx = pool.begin_write().await?;
    pane::ask_stop(&mut tx, &attempt.run_id, &chrono::Utc::now().to_rfc3339()).await?;
    let command = Command::SteerRefused { attempt };
    let name = command.name();
    let applied = apply_in(&mut tx, rt, goal_id, command).await?;
    tx.commit().await?;
    crash_points(&[name]);
    announce(rt, &applied);
    Ok(())
}

/// The owner stopped everything: records the end of the run `run_id`, having first asked for its
/// pane to be stopped, so a hub that dies before it does repeats the stop.
pub(super) async fn end_stopped(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    run_id: &str,
) -> Result<(), SupervisorError> {
    let now = chrono::Utc::now().to_rfc3339();
    let mut conn = pool.acquire().await?;
    pane::ask_stop(&mut conn, run_id, &now)
        .await
        .map_err(store_error)?;
    drop(conn);
    if run_id.starts_with("review:") {
        let mut conn = pool.acquire().await?;
        return store::end_side_run(&mut conn, run_id, "stopped", None, &now)
            .await
            .map_err(store_error);
    }
    let work = load(pool, goal_id).await?;
    let claimed = work
        .attempt()
        .filter(|d| work.phase == Phase::Sending && d.run_id.as_deref() == Some(run_id));
    let Some(claimed) = claimed else {
        let outcome = RunOutcome::Interrupted {
            failure: RunFailure {
                code: OWNER_STOPPED.to_owned(),
                text: String::new(),
            },
        };
        return end_run(pool, rt, goal_id, run_id, outcome, None)
            .await
            .map(drop);
    };
    let attempt = Attempt {
        request: claimed.request,
        generation: claimed.generation,
        run_id: run_id.to_owned(),
    };
    // Once typing began it may have reached the worker.
    // Read where it is applied: typing may have begun since the stop listed the run.
    let mut tx = pool.begin_write().await?;
    let handed: bool = sqlx::query_scalar(
        "SELECT handed_at IS NOT NULL FROM supervisor_goal_runs WHERE run_id = ?",
    )
    .bind(run_id)
    .fetch_one(&mut *tx)
    .await?;
    let command = if handed {
        Command::SendUnknown {
            attempt,
            code: OWNER_STOPPED.to_owned(),
        }
    } else {
        Command::NotSent {
            attempt,
            reason: NotSentReason::Held,
        }
    };
    let name = command.name();
    match apply_in(&mut tx, rt, goal_id, command).await {
        Ok(applied) => {
            tx.commit().await?;
            crash_points(&[name]);
            announce(rt, &applied);
            Ok(())
        }
        Err(StoreError::Refused(_)) => Ok(()),
        Err(error) => Err(store_error(error)),
    }
}

const OWNER_STOPPED: &str = "OWNER_STOPPED";

/// A steered correction whose outcome was never recorded may have been typed: before its run
/// ends it becomes an unknown send, so its request is never typed again.
fn unrecorded_steer(work: &Work, attempt: &Attempt) -> Option<Command> {
    let open = work
        .attempt()
        .is_some_and(|d| d.state == DispatchState::Claimed && !d.earlier.is_empty());
    open.then(|| Command::SteerUnknown {
        attempt: attempt.clone(),
        code: HUB_RESTARTED.to_owned(),
    })
}

/// The live attempt of the goal's run `run_id`, while the goal is running it.
fn live_attempt(work: &Work, run_id: &str) -> Option<Attempt> {
    if work.phase != Phase::Running {
        return None;
    }
    let run = work.run.as_ref().filter(|run| run.run_id == run_id)?;
    Some(Attempt {
        request: *run.requests.last()?,
        generation: work.generation,
        run_id: run.run_id.clone(),
    })
}

/// Ends the goal's live run `run_id`. `false` when the goal is not running it.
pub(super) async fn end_run(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    run_id: &str,
    outcome: RunOutcome,
    then: Option<Command>,
) -> Result<bool, SupervisorError> {
    let work = load(pool, goal_id).await?;
    let Some(attempt) = live_attempt(&work, run_id) else {
        return Ok(false);
    };
    let outcome = match outcome {
        // An idle pane the hub told to stop did not finish its work.
        RunOutcome::Ok {
            ref response,
            ref waits,
        } if response.is_empty()
            && waits.is_empty()
            && stopped_by_hub(pool, run_id, work.has_pause()).await? =>
        {
            RunOutcome::Interrupted {
                failure: RunFailure {
                    code: STOPPED_BY_HUB.to_owned(),
                    text: String::new(),
                },
            }
        }
        outcome => outcome,
    };
    let unrecorded = unrecorded_steer(&work, &attempt);
    let ended = Command::RunEnded {
        attempt,
        outcome,
        usage: None,
    };
    let commands = unrecorded.into_iter().chain([ended]).chain(then).collect();
    apply(pool, rt, goal_id, commands)
        .await
        .map_err(store_error)?;
    Ok(true)
}

/// Whether the hub's stop is what left the worker idle: it reached the pane, or the pause that
/// asked for it still holds. A worker that finished before either did its work.
async fn stopped_by_hub(
    pool: &SqlitePool,
    run_id: &str,
    paused: bool,
) -> Result<bool, SupervisorError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_goal_runs
          WHERE run_id = ? AND stop_asked_at IS NOT NULL AND (pane_state = 'closed' OR ?))",
    )
    .bind(run_id)
    .bind(paused)
    .fetch_one(pool)
    .await?)
}

const STOPPED_BY_HUB: &str = "STOPPED_BY_HUB";

/// Settles a run whose row an earlier build ended without moving its goal: the row is live
/// again only inside the transaction that ends it through the store.
pub(super) async fn end_recorded_run(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    run_id: &str,
    outcome: RunOutcome,
) -> Result<(), SupervisorError> {
    let mut tx = pool.begin_write().await?;
    if !pane::reopen_ended_run(&mut tx, run_id)
        .await
        .map_err(store_error)?
    {
        return Ok(());
    }
    let work = store::load(&mut tx, goal_id).await.map_err(store_error)?;
    // Another sweep settled it, or it is not the run this goal is on.
    let Some(attempt) = live_attempt(&work, run_id) else {
        return Ok(());
    };
    let mut names = Vec::with_capacity(2);
    if let Some(unrecorded) = unrecorded_steer(&work, &attempt) {
        names.push(unrecorded.name());
        apply_in(&mut tx, rt, goal_id, unrecorded)
            .await
            .map_err(store_error)?;
    }
    let command = Command::RunEnded {
        attempt,
        outcome,
        usage: None,
    };
    names.push(command.name());
    let applied = apply_in(&mut tx, rt, goal_id, command)
        .await
        .map_err(store_error)?;
    tx.commit().await?;
    crash_points(&names);
    announce(rt, &applied);
    Ok(())
}

/// Holds the goal of a run on a host that cannot be reached; the run is still its live run.
pub(super) async fn hold_unreachable(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    run_id: &str,
) -> Result<(), SupervisorError> {
    if live_attempt(&load(pool, goal_id).await?, run_id).is_none() {
        return Ok(());
    }
    let command = Command::OpenBlock {
        kind: BlockKind::HostUnreachable,
        reference: None,
        detail: None,
    };
    apply(pool, rt, goal_id, vec![command])
        .await
        .map_err(store_error)?;
    Ok(())
}

/// The block of a goal whose worker could not be told to stop: nothing is claimed while the
/// stop is outstanding, and the owner is told why when the host limit passes.
pub(super) const STOP_UNDELIVERED: &str = "WORKER_STOP_UNDELIVERED";

/// Carries out the recorded stops ([`stop_asked_workers`]) and shows on each goal whether one is
/// still outstanding.
pub(super) async fn stop_asked(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    control: &dyn AgentControl,
    local_host_id: &str,
    only: Option<&str>,
) -> Result<Vec<Stop>, SupervisorError> {
    let stops = stop_asked_workers(pool, control, local_host_id, only).await?;
    for stop in &stops {
        let Some(error) = &stop.error else {
            continue;
        };
        let command = Command::OpenBlock {
            kind: BlockKind::HostUnreachable,
            reference: Some(BlockRef::Code(STOP_UNDELIVERED.to_owned())),
            detail: Some(format!(
                "{STOP_UNDELIVERED}: the worker in {} was not told to stop ({error}); \
                 nothing is sent until it is",
                stop.session
            )),
        };
        if let Err(error) = apply(pool, rt, &stop.goal_id, vec![command]).await {
            tracing::warn!(%error, goal_id = %stop.goal_id, "an outstanding stop was not shown");
        }
    }
    close_delivered_stops(pool, rt).await?;
    Ok(stops)
}

/// Closes the undelivered-stop block of every goal that owes no stop any more, whoever recorded
/// the pane closed and however long ago.
async fn close_delivered_stops(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
) -> Result<(), SupervisorError> {
    let blocked: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT goal_id FROM work_blocks
          WHERE kind = 'host_unreachable' AND closed_at_ms IS NULL",
    )
    .fetch_all(pool)
    .await?;
    let reference = Some(BlockRef::Code(STOP_UNDELIVERED.to_owned()));
    for goal_id in blocked {
        let work = load(pool, &goal_id).await?;
        if !work.blocks.iter().any(|block| block.reference == reference) {
            continue;
        }
        let mut conn = pool.acquire().await?;
        let owed = store::stop_owed(&mut conn, &goal_id)
            .await
            .map_err(store_error)?;
        drop(conn);
        if owed {
            continue;
        }
        let command = Command::CloseBlock {
            kind: BlockKind::HostUnreachable,
            reference: reference.clone(),
        };
        if let Err(error) = apply(pool, rt, &goal_id, vec![command]).await {
            tracing::warn!(%error, %goal_id, "a delivered stop's block was not closed");
        }
    }
    Ok(())
}
