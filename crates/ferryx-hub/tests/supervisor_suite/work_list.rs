//! The panel's work list (plan todo 16): every open supervisor goal with its origin and what
//! done means for it, plus the goals that ended inside the panel's window.
use crate::work::transition_goal;
use std::collections::HashMap;
use std::sync::Arc;

use ferryx_hub::fleet::{assemble_panel, PanelSources};
use ferryx_hub::goals::contract::RequirementSpec;
use ferryx_hub::supervisor::admission::{
    submit_work, ActorContext, OperationClass, OwnerChoices, SubmitOutcome, SubmitWork,
};
use ferryx_hub::supervisor::panel_contract::{WorkItem, WorkOrigin};
use ferryx_hub::supervisor::system_work::{self, tests::owner_pool, tests::OWNER};
use ferryx_hub::supervisor::work_list::SqliteWorkList;
use ferryx_hub::supervisor::{ChannelProvider, RunState};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

fn work(title: &str, done_means: &str) -> SubmitWork {
    SubmitWork {
        project_id: None,
        host_id: None,
        kind: None,
        title: title.into(),
        instruction: format!("{title}."),
        requirements: vec![RequirementSpec {
            id: "r1".into(),
            text: done_means.into(),
            verifier: "verify.sh exits 0".into(),
        }],
        cwd: None,
        operations: OperationClass::BASELINE.to_vec(),
        turn_limit: None,
    }
}

fn owner_actor(message_id: &str, body: &str) -> ActorContext {
    ActorContext {
        principal: OWNER.into(),
        source_adapter: ChannelProvider::DESKTOP,
        source_message_id: message_id.into(),
        source_body: body.into(),
        original_body: None,
        channel_binding_id: None,
        choices: OwnerChoices::default(),
    }
}

/// The admitted goal's id, revision and state.
fn admitted(outcome: SubmitOutcome) -> (String, i64, RunState) {
    match outcome {
        SubmitOutcome::Admitted(work) | SubmitOutcome::AwaitingOwner(work) => {
            (work.receipt.goal_id.clone(), work.revision, work.run_state)
        }
        other => panic!("expected an admitted goal, got {other:?}"),
    }
}

async fn owner_goal(
    pool: &sqlx::SqlitePool,
    message_id: &str,
    title: &str,
) -> (String, i64, RunState) {
    let body = format!("{title}, please.");
    admitted(
        submit_work(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            &owner_actor(message_id, &body),
            &work(title, "result.txt contains READY"),
        )
        .await
        .unwrap(),
    )
}

async fn cancel(pool: &sqlx::SqlitePool, (goal_id, revision, state): &(String, i64, RunState)) {
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        *revision,
        *state,
        RunState::Cancelled,
        Some("owner cancelled"),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn the_work_list_shows_owner_and_cron_goals_with_what_done_means() {
    let pool = owner_pool().await;
    let (owner, ..) = owner_goal(&pool, "m-1", "Write result.txt").await;
    let (cron, ..) = admitted(
        system_work::submit(
            &pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            "cron-problem-7",
            "Cron job nightly failed (problem 7).",
            &work("Fix cron nightly", "the job's next run succeeds"),
        )
        .await
        .unwrap(),
    );
    let (system, ..) = admitted(
        system_work::submit(
            &pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            "digest-1",
            "Shorten the digest.",
            &work("Shorten the digest", "the digest fits one screen"),
        )
        .await
        .unwrap(),
    );
    let ended_today = owner_goal(&pool, "m-2", "Rename the flag").await;
    cancel(&pool, &ended_today).await;
    let ended_long_ago = owner_goal(&pool, "m-3", "Drop the old index").await;
    cancel(&pool, &ended_long_ago).await;
    sqlx::query(
        "UPDATE supervisor_goals SET updated_at = '2020-01-01T00:00:00+00:00' WHERE goal_id = ?",
    )
    .bind(&ended_long_ago.0)
    .execute(&pool)
    .await
    .unwrap();

    let sources = PanelSources {
        work: Some(Arc::new(SqliteWorkList::new(pool.clone()))),
        ..PanelSources::default()
    };
    let since_ms = chrono::Utc::now().timestamp_millis() - DAY_MS;
    let panel = assemble_panel(&sources, Vec::new(), false, true, since_ms).await;
    let rows: HashMap<&str, &WorkItem> = panel
        .work
        .iter()
        .map(|item| (item.goal_id.as_str(), item))
        .collect();

    let cron = rows[cron.as_str()];
    assert_eq!(cron.origin, WorkOrigin::Cron);
    assert_eq!(cron.title, "Fix cron nightly");
    assert_eq!(
        cron.done_means,
        vec!["the job's next run succeeds".to_owned()]
    );
    let owner = rows[owner.as_str()];
    assert_eq!(owner.origin, WorkOrigin::Owner);
    assert_eq!(owner.title, "Write result.txt");
    assert_eq!(
        owner.done_means,
        vec!["result.txt contains READY".to_owned()]
    );
    assert_eq!(
        rows[system.as_str()].origin,
        WorkOrigin::System,
        "other hub work is the system's"
    );
    assert_eq!(
        rows[ended_today.0.as_str()].run_state,
        RunState::Cancelled,
        "a goal cancelled inside the window stays listed"
    );
    assert!(
        !rows.contains_key(ended_long_ago.0.as_str()),
        "a goal that ended before the window is gone"
    );
    assert_eq!(panel.work.len(), 4);
}
