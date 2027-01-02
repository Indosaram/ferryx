//! What one command must leave behind, each found missing by a review.

mod support;

use ferryx_hub_core::supervisor::MAX_BODY_CHARS;
use ferryx_hub_work::store::{self, Overdue, StoreError};
use ferryx_hub_work::*;
use support::{Admit, Db, NOW};

fn claim(goal: &str) -> Command {
    Command::Claim {
        run_id: format!("run-{goal}"),
        harness_id: "omo".into(),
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

async fn sending(db: &Db, goal: &str) -> Work {
    db.apply(goal, claim(goal)).await.expect("claim");
    db.load(goal).await
}

async fn running(db: &Db, goal: &str) -> Work {
    let attempt = attempt(&sending(db, goal).await);
    let session = format!("s-{goal}");
    db.apply(goal, Command::Started { attempt, session })
        .await
        .expect("started");
    db.load(goal).await
}

fn ended(work: &Work, waits: Vec<WaitRequest>) -> Command {
    Command::RunEnded {
        attempt: attempt(work),
        outcome: RunOutcome::Ok {
            response: "answer".into(),
            waits,
        },
        usage: Some(7),
    }
}

fn child(id: &str) -> WaitRequest {
    WaitRequest::Dependency(Dependency::Child(id.into()), DependencyState::Pending)
}

fn wait_on(id: &str) -> Command {
    Command::OpenBlock {
        kind: BlockKind::ChildGoal,
        reference: Some(BlockRef::Dependency(Dependency::Child(id.into()))),
        detail: None,
    }
}

async fn cancel(db: &Db, goal: &str) -> store::Applied {
    let command = Command::Cancel {
        revision: db.load(goal).await.revision,
        cause: ferryx_hub_work::CancelCause::Owner,
        cancelled_with: Vec::new(),
    };
    db.apply(goal, command).await.expect("cancel")
}

async fn text(db: &Db, sql: &str) -> Vec<String> {
    sqlx::query_scalar(sql)
        .fetch_all(&db.pool)
        .await
        .expect("query")
}

#[tokio::test]
async fn a_cancelled_plan_tells_an_outside_waiter_about_every_part_it_waited_for() {
    let db = Db::new().await;
    let plan = db.admit(1, &Admit::default()).await;
    let a = db.admit(2, &Admit::default()).await;
    let b = db.admit(3, &Admit::default()).await;
    let outside = db.admit(4, &Admit::default()).await;
    db.part(&plan, &a, 1).await;
    db.part(&plan, &b, 2).await;
    db.apply(&outside, wait_on(&a)).await.expect("wait");
    db.apply(&outside, wait_on(&b)).await.expect("wait");

    cancel(&db, &plan).await;

    let work = db.load(&outside).await;
    assert!(work.waits.is_empty(), "{:?}", work.waits);
    assert!(work.blocks.iter().all(|x| x.kind != BlockKind::ChildGoal));
}

#[tokio::test]
async fn a_goal_many_wait_for_ends_all_or_nothing_at_every_write() {
    for finish in [true, false] {
        let db = Db::new().await;
        let awaited = db.admit(1, &Admit::default()).await;
        for n in 2..6 {
            let waiter = db.admit(n, &Admit::default()).await;
            db.apply(&waiter, wait_on(&awaited)).await.expect("wait");
        }
        let command = if finish {
            testkit::put(&db.pool, &awaited, Phase::Checking, &[])
                .await
                .expect("put");
            let passed = Command::CheckPassed {
                request_revision: 1,
                evidence_id: "e".into(),
            };
            db.apply(&awaited, passed).await.expect("passed");
            Command::Finish {
                request_revision: 1,
            }
        } else {
            Command::Cancel {
                revision: db.load(&awaited).await.revision,
                cause: ferryx_hub_work::CancelCause::Owner,
                cancelled_with: Vec::new(),
            }
        };
        db.arm_faults().await;
        let before = db.dump().await;
        let context = db.context(NOW + 900_000_000);
        let mut writes = 0;
        loop {
            db.fail_at(writes + 1).await;
            let result = store::apply(&db.pool, &context, &awaited, command.clone()).await;
            db.fail_at(0).await;
            let Err(error) = result else { break };
            assert!(error.to_string().contains("INJECTED"), "{error}");
            assert_eq!(db.dump().await, before, "write {}", writes + 1);
            writes += 1;
        }
        assert!(writes > 20, "{writes}");
    }
}

#[tokio::test]
async fn a_run_end_is_recorded_when_the_wait_it_asks_for_is_impossible() {
    let cases = [
        ("self", ImpossibleWait::SelfWait),
        ("waiter", ImpossibleWait::WaitCycle),
        ("unknown", ImpossibleWait::UnknownGoal),
    ];
    for (asked, why) in cases {
        let db = Db::new().await;
        let waiter = db.admit(1, &Admit::default()).await;
        let worker = db.admit(2, &Admit::default()).await;
        let other = db.admit(3, &Admit::default()).await;
        db.apply(&waiter, wait_on(&worker)).await.expect("wait");
        let work = running(&db, &worker).await;
        let goal = match asked {
            "self" => worker.clone(),
            "waiter" => waiter.clone(),
            _ => "no-such-goal".to_owned(),
        };

        let waits = vec![child(&goal), child(&other)];
        db.apply(&worker, ended(&work, waits)).await.expect("ended");

        let work = db.load(&worker).await;
        assert_eq!(work.phase, Phase::Checking, "{asked}");
        assert_eq!(work.waits.len(), 1, "{asked}: the possible wait is kept");
        let expected = Some(BlockRef::ImpossibleWait {
            why,
            goal: goal.clone(),
        });
        assert!(
            work.blocks.iter().any(|b| b.reference == expected),
            "{asked}"
        );
        assert_eq!(
            text(
                &db,
                "SELECT value FROM hub_meta WHERE key LIKE 'run_response:%'"
            )
            .await,
            ["answer"]
        );
        let told = text(&db, "SELECT payload FROM work_outbox").await;
        assert!(told.iter().any(|p| p.contains(&goal)), "{asked}: {told:?}");
    }
}

#[tokio::test]
async fn a_pane_the_owner_chose_can_be_called_delivered_after_an_unknown_send() {
    let db = Db::new().await;
    let goal = db
        .admit(
            1,
            &Admit {
                chosen: true,
                ..Admit::default()
            },
        )
        .await;
    assert_eq!(
        db.load(&goal).await.binding.expect("chosen").session,
        "pane-1"
    );
    let work = sending(&db, &goal).await;
    assert_eq!(
        work.binding.as_ref().expect("kept by claim").session,
        "pane-1"
    );
    let unknown = Command::SendUnknown {
        attempt: attempt(&work),
        code: "X".into(),
    };
    db.apply(&goal, unknown).await.expect("unknown");

    let delivered = Command::ResolveSend {
        revision: db.load(&goal).await.revision,
        resolution: SendResolution::Delivered,
    };

    db.apply(&goal, delivered).await.expect("delivered");
}

#[tokio::test]
async fn a_handed_over_pane_named_only_on_the_binding_row_can_end() {
    let db = Db::new().await;
    let goal = db
        .admit(
            1,
            &Admit {
                observed: true,
                ..Admit::default()
            },
        )
        .await;
    sqlx::query("UPDATE supervisor_dispatches SET provider_session_id = NULL")
        .execute(&db.pool)
        .await
        .expect("converted row");
    let work = db.load(&goal).await;
    assert!(work.ever_sent);
    let end = Command::ObservedEnded {
        request: work.binding.expect("binding").request,
        generation: 1,
        pane_gone: false,
    };

    db.apply(&goal, end).await.expect("ended");
}

/// A queued goal whose instruction is just under the limit.
async fn long_goal(db: &Db) -> (String, Work) {
    let goal = db.admit(1, &Admit::default()).await;
    sqlx::query("UPDATE supervisor_dispatches SET instruction = ?")
        .bind("x".repeat(MAX_BODY_CHARS - 10))
        .execute(&db.pool)
        .await
        .expect("long instruction");
    let work = db.load(&goal).await;
    (goal, work)
}

#[tokio::test]
async fn an_owner_correction_over_the_limit_is_refused_and_writes_nothing() {
    let db = Db::new().await;
    let (goal, work) = long_goal(&db).await;
    let before = db.dump().await;
    let correct = Command::Correct {
        revision: work.revision,
        text: "y".repeat(100),
    };

    let result = db.apply(&goal, correct).await;

    assert!(
        matches!(&result, Err(StoreError::Supervisor(e)) if e.code() == "INVALID_REQUEST"),
        "{result:?}"
    );
    assert_eq!(db.dump().await, before);
}

#[tokio::test]
async fn an_automatic_instruction_over_the_limit_asks_the_owner_and_keeps_the_end() {
    let db = Db::new().await;
    let (goal, _) = long_goal(&db).await;
    let work = running(&db, &goal).await;
    let correct = Command::Correct {
        revision: work.revision,
        text: "y".repeat(100),
    };
    db.apply(&goal, correct).await.expect("correct");
    let interrupted = Command::RunEnded {
        attempt: attempt(&work),
        outcome: RunOutcome::Interrupted {
            failure: RunFailure {
                code: "BROKE".into(),
                text: "it broke".into(),
            },
        },
        usage: None,
    };
    let queued = db.apply(&goal, interrupted).await;

    let work = db.load(&goal).await;
    assert!(queued.is_ok(), "{queued:?}");
    let longest: i64 =
        sqlx::query_scalar("SELECT max(length(instruction)) FROM supervisor_dispatches")
            .fetch_one(&db.pool)
            .await
            .expect("length");
    assert!(longest <= i64::try_from(MAX_BODY_CHARS).expect("limit"));
    assert!(work
        .blocks
        .iter()
        .any(|b| b.reference == Some(BlockRef::InstructionTooLong)));
}

#[tokio::test]
async fn one_command_writes_one_state_event_from_before_to_after() {
    let db = Db::new().await;
    let goal = db.admit(1, &Admit::default()).await;
    let count = "SELECT cast(count(*) AS TEXT) FROM supervisor_state_events";
    let before = text(&db, count).await;
    let from = db.load(&goal).await.run_state();
    let pause = Command::Pause { revision: 1 };

    db.apply(&goal, pause).await.expect("pause");

    let number = |v: &[String]| v[0].parse::<u32>().expect("count");
    assert_eq!(number(&text(&db, count).await), number(&before) + 1);
    let last = text(
        &db,
        "SELECT from_state || '>' || to_state FROM supervisor_state_events ORDER BY seq DESC LIMIT 1",
    )
    .await;
    assert_eq!(last, [format!("{from}>paused")]);
    // Stamped with the command's clock.
    let at = text(&db, "SELECT updated_at FROM supervisor_goals").await;
    assert!(at[0].starts_with("2027-01-15T08:00:00"), "{at:?}");
}

#[tokio::test]
async fn the_state_detail_describes_the_present_block_only() {
    let db = Db::new().await;
    let goal = db.admit(1, &Admit::default()).await;
    let detail = "SELECT coalesce(state_detail, '') FROM supervisor_goals";
    let event = Dependency::Event("WHY".into());
    let open = Command::OpenBlock {
        kind: BlockKind::ExternalEvent,
        reference: Some(BlockRef::Dependency(event.clone())),
        detail: None,
    };
    db.apply(&goal, open).await.expect("open");
    assert_eq!(
        text(&db, detail).await,
        ["WAITING_ON: 1 pending dependencies"]
    );
    let arrived = Command::DependencyEnded {
        dependency: event,
        failed: false,
    };

    db.apply(&goal, arrived).await.expect("arrived");

    assert_eq!(text(&db, detail).await, [""]);
}

#[tokio::test]
async fn overdue_names_a_setup_failure_only_while_the_clock_retry_accepts_it() {
    let db = Db::new().await;
    let goal = db.admit(1, &Admit::default()).await;
    let blocks = [(BlockKind::SetupMissing, None)];
    testkit::put(&db.pool, &goal, Phase::Running, &blocks)
        .await
        .expect("put");
    // Opened now, so that no reminder is due either.
    sqlx::query("UPDATE work_blocks SET escalate_at_ms = ?1, opened_at_ms = ?1")
        .bind(NOW)
        .execute(&db.pool)
        .await
        .expect("due");
    let retry = decide(&db.load(&goal).await, &Command::ClockRetry, NOW + 1);
    assert!(retry.is_err(), "{retry:?}");
    let mut conn = db.pool.acquire().await.expect("connection");

    let due = store::overdue(&mut conn, NOW + 1).await.expect("overdue");

    assert!(
        !due.iter().any(|d| matches!(d, Overdue::Block { .. })),
        "{due:?}"
    );
}

#[tokio::test]
async fn a_carried_instruction_keeps_every_text() {
    let db = Db::new().await;
    let goal = db.admit(1, &Admit::default()).await;
    let correct = Command::Correct {
        revision: 1,
        text: "also this".into(),
    };

    db.apply(&goal, correct).await.expect("correct");

    assert_eq!(
        text(
            &db,
            "SELECT instruction FROM supervisor_dispatches WHERE state = 'ready'"
        )
        .await,
        ["do it\n\nalso this"]
    );
}

#[tokio::test]
async fn finishing_and_cancelling_write_their_notices_and_name_the_worker_to_stop() {
    let db = Db::new().await;
    let done = db.admit(1, &Admit::default()).await;
    testkit::put(&db.pool, &done, Phase::Checking, &[])
        .await
        .expect("put");
    let passed = Command::CheckPassed {
        request_revision: 1,
        evidence_id: "e".into(),
    };
    db.apply(&done, passed).await.expect("passed");
    let finish = Command::Finish {
        request_revision: 1,
    };
    store::apply(&db.pool, &db.context(NOW + 900_000_000), &done, finish)
        .await
        .expect("finished");
    let stopped = db.admit(2, &Admit::default()).await;
    let attempt = attempt(&running(&db, &stopped).await);

    let applied = cancel(&db, &stopped).await;

    assert_eq!(applied.stop_workers, [(stopped, attempt)]);
    let mut kinds = text(&db, "SELECT kind FROM work_outbox").await;
    kinds.sort();
    assert_eq!(kinds, ["cancelled", "done"]);
}

#[tokio::test]
async fn a_refused_send_says_why_the_goal_waits() {
    let db = Db::new().await;
    let goal = db.admit(1, &Admit::default()).await;
    let attempt = attempt(&sending(&db, &goal).await);
    let refused = Command::NotSent {
        attempt,
        reason: NotSentReason::Refused,
    };

    db.apply(&goal, refused).await.expect("not sent");

    let detail = "SELECT coalesce(state_detail, '') FROM supervisor_goals";
    let said = text(&db, detail).await;
    assert!(
        said[0].starts_with("SEND_REFUSED_RETRY") && said[0].contains("refusal 1 of"),
        "{said:?}"
    );
}

#[tokio::test]
async fn a_side_run_is_ended_once_and_moves_no_goal() {
    let db = Db::new().await;
    let goal = db.admit(1, &Admit::default()).await;
    let mut conn = db.pool.acquire().await.expect("connection");
    store::open_side_run(&mut conn, &goal, "review:x:1", "alpha", "t1")
        .await
        .expect("open");
    store::end_side_run(&mut conn, "review:x:1", "succeeded", None, "t2")
        .await
        .expect("end");
    store::end_side_run(&mut conn, "review:x:1", "failed", Some("late"), "t3")
        .await
        .expect("ended already");
    drop(conn);

    let row = "SELECT state || ' ' || ended_at FROM supervisor_goal_runs";
    assert_eq!(text(&db, row).await, ["succeeded t2"]);
    assert_eq!(db.load(&goal).await.phase, Phase::Queued);
}
