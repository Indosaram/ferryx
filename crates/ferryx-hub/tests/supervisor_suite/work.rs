//! Moves a seeded goal the way production does: by commands to the work store.

use ferryx_hub::supervisor::{
    claim_moved, dispatches_of, goal_of, Dispatch, DispatchState, Receipt, RunState,
    SupervisorError, SupervisorGoal, SupervisorRuntime,
};
use ferryx_hub_work::store::{self, Applied, Context, StoreError};
use ferryx_hub_work::{Attempt, BlockKind, Command, NotSentReason, Phase, RunOutcome, Work};
use sqlx::SqlitePool;

pub async fn load(pool: &SqlitePool, goal_id: &str) -> Work {
    let mut conn = pool.acquire().await.unwrap();
    store::load(&mut conn, goal_id).await.unwrap()
}

pub async fn command(pool: &SqlitePool, goal_id: &str, command: Command) {
    try_command(pool, goal_id, command).await.unwrap();
}

pub async fn try_command(
    pool: &SqlitePool,
    goal_id: &str,
    command: Command,
) -> Result<Applied, StoreError> {
    let rt = SupervisorRuntime::of_test_thread();
    let context = Context {
        revocations: rt.revocations(),
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery: None,
    };
    store::apply(pool, &context, goal_id, command).await
}

/// Claims the goal's ready request and returns the attempt it opened.
pub async fn claim(pool: &SqlitePool, goal_id: &str) -> Attempt {
    let claim = Command::Claim {
        run_id: format!("run-{}", uuid::Uuid::new_v4()),
        harness_id: String::new(),
        account_id: String::new(),
    };
    command(pool, goal_id, claim).await;
    attempt(pool, goal_id).await
}

pub async fn attempt(pool: &SqlitePool, goal_id: &str) -> Attempt {
    let work = load(pool, goal_id).await;
    let dispatch = work.attempt().expect("an attempt in flight");
    Attempt {
        request: dispatch.request,
        generation: dispatch.generation,
        run_id: dispatch
            .run_id
            .clone()
            .expect("a claimed attempt names its run"),
    }
}

/// Claims the ready request and records that `session` started it.
pub async fn start(pool: &SqlitePool, goal_id: &str, run_id: &str, session: &str) {
    // A run id names one attempt: a second pass of the same test step takes a new one.
    let taken: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM supervisor_goal_runs WHERE run_id = ?)")
            .bind(run_id)
            .fetch_one(pool)
            .await
            .unwrap();
    let run_id = &if taken {
        format!("{run_id}-{}", uuid::Uuid::new_v4())
    } else {
        run_id.to_owned()
    };
    let claim = Command::Claim {
        run_id: run_id.clone(),
        harness_id: String::new(),
        account_id: String::new(),
    };
    command(pool, goal_id, claim).await;
    let started = Command::Started {
        attempt: attempt(pool, goal_id).await,
        session: session.to_owned(),
    };
    command(pool, goal_id, started).await;
}

pub async fn succeed(pool: &SqlitePool, goal_id: &str) {
    let ended = Command::RunEnded {
        attempt: attempt(pool, goal_id).await,
        outcome: RunOutcome::Ok {
            response: "done".to_owned(),
            waits: Vec::new(),
        },
        usage: None,
    };
    command(pool, goal_id, ended).await;
}

/// The check passes and the objection window, which a plan part does not have, runs out.
pub async fn complete(pool: &SqlitePool, goal_id: &str) {
    let request_revision = load(pool, goal_id).await.request_revision;
    let passed = Command::CheckPassed {
        request_revision,
        evidence_id: "evidence".to_owned(),
    };
    command(pool, goal_id, passed).await;
    if load(pool, goal_id).await.phase == Phase::Done {
        return;
    }
    let rt = SupervisorRuntime::of_test_thread();
    let context = Context {
        revocations: rt.revocations(),
        now_ms: chrono::Utc::now().timestamp_millis() + 7 * 24 * 60 * 60 * 1000,
        delivery: None,
    };
    let finish = Command::Finish { request_revision };
    store::apply(pool, &context, goal_id, finish).await.unwrap();
}

pub async fn cancel(pool: &SqlitePool, goal_id: &str) {
    let revision = load(pool, goal_id).await.revision;
    let cancel = Command::Cancel {
        revision,
        cancelled_with: Vec::new(),
    };
    command(pool, goal_id, cancel).await;
}

