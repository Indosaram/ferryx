//! Integration tests for `ferryx_hub::supervisor::watchdog::pass`.

use ferryx_hub::supervisor::watchdog::pass;
use ferryx_hub::supervisor::SupervisorRuntime;
use ferryx_hub_work::store::{self, Context};
use ferryx_hub_work::testkit::{admit, put};
use ferryx_hub_work::{limits, BlockKind, BlockRef, Command, Dependency, Phase, Work};
use sqlx::SqlitePool;

async fn load(pool: &SqlitePool, goal_id: &str) -> Work {
    let mut conn = pool.acquire().await.unwrap();
    store::load(&mut conn, goal_id).await.unwrap()
}

async fn apply_at(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    now_ms: i64,
    command: Command,
) {
    let context = Context {
        revocations: rt.revocations(),
        now_ms,
        delivery: None,
    };
    store::apply(pool, &context, goal_id, command)
        .await
        .unwrap();
}

async fn notice_keys(pool: &SqlitePool, goal_id: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT notice_key FROM work_outbox WHERE goal_id = ? ORDER BY created_at_ms, notice_key",
    )
    .bind(goal_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn limited_blocks_emit_one_late_notice_and_one_reminder() {
    let cases = [
        (BlockKind::HostUnreachable, Phase::Queued, None),
        (
            BlockKind::ChildGoal,
            Phase::Queued,
            Some(BlockRef::Dependency(Dependency::Child(
                "child-1".to_owned(),
            ))),
        ),
        (
            BlockKind::ExternalEvent,
            Phase::Queued,
            Some(BlockRef::Dependency(Dependency::Event(
                "event-1".to_owned(),
            ))),
        ),
        (BlockKind::Capacity, Phase::Queued, None),
        (BlockKind::CheckerUnavailable, Phase::Checking, None),
    ];

    for (kind, phase, reference) in cases {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let rt = SupervisorRuntime::of_test_thread();
        let work = admit(&pool, "limited").await.unwrap();
        let work = put(&pool, &work.goal_id, phase, &[(kind, reference)])
            .await
            .unwrap();
        let limit = work.blocks[0].escalate_at_ms.unwrap();

        pass(&pool, &rt, None, limit - 1).await.unwrap();
        assert!(
            notice_keys(&pool, &work.goal_id).await.is_empty(),
            "{kind:?}: no notice before limit"
        );

        pass(&pool, &rt, None, limit).await.unwrap();
        let keys = notice_keys(&pool, &work.goal_id).await;
        assert_eq!(keys.len(), 1, "{kind:?}: one late notice at limit");
        assert!(keys[0].ends_with(":late"), "{kind:?}: {}", keys[0]);

        pass(&pool, &rt, None, limit + 1_000).await.unwrap();
        assert_eq!(
            notice_keys(&pool, &work.goal_id).await.len(),
            1,
            "{kind:?}: no duplicate late notice"
        );

        let reminder_at = limit + limits::REMINDER_DELAY_MS;
        pass(&pool, &rt, None, reminder_at - 1).await.unwrap();
        assert_eq!(
            notice_keys(&pool, &work.goal_id).await.len(),
            1,
            "{kind:?}: no reminder before 24 h"
        );

        pass(&pool, &rt, None, reminder_at).await.unwrap();
        let keys = notice_keys(&pool, &work.goal_id).await;
        assert_eq!(keys.len(), 2, "{kind:?}: one reminder after 24 h");
        assert!(
            keys.iter().any(|k| k.ends_with(":reminder")),
            "{kind:?}: {keys:?}"
        );

        pass(&pool, &rt, None, reminder_at + limits::REMINDER_DELAY_MS)
            .await
            .unwrap();
        assert_eq!(
            notice_keys(&pool, &work.goal_id).await.len(),
            2,
            "{kind:?}: never more than one reminder"
        );
    }
}

#[tokio::test]
async fn owner_blocks_emit_one_reminder_after_24_hours() {
    let notified_kinds = [
        BlockKind::CeilingPause,
        BlockKind::UnknownSend,
        BlockKind::OwnerDecision,
        BlockKind::WorkerQuestion,
        BlockKind::LimitReached,
        BlockKind::GrantMissing,
        BlockKind::RunFailed,
    ];

    for kind in notified_kinds {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let rt = SupervisorRuntime::of_test_thread();
        let work = admit(&pool, "owner-block").await.unwrap();
        let work = put(&pool, &work.goal_id, Phase::Queued, &[(kind, None)])
            .await
            .unwrap();
        let opened = work.blocks[0].opened_at_ms;
        assert_eq!(
            notice_keys(&pool, &work.goal_id).await.len(),
            1,
            "{kind:?}: initial notice"
        );

        let reminder_at = opened + limits::REMINDER_DELAY_MS;
        pass(&pool, &rt, None, reminder_at - 1).await.unwrap();
        assert_eq!(
            notice_keys(&pool, &work.goal_id).await.len(),
            1,
            "{kind:?}: no reminder before 24 h"
        );

        pass(&pool, &rt, None, reminder_at).await.unwrap();
        let keys = notice_keys(&pool, &work.goal_id).await;
        assert_eq!(keys.len(), 2, "{kind:?}: one reminder at 24 h");
        assert!(
            keys.iter().any(|k| k.ends_with(":reminder")),
            "{kind:?}: {keys:?}"
        );

        pass(&pool, &rt, None, reminder_at + limits::REMINDER_DELAY_MS)
            .await
            .unwrap();
        assert_eq!(
            notice_keys(&pool, &work.goal_id).await.len(),
            2,
            "{kind:?}: never more than one reminder"
        );
    }

    // OwnerPause is answered by the owner's own command, so it emits no notice or reminder.
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let rt = SupervisorRuntime::of_test_thread();
    let work = admit(&pool, "owner-pause").await.unwrap();
    let work = put(
        &pool,
        &work.goal_id,
        Phase::Queued,
        &[(BlockKind::OwnerPause, None)],
    )
    .await
    .unwrap();
    let opened = work.blocks[0].opened_at_ms;
    pass(&pool, &rt, None, opened + 2 * limits::REMINDER_DELAY_MS)
        .await
        .unwrap();
    assert!(notice_keys(&pool, &work.goal_id).await.is_empty());
}

#[tokio::test]
async fn external_event_past_limit_still_continues_when_event_arrives() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let rt = SupervisorRuntime::of_test_thread();
    let dep = Dependency::Event("deploy-finished".to_owned());
    let work = admit(&pool, "ext-event").await.unwrap();
    let work = put(
        &pool,
        &work.goal_id,
        Phase::Queued,
        &[(
            BlockKind::ExternalEvent,
            Some(BlockRef::Dependency(dep.clone())),
        )],
    )
    .await
    .unwrap();
    let limit = work.blocks[0].escalate_at_ms.unwrap();

    pass(&pool, &rt, None, limit).await.unwrap();
    assert_eq!(notice_keys(&pool, &work.goal_id).await.len(), 1);
    assert!(load(&pool, &work.goal_id)
        .await
        .has_block(BlockKind::ExternalEvent));

    apply_at(
        &pool,
        &rt,
        &work.goal_id,
        limit + 1_000,
        Command::DependencyEnded {
            dependency: dep,
            failed: false,
        },
    )
    .await;

    let after = load(&pool, &work.goal_id).await;
    assert_eq!(after.phase, Phase::Queued);
    assert!(after.blocks.is_empty());
    assert!(after.ready().is_some());
}

