//! Automatic backlog starter and settlement pass, run after each dispatcher drain.

use std::collections::HashSet;

use sqlx::SqlitePool;
use uuid::Uuid;

use crate::supervisor::admission::{self, AdmissionError, SubmitOutcome};
use crate::supervisor::backlog::{self, BacklogItem, GoalEndState};
use crate::supervisor::memory_import::looks_like_secret;
use crate::supervisor::request::FAILED_GOAL_CANCELLED;
use crate::supervisor::run_queue::failed_for_good;
use crate::supervisor::system_work::{SYSTEM_CHANNEL, SYSTEM_TURNS};
use crate::supervisor::transcript::{self, Role};
use crate::supervisor::{
    delivery_report, goal_delivery, goal_of, owner_commands, request, SupervisorError,
    SupervisorRuntime,
};

/// Settles finished `started` backlog items from their goals and deliveries, recovers any
/// `started` item whose `goal_id` was not recorded before a crash, and starts queued items
/// while the hub is running, unpaused, within the day token limit, and under `max_open`.
pub async fn tick(pool: &SqlitePool, rt: &SupervisorRuntime) -> Result<(), SupervisorError> {
    if owner_commands::is_stopped(pool)
        .await
        .map_err(backlog::storage_error)?
    {
        return Ok(());
    }

    cancel_orphaned_goals(pool, rt).await?;
    let mut attempted = HashSet::new();
    settle_and_recover(pool, rt, &mut attempted).await?;
    start_queued(pool, rt, &mut attempted).await?;
    // After every move to `question`, including one an earlier process did not get to tell.
    announce_questions(pool).await
}

async fn start_queued(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    attempted: &mut HashSet<String>,
) -> Result<(), SupervisorError> {
    if backlog::start_block_reason(pool).await?.is_some() {
        return Ok(());
    }

    let ready_waiting: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_dispatches WHERE state = 'ready')",
    )
    .fetch_one(pool)
    .await?;
    if ready_waiting {
        return Ok(());
    }

    while backlog::start_block_reason(pool).await?.is_none() {
        let Some(next) = backlog::next(pool).await? else {
            break;
        };
        if !attempted.insert(next.item_id.clone()) {
            break;
        }
        let Some(claimed) = backlog::claim(pool, &next.item_id).await? else {
            break;
        };
        match submit_claimed(pool, rt, &claimed).await {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, item_id = %claimed.item_id, "backlog start failed");
            }
        }
    }

    Ok(())
}

/// Cancels the goal of a cancelled item: the owner's cancel won against the admission of its
/// last start, whether or not this process saw that happen.
async fn cancel_orphaned_goals(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
) -> Result<(), SupervisorError> {
    let orphans: Vec<String> = sqlx::query_scalar(
        "SELECT g.goal_id FROM supervisor_backlog b
           JOIN supervisor_requests r
             ON r.source_adapter = ? AND r.source_message_id = ? || b.item_id || ':' || b.start_no
           JOIN supervisor_goals g ON g.goal_id = r.goal_id
          WHERE b.state = 'cancelled' AND g.run_state NOT IN ('completed', 'cancelled')",
    )
    .bind(crate::supervisor::ChannelProvider::SYSTEM.as_str())
    .bind(format!("{SYSTEM_CHANNEL}:backlog:"))
    .fetch_all(pool)
    .await?;
    let control = owner_commands::agent_control();
    for goal_id in orphans {
        let Some(goal) = goal_of(pool, &goal_id).await? else {
            continue;
        };
        if let Err(error) = request::cancel_goal(
            pool,
            rt,
            &goal,
            goal.revision,
            "backlog item cancelled",
            control.as_ref(),
        )
        .await
        {
            tracing::warn!(%error, %goal_id, "the goal of a cancelled backlog item was not cancelled");
        }
    }
    Ok(())
}

/// Tells the owner, in the app transcript, about each item waiting on his answer. The request id
/// carries the item and its start number, so it is said once, also across restarts.
async fn announce_questions(pool: &SqlitePool) -> Result<(), SupervisorError> {
    for item in backlog::list(pool, false).await? {
        if item.state != backlog::State::Question {
            continue;
        }
        let title = &item.title;
        let reason = item.reason.as_deref().unwrap_or_default();
        let body = crate::locale::text(
            &format!("백로그 확인 필요: {title}\n이유: {reason}\n답을 말씀해 주시면 다시 대기열에 넣고, 그만두려면 이 항목을 취소해 달라고 해 주세요."),
            &format!("Backlog item needs your answer: {title}\nReason: {reason}\nReply with the answer to queue it again, or ask me to cancel the item."),
        );
        let body = body
            .lines()
            .filter(|line| !looks_like_secret(line))
            .collect::<Vec<_>>()
            .join("\n");
        let key = format!("backlog-question:{}:{}", item.item_id, item.start_no);
        transcript::append(
            pool,
            Role::Supervisor,
            &body,
            &[],
            &key,
            transcript::now_ms(),
        )
        .await
        .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
    }
    Ok(())
}