pub async fn pause(pool: &SqlitePool, goal_id: &str) {
    let revision = load(pool, goal_id).await.revision;
    command(pool, goal_id, Command::Pause { revision }).await;
}

/// Puts a goal in the state a test needs, by the command production would use to get there.
/// The arguments are those of the transition the test used to write directly.
pub async fn transition_goal(
    pool: &SqlitePool,
    _rt: &SupervisorRuntime,
    goal_id: &str,
    _revision: i64,
    _from: RunState,
    to: RunState,
    detail: Option<&str>,
) -> Result<SupervisorGoal, SupervisorError> {
    let revision = load(pool, goal_id).await.revision;
    let hold = |kind| Command::OpenBlock {
        kind,
        reference: None,
        detail: detail.map(str::to_owned),
    };
    let current = goal_of(pool, goal_id).await?.expect("the goal");
    if current.run_state == to {
        return Ok(current);
    }
    if current.run_state == RunState::Paused && to != RunState::Cancelled {
        // Resuming keeps the goal in the phase it was paused in.
        command(pool, goal_id, Command::Resume { revision }).await;
        return Ok(goal_of(pool, goal_id).await?.expect("the goal"));
    }
    if current.run_state == RunState::AwaitingOwner && to != RunState::Cancelled {
        let retry = Command::Retry {
            revision,
            grant_present: true,
        };
        command(pool, goal_id, retry).await;
        return Ok(goal_of(pool, goal_id).await?.expect("the goal"));
    }
    match to {
        RunState::Paused => pause(pool, goal_id).await,
        RunState::Degraded => command(pool, goal_id, hold(BlockKind::SetupMissing)).await,
        RunState::AwaitingOwner => command(pool, goal_id, hold(BlockKind::OwnerDecision)).await,
        RunState::Cancelled => cancel(pool, goal_id).await,
        RunState::Running => {
            start(pool, goal_id, &format!("run-{goal_id}"), "pane-seeded").await;
        }
        RunState::Verifying => {
            if load(pool, goal_id).await.attempt().is_none() {
                start(pool, goal_id, &format!("run-{goal_id}"), "pane-seeded").await;
            }
            succeed(pool, goal_id).await;
        }
        RunState::Completed => complete(pool, goal_id).await,
        RunState::Ready => {
            let retry = Command::Retry {
                revision,
                grant_present: true,
            };
            command(pool, goal_id, retry).await;
        }
        other => panic!("no command leads to {other:?}"),
    }
    Ok(goal_of(pool, goal_id).await?.expect("the goal"))
}

fn invalid(why: impl std::fmt::Display) -> SupervisorError {
    SupervisorError::Invalid(why.to_string())
}

async fn row(pool: &SqlitePool, request_id: &str) -> Result<Dispatch, SupervisorError> {
    let goal_id: String =
        sqlx::query_scalar("SELECT goal_id FROM supervisor_dispatches WHERE request_id = ?")
            .bind(request_id)
            .fetch_one(pool)
            .await?;
    Ok(dispatches_of(pool, &goal_id)
        .await?
        .into_iter()
        .find(|dispatch| dispatch.request_id == request_id)
        .expect("the dispatch"))
}

async fn apply(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    command: Command,
) -> Result<(), SupervisorError> {
    let context = Context {
        revocations: rt.revocations(),
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery: None,
    };
    store::apply(pool, &context, goal_id, command)
        .await
        .map_err(invalid)?;
    rt.changes().announce(goal_id);
    Ok(())
}

/// Claims the goal's ready request, as the dispatcher does before it types.
pub async fn claim_dispatch(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    request_id: &str,
    _revision: i64,
    _generation: i64,
) -> Result<Dispatch, SupervisorError> {
    let dispatch = row(pool, request_id).await?;
    if dispatch.state != DispatchState::Ready {
        return Err(SupervisorError::NotClaimable {
            request_id: request_id.to_owned(),
            why: format!("it is {}", dispatch.state),
        });
    }
    let claim = Command::Claim {
        run_id: format!("run-{}", uuid::Uuid::new_v4()),
        harness_id: String::new(),
        account_id: String::new(),
    };
    apply(pool, rt, &dispatch.goal_id, claim).await?;
    row(pool, request_id).await
}