#[tokio::test]
async fn setup_missing_is_retried_three_times_60s_apart_then_stops() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let rt = SupervisorRuntime::of_test_thread();
    let work = admit(&pool, "setup-retry").await.unwrap();
    let work = put(
        &pool,
        &work.goal_id,
        Phase::Queued,
        &[(BlockKind::SetupMissing, None)],
    )
    .await
    .unwrap();
    let mut now = work.blocks[0].escalate_at_ms.unwrap();

    pass(&pool, &rt, None, now - 1).await.unwrap();
    let before = load(&pool, &work.goal_id).await;
    assert!(before.has_block(BlockKind::SetupMissing));
    assert_eq!(before.setup_retries, 0);

    pass(&pool, &rt, None, now).await.unwrap();
    let first = load(&pool, &work.goal_id).await;
    assert!(!first.has_block(BlockKind::SetupMissing));
    assert_eq!(first.setup_retries, 1);

    for expected in 2..=limits::SETUP_MISSING_MAX_RETRIES {
        apply_at(
            &pool,
            &rt,
            &work.goal_id,
            now,
            Command::OpenBlock {
                kind: BlockKind::SetupMissing,
                reference: None,
                detail: None,
            },
        )
        .await;
        let blocked = load(&pool, &work.goal_id).await;
        let next = now + limits::SETUP_MISSING_RETRY_INTERVAL_MS;
        assert_eq!(blocked.blocks[0].escalate_at_ms, Some(next));

        pass(&pool, &rt, None, next - 1).await.unwrap();
        assert!(load(&pool, &work.goal_id)
            .await
            .has_block(BlockKind::SetupMissing));

        now = next;
        pass(&pool, &rt, None, now).await.unwrap();
        let retried = load(&pool, &work.goal_id).await;
        assert!(!retried.has_block(BlockKind::SetupMissing));
        assert_eq!(retried.setup_retries, expected);
    }

    // After three clock retries, another setup_missing is not retried by the clock.
    apply_at(
        &pool,
        &rt,
        &work.goal_id,
        now,
        Command::OpenBlock {
            kind: BlockKind::SetupMissing,
            reference: None,
            detail: None,
        },
    )
    .await;
    pass(
        &pool,
        &rt,
        None,
        now + 10 * limits::SETUP_MISSING_RETRY_INTERVAL_MS,
    )
    .await
    .unwrap();
    let exhausted = load(&pool, &work.goal_id).await;
    assert!(exhausted.has_block(BlockKind::SetupMissing));
    assert_eq!(exhausted.setup_retries, limits::SETUP_MISSING_MAX_RETRIES);
}