async fn settle_and_recover(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    attempted: &mut HashSet<String>,
) -> Result<(), SupervisorError> {
    let started = backlog::list_started(pool).await?;
    for item in started {
        let Some(goal_id) = item.goal_id.as_deref() else {
            attempted.insert(item.item_id.clone());
            // While starts are blocked, only a goal already admitted for this start is linked.
            // The item stays `started` with no goal, and a later pass starts it.
            if backlog::start_block_reason(pool).await?.is_some() {
                let admitted = backlog::admitted_goal(pool, &item.item_id, item.start_no).await?;
                if let Some(goal_id) = admitted {
                    backlog::set_goal_id(pool, &item.item_id, &goal_id).await?;
                }
                continue;
            }
            if let Err(error) = submit_claimed(pool, rt, &item).await {
                tracing::warn!(%error, item_id = %item.item_id, "backlog crash recovery failed");
            }
            continue;
        };
        let row: Option<(String, Option<String>)> = match sqlx::query_as(
            "SELECT run_state, state_detail FROM supervisor_goals WHERE goal_id = ?",
        )
        .bind(goal_id)
        .fetch_optional(pool)
        .await
        {
            Ok(row) => row,
            Err(error) => {
                tracing::warn!(%error, item_id = %item.item_id, "backlog goal lookup failed");
                continue;
            }
        };
        let Some((run_state, state_detail)) = row else {
            continue;
        };
        let settle_res = match run_state.as_str() {
            "completed" => {
                let delivery = match goal_delivery::get_delivery(pool, goal_id).await {
                    Ok(delivery) => delivery,
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            item_id = %item.item_id,
                            "backlog delivery lookup failed"
                        );
                        continue;
                    }
                };
                let (d_state, d_reason) = match delivery {
                    Some(record) => (Some(record.state), delivery_report::reason_words(&record)),
                    None => (None, None),
                };
                backlog::settle_from_goal(
                    pool,
                    goal_id,
                    GoalEndState::Completed {
                        delivery: d_state,
                        reason: d_reason,
                    },
                )
                .await
            }
            // The starter's own cancel of a failed goal: the pass that made it stopped before
            // queueing the item again.
            "cancelled" if state_detail.as_deref() == Some(FAILED_GOAL_CANCELLED) => {
                let reason = item
                    .reason
                    .clone()
                    .unwrap_or_else(|| "goal failed".to_owned());
                backlog::settle_from_goal(pool, goal_id, GoalEndState::Failed { reason }).await
            }
            "cancelled" => {
                backlog::settle_from_goal(
                    pool,
                    goal_id,
                    GoalEndState::Cancelled {
                        reason: state_detail,
                    },
                )
                .await
            }
            // A goal has no `failed` state: `degraded` with no automatic recovery left, or a
            // hold for a run that failed for good.
            _ => fail_goal_item(pool, rt, &item.item_id, goal_id).await,
        };
        if let Err(error) = settle_res {
            tracing::warn!(%error, item_id = %item.item_id, "backlog settle_from_goal failed");
        }
    }
    Ok(())
}

/// Settles the item of a goal that [`failed_for_good`]. The goal is cancelled first, so it cannot
/// resume beside the goal that replaces it.
async fn fail_goal_item(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    item_id: &str,
    goal_id: &str,
) -> Result<bool, SupervisorError> {
    let Some(goal) = goal_of(pool, goal_id).await? else {
        return Ok(false);
    };
    if !failed_for_good(pool, &goal).await? {
        return Ok(false);
    }
    let detail = goal.state_detail.as_deref();
    let reason = detail.unwrap_or("goal failed").to_owned();
    backlog::note_failure(pool, item_id, &reason).await?;
    request::cancel_failed_goal(pool, rt, &goal).await?;
    backlog::settle_from_goal(pool, goal_id, GoalEndState::Failed { reason }).await
}

/// Returns `Ok(true)` when admission held the goal for the owner (`AwaitingOwner`).
async fn submit_claimed(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    item: &BacklogItem,
) -> Result<bool, SupervisorError> {
    let owner = admission::installation_owner(pool)
        .await
        .map_err(|error| SupervisorError::Storage(error.to_string()))?;
    let source_message_id = backlog::start_source_id(&item.item_id, item.start_no);
    let mut actor = SYSTEM_TURNS.actor(&owner, &source_message_id, &item.work.instruction);
    actor.choices.project_id = item.work.project_id.clone();
    actor.choices.host_id = item.work.host_id.clone();
    let goal_id = Uuid::new_v4();
    match admission::submit_hub_work(pool, rt, &actor, &item.work, goal_id, None).await {
        Ok(SubmitOutcome::Admitted(work)) => {
            link_goal(pool, rt, &item.item_id, &work.receipt.goal_id).await?;
            Ok(false)
        }
        Ok(SubmitOutcome::AwaitingOwner(work)) => {
            link_goal(pool, rt, &item.item_id, &work.receipt.goal_id).await
        }
        Ok(SubmitOutcome::Conversational { reason })
        | Ok(SubmitOutcome::NeedsChoice { detail: reason, .. }) => {
            backlog::fail_unadmitted(pool, &item.item_id, &reason).await?;
            Ok(false)
        }
        Err(AdmissionError::Refused { message, .. }) => {
            backlog::fail_unadmitted(pool, &item.item_id, &message).await?;
            Ok(false)
        }
        Err(AdmissionError::Unauthorized(message)) => {
            backlog::fail_unadmitted(pool, &item.item_id, &message).await?;
            Ok(false)
        }
        Err(AdmissionError::Store(
            ref error @ (SupervisorError::Invalid(_) | SupervisorError::Unknown { .. }),
        )) => {
            backlog::fail_unadmitted(pool, &item.item_id, &error.to_string()).await?;
            Ok(false)
        }
        Err(AdmissionError::Store(error)) => Err(error),
    }
}

