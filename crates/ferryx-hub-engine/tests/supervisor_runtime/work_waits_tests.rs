//! A dependency is a block of its goal, and ending it commits with what ends it.

use ferryx_hub_supervisor::supervisor::{
    wakes::{add_dependency, deliver_event},
    SupervisorRuntime, WaitOutcome, WaitState, WaitTarget,
};
use ferryx_hub_work::{BlockKind, Command, Phase};

use crate::work_route_support::{admit, apply, database, load, SUPERVISOR};

fn kinds(work: &ferryx_hub_work::Work) -> Vec<BlockKind> {
    work.blocks.iter().map(|block| block.kind).collect()
}

async fn cancel(pool: &sqlx::SqlitePool, rt: &SupervisorRuntime, goal: &str) {
    let command = Command::Cancel {
        revision: load(pool, goal).await.revision,
        cause: ferryx_hub_work::CancelCause::Owner,
        cancelled_with: Vec::new(),
    };
    apply(pool, rt, goal, command).await;
}

#[tokio::test]
async fn waiting_on_a_child_is_a_block_with_a_limit_and_a_cancelled_child_asks_the_owner() {
    let (pool, rt) = (database().await, SupervisorRuntime::new());
    let parent = admit(&pool, &rt, 1).await;
    let child = admit(&pool, &rt, 2).await;

    let wait = add_dependency(&pool, &rt, &parent, &WaitTarget::ChildGoal(child.clone()))
        .await
        .expect("wait");
    assert_eq!(wait.state, WaitState::Pending);
    let work = load(&pool, &parent).await;
    assert_eq!(kinds(&work), [BlockKind::ChildGoal]);
    assert!(work.blocks[0].escalate_at_ms.is_some());

    cancel(&pool, &rt, &child).await;
    assert_eq!(
        kinds(&load(&pool, &parent).await),
        [BlockKind::OwnerDecision]
    );
}

#[tokio::test]
async fn a_child_that_already_ended_settles_the_new_wait_at_once() {
    let (pool, rt) = (database().await, SupervisorRuntime::new());
    let parent = admit(&pool, &rt, 1).await;
    let child = admit(&pool, &rt, 2).await;
    cancel(&pool, &rt, &child).await;

    let wait = add_dependency(&pool, &rt, &parent, &WaitTarget::ChildGoal(child))
        .await
        .expect("wait");

    assert_ne!(wait.state, WaitState::Pending);
    assert_eq!(
        kinds(&load(&pool, &parent).await),
        [BlockKind::OwnerDecision]
    );
}

#[tokio::test]
async fn an_event_ends_its_block_and_only_once() {
    let (pool, rt) = (database().await, SupervisorRuntime::new());
    let goal = admit(&pool, &rt, 1).await;
    add_dependency(
        &pool,
        &rt,
        &goal,
        &WaitTarget::ExternalEvent("ci".to_owned()),
    )
    .await
    .expect("wait");
    assert_eq!(kinds(&load(&pool, &goal).await), [BlockKind::ExternalEvent]);

    let send = |outcome| deliver_event(&pool, &rt, SUPERVISOR, "ci", "run-1", outcome, &[]);
    let receipts = send(WaitOutcome::Satisfied).await.expect("delivered");

    assert_eq!(receipts[0].wait.state, WaitState::Satisfied);
    let work = load(&pool, &goal).await;
    assert_eq!(work.phase, Phase::Queued);
    assert!(work.blocks.is_empty());
    assert!(send(WaitOutcome::Failed)
        .await
        .expect("replayed")
        .is_empty());
    assert!(load(&pool, &goal).await.blocks.is_empty());
}
