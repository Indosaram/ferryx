use ferryx_hub_engine::chat::session::SessionKey;
use ferryx_hub_engine::error::Result;
use ferryx_hub_engine::lanes::dispatch::*;
use ferryx_hub_engine::storage::{now_rfc3339, WriteTx};
use sqlx::SqlitePool;

#[tokio::test]
async fn a_supervisor_lane_report_becomes_a_goal_wake_not_a_lead_turn() {
    use ferryx_hub_engine::supervisor::admission::{
        submit_work, ActorContext, OperationClass, OwnerChoices, SubmitOutcome, SubmitWork,
    };
    use ferryx_hub_engine::supervisor::{
        bind_project_host, create_project, ensure_identity, pending_wakes, ChannelProvider,
        WakeCause,
    };
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let owner = "slack:T1:U-owner";
    let identity = ensure_identity(&pool, owner).await.unwrap();
    let project = create_project(
        &pool,
        &identity.supervisor_id,
        "ferryx",
        "github.com/x/ferryx",
    )
    .await
    .unwrap();
    bind_project_host(&pool, &project.project_id, "host-a", "/home/o/ferryx/.git")
        .await
        .unwrap();
    let actor = ActorContext {
        principal: owner.into(),
        source_adapter: ChannelProvider::messenger("slack"),
        source_message_id: "D1/1.1".into(),
        source_body: "Create result.txt containing READY.".into(),
        original_body: None,
        channel_binding_id: None,
        choices: OwnerChoices::default(),
    };
    let work = SubmitWork {
        project_id: None,
        host_id: None,
        kind: None,
        title: "Write result.txt".into(),
        instruction: "Create result.txt containing READY.".into(),
        requirements: vec![ferryx_hub_engine::goals::contract::RequirementSpec {
            id: "r1".into(),
            text: "result.txt contains READY".into(),
            verifier: "verify.sh exits 0".into(),
        }],
        cwd: None,
        operations: OperationClass::BASELINE.to_vec(),
        turn_limit: None,
    };
    let SubmitOutcome::Admitted(admitted) = submit_work(
        &pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        &actor,
        &work,
    )
    .await
    .unwrap() else {
        panic!("expected an admitted goal");
    };
    let goal_id = admitted.receipt.goal_id.clone();
    let lane_key = admitted.receipt.lane_key.clone();
    let lead = SessionKey::new("slack", None::<String>, "D1", None::<String>, "U-owner")
        .with_bot_id("UBOT")
        .storage_key();
    let old = chrono::Utc::now() - chrono::Duration::minutes(5);
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at)
         VALUES(?, ?, 'done_claimed', 'finished', ?) RETURNING id",
    )
    .bind(&lane_key)
    .bind(&lead)
    .bind(old.to_rfc3339())
    .fetch_one(&pool)
    .await
    .unwrap();
    let turns = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = turns.clone();
    let admitted_turns = dispatch_tick(
        &pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        chrono::Utc::now(),
        move |_, _| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { true }
        },
    )
    .await
    .unwrap();
    assert_eq!(
        admitted_turns, 0,
        "no lead turn for a supervisor-owned lane"
    );
    assert_eq!(turns.load(std::sync::atomic::Ordering::SeqCst), 0);
    let reason: Option<String> =
        sqlx::query_scalar("SELECT delivery_reason FROM lane_events WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(reason.as_deref(), Some(SUPERVISOR_WAKE));
    let due = chrono::Utc::now() + chrono::Duration::hours(1);
    let wakes = pending_wakes(&pool, due, 10).await.unwrap();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert_eq!(wakes[0].goal_id, goal_id);
    assert_eq!(wakes[0].cause, WakeCause::Report);
    assert_eq!(wakes[0].event_id, format!("lane_event:{id}"));

    // A replay of the same event (a crash before the receipt) is the same wake.
    sqlx::query("UPDATE lane_events SET delivered_at = NULL, delivery_reason = NULL WHERE id = ?")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    dispatch_tick(
        &pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        chrono::Utc::now(),
        |_, _| async { true },
    )
    .await
    .unwrap();
    assert_eq!(pending_wakes(&pool, due, 10).await.unwrap().len(), 1);

    // An owner-urgent kind wakes the goal and still reaches the owner DM.
    let dead: i64 = sqlx::query_scalar(
        "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at)
         VALUES(?, ?, 'dead', 'worker exited', ?) RETURNING id",
    )
    .bind(&lane_key)
    .bind(&lead)
    .bind(old.to_rfc3339())
    .fetch_one(&pool)
    .await
    .unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let record = seen.clone();
    let later = chrono::Utc::now() + chrono::Duration::minutes(2);
    let lead_turns = dispatch_tick(
        &pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        later,
        move |key, text| {
            record.lock().unwrap().push((key.storage_key(), text));
            async { true }
        },
    )
    .await
    .unwrap();
    assert_eq!(lead_turns, 1, "the owner still hears that the worker died");
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].0, lead);
    let wakes = pending_wakes(&pool, due, 10).await.unwrap();
    assert!(
        wakes
            .iter()
            .any(|wake| wake.event_id == format!("lane_event:{dead}")),
        "{wakes:?}"
    );
    let reason: Option<String> =
        sqlx::query_scalar("SELECT delivery_reason FROM lane_events WHERE id = ?")
            .bind(dead)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_ne!(reason.as_deref(), Some(SUPERVISOR_WAKE));

    // The goal's wake cannot be queued (its execution binding is gone): an ordinary report
    // stays queued, an owner-urgent one still reaches the owner.
    sqlx::query("DELETE FROM supervisor_execution_bindings WHERE goal_id = ?")
        .bind(&goal_id)
        .execute(&pool)
        .await
        .unwrap();
    let mut failed_handover = Vec::new();
    for (kind, body) in [
        ("launch_failed", "worker could not start"),
        ("not_done", "still missing tests"),
    ] {
        let event: i64 = sqlx::query_scalar(
            "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at)
             VALUES(?, ?, ?, ?, ?) RETURNING id",
        )
        .bind(&lane_key)
        .bind(&lead)
        .bind(kind)
        .bind(body)
        .bind(old.to_rfc3339())
        .fetch_one(&pool)
        .await
        .unwrap();
        failed_handover.push(event);
    }
    let urgent = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let heard = urgent.clone();
    let much_later = chrono::Utc::now() + chrono::Duration::minutes(10);
    let lead_turns = dispatch_tick(
        &pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        much_later,
        move |_, text| {
            heard.lock().unwrap().push(text);
            async { true }
        },
    )
    .await
    .unwrap();
    assert_eq!(lead_turns, 1, "the owner hears the failed launch");
    let heard = urgent.lock().unwrap().clone();
    assert!(
        heard
            .iter()
            .any(|text| text.contains("worker could not start")),
        "{heard:?}"
    );
    assert!(
        !heard
            .iter()
            .any(|text| text.contains("still missing tests")),
        "{heard:?}"
    );
    let delivered: Vec<(i64, Option<String>)> =
        sqlx::query_as("SELECT id, delivered_at FROM lane_events WHERE id IN (?, ?) ORDER BY id")
            .bind(failed_handover[0])
            .bind(failed_handover[1])
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(delivered[0].1.is_some(), "{delivered:?}");
    assert!(
        delivered[1].1.is_none(),
        "an ordinary report stays queued: {delivered:?}"
    );
}