/// Gives the claim back when the goal moved or the owner revoked it.
pub async fn confirm_claim_before_transmit(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    request_id: &str,
) -> Result<Dispatch, SupervisorError> {
    let dispatch = row(pool, request_id).await?;
    let revoked = rt.revocations().check_before_typing(request_id).is_err();
    let mut conn = pool.acquire().await?;
    let (_, _, moved) = claim_moved(&mut conn, request_id).await?;
    drop(conn);
    let Some(why) = moved.or_else(|| revoked.then(|| "revoked".to_owned())) else {
        return Ok(dispatch);
    };
    let not_sent = Command::NotSent {
        attempt: attempt(pool, &dispatch.goal_id).await,
        reason: NotSentReason::LeaseLost,
    };
    apply(pool, rt, &dispatch.goal_id, not_sent).await?;
    Err(SupervisorError::ClaimReleased {
        request_id: request_id.to_owned(),
        why,
    })
}

/// What the target said about the claimed request.
pub async fn record_receipt(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    request_id: &str,
    _generation: i64,
    receipt: &Receipt,
) -> Result<Dispatch, SupervisorError> {
    let dispatch = row(pool, request_id).await?;
    let goal_id = dispatch.goal_id.as_str();
    // A receipt names its own request: one that is over takes nothing more.
    let live = match receipt {
        Receipt::Accepted => dispatch.state == DispatchState::Claimed,
        Receipt::Started { .. } | Receipt::Uncertain { .. } => {
            matches!(
                dispatch.state,
                DispatchState::Claimed | DispatchState::Uncertain
            )
        }
        Receipt::Settled { .. } => dispatch.state == DispatchState::Started,
    };
    if !live {
        return Err(SupervisorError::ReceiptOutOfOrder {
            request_id: request_id.to_owned(),
            from: dispatch.state,
            to: receipt.state(),
        });
    }
    match receipt {
        Receipt::Accepted => {
            sqlx::query("UPDATE supervisor_dispatches SET accepted_at = ? WHERE request_id = ?")
                .bind(chrono::Utc::now().to_rfc3339())
                .bind(request_id)
                .execute(pool)
                .await?;
        }
        Receipt::Started {
            run_id,
            provider_session_id,
        } => {
            let claimed = attempt(pool, goal_id).await;
            let started = Command::Started {
                attempt: claimed.clone(),
                session: provider_session_id.clone(),
            };
            apply(pool, rt, goal_id, started).await?;
            sqlx::query("UPDATE supervisor_goal_runs SET target_run = ? WHERE run_id = ?")
                .bind(run_id)
                .bind(&claimed.run_id)
                .execute(pool)
                .await?;
        }
        Receipt::Settled { .. } => {
            let ended = Command::RunEnded {
                attempt: attempt(pool, goal_id).await,
                outcome: RunOutcome::Ok {
                    response: "done".to_owned(),
                    waits: Vec::new(),
                },
                usage: None,
            };
            apply(pool, rt, goal_id, ended).await?;
        }
        Receipt::Uncertain { code } => {
            let unknown = Command::SendUnknown {
                attempt: attempt(pool, goal_id).await,
                code: code.clone(),
            };
            apply(pool, rt, goal_id, unknown).await?;
        }
    }
    row(pool, request_id).await
}

/// Fences the goal's execution generation, as a move of the goal to another worker does, and
/// binds `session` to the new one.
pub async fn advance_generation(pool: &SqlitePool, goal_id: &str, session: &str) {
    sqlx::query(
        "UPDATE supervisor_execution_bindings
            SET generation = generation + 1, provider_session_id = ?, run_id = NULL
          WHERE goal_id = ?",
    )
    .bind(session)
    .bind(goal_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE supervisor_dispatches
            SET generation = (SELECT generation FROM supervisor_execution_bindings
                               WHERE goal_id = ?1)
          WHERE goal_id = ?1 AND state = 'ready'",
    )
    .bind(goal_id)
    .execute(pool)
    .await
    .unwrap();
}

/// The owner's correction of the goal at `revision`; returns the request id it queued.
pub async fn correct(pool: &SqlitePool, goal_id: &str, revision: u64, text: &str) -> String {
    let correction = Command::Correct {
        revision,
        text: text.to_owned(),
    };
    command(pool, goal_id, correction).await;
    sqlx::query_scalar(
        "SELECT request_id FROM supervisor_dispatches WHERE goal_id = ? AND state = 'ready'",
    )
    .bind(goal_id)
    .fetch_one(pool)
    .await
    .unwrap()
}
