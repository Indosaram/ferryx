//! The store's own rules: one transaction, fencing, replay, cascades and test states.

mod support;

use ferryx_hub_core::storage::{self, WriteTx};
use ferryx_hub_core::supervisor::{SupervisorError, MAX_BODY_CHARS};
use ferryx_hub_work::store::{self, NewGoal, Overdue, StoreError};
use ferryx_hub_work::{
    testkit, Attempt, BlockKind, BlockRef, Command, Dependency, DependencyState, DispatchState,
    ImpossibleWait, Phase, Refusal, RunFailure, RunOutcome, WaitRequest, Work,
};
use support::{goal_uuid, request, Admit, Db, NOW, OWNER, SUPERVISOR};

fn claim(run_id: &str) -> Command {
    Command::Claim {
        run_id: run_id.to_owned(),
        harness_id: "omo".to_owned(),
        account_id: String::new(),
    }
}

fn attempt(work: &Work) -> Attempt {
    let d = work.attempt().expect("attempt");
    Attempt {
        request: d.request,
        generation: d.generation,
        run_id: d.run_id.clone().expect("run"),
    }
}

async fn running(db: &Db, goal: &str) -> Work {
    db.apply(goal, claim(&format!("run-{goal}")))
        .await
        .expect("claim");
    let started = Command::Started {
        attempt: attempt(&db.load(goal).await),
        session: "s".to_owned(),
    };
    db.apply(goal, started).await.expect("started");
    db.load(goal).await
}

async fn text(db: &Db, sql: &str) -> Vec<String> {
    sqlx::query_scalar(sql)
        .fetch_all(&db.pool)
        .await
        .expect("query")
}

#[tokio::test]
async fn the_time_asking_first_failed_is_kept_until_an_answer_clears_it() {
    let db = Db::new().await;
    let goal = db.admit(1, &Admit::default()).await;
    running(&db, &goal).await;
    let run = format!("run-{goal}");
    let mut conn = db.pool.acquire().await.expect("conn");
    let mut failed = Vec::new();
    for now in ["1", "2"] {
        let first = store::pane::record_ask_failed(&mut conn, &run, now).await;
        failed.push(first.expect("record"));
    }
    store::pane::clear_ask_failed(&mut conn, &run)
        .await
        .expect("clear");
    let later = store::pane::record_ask_failed(&mut conn, &run, "3").await;
    assert_eq!(failed, ["1", "1"]);
    assert_eq!(later.expect("record"), "3");
}

#[tokio::test]
async fn rows_written_past_the_core_are_named_as_broken() {
    let db = Db::new().await;
    let goal = db.admit(1, &Admit::default()).await;
    let mut conn = db.pool.acquire().await.expect("conn");
    assert_eq!(store::broken_rules(&mut conn).await.expect("rules"), []);
    sqlx::query("DELETE FROM supervisor_dispatches")
        .execute(&mut *conn)
        .await
        .expect("delete");
    let broken = store::broken_rules(&mut conn).await.expect("rules");
    assert_eq!(broken.len(), 1, "{broken:?}");
    assert_eq!(broken[0].goal_id, goal);
}