/// Records the goal just admitted for an item, or cancels it when the item was cancelled while
/// admission ran. Returns whether it was recorded.
async fn link_goal(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    item_id: &str,
    goal_id: &str,
) -> Result<bool, SupervisorError> {
    let linked = backlog::set_goal_id(pool, item_id, goal_id).await?;
    if !linked {
        cancel_orphaned_goals(pool, rt).await?;
    }
    Ok(linked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::goals::contract::RequirementSpec;
    use crate::supervisor::usage_limits::{self, Scope};
    use crate::supervisor::work_call::WorkToolHandler;
    use crate::supervisor::{bind_project_host, create_project, ensure_identity};
    use ferryx_hub_proto::supervisor::SubmitWork;
    use ferryx_hub_work::{store, testkit, Attempt, BlockKind, Command, Phase};

    /// An owner with one project checked out at `/tmp/proj-1`, and that project's id.
    async fn owner_pool() -> (SqlitePool, String) {
        let pool = crate::storage::memory().await.unwrap();
        let identity = ensure_identity(&pool, "desktop:owner").await.unwrap();
        let project = add_project(&pool, &identity.supervisor_id, "proj-1").await;
        (pool, project)
    }

    async fn add_project(pool: &SqlitePool, supervisor_id: &str, name: &str) -> String {
        let repo = format!("github.com/example/{name}");
        let project = create_project(pool, supervisor_id, name, &repo)
            .await
            .unwrap();
        bind_project_host(
            pool,
            &project.project_id,
            crate::agent_control::LOCAL_HOST_ID,
            &format!("/tmp/{name}/.git"),
        )
        .await
        .unwrap();
        project.project_id
    }

    async fn complete_goal(pool: &SqlitePool, goal_id: &str) {
        testkit::put(pool, goal_id, Phase::Done, &[]).await.unwrap();
    }

    async fn fail_goal(pool: &SqlitePool, goal_id: &str) {
        degrade(pool, goal_id, "DISPATCH_FAILED: worker exited").await;
    }

    /// A goal stopped on a failed run, with the words its row would show.
    async fn degrade(pool: &SqlitePool, goal_id: &str, detail: &str) {
        // A launch that failed on the setup shows `degraded`; a run that failed for good waits
        // for the owner.
        let kind = if detail.starts_with("RUN_FAILED") {
            BlockKind::RunFailed
        } else {
            BlockKind::SetupMissing
        };
        testkit::put(pool, goal_id, Phase::Queued, &[(kind, None)])
            .await
            .unwrap();
        sqlx::query("UPDATE supervisor_goals SET state_detail = ? WHERE goal_id = ?")
            .bind(detail)
            .bind(goal_id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// One queued item, started: its id and its goal.
    async fn started_item(pool: &SqlitePool, rt: &SupervisorRuntime) -> (String, String) {
        let item = backlog::add(pool, &sample_work("failing"), 0, Some("m12:c1"))
            .await
            .unwrap();
        tick(pool, rt).await.unwrap();
        let started = backlog::get(pool, &item.item_id).await.unwrap().unwrap();
        (item.item_id, started.goal_id.unwrap())
    }

    async fn goal_state(pool: &SqlitePool, goal_id: &str) -> String {
        sqlx::query_scalar("SELECT run_state FROM supervisor_goals WHERE goal_id = ?")
            .bind(goal_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn degraded_goal_is_left_alone_until_its_automatic_retries_are_used_up() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let (item_id, goal_id) = started_item(&pool, &rt).await;
        degrade(&pool, &goal_id, "LAUNCH_FAILED_CONFIG: no workspace").await;

        tick(&pool, &rt).await.unwrap();
        let waiting = backlog::get(&pool, &item_id).await.unwrap().unwrap();
        assert_eq!(waiting.goal_id.as_deref(), Some(goal_id.as_str()));
        assert_eq!(waiting.attempts, 0);
        assert_eq!(goal_state(&pool, &goal_id).await, "degraded");

        sqlx::query("UPDATE supervisor_goals SET setup_retries = 3 WHERE goal_id = ?")
            .bind(&goal_id)
            .execute(&pool)
            .await
            .unwrap();
        // Paused, so the queued item is read before anything starts it again.
        backlog::set_paused(&pool, true).await.unwrap();
        tick(&pool, &rt).await.unwrap();
        let queued = backlog::get(&pool, &item_id).await.unwrap().unwrap();
        assert_eq!(queued.state, backlog::State::Queued);
        assert_eq!(queued.attempts, 1);
        assert_eq!(goal_state(&pool, &goal_id).await, "cancelled");
    }

    #[tokio::test]
    async fn backlog_goal_degraded_twice_tells_the_owner_one_question() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let (item_id, first) = started_item(&pool, &rt).await;
        let mut goal_id = first;
        for _ in 0..2 {
            // The dispatcher's own steps for a launch that failed: claim, hold, report.
            claim_ready(&pool, &rt).await;
            degrade(&pool, &goal_id, "DISPATCH_FAILED: nothing was sent").await;
            crate::supervisor::after_settle(
                &pool,
                &rt,
                &goal_id,
                crate::supervisor::RunState::Degraded,
            )
            .await;
            tick(&pool, &rt).await.unwrap();
            let item = backlog::get(&pool, &item_id).await.unwrap().unwrap();
            goal_id = item.goal_id.unwrap_or_default();
        }
        let told: Vec<String> = sqlx::query_scalar("SELECT text FROM supervisor_app_transcript")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(told.len(), 1, "{told:?}");
    }

    #[tokio::test]
    async fn uncertain_start_is_told_once_and_resend_or_cancel_moves_the_item_on() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let (item_id, goal_id) = started_item(&pool, &rt).await;
        // The claim is taken, then the hub restarts before any start is confirmed.
        claim_ready(&pool, &rt).await;
        lose_claims(&pool, &rt).await;

        for _ in 0..2 {
            crate::supervisor::goal_report::announce_uncertain(&pool)
                .await
                .unwrap();
            tick(&pool, &rt).await.unwrap();
        }
        let told: Vec<String> = sqlx::query_scalar("SELECT text FROM supervisor_app_transcript")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].contains(&goal_id), "{told:?}");

        let resend = format!("resend goal {goal_id}");
        let chatter = format!("please {resend} when you can");
        assert!(owner_commands::handle(&pool, &chatter).await.is_none());
        assert_eq!(goal_state(&pool, &goal_id).await, "delivery_uncertain");

        owner_commands::handle(&pool, &resend).await.unwrap();
        crate::supervisor::goal_report::announce_uncertain(&pool)
            .await
            .unwrap();
        tick(&pool, &rt).await.unwrap();
        assert_eq!(goal_state(&pool, &goal_id).await, "ready");
        let resent = crate::supervisor::ready_dispatches(&pool, 1).await.unwrap();
        assert_eq!(resent[0].goal_id, goal_id);
        let told: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_app_transcript")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(told, 1);

        owner_commands::handle(&pool, &format!("cancel goal {goal_id}"))
            .await
            .unwrap();
        tick(&pool, &rt).await.unwrap();
        let item = backlog::get(&pool, &item_id).await.unwrap().unwrap();
        assert_eq!(item.state, backlog::State::Cancelled);
    }

    /// Claims the one ready dispatch through the work store, as the dispatcher does before it
    /// launches.
    /// Every send in flight loses its answer, as a restart leaves it.
    async fn lose_claims(pool: &SqlitePool, rt: &SupervisorRuntime) {
        let sending: Vec<String> =
            sqlx::query_scalar("SELECT goal_id FROM supervisor_dispatches WHERE state = 'claimed'")
                .fetch_all(pool)
                .await
                .unwrap();
        for goal_id in sending {
            let mut conn = pool.acquire().await.unwrap();
            let work = store::load(&mut conn, &goal_id).await.unwrap();
            drop(conn);
            let attempt = work.attempt().unwrap();
            let lost = Command::SendUnknown {
                attempt: Attempt {
                    request: attempt.request,
                    generation: attempt.generation,
                    run_id: attempt.run_id.clone().unwrap(),
                },
                code: "CLAIM_UNCONFIRMED_AT_RESTART".to_owned(),
            };
            let context = store::Context {
                revocations: rt.revocations(),
                now_ms: chrono::Utc::now().timestamp_millis(),
                delivery: None,
            };
            store::apply(pool, &context, &goal_id, lost).await.unwrap();
        }
    }

    async fn claim_ready(pool: &SqlitePool, rt: &SupervisorRuntime) -> crate::supervisor::Dispatch {
        let dispatch = crate::supervisor::ready_dispatches(pool, 1)
            .await
            .unwrap()
            .remove(0);
        let context = store::Context {
            revocations: rt.revocations(),
            now_ms: chrono::Utc::now().timestamp_millis(),
            delivery: None,
        };
        let claim = Command::Claim {
            run_id: format!("run-{}", dispatch.goal_id),
            harness_id: "omo".to_owned(),
            account_id: String::new(),
        };
        store::apply(pool, &context, &dispatch.goal_id, claim)
            .await
            .unwrap();
        dispatch
    }

    #[tokio::test]
    async fn cancel_command_says_when_a_worker_was_not_stopped() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let (_, goal_id) = started_item(&pool, &rt).await;
        let dispatch = claim_ready(&pool, &rt).await;
        let mut conn = pool.acquire().await.unwrap();
        let work = store::load(&mut conn, &dispatch.goal_id).await.unwrap();
        drop(conn);
        let attempt = work.attempt().unwrap();
        let started = Command::Started {
            attempt: Attempt {
                request: attempt.request,
                generation: attempt.generation,
                run_id: attempt.run_id.clone().unwrap(),
            },
            session: "pane-1".to_owned(),
        };
        let context = store::Context {
            revocations: rt.revocations(),
            now_ms: chrono::Utc::now().timestamp_millis(),
            delivery: None,
        };
        store::apply(&pool, &context, &dispatch.goal_id, started)
            .await
            .unwrap();
        // As the dispatcher does before it types: the run records the pane it goes into.
        sqlx::query("UPDATE supervisor_goal_runs SET fap_thread = 'pane-1', pane_state = 'open'")
            .execute(&pool)
            .await
            .unwrap();

        // No agent control here, so the stop receipt is `not_available`.
        let reply = owner_commands::handle(&pool, &format!("cancel goal {goal_id}"))
            .await
            .unwrap();
        assert!(
            reply.contains("may still be running") || reply.contains("직접 중지"),
            "{reply}"
        );
    }

    #[tokio::test]
    async fn cancel_command_on_an_uncertain_goal_names_the_first_worker() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let (_, goal_id) = started_item(&pool, &rt).await;
        claim_ready(&pool, &rt).await;
        lose_claims(&pool, &rt).await;

        let reply = owner_commands::handle(&pool, &format!("cancel goal {goal_id}"))
            .await
            .unwrap();
        assert!(
            reply.contains("first worker") || reply.contains("첫 작업자"),
            "{reply}"
        );

        // A run a restart could not confirm is the same unknown send, and warns the same way.
        backlog::add(&pool, &sample_work("unconfirmed"), 0, Some("m21:c1"))
            .await
            .unwrap();
        tick(&pool, &rt).await.unwrap();
        let held: String =
            sqlx::query_scalar("SELECT goal_id FROM supervisor_goals WHERE run_state = 'ready'")
                .fetch_one(&pool)
                .await
                .unwrap();
        claim_ready(&pool, &rt).await;
        lose_claims(&pool, &rt).await;
        let reply = owner_commands::handle(&pool, &format!("cancel goal {held}"))
            .await
            .unwrap();
        assert!(
            reply.contains("first worker") || reply.contains("첫 작업자"),
            "{reply}"
        );
    }

    #[tokio::test]
    async fn an_uncertain_message_leaves_out_a_title_that_looks_like_a_secret() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        backlog::set_max_open(&pool, 20).await.unwrap();
        // One goal is told on its own, the four after it in one summary.
        for (batch, goals) in [1_usize, 4].into_iter().enumerate() {
            for n in 0..goals {
                let source = format!("m22:c{batch}-{n}");
                let work = sample_work(&format!("hidden-{batch}-{n}"));
                backlog::add(&pool, &work, 0, Some(&source)).await.unwrap();
                tick(&pool, &rt).await.unwrap();
                claim_ready(&pool, &rt).await;
            }
            sqlx::query("UPDATE lanes SET title = 'rotate ghp_0123456789abcdefghij'")
                .execute(&pool)
                .await
                .unwrap();
            lose_claims(&pool, &rt).await;
            crate::supervisor::goal_report::announce_uncertain(&pool)
                .await
                .unwrap();
        }
        let messages: Vec<String> =
            sqlx::query_scalar("SELECT text FROM supervisor_app_transcript ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(
            messages.iter().all(|message| !message.contains("ghp_")),
            "{messages:?}"
        );
        let goals: Vec<String> = sqlx::query_scalar("SELECT goal_id FROM supervisor_goals")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(goals.len(), 5);
        assert!(goals.iter().all(|goal| messages
            .iter()
            .any(|message| message.contains(goal.as_str()))));
    }

    #[tokio::test]
    async fn many_uncertain_goals_get_one_summary_and_a_later_one_its_own_message() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        backlog::set_max_open(&pool, 20).await.unwrap();
        let start = |n: usize| {
            let (pool, rt) = (pool.clone(), rt.clone());
            async move {
                let source = format!("m20:c{n}");
                let work = sample_work(&format!("lost-{n}"));
                backlog::add(&pool, &work, 0, Some(&source)).await.unwrap();
                tick(&pool, &rt).await.unwrap();
                claim_ready(&pool, &rt).await;
            }
        };
        let told = || async {
            sqlx::query_scalar::<_, String>(
                "SELECT text FROM supervisor_app_transcript ORDER BY id",
            )
            .fetch_all(&pool)
            .await
            .unwrap()
        };
        for n in 0..12 {
            start(n).await;
        }
        lose_claims(&pool, &rt).await;
        for _ in 0..2 {
            crate::supervisor::goal_report::announce_uncertain(&pool)
                .await
                .unwrap();
        }
        let messages = told().await;
        assert_eq!(messages.len(), 1, "{messages:?}");
        let goals: Vec<String> = sqlx::query_scalar("SELECT goal_id FROM supervisor_goals")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(goals.len(), 12);
        assert!(
            goals.iter().all(|goal| messages[0].contains(goal.as_str())),
            "{messages:?}"
        );

        start(12).await;
        lose_claims(&pool, &rt).await;
        crate::supervisor::goal_report::announce_uncertain(&pool)
            .await
            .unwrap();
        let messages = told().await;
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(messages[1].contains("lost-12") && !messages[1].contains("lost-0"));
    }

    #[tokio::test]
    async fn crash_after_cancelling_a_failed_goal_still_queues_the_item() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let (item_id, goal_id) = started_item(&pool, &rt).await;
        backlog::note_failure(&pool, &item_id, "DISPATCH_FAILED: first reason")
            .await
            .unwrap();
        let goal = goal_of(&pool, &goal_id).await.unwrap().unwrap();
        request::cancel_goal(
            &pool,
            &rt,
            &goal,
            goal.revision,
            FAILED_GOAL_CANCELLED,
            None,
        )
        .await
        .unwrap();

        backlog::set_paused(&pool, true).await.unwrap();
        tick(&pool, &rt).await.unwrap();
        let queued = backlog::get(&pool, &item_id).await.unwrap().unwrap();
        assert_eq!(queued.state, backlog::State::Queued);
        assert_eq!(queued.reason.as_deref(), Some("first reason"));
    }

    #[tokio::test]
    async fn no_code_prefix_reaches_the_item() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let (item_id, goal_id) = started_item(&pool, &rt).await;
        backlog::set_paused(&pool, true).await.unwrap();
        degrade(
            &pool,
            &goal_id,
            "SETTLE_REFUSED: CHECK_FAILED: tests failed; OWNER_APPROVAL_REQUIRED: confirm it",
        )
        .await;

        tick(&pool, &rt).await.unwrap();
        let queued = backlog::get(&pool, &item_id).await.unwrap().unwrap();
        assert_eq!(queued.reason.as_deref(), Some("tests failed; confirm it"));

        backlog::claim(&pool, &item_id).await.unwrap().unwrap();
        backlog::fail_unadmitted(&pool, &item_id, "SUPERVISOR_STANDBY: goal g is held")
            .await
            .unwrap();
        let asked = backlog::get(&pool, &item_id).await.unwrap().unwrap();
        assert_eq!(asked.reason.as_deref(), Some("goal g is held"));
    }

    #[tokio::test]
    async fn goal_cancelled_by_the_owner_closes_the_item() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let (item_id, goal_id) = started_item(&pool, &rt).await;
        let goal = goal_of(&pool, &goal_id).await.unwrap().unwrap();
        request::cancel_goal(&pool, &rt, &goal, goal.revision, "cancelled by owner", None)
            .await
            .unwrap();

        tick(&pool, &rt).await.unwrap();
        let closed = backlog::get(&pool, &item_id).await.unwrap().unwrap();
        assert_eq!(closed.state, backlog::State::Cancelled);
    }

    /// Stands in for the dispatcher: no start waits for a worker any more.
    async fn drain_ready(pool: &SqlitePool) {
        sqlx::query("UPDATE supervisor_dispatches SET state = 'superseded' WHERE state = 'ready'")
            .execute(pool)
            .await
            .unwrap();
    }

    fn sample_work(title: &str) -> SubmitWork {
        SubmitWork {
            project_id: None,
            host_id: None,
            kind: None,
            title: title.into(),
            instruction: format!("Complete {title}."),
            requirements: vec![RequirementSpec {
                id: "R1".into(),
                text: "Tests pass".into(),
                verifier: "cargo test".into(),
            }],
            cwd: None,
            operations: Vec::new(),
            turn_limit: None,
        }
    }

    #[tokio::test]
    async fn starts_up_to_limit_in_priority_order_and_starts_third_when_one_ends() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let a = backlog::add(&pool, &sample_work("low"), 2, Some("m1:c1"))
            .await
            .unwrap();
        let b = backlog::add(&pool, &sample_work("high-1"), 0, Some("m1:c2"))
            .await
            .unwrap();
        let c = backlog::add(&pool, &sample_work("high-2"), 1, Some("m1:c3"))
            .await
            .unwrap();

        tick(&pool, &rt).await.unwrap();
        let b_after = backlog::get(&pool, &b.item_id).await.unwrap().unwrap();
        let c_after = backlog::get(&pool, &c.item_id).await.unwrap().unwrap();
        let a_after = backlog::get(&pool, &a.item_id).await.unwrap().unwrap();
        assert_eq!(b_after.state, backlog::State::Started);
        assert_eq!(c_after.state, backlog::State::Started);
        assert_eq!(a_after.state, backlog::State::Queued);

        complete_goal(&pool, &b_after.goal_id.unwrap()).await;
        drain_ready(&pool).await;

        tick(&pool, &rt).await.unwrap();
        let b_done = backlog::get(&pool, &b.item_id).await.unwrap().unwrap();
        let a_started = backlog::get(&pool, &a.item_id).await.unwrap().unwrap();
        assert_eq!(b_done.state, backlog::State::Done);
        assert_eq!(a_started.state, backlog::State::Started);
    }

    #[tokio::test]
    async fn crash_after_claim_recovers_same_goal_not_two() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let item = backlog::add(&pool, &sample_work("crash-test"), 0, Some("m2:c1"))
            .await
            .unwrap();
        let claimed = backlog::claim(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(claimed.start_no, 1);
        assert!(claimed.goal_id.is_none());

        tick(&pool, &rt).await.unwrap();
        let first = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        let goal_id = first.goal_id.clone().expect("goal_id recorded");

        sqlx::query("UPDATE supervisor_backlog SET goal_id = NULL WHERE item_id = ?")
            .bind(&item.item_id)
            .execute(&pool)
            .await
            .unwrap();
        tick(&pool, &rt).await.unwrap();
        let second = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(second.goal_id.as_deref(), Some(goal_id.as_str()));
        assert_eq!(second.start_no, 1);
    }

    #[tokio::test]
    async fn failed_twice_then_answered_gets_new_goal() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let item = backlog::add(&pool, &sample_work("retry-test"), 0, Some("m3:c1"))
            .await
            .unwrap();

        tick(&pool, &rt).await.unwrap();
        let s1 = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        let g1 = s1.goal_id.unwrap();
        fail_goal(&pool, &g1).await;

        tick(&pool, &rt).await.unwrap();
        let s2 = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        let g2 = s2.goal_id.unwrap();
        assert_ne!(g1, g2);
        fail_goal(&pool, &g2).await;

        tick(&pool, &rt).await.unwrap();
        let q = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(q.state, backlog::State::Question);

        assert!(backlog::answer(&pool, &item.item_id, Some("try again"))
            .await
            .unwrap());
        tick(&pool, &rt).await.unwrap();
        let s3 = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(s3.state, backlog::State::Started);
        let g3 = s3.goal_id.unwrap();
        assert_ne!(g3, g2);
    }

    #[tokio::test]
    async fn stop_pause_question_and_day_limit_start_nothing() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let item = backlog::add(&pool, &sample_work("gated"), 0, Some("m4:c1"))
            .await
            .unwrap();

        backlog::set_paused(&pool, true).await.unwrap();
        tick(&pool, &rt).await.unwrap();
        assert_eq!(
            backlog::get(&pool, &item.item_id)
                .await
                .unwrap()
                .unwrap()
                .state,
            backlog::State::Queued
        );
        backlog::set_paused(&pool, false).await.unwrap();

        sqlx::query(
            "INSERT INTO supervisor_stop(id, stopped_at) VALUES(1, '2026-12-26T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        tick(&pool, &rt).await.unwrap();
        assert_eq!(
            backlog::get(&pool, &item.item_id)
                .await
                .unwrap()
                .unwrap()
                .state,
            backlog::State::Queued
        );
        sqlx::query("DELETE FROM supervisor_stop")
            .execute(&pool)
            .await
            .unwrap();

        usage_limits::set_limit(&pool, Scope::Day, Some(100))
            .await
            .unwrap();
        usage_limits::record_usage(&pool, "run-1", 100)
            .await
            .unwrap();
        tick(&pool, &rt).await.unwrap();
        assert_eq!(
            backlog::get(&pool, &item.item_id)
                .await
                .unwrap()
                .unwrap()
                .state,
            backlog::State::Queued
        );
    }

    #[tokio::test]
    async fn one_message_queues_three_items_and_replay_adds_none() {
        let (pool, _) = owner_pool().await;
        let rt = std::sync::Arc::new(SupervisorRuntime::new());
        let tools = crate::supervisor::app_work::AppWorkTools::new(
            pool.clone(),
            std::sync::Arc::clone(&rt),
        );
        let guard = crate::supervisor::app_work::AppTurnGuard::begin_on(
            rt.turns(),
            crate::supervisor::app_work::APP_TURNS,
            "msg-1",
            "queue three items",
        );
        let turn = Some(guard.token());
        for title in ["one", "two", "three"] {
            let req = crate::supervisor::work_call::WorkToolRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                scope: crate::supervisor::app_work::app_scope(),
                turn,
                engine_corrects: true,
                call: crate::supervisor::work_call::WorkToolCall::BacklogAdd {
                    title: title.into(),
                    requirements: vec![r#"Tests pass | check: command ["cargo","test"]"#.into()],
                    project: None,
                    cwd: None,
                    checks: Vec::new(),
                    priority: 2,
                },
            };
            tools.handle(req).await.unwrap();
        }
        assert_eq!(backlog::list(&pool, false).await.unwrap().len(), 3);
        assert!(guard.record().queued);

        let replay = crate::supervisor::work_call::WorkToolRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            scope: crate::supervisor::app_work::app_scope(),
            turn,
            engine_corrects: true,
            call: crate::supervisor::work_call::WorkToolCall::BacklogAdd {
                title: "one".into(),
                requirements: vec![r#"Tests pass | check: command ["cargo","test"]"#.into()],
                project: None,
                cwd: None,
                checks: Vec::new(),
                priority: 2,
            },
        };
        tools.handle(replay).await.unwrap();
        let items = backlog::list(&pool, false).await.unwrap();
        assert_eq!(items.len(), 3);
        // The unique source id carries a hash of the work, never the work itself.
        for item in items {
            let source = item.source_message_id.unwrap();
            let (_, digest) = source.rsplit_once(':').unwrap();
            assert_eq!(digest.len(), 64);
            assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
            assert!(!source.contains("Tests pass"));
        }
    }

    #[tokio::test]
    async fn backlog_update_refuses_priority_together_with_cancel_or_answer() {
        let (pool, _) = owner_pool().await;
        let item = backlog::add(&pool, &sample_work("mixed-update"), 2, None)
            .await
            .unwrap();
        let rt = SupervisorRuntime::new();
        let tools = crate::supervisor::app_work::AppWorkTools::new(pool.clone(), rt.clone());
        let guard = crate::supervisor::app_work::AppTurnGuard::begin(
            rt.turns(),
            "msg-mixed",
            "change the queued fix",
        );
        for (cancel, answer) in [(true, false), (false, true)] {
            let refused = tools
                .handle(crate::supervisor::work_call::WorkToolRequest {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    scope: crate::supervisor::app_work::app_scope(),
                    turn: Some(guard.token()),
                    engine_corrects: true,
                    call: crate::supervisor::work_call::WorkToolCall::BacklogUpdate {
                        item_id: item.item_id.clone(),
                        priority: Some(0),
                        cancel,
                        answer,
                        reason: Some("yes".into()),
                    },
                })
                .await
                .unwrap_err();
            assert_eq!(refused.code, "SUPERVISOR_WORK_INVALID");
        }
        let kept = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(kept, item);
    }

    /// One owner turn that queues a task for the project it names.
    async fn add_to_project(
        pool: &SqlitePool,
        project: &str,
    ) -> Result<serde_json::Value, crate::supervisor::work_call::WorkToolRejection> {
        let rt = SupervisorRuntime::new();
        let tools = crate::supervisor::app_work::AppWorkTools::new(pool.clone(), rt.clone());
        let guard = crate::supervisor::app_work::AppTurnGuard::begin(
            rt.turns(),
            "msg-named",
            "queue the readme fix",
        );
        tools
            .handle(crate::supervisor::work_call::WorkToolRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                scope: crate::supervisor::app_work::app_scope(),
                turn: Some(guard.token()),
                engine_corrects: true,
                call: crate::supervisor::work_call::WorkToolCall::BacklogAdd {
                    title: "readme fix".into(),
                    requirements: vec![r#"Tests pass | check: command ["cargo","test"]"#.into()],
                    project: Some(project.into()),
                    cwd: None,
                    checks: Vec::new(),
                    priority: 2,
                },
            })
            .await
    }

    #[tokio::test]
    async fn backlog_add_uses_the_named_project() {
        let (pool, _) = owner_pool().await;
        let identity = ensure_identity(&pool, "desktop:owner").await.unwrap();
        let second = add_project(&pool, &identity.supervisor_id, "proj-2").await;

        add_to_project(&pool, "proj-2").await.unwrap();

        let items = backlog::list(&pool, false).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].project_id, second);
    }

    #[tokio::test]
    async fn backlog_add_refuses_an_unknown_project_and_stores_nothing() {
        let (pool, _) = owner_pool().await;
        let identity = ensure_identity(&pool, "desktop:owner").await.unwrap();
        add_project(&pool, &identity.supervisor_id, "proj-2").await;

        let refused = add_to_project(&pool, "nosuchproject").await.unwrap_err();

        assert_eq!(refused.code, "SUPERVISOR_WORK_INVALID");
        assert!(backlog::list(&pool, true).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn mail_or_webhook_turn_cannot_add_or_update() {
        let (pool, _) = owner_pool().await;
        let rt = std::sync::Arc::new(SupervisorRuntime::new());
        let hub_channel = crate::supervisor::app_work::OwnerChannel {
            channel_key: std::borrow::Cow::Borrowed("system"),
            adapter: crate::supervisor::ChannelProvider::SYSTEM,
            owner_authored: false,
        };
        let tools = crate::supervisor::app_work::AppWorkTools::on(
            pool.clone(),
            std::sync::Arc::clone(&rt),
            hub_channel.clone(),
        );
        let guard = crate::supervisor::app_work::AppTurnGuard::begin_on(
            rt.turns(),
            hub_channel.clone(),
            "mail-1",
            "from mail",
        );
        let turn = Some(guard.token());
        let add_req = crate::supervisor::work_call::WorkToolRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            scope: hub_channel.scope(),
            turn,
            engine_corrects: true,
            call: crate::supervisor::work_call::WorkToolCall::BacklogAdd {
                title: "tainted".into(),
                requirements: vec![r#"Tests pass | check: command ["cargo","test"]"#.into()],
                project: None,
                cwd: None,
                checks: Vec::new(),
                priority: 2,
            },
        };
        assert!(tools.handle(add_req).await.is_err());

        let upd_req = crate::supervisor::work_call::WorkToolRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            scope: hub_channel.scope(),
            turn,
            engine_corrects: true,
            call: crate::supervisor::work_call::WorkToolCall::BacklogUpdate {
                item_id: "x".into(),
                priority: Some(0),
                cancel: false,
                answer: false,
                reason: None,
            },
        };
        assert!(tools.handle(upd_req).await.is_err());
    }

    #[tokio::test]
    async fn blocked_recovery_admits_nothing_until_resume() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let item = backlog::add(&pool, &sample_work("paused-crash"), 0, Some("m13:c1"))
            .await
            .unwrap();
        backlog::claim(&pool, &item.item_id).await.unwrap().unwrap();
        backlog::set_paused(&pool, true).await.unwrap();

        tick(&pool, &rt).await.unwrap();
        let held = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(held.state, backlog::State::Started);
        assert!(held.goal_id.is_none());
        let goals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_goals")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(goals, 0);

        backlog::set_paused(&pool, false).await.unwrap();
        tick(&pool, &rt).await.unwrap();
        let resumed = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        assert!(resumed.goal_id.is_some());
    }

    #[tokio::test]
    async fn item_cancelled_during_admission_leaves_no_live_goal() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let item = backlog::add(&pool, &sample_work("cancel-race"), 0, Some("m14:c1"))
            .await
            .unwrap();
        let claimed = backlog::claim(&pool, &item.item_id).await.unwrap().unwrap();
        backlog::cancel(&pool, &item.item_id, Some("stop"))
            .await
            .unwrap();

        submit_claimed(&pool, &rt, &claimed).await.unwrap();

        let states: Vec<String> = sqlx::query_scalar("SELECT run_state FROM supervisor_goals")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(states, vec!["cancelled".to_owned()]);
    }

    #[tokio::test]
    async fn item_that_becomes_a_question_is_told_once() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let item = backlog::add(&pool, &sample_work("ask-me"), 0, Some("m15:c1"))
            .await
            .unwrap();
        for reason in ["first refusal", "several hosts; pick one"] {
            backlog::claim(&pool, &item.item_id).await.unwrap().unwrap();
            backlog::fail_unadmitted(&pool, &item.item_id, reason)
                .await
                .unwrap();
        }

        tick(&pool, &rt).await.unwrap();
        tick(&pool, &SupervisorRuntime::new()).await.unwrap();

        let told: Vec<String> = sqlx::query_scalar("SELECT text FROM supervisor_app_transcript")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(
            told[0].contains("ask-me") && told[0].contains("pick one"),
            "{told:?}"
        );
    }

    #[tokio::test]
    async fn answer_reaches_new_goal_body() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let item = backlog::add(&pool, &sample_work("ans-body"), 0, Some("m5:c1"))
            .await
            .unwrap();
        sqlx::query(
            "UPDATE supervisor_backlog SET state = 'question', attempts = 2 WHERE item_id = ?",
        )
        .bind(&item.item_id)
        .execute(&pool)
        .await
        .unwrap();

        assert!(backlog::answer(&pool, &item.item_id, Some("use port 8080"))
            .await
            .unwrap());
        tick(&pool, &rt).await.unwrap();
        let updated = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(updated.state, backlog::State::Started);
        let body: String =
            sqlx::query_scalar("SELECT body FROM supervisor_requests WHERE goal_id = ?")
                .bind(updated.goal_id.unwrap())
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(body.contains("use port 8080"));
    }

    #[tokio::test]
    async fn temporary_error_does_not_use_attempt() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let item = backlog::add(&pool, &sample_work("temp-err"), 0, Some("m6:c1"))
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER fail_req_insert BEFORE INSERT ON supervisor_requests
             BEGIN SELECT RAISE(ABORT, 'simulated storage failure'); END;",
        )
        .execute(&pool)
        .await
        .unwrap();

        tick(&pool, &rt).await.unwrap();
        let after_err = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(after_err.state, backlog::State::Started);
        assert_eq!(after_err.attempts, 0);
        assert_eq!(after_err.start_no, 1);
        assert!(after_err.goal_id.is_none());

        sqlx::query("DROP TRIGGER fail_req_insert")
            .execute(&pool)
            .await
            .unwrap();
        tick(&pool, &rt).await.unwrap();
        let recovered = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(recovered.state, backlog::State::Started);
        assert_eq!(recovered.start_no, 1);
        assert!(recovered.goal_id.is_some());
    }

    #[tokio::test]
    async fn cancel_started_item_without_goal_id_cancels_goal() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let item = backlog::add(&pool, &sample_work("cancel-no-id"), 0, Some("m8b:c1"))
            .await
            .unwrap();
        tick(&pool, &rt).await.unwrap();
        let started = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        let goal_id = started.goal_id.unwrap();

        sqlx::query("UPDATE supervisor_backlog SET goal_id = NULL WHERE item_id = ?")
            .bind(&item.item_id)
            .execute(&pool)
            .await
            .unwrap();

        assert!(
            backlog::cancel_item_and_goal(&pool, &rt, &item.item_id, Some("stop"), None)
                .await
                .unwrap()
        );
        let cancelled = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(cancelled.state, backlog::State::Cancelled);
        let run_state: String =
            sqlx::query_scalar("SELECT run_state FROM supervisor_goals WHERE goal_id = ?")
                .bind(&goal_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(run_state, "cancelled");
    }

    #[tokio::test]
    async fn refusal_ends_as_question_after_two_passes() {
        let (pool, _) = owner_pool().await;
        let item = backlog::add(&pool, &sample_work("refuse-2"), 0, Some("m7:c1"))
            .await
            .unwrap();
        backlog::claim(&pool, &item.item_id).await.unwrap().unwrap();
        assert!(backlog::fail_unadmitted(&pool, &item.item_id, "refused 1")
            .await
            .unwrap());
        let after1 = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(after1.state, backlog::State::Queued);
        assert_eq!(after1.attempts, 1);

        backlog::claim(&pool, &item.item_id).await.unwrap().unwrap();
        assert!(backlog::fail_unadmitted(&pool, &item.item_id, "refused 2")
            .await
            .unwrap());
        let after2 = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(after2.state, backlog::State::Question);
        assert_eq!(after2.attempts, 2);
    }

    #[tokio::test]
    async fn held_admissions_do_not_drain_backlog() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let mut w1 = sample_work("held-1");
        w1.cwd = Some("/tmp/nonexistent-project".into());
        let mut w2 = sample_work("held-2");
        w2.cwd = Some("/tmp/nonexistent-project".into());
        let i1 = backlog::add(&pool, &w1, 0, Some("m9:c1")).await.unwrap();
        let i2 = backlog::add(&pool, &w2, 0, Some("m9:c2")).await.unwrap();

        tick(&pool, &rt).await.unwrap();
        let s1 = backlog::get(&pool, &i1.item_id).await.unwrap().unwrap();
        let s2 = backlog::get(&pool, &i2.item_id).await.unwrap().unwrap();
        assert_eq!(s1.state, backlog::State::Started);
        assert_eq!(s2.state, backlog::State::Queued);
    }

    #[tokio::test]
    async fn project_and_cwd_reach_goal_without_hold() {
        let (pool, project) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let mut w = sample_work("with-proj");
        w.project_id = Some(project);
        w.cwd = Some("/tmp/proj-1".into());
        let item = backlog::add(&pool, &w, 0, Some("m10:c1")).await.unwrap();
        tick(&pool, &rt).await.unwrap();
        let started = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(started.state, backlog::State::Started);
        let goal_id = started.goal_id.unwrap();
        let run_state: String =
            sqlx::query_scalar("SELECT run_state FROM supervisor_goals WHERE goal_id = ?")
                .bind(&goal_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_ne!(run_state, "awaiting_owner");
    }

    #[tokio::test]
    async fn unchanged_pass_writes_nothing() {
        let (pool, _) = owner_pool().await;
        let rt = SupervisorRuntime::new();
        let item = backlog::add(&pool, &sample_work("no-write"), 0, Some("m11:c1"))
            .await
            .unwrap();
        tick(&pool, &rt).await.unwrap();
        let started = backlog::get(&pool, &item.item_id).await.unwrap().unwrap();
        let goal_id = started.goal_id.unwrap();

        let changed = backlog::settle_from_goal(
            &pool,
            &goal_id,
            GoalEndState::Completed {
                delivery: Some(goal_delivery::State::Declined),
                reason: Some("declined by owner".into()),
            },
        )
        .await
        .unwrap();
        assert!(changed);
        let first_ts = backlog::get(&pool, &item.item_id)
            .await
            .unwrap()
            .unwrap()
            .updated_at;

        let changed_again = backlog::settle_from_goal(
            &pool,
            &goal_id,
            GoalEndState::Completed {
                delivery: Some(goal_delivery::State::Declined),
                reason: Some("declined by owner".into()),
            },
        )
        .await
        .unwrap();
        assert!(!changed_again);
        let second_ts = backlog::get(&pool, &item.item_id)
            .await
            .unwrap()
            .unwrap()
            .updated_at;
        assert_eq!(first_ts, second_ts);
    }
}