/// A worker report reaches its own goal's wake service as one `report` wake per report id:
/// a retry or an out-of-order replay of an earlier id is the same lane event and wake; a
/// session bound to no open goal, and a malformed report, write nothing; another goal's
/// report never lands on this goal.
#[tokio::test]
async fn a_worker_report_becomes_one_wake_on_its_own_goal() {
    use ferryx_hub_engine::supervisor::admission::{
        submit_work, ActorContext, OperationClass, OwnerChoices, SubmitOutcome, SubmitWork,
    };
    use ferryx_hub_engine::supervisor::{
        attach_session, bind_project_host, create_project, ensure_identity, goal_of, pending_wakes,
        ChannelProvider, WakeCause,
    };
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let owner = "slack:T1:U-owner";
    let identity = ensure_identity(&pool, owner).await.unwrap();
    let project = create_project(
        &pool,
        &identity.supervisor_id,
        "ferryx",
        "github.com/x/ferryx",
    )
    .await
    .unwrap();
    bind_project_host(&pool, &project.project_id, "host-a", "/home/o/ferryx/.git")
        .await
        .unwrap();
    let admit = |message: &'static str| {
        let pool = pool.clone();
        async move {
            let actor = ActorContext {
                principal: owner.into(),
                source_adapter: ChannelProvider::messenger("slack"),
                source_message_id: message.into(),
                source_body: "Create result.txt containing READY.".into(),
                original_body: None,
                channel_binding_id: None,
                choices: OwnerChoices::default(),
            };
            let work = SubmitWork {
                project_id: None,
                host_id: None,
                kind: None,
                title: "Write result.txt".into(),
                instruction: "Create result.txt containing READY.".into(),
                requirements: vec![ferryx_hub_engine::goals::contract::RequirementSpec {
                    id: "r1".into(),
                    text: "result.txt contains READY".into(),
                    verifier: "verify.sh exits 0".into(),
                }],
                cwd: None,
                operations: OperationClass::BASELINE.to_vec(),
                turn_limit: None,
            };
            let SubmitOutcome::Admitted(admitted) = submit_work(
                &pool,
                &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
                &actor,
                &work,
            )
            .await
            .unwrap() else {
                panic!("expected an admitted goal");
            };
            admitted.receipt
        }
    };
    let mine = admit("D1/1.1").await;
    let other = admit("D1/2.2").await;
    attach_session(&pool, &mine.goal_id, 1, "pane-mine")
        .await
        .unwrap();
    attach_session(&pool, &other.goal_id, 1, "pane-other")
        .await
        .unwrap();
    let revision = goal_of(&pool, &mine.goal_id)
        .await
        .unwrap()
        .unwrap()
        .revision;
    let due = chrono::Utc::now() + chrono::Duration::hours(1);
    let wakes_of = |goal: String| {
        let pool = pool.clone();
        async move {
            pending_wakes(&pool, due, 100)
                .await
                .unwrap()
                .into_iter()
                .filter(|wake| wake.goal_id == goal)
                .collect::<Vec<_>>()
        }
    };

    let mut first = Vec::new();
    for id in ["r-0", "r-1", "r-2", "r-3"] {
        let report = report_from_worker(
            &pool,
            &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            "host-a",
            "pane-mine",
            id,
            "progress",
        )
        .await
        .unwrap();
        assert_eq!(report.goal_id, mine.goal_id);
        assert_eq!(report.lane_key, mine.lane_key);
        assert!(!report.duplicate, "{id}");
        first.push(report);
    }
    // A retry of the newest and an out-of-order replay of the oldest.
    for id in ["r-3", "r-0"] {
        let again = report_from_worker(
            &pool,
            &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            "host-a",
            "pane-mine",
            id,
            "progress",
        )
        .await
        .unwrap();
        assert!(again.duplicate, "{id}");
        let original = first
            .iter()
            .find(|report| report.wake_event_id == again.wake_event_id);
        assert!(original.is_some(), "{id} is the same lane event");
    }
    let wakes = wakes_of(mine.goal_id.clone()).await;
    assert_eq!(wakes.len(), 4, "{wakes:?}");
    assert!(wakes.iter().all(|wake| wake.cause == WakeCause::Report));
    let mut ids: Vec<String> = wakes.iter().map(|wake| wake.event_id.clone()).collect();
    ids.sort();
    let mut expected: Vec<String> = first
        .iter()
        .map(|report| report.wake_event_id.clone())
        .collect();
    expected.sort();
    assert_eq!(ids, expected);
    let events: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT kind, delivery_reason FROM lane_events WHERE lane_key = ? ORDER BY id",
    )
    .bind(&mine.lane_key)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(events.len(), 4, "one lane event per report id");
    assert!(events
        .iter()
        .all(|(kind, reason)| kind == WORKER_REPORT && reason.as_deref() == Some(SUPERVISOR_WAKE)));
    // Status only: the goal did not move.
    let after = goal_of(&pool, &mine.goal_id).await.unwrap().unwrap();
    assert_eq!(after.revision, revision);

    // Another goal's worker reports only to its own goal.
    let theirs = report_from_worker(
        &pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        "host-a",
        "pane-other",
        "r-0",
        "elsewhere",
    )
    .await
    .unwrap();
    assert_eq!(theirs.goal_id, other.goal_id);
    assert!(!theirs.duplicate, "report ids are per lane");
    assert_eq!(wakes_of(mine.goal_id.clone()).await.len(), 4);
    assert_eq!(wakes_of(other.goal_id.clone()).await.len(), 1);

    // Refusals write nothing.
    let count = || {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM lane_events")
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let before = count().await;
    let unbound = report_from_worker(
        &pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        "host-a",
        "pane-stranger",
        "r-9",
        "x",
    )
    .await
    .unwrap_err();
    assert_eq!(unbound.code(), "NOT_FOUND");
    let wrong_host = report_from_worker(
        &pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        "host-b",
        "pane-mine",
        "r-9",
        "x",
    )
    .await
    .unwrap_err();
    assert_eq!(wrong_host.code(), "NOT_FOUND");
    for (id, body) in [("", "x"), (" r-9", "x"), ("r-9", "  ")] {
        let bad = report_from_worker(
            &pool,
            &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            "host-a",
            "pane-mine",
            id,
            body,
        )
        .await
        .unwrap_err();
        assert_eq!(bad.code(), "INVALID_REQUEST", "{id:?} {body:?}");
    }
    assert_eq!(count().await, before);

    // A goal that ended takes no more reports. The lane is the lifecycle authority, so it
    // ends first and the goal's terminal state follows it (migration 0067).
    ferryx_hub_engine::lanes::state::transition(
        &pool,
        &other.lane_key,
        ferryx_hub_engine::lanes::state::LaneStatus::Failed,
        Some(ferryx_hub_engine::lanes::state::GOAL_CANCELLED_REASON),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE supervisor_goals SET run_state = 'cancelled' WHERE goal_id = ?")
        .bind(&other.goal_id)
        .execute(&pool)
        .await
        .unwrap();
    let ended = report_from_worker(
        &pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        "host-a",
        "pane-other",
        "r-1",
        "late",
    )
    .await
    .unwrap_err();
    assert_eq!(ended.code(), "NOT_FOUND");
    assert_eq!(count().await, before);
}