#[tokio::test]
async fn a_successful_run_leaves_run_dispatch_goal_and_response_in_one_commit() {
    let db = Db::new().await;
    let goal = db.admit(1, &Admit::default()).await;
    let work = running(&db, &goal).await;
    let ended = Command::RunEnded {
        attempt: attempt(&work),
        outcome: RunOutcome::Ok {
            response: "all done".to_owned(),
            waits: Vec::new(),
        },
        usage: Some(9),
    };

    db.apply(&goal, ended).await.expect("ended");

    assert_eq!(
        text(&db, "SELECT state FROM supervisor_goal_runs").await,
        ["succeeded"]
    );
    assert_eq!(
        text(&db, "SELECT state FROM supervisor_dispatches").await,
        ["settled"]
    );
    assert_eq!(
        text(&db, "SELECT run_state FROM supervisor_goals").await,
        ["verifying"]
    );
    assert_eq!(
        text(
            &db,
            "SELECT value FROM hub_meta WHERE key LIKE 'run_response:%'"
        )
        .await,
        ["all done"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn of_two_concurrent_claims_one_wins_and_the_other_is_stale() {
    let path = std::env::temp_dir().join(format!("hub-work-{}.db", uuid::Uuid::new_v4()));
    let pool = storage::connect(&path).await.expect("database");
    support::schema(&pool).await;
    let db = std::sync::Arc::new(Db::over(pool));
    for n in 0..20 {
        let goal = db.admit(n, &Admit::default()).await;

        let claims = ["a", "b"].map(|who| {
            let (db, goal) = (db.clone(), goal.clone());
            tokio::spawn(async move { db.apply(&goal, claim(&format!("{who}-{goal}"))).await })
        });
        let [first, second] = claims;
        let results = [first.await.expect("task"), second.await.expect("task")];

        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(
            results
                .iter()
                .any(|r| matches!(r, Err(StoreError::Refused(Refusal::Stale)))),
            "{results:?}"
        );
    }
    db.pool.close().await;
    for suffix in ["", "-wal", "-shm"] {
        let mut file = path.clone().into_os_string();
        file.push(suffix);
        if let Err(error) = std::fs::remove_file(&file) {
            assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
        }
    }
}

#[tokio::test]
async fn a_replayed_request_returns_its_receipt_and_a_changed_body_is_refused() {
    let db = Db::new().await;
    db.admit(1, &Admit::default()).await;
    let mut conn = db.pool.acquire().await.expect("connection");
    let admitted = request(1, "body");
    let source = admitted.source_adapter;

    let replay = store::replayed(&mut conn, SUPERVISOR, OWNER, source, "m1", "body")
        .await
        .expect("replay");
    let changed = store::replayed(&mut conn, SUPERVISOR, OWNER, source, "m1", "other").await;
    let foreign = store::replayed(&mut conn, SUPERVISOR, "other", source, "m1", "body").await;
    drop(conn);
    let before = db.dump().await;
    let again = db
        .try_admit(1, &Admit::default(), NOW)
        .await
        .expect("replayed");

    assert_eq!(replay.expect("receipt").goal_id, goal_uuid(1).to_string());
    let code = |result: Result<_, StoreError>| match result {
        Err(StoreError::Supervisor(error)) => error.code(),
        _ => "accepted",
    };
    assert_eq!(code(changed), "REQUEST_CONFLICT");
    assert_eq!(code(foreign), "CROSS_OWNER");
    assert!(again.goals.is_empty());
    assert_eq!(db.dump().await, before);
}

fn wait_on(child: &str) -> Command {
    Command::OpenBlock {
        kind: BlockKind::ChildGoal,
        reference: Some(BlockRef::Dependency(Dependency::Child(child.to_owned()))),
        detail: None,
    }
}

#[tokio::test]
async fn a_wait_that_closes_a_cycle_or_names_itself_writes_nothing() {
    let db = Db::new().await;
    let first = db.admit(1, &Admit::default()).await;
    let second = db.admit(2, &Admit::default()).await;
    db.apply(&first, wait_on(&second)).await.expect("wait");
    let before = db.dump().await;

    let cycle = db.apply(&second, wait_on(&first)).await;
    let itself = db.apply(&second, wait_on(&second)).await;

    for result in [cycle, itself] {
        assert!(
            matches!(&result, Err(StoreError::Supervisor(e)) if e.code() == "WAIT_CYCLE"),
            "{result:?}"
        );
    }
    assert_eq!(db.dump().await, before);
}

#[tokio::test]
async fn cancelling_a_plan_cancels_its_parts_and_tells_only_outside_waiters() {
    let db = Db::new().await;
    let parent = db.admit(1, &Admit::default()).await;
    let first = db.admit(2, &Admit::default()).await;
    let second = db.admit(3, &Admit::default()).await;
    let outside = db.admit(4, &Admit::default()).await;
    db.part(&parent, &first, 1).await;
    db.part(&parent, &second, 2).await;
    // The second part depends on the first; the parent waits for both.
    db.apply(&second, wait_on(&first)).await.expect("wait");
    db.apply(&parent, wait_on(&first)).await.expect("wait");
    db.apply(&parent, wait_on(&second)).await.expect("wait");
    db.apply(&outside, wait_on(&second)).await.expect("wait");
    let cancel = Command::Cancel {
        revision: db.load(&parent).await.revision,
        cause: ferryx_hub_work::CancelCause::Owner,
        cancelled_with: Vec::new(),
    };

    let applied = db.apply(&parent, cancel).await.expect("cancel");

    let changed: Vec<&str> = applied.goals.iter().map(|w| w.goal_id.as_str()).collect();
    assert_eq!(changed, [&parent, &first, &second, &outside]);
    for goal in [&parent, &first, &second] {
        let work = db.load(goal).await;
        assert_eq!(work.phase, Phase::Cancelled);
        assert!(work.blocks.is_empty() && work.waits.is_empty());
    }
    let waiter = db.load(&outside).await;
    assert_eq!(waiter.blocks.len(), 1);
    assert_eq!(
        waiter.blocks[0].reference,
        Some(BlockRef::DependencyFailed(Some(second.clone())))
    );
    assert_eq!(waiter.run_state(), "awaiting_owner");
}

#[tokio::test]
async fn each_failed_dependency_is_held_and_told_under_its_own_name() {
    let db = Db::new().await;
    let parent = db.admit(1, &Admit::default()).await;
    let first = db.admit(2, &Admit::default()).await;
    let second = db.admit(3, &Admit::default()).await;
    for child in [&first, &second] {
        testkit::put(&db.pool, child, Phase::Cancelled, &[])
            .await
            .expect("put");
        db.apply(&parent, wait_on(child)).await.expect("wait");
    }

    let work = db.load(&parent).await;

    let references: Vec<_> = work.blocks.iter().map(|b| b.reference.clone()).collect();
    assert_eq!(
        references,
        [&first, &second].map(|c| Some(BlockRef::DependencyFailed(Some(c.clone()))))
    );
    assert_eq!(
        text(
            &db,
            "SELECT detail FROM work_blocks WHERE kind = 'owner_decision' ORDER BY block_id"
        )
        .await,
        [&first, &second].map(|c| format!("DEPENDENCY_FAILED: child goal {c}"))
    );
    assert_eq!(
        text(
            &db,
            "SELECT kind FROM work_outbox WHERE kind = 'owner_decision'"
        )
        .await,
        ["owner_decision", "owner_decision"]
    );
}

#[tokio::test]
async fn a_parent_with_several_waits_is_released_by_the_last_child() {
    let db = Db::new().await;
    let parent = db.admit(1, &Admit::default()).await;
    let first = db.admit(2, &Admit::default()).await;
    let second = db.admit(3, &Admit::default()).await;
    let work = running(&db, &parent).await;
    let waits = [&first, &second]
        .map(|c| WaitRequest::Dependency(Dependency::Child(c.clone()), DependencyState::Pending));
    let ended = Command::RunEnded {
        attempt: attempt(&work),
        outcome: RunOutcome::Ok {
            response: "parts".to_owned(),
            waits: waits.to_vec(),
        },
        usage: None,
    };
    db.apply(&parent, ended).await.expect("ended");

    let mut seen = Vec::new();
    for child in [&first, &second] {
        testkit::put(&db.pool, child, Phase::Checking, &[])
            .await
            .expect("put");
        let passed = Command::CheckPassed {
            request_revision: 1,
            evidence_id: "e".to_owned(),
        };
        db.apply(child, passed).await.expect("passed");
        let finish = Command::Finish {
            request_revision: 1,
        };
        store::apply(&db.pool, &db.context(NOW + 900_000_000), child, finish)
            .await
            .expect("finished");
        seen.push(db.load(&parent).await.run_state());
    }

    assert_eq!(seen, ["waiting_children", "verifying"]);
    assert_eq!(
        text(&db, "SELECT state FROM supervisor_deliveries").await,
        ["pending", "pending"]
    );
}

#[tokio::test]
async fn a_wait_on_a_child_that_already_ended_is_settled_at_once() {
    let db = Db::new().await;
    let parent = db.admit(1, &Admit::default()).await;
    let child = db.admit(2, &Admit::default()).await;
    testkit::put(&db.pool, &child, Phase::Cancelled, &[])
        .await
        .expect("put");

    db.apply(&parent, wait_on(&child)).await.expect("wait");

    let work = db.load(&parent).await;
    assert!(work.waits.is_empty());
    assert_eq!(
        work.blocks[0].reference,
        Some(BlockRef::DependencyFailed(Some(child.clone())))
    );
    assert_eq!(work.blocks.len(), 1);
}

#[tokio::test]
async fn the_generated_run_state_names_what_the_projection_names_for_every_phase_and_block() {
    const KINDS: [BlockKind; 15] = [
        BlockKind::OwnerPause,
        BlockKind::CeilingPause,
        BlockKind::UnknownSend,
        BlockKind::OwnerDecision,
        BlockKind::WorkerQuestion,
        BlockKind::LimitReached,
        BlockKind::GrantMissing,
        BlockKind::RunFailed,
        BlockKind::SetupMissing,
        BlockKind::HostUnreachable,
        BlockKind::ChildGoal,
        BlockKind::ExternalEvent,
        BlockKind::Capacity,
        BlockKind::CheckerUnavailable,
        BlockKind::ObjectionWindow,
    ];
    let db = Db::new().await;
    let mut checked = 0;
    for (p, phase) in [
        Phase::Queued,
        Phase::Sending,
        Phase::Running,
        Phase::Checking,
    ]
    .into_iter()
    .enumerate()
    {
        let goal = db.admit(p as u64, &Admit::default()).await;
        // Every block alone, and every pair: the one that wins the projection wins the column.
        for (a, first) in KINDS.into_iter().enumerate() {
            for (b, second) in KINDS.into_iter().enumerate().skip(a) {
                let mut blocks = vec![(first, None)];
                if b > a {
                    blocks.push((second, None));
                }

                let work = testkit::put(&db.pool, &goal, phase, &blocks)
                    .await
                    .expect("put");

                let column: String =
                    sqlx::query_scalar("SELECT run_state FROM supervisor_goals WHERE goal_id = ?")
                        .bind(&goal)
                        .fetch_one(&db.pool)
                        .await
                        .expect("run state");
                assert_eq!(column, work.run_state(), "{phase:?} {blocks:?}");
                assert_eq!(work.blocks.len(), blocks.len());
                checked += 1;
            }
        }
    }
    for (n, phase, name) in [
        (8, Phase::Done, "completed"),
        (9, Phase::Cancelled, "cancelled"),
    ] {
        let goal = db.admit(n, &Admit::default()).await;
        testkit::put(&db.pool, &goal, phase, &[])
            .await
            .expect("put");
        assert_eq!(db.load(&goal).await.run_state(), name);
    }
    println!("phase and block sets checked: {checked}");
}

#[tokio::test]
async fn a_put_state_has_the_dispatch_run_and_notice_rows_of_that_state() {
    let db = Db::new().await;
    let goal = db.admit(1, &Admit::default()).await;

    let work = testkit::put(
        &db.pool,
        &goal,
        Phase::Running,
        &[(BlockKind::RunFailed, None)],
    )
    .await
    .expect("put");

    assert_eq!(
        work.attempt().expect("attempt").state,
        DispatchState::Started
    );
    assert!(work.run.is_some() && work.binding.is_some());
    assert_eq!(
        text(&db, "SELECT kind FROM work_outbox").await,
        ["run_failed"]
    );
    let mut conn = db.pool.acquire().await.expect("connection");
    let flights = store::in_flight(&mut conn).await.expect("in flight");
    assert_eq!(flights.len(), 1);
    assert_eq!(
        store::open_blocks(&mut conn, &goal).await.expect("blocks"),
        work.blocks
    );
}

#[tokio::test]
async fn runnable_and_overdue_name_what_is_due() {
    let db = Db::new().await;
    let free = db.admit(1, &Admit::default()).await;
    let waiting = db.admit(2, &Admit::default()).await;
    let capacity = Command::OpenBlock {
        kind: BlockKind::Capacity,
        reference: None,
        detail: None,
    };
    db.apply(&waiting, capacity).await.expect("capacity");
    let mut conn = db.pool.acquire().await.expect("connection");

    let runnable = store::runnable(&mut conn, NOW).await.expect("runnable");
    let early = store::overdue(&mut conn, NOW).await.expect("overdue");
    let late = store::overdue(&mut conn, NOW + 2_000_000)
        .await
        .expect("overdue");

    assert_eq!(runnable, [free]);
    assert!(early.is_empty());
    assert!(matches!(&late[..], [Overdue::Block { goal_id, .. }] if *goal_id == waiting));
}

#[tokio::test]
async fn a_standby_writes_nothing_except_the_release_of_its_own_claim() {
    let db = Db::new().await;
    let goal = db.admit(1, &Admit::default()).await;
    db.apply(&goal, claim("r")).await.expect("claim");
    let work = db.load(&goal).await;
    let before = db.dump().await;
    let release = Command::NotSent {
        attempt: attempt(&work),
        reason: ferryx_hub_work::NotSentReason::LeaseLost,
    };

    let standby: ferryx_hub_core::holder::HolderGate = std::sync::Arc::new(|| false);
    let (paused, released) = ferryx_hub_core::holder::scope(standby, async {
        let pause = Command::Pause {
            revision: work.revision,
        };
        let paused = db.apply(&goal, pause).await;
        let unchanged = db.dump().await == before;
        ((paused, unchanged), db.apply(&goal, release).await)
    })
    .await;

    assert!(matches!(
        paused.0,
        Err(StoreError::Supervisor(SupervisorError::Standby { .. }))
    ));
    assert!(paused.1);
    assert_eq!(released.expect("released").goals[0].phase, Phase::Queued);
}

#[tokio::test]
async fn a_pause_of_a_claim_revokes_it_in_the_typing_fence() {
    let db = Db::new().await;
    let goal = db.admit(1, &Admit::default()).await;
    db.apply(&goal, claim("r")).await.expect("claim");
    let work = db.load(&goal).await;

    let pause = Command::Pause {
        revision: work.revision,
    };
    db.apply(&goal, pause).await.expect("pause");

    let request_id = format!("sv-{goal}-r1-d1");
    assert_eq!(
        db.revocations.check_before_typing(&request_id),
        Err(ferryx_hub_core::supervisor::delivery::SEND_REVOKED)
    );
}

#[tokio::test]
async fn a_refused_command_inside_a_caller_transaction_leaves_it_usable() {
    let db = Db::new().await;
    let first = db.admit(1, &Admit::default()).await;
    let second = db.admit(2, &Admit::default()).await;
    let mut tx = db.pool.begin_write().await.expect("transaction");
    let context = db.context(NOW);
    store::apply_in(&mut tx, &context, &first, wait_on(&second))
        .await
        .expect("wait");

    let cycle = store::apply_in(&mut tx, &context, &second, wait_on(&first)).await;
    tx.commit().await.expect("commit");

    assert!(cycle.is_err());
    assert_eq!(db.load(&first).await.waits.len(), 1);
    assert!(db.load(&second).await.blocks.is_empty());
}

/// The goal after an admission whose running instruction, with a correction behind it, no
/// longer fits in one dispatch, and whose run then stopped.
async fn too_long(db: &Db) -> String {
    let goal = db.admit(1, &Admit::default()).await;
    let work = running(db, &goal).await;
    sqlx::query("UPDATE supervisor_dispatches SET instruction = ?")
        .bind("ORIGINAL ".repeat(7_100))
        .execute(&db.pool)
        .await
        .expect("long instruction");
    let correct = Command::Correct {
        revision: work.revision,
        text: "CORRECTION ".repeat(20),
    };
    db.apply(&goal, correct).await.expect("corrected");
    let ended = Command::RunEnded {
        attempt: attempt(&work),
        outcome: RunOutcome::Interrupted {
            failure: RunFailure {
                code: "STOPPED".to_owned(),
                text: String::new(),
            },
        },
        usage: None,
    };
    db.apply(&goal, ended).await.expect("ended");
    goal
}

#[tokio::test]
async fn a_too_long_instruction_is_replaced_only_by_a_correction() {
    let db = Db::new().await;
    let goal = too_long(&db).await;
    let work = db.load(&goal).await;

    let approved = db
        .apply(
            &goal,
            Command::Approve {
                revision: work.revision,
                grant_present: true,
            },
        )
        .await;

    assert!(
        matches!(approved, Err(StoreError::Refused(Refusal::NotApprovable))),
        "{approved:?}"
    );
    assert!(work.ready().is_none(), "{:?}", work.dispatches);
    let correct = Command::Correct {
        revision: work.revision,
        text: "the whole request again".to_owned(),
    };
    db.apply(&goal, correct).await.expect("replaced");
    assert!(db.load(&goal).await.blocks.is_empty());
    assert_eq!(
        text(
            &db,
            "SELECT instruction FROM supervisor_dispatches WHERE state = 'ready'"
        )
        .await,
        ["the whole request again"]
    );
}

#[tokio::test]
async fn a_too_long_check_finding_is_shortened_and_sent() {
    let db = Db::new().await;
    let goal = db.admit(1, &Admit::default()).await;
    let work = running(&db, &goal).await;
    let ended = Command::RunEnded {
        attempt: attempt(&work),
        outcome: RunOutcome::Ok {
            response: "done".to_owned(),
            waits: Vec::new(),
        },
        usage: None,
    };
    db.apply(&goal, ended).await.expect("ended");
    let finding = Command::CheckFailed {
        request_revision: work.request_revision,
        correction: "FAILED ".repeat(10_000),
    };

    db.apply(&goal, finding).await.expect("check failed");

    assert!(db.load(&goal).await.blocks.is_empty());
    let ready = text(
        &db,
        "SELECT instruction FROM supervisor_dispatches WHERE state = 'ready'",
    )
    .await;
    assert_eq!(ready.len(), 1);
    assert!(ready[0].starts_with("FAILED "));
    assert_eq!(ready[0].chars().count(), MAX_BODY_CHARS);
}

#[tokio::test]
async fn a_run_end_with_an_unusable_event_key_is_recorded_and_asks_the_owner() {
    for key in [String::new(), "k".repeat(5_000)] {
        let db = Db::new().await;
        let goal = db.admit(1, &Admit::default()).await;
        let work = running(&db, &goal).await;
        let ended = Command::RunEnded {
            attempt: attempt(&work),
            outcome: RunOutcome::Ok {
                response: "all done".to_owned(),
                waits: vec![WaitRequest::Dependency(
                    Dependency::Event(key),
                    DependencyState::Pending,
                )],
            },
            usage: Some(9),
        };

        db.apply(&goal, ended).await.expect("ended");

        let work = db.load(&goal).await;
        assert_eq!(work.phase, Phase::Checking);
        assert!(
            matches!(
                work.blocks.as_slice(),
                [block] if block.kind == BlockKind::OwnerDecision
                    && matches!(
                        block.reference,
                        Some(BlockRef::ImpossibleWait { why: ImpossibleWait::BadEventKey, .. })
                    )
            ),
            "{:?}",
            work.blocks
        );
        assert_eq!(
            text(&db, "SELECT state FROM supervisor_goal_runs").await,
            ["succeeded"]
        );
        assert_eq!(
            text(&db, "SELECT CAST(tokens AS TEXT) FROM supervisor_run_usage").await,
            ["9"]
        );
        assert_eq!(
            text(
                &db,
                "SELECT value FROM hub_meta WHERE key LIKE 'run_response:%'"
            )
            .await,
            ["all done"]
        );
    }
}

#[tokio::test]
async fn a_part_admission_creates_the_goal_without_a_request_row() {
    let db = Db::new().await;
    let request = request(7, "body");
    let new = NewGoal {
        request: &request,
        goal_id: goal_uuid(7),
        source_message_id: &request.source_message_id,
        done_signals: "[]",
        session: None,
        observed: false,
        blocks: Vec::new(),
    };
    let mut tx = db.pool.begin_write().await.expect("tx");
    store::admit_part_in(&mut tx, &db.context(NOW), &new)
        .await
        .expect("admitted");
    tx.commit().await.expect("commit");

    let goal = goal_uuid(7).to_string();
    assert_eq!(db.load(&goal).await.phase, Phase::Queued);
    let requests = text(&db, "SELECT goal_id FROM supervisor_requests").await;
    assert!(requests.is_empty(), "{requests:?}");
}

#[tokio::test]
async fn the_testkit_admits_goals_into_an_empty_database_under_one_project() {
    let pool = storage::memory().await.expect("migrated database");

    let first = testkit::admit(&pool, "first").await.expect("first");
    let second = testkit::admit(&pool, "second").await.expect("second");

    assert_eq!((first.run_state(), second.run_state()), ("ready", "ready"));
    let projects: i64 =
        sqlx::query_scalar("SELECT COUNT(DISTINCT project_id) FROM supervisor_goals")
            .fetch_one(&pool)
            .await
            .expect("query");
    assert_eq!(projects, 1);
}

#[tokio::test]
async fn a_state_the_testkit_puts_carries_the_detail_of_its_block() {
    let pool = storage::memory().await.expect("migrated database");
    let goal = testkit::admit(&pool, "held").await.expect("admit").goal_id;
    let code = Some(BlockRef::Code("LAUNCH_FAILED".to_owned()));

    testkit::put(
        &pool,
        &goal,
        Phase::Queued,
        &[(BlockKind::SetupMissing, code)],
    )
    .await
    .expect("put");

    let detail: String = sqlx::query_scalar("SELECT state_detail FROM supervisor_goals")
        .fetch_one(&pool)
        .await
        .expect("query");
    assert!(detail.contains("LAUNCH_FAILED"), "{detail}");
}

#[tokio::test]
async fn a_pause_of_a_running_goal_records_the_stop_on_its_run_row() {
    let db = Db::new().await;
    let goal = db.admit(1, &Admit::default()).await;
    let work = running(&db, &goal).await;
    let pause = Command::Pause {
        revision: work.revision,
    };
    db.apply(&goal, pause).await.expect("pause");
    let asked = "SELECT run_id FROM supervisor_goal_runs WHERE stop_asked_at IS NOT NULL";
    assert_eq!(text(&db, asked).await, [format!("run-{goal}")]);
}

#[tokio::test]
async fn nothing_is_claimed_while_a_worker_asked_to_stop_has_an_open_pane() {
    let db = Db::new().await;
    let goal = db.admit(1, &Admit::default()).await;
    sqlx::query(
        "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, state, created_at,
                fap_thread, pane_state, stop_asked_at)
         VALUES('old', ?, 9, 'omo', 'stopped', 'now', 'pane-old', 'open', 'now')",
    )
    .bind(&goal)
    .execute(&db.pool)
    .await
    .expect("old run");

    let refused = db.apply(&goal, claim("next")).await.expect_err("claim");

    assert!(
        matches!(refused, StoreError::Refused(Refusal::Blocked)),
        "{refused}"
    );
    sqlx::query("UPDATE supervisor_goal_runs SET pane_state = 'closed'")
        .execute(&db.pool)
        .await
        .expect("closed");
    db.apply(&goal, claim("next")).await.expect("claimed");
}

#[tokio::test]
async fn a_stale_check_is_named_as_broken() {
    for (phase, sql, rule) in [
        (
            Phase::Done,
            "UPDATE supervisor_goals SET evidence_revision = request_revision - 1",
            "finished work without a current check",
        ),
        (
            Phase::Checking,
            "UPDATE supervisor_goals SET attempt_revision = request_revision - 1",
            "a check while a correction is undelivered",
        ),
    ] {
        let db = Db::new().await;
        let goal = db.admit(1, &Admit::default()).await;
        testkit::put(&db.pool, &goal, phase, &[])
            .await
            .expect("put");
        let mut conn = db.pool.acquire().await.expect("conn");
        assert_eq!(store::broken_rules(&mut conn).await.expect("rules"), []);
        sqlx::query(sql).execute(&mut *conn).await.expect("update");

        let broken = store::broken_rules(&mut conn).await.expect("rules");

        assert_eq!(broken.len(), 1, "{broken:?}");
        assert_eq!(
            (broken[0].goal_id.as_str(), broken[0].rule),
            (goal.as_str(), rule)
        );
    }
}
