//! What the dispatcher leaves in the work store when it cannot send: one `capacity` block while
//! it waits for a pane, and `setup_missing` when no worker can be launched.

use std::sync::Arc;

use ferryx_hub::agent_control::{AgentOp, RecordingControl, LOCAL_HOST_ID};
use ferryx_hub::goals::contract::RequirementSpec;
use ferryx_hub::storage::WriteTx;
use ferryx_hub::supervisor::dispatcher::Dispatcher;
use ferryx_hub::supervisor::*;
use ferryx_hub_core::supervisor::delivery::Revocations;
use ferryx_hub_work::store::{self, Context, NewGoal};
use ferryx_hub_work::{BlockKind, Phase};
use sqlx::SqlitePool;
use uuid::Uuid;

use super::pane_dispatch::PaneDispatcher;
use crate::work;

const PANE: &str = "pane-freed";

/// One admitted local terminal goal that no pane is chosen for.
async fn admitted() -> (SqlitePool, String) {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let (identity, project, _) = provision_owner(
        &pool,
        "owner",
        "project",
        "repo",
        LOCAL_HOST_ID,
        "/tmp/.git",
    )
    .await
    .unwrap();
    let request = AdmitRequest {
        supervisor_id: identity.supervisor_id,
        owner_principal: "owner".to_owned(),
        source_adapter: ChannelProvider::CLI,
        source_message_id: "m1".to_owned(),
        body: "do it".to_owned(),
        project_id: project.project_id,
        channel_binding_id: None,
        target: ExecutionTarget {
            kind: ExecutionKind::Pty,
            host_id: LOCAL_HOST_ID.to_owned(),
        },
        title: "title".to_owned(),
        cwd: "/tmp".to_owned(),
        instruction: "do it".to_owned(),
        requirements: vec![RequirementSpec {
            id: "r1".to_owned(),
            text: "it works".to_owned(),
            verifier: "owner".to_owned(),
        }],
        mode: ferryx_hub::goals::types::GoalMode::Full,
        turn_limit: 3,
        operation_grant: Vec::new(),
    };
    let goal_id = Uuid::new_v4();
    let new = NewGoal {
        request: &request,
        goal_id,
        source_message_id: "m1",
        done_signals: "[]",
        session: None,
        observed: false,
        blocks: Vec::new(),
    };
    let revocations = Revocations::default();
    let context = Context {
        revocations: &revocations,
        now_ms: 1,
        delivery: None,
    };
    let mut tx = pool.begin_write().await.unwrap();
    store::admit_in(&mut tx, &context, &new).await.unwrap();
    tx.commit().await.unwrap();
    (pool, goal_id.to_string())
}

/// How many instructions reached a pane.
fn typed(control: &RecordingControl) -> usize {
    control
        .ops()
        .iter()
        .filter(|(_, op)| matches!(op, AgentOp::Send { .. }))
        .count()
}

#[tokio::test]
async fn a_wait_for_a_pane_keeps_one_capacity_block_and_is_claimed_once() {
    let (pool, goal) = admitted().await;
    let control = Arc::new(RecordingControl::observing());
    let dispatcher = PaneDispatcher::new(&pool, control.clone(), LOCAL_HOST_ID, PANE);

    // The inner drain binds no pane: the run queue has no pane host to open one.
    Dispatcher::drain(&dispatcher).await;
    let first = work::load(&pool, &goal).await;
    let kinds: Vec<BlockKind> = first.blocks.iter().map(|block| block.kind).collect();
    assert_eq!(kinds, [BlockKind::Capacity]);
    assert!(first.blocks[0].escalate_at_ms > Some(first.blocks[0].opened_at_ms));
    for _ in 0..5 {
        dispatcher.sweep().await;
        Dispatcher::drain(&dispatcher).await;
    }
    let waiting = work::load(&pool, &goal).await;
    assert_eq!(waiting.phase, Phase::Queued);
    assert_eq!(waiting.blocks, first.blocks, "the limit is not restarted");
    assert_eq!(typed(&control), 0);

    dispatcher.drain().await;
    dispatcher.drain().await;

    let work = work::load(&pool, &goal).await;
    assert_eq!(work.phase, Phase::Running, "{:?}", work.blocks);
    assert!(work.blocks.is_empty(), "{:?}", work.blocks);
    assert_eq!(typed(&control), 1);
    let (blocks, open): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE closed_at_ms IS NULL)
           FROM work_blocks WHERE goal_id = ? AND kind = 'capacity'",
    )
    .bind(&goal)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((blocks, open), (1, 0));
}

#[tokio::test]
async fn a_launch_no_worker_can_serve_is_setup_missing_with_one_notice() {
    let (pool, goal) = admitted().await;
    // Nothing on this machine serves a native worker session.
    sqlx::query("UPDATE supervisor_execution_bindings SET kind = 'mhc' WHERE goal_id = ?")
        .bind(&goal)
        .execute(&pool)
        .await
        .unwrap();
    let control = Arc::new(RecordingControl::observing());
    let dispatcher = PaneDispatcher::new(&pool, control.clone(), LOCAL_HOST_ID, PANE);

    Dispatcher::drain(&dispatcher).await;
    Dispatcher::drain(&dispatcher).await;

    let work = work::load(&pool, &goal).await;
    assert_eq!(work.phase, Phase::Queued);
    let kinds: Vec<BlockKind> = work.blocks.iter().map(|block| block.kind).collect();
    assert_eq!(kinds, [BlockKind::SetupMissing]);
    let notices: i64 = sqlx::query_scalar("SELECT count(*) FROM work_outbox WHERE goal_id = ?")
        .bind(&goal)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(notices, 1);
    assert_eq!(typed(&control), 0);
}