#[tokio::test]
async fn checking_deadline_opens_checker_unavailable_only_when_unblocked() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let rt = SupervisorRuntime::of_test_thread();

    let open = admit(&pool, "checking-open").await.unwrap();
    let open = put(&pool, &open.goal_id, Phase::Checking, &[])
        .await
        .unwrap();
    let open_deadline = open.phase_deadline_ms.unwrap();

    let paused = admit(&pool, "checking-paused").await.unwrap();
    let paused = put(
        &pool,
        &paused.goal_id,
        Phase::Checking,
        &[(BlockKind::OwnerPause, None)],
    )
    .await
    .unwrap();
    let paused_deadline = paused.phase_deadline_ms.unwrap();

    let before = open_deadline.min(paused_deadline) - 1;
    pass(&pool, &rt, None, before).await.unwrap();
    assert!(!load(&pool, &open.goal_id)
        .await
        .has_block(BlockKind::CheckerUnavailable));

    let after = open_deadline.max(paused_deadline);
    pass(&pool, &rt, None, after).await.unwrap();
    assert!(load(&pool, &open.goal_id)
        .await
        .has_block(BlockKind::CheckerUnavailable));
    let paused_after = load(&pool, &paused.goal_id).await;
    assert!(paused_after.has_block(BlockKind::OwnerPause));
    assert!(!paused_after.has_block(BlockKind::CheckerUnavailable));
}

#[tokio::test]
async fn hub_stopped_across_limit_writes_notice_once_on_first_pass() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let rt = SupervisorRuntime::of_test_thread();
    let work = admit(&pool, "stopped-across").await.unwrap();
    let work = put(
        &pool,
        &work.goal_id,
        Phase::Queued,
        &[(BlockKind::HostUnreachable, None)],
    )
    .await
    .unwrap();
    let limit = work.blocks[0].escalate_at_ms.unwrap();

    // First pass happens well after the limit, as after a hub restart.
    let restart_ms = limit + 3_600_000;
    pass(&pool, &rt, None, restart_ms).await.unwrap();
    let keys = notice_keys(&pool, &work.goal_id).await;
    assert_eq!(keys.len(), 1);
    assert!(keys[0].ends_with(":late"), "{}", keys[0]);

    pass(&pool, &rt, None, restart_ms + 1_000).await.unwrap();
    assert_eq!(notice_keys(&pool, &work.goal_id).await.len(), 1);
}

#[tokio::test]
async fn a_failed_overdue_command_is_tried_again_in_a_minute() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let rt = SupervisorRuntime::of_test_thread();
    let work = admit(&pool, "limited").await.unwrap();
    let blocks = [(BlockKind::HostUnreachable, None)];
    let work = put(&pool, &work.goal_id, Phase::Queued, &blocks)
        .await
        .unwrap();
    let limit = work.blocks[0].escalate_at_ms.unwrap();
    sqlx::query(
        "CREATE TRIGGER cut BEFORE INSERT ON work_outbox BEGIN SELECT RAISE(ABORT, 'cut'); END",
    )
    .execute(&pool)
    .await
    .unwrap();

    let next = pass(&pool, &rt, None, limit).await.unwrap();

    assert_eq!(next, Some(limit + 60_000));
}
