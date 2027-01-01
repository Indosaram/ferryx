use ferryx_hub_engine::supervisor::owner_commands::*;
use ferryx_hub_engine::supervisor::owner_decision;
use ferryx_hub_engine::supervisor::usage_limits::{self};
use ferryx_hub_work::{Attempt, Command};
use sqlx::SqlitePool;

use crate::run_queue_tests::{admit, command, OWNER};

#[tokio::test]
async fn stop_blocks_starts_and_stops_running_runs_until_resume() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&pool)
        .await
        .unwrap();
    // A run that works and a queued choice row, of a real goal: a stop records the end of a
    // run through a command, which needs the goal it belongs to.
    ferryx_hub_engine::supervisor::provision_owner(
        &pool,
        OWNER,
        "qa-supervisor",
        "qa:qa-supervisor",
        ferryx_hub_engine::agent_control::LOCAL_HOST_ID,
        env!("CARGO_MANIFEST_DIR"),
    )
    .await
    .unwrap();
    let goal = admit(&pool, "m-1").await;
    let claim = Command::Claim {
        run_id: "r1".into(),
        harness_id: "h".into(),
        account_id: String::new(),
    };
    command(&pool, &goal, claim).await;
    let work = ferryx_hub_work::store::load(&mut pool.acquire().await.unwrap(), &goal)
        .await
        .unwrap();
    let claimed = work.attempt().unwrap();
    let started = Command::Started {
        attempt: Attempt {
            request: claimed.request,
            generation: claimed.generation,
            run_id: "r1".into(),
        },
        session: "s-1".into(),
    };
    command(&pool, &goal, started).await;
    sqlx::query(
        "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, state, created_at)
         VALUES('r2', ?, 2, 'h', 'queued', 'now')",
    )
    .bind(&goal)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json)
         VALUES('job', 'every 10m', '{}', 1, '2020-01-01T00:00:00Z', '[]')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let turn = ferryx_hub_engine::chat::turns::begin("turn-under-way", "C1");
    let cancelled = turn.stop();
    let mut asked = turn.stop();
    let ending = tokio::spawn(async move {
        let heard = asked.wait_for(|stop| *stop).await.is_ok();
        drop(turn);
        heard
    });
    assert!(handle(&pool, "resume").await.is_none());
    assert!(handle(&pool, "stop everything").await.is_some());
    assert!(is_stopped(&pool).await.unwrap());
    assert!(stopped_notice(&pool).await.is_some());
    assert!(usage_limits::may_start(&pool, "r2")
        .await
        .unwrap()
        .is_some());
    assert!(*cancelled.borrow());
    assert!(ending.is_finished(), "the reply waits for the turn");
    assert!(ending.await.unwrap());
    assert!(ferryx_hub_engine::control::is_paused(&pool).await.unwrap());
    let now = chrono::Utc::now();
    assert!(ferryx_hub_engine::schedule::claim_due(&pool, now, 1)
        .await
        .unwrap()
        .is_empty());
    assert!(!ferryx_hub_engine::schedule::next_wait(&pool, now)
        .await
        .unwrap()
        .is_zero());
    let states: Vec<String> =
        sqlx::query_scalar("SELECT state FROM supervisor_goal_runs ORDER BY run_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(states, ["stopped", "queued"]);
    assert!(handle(&pool, "resume").await.is_some());
    assert!(!is_stopped(&pool).await.unwrap());
    assert!(stopped_notice(&pool).await.is_none());
    assert_eq!(usage_limits::may_start(&pool, "r2").await.unwrap(), None);
    assert!(!ferryx_hub_engine::control::is_paused(&pool).await.unwrap());
    assert_eq!(
        ferryx_hub_engine::schedule::claim_due(&pool, chrono::Utc::now(), 1)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn only_enabled_jobs_of_another_computer_may_go_on_elsewhere() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    for (id, machine, enabled) in [
        ("away", Some("m-b"), 1),
        ("away-off", Some("m-b"), 0),
        ("here", Some("m-a"), 1),
        ("unpinned", None, 1),
    ] {
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, machine_id)
             VALUES(?, 'every 10m', '{}', ?, ?)",
        )
        .bind(id)
        .bind(enabled)
        .bind(machine)
        .execute(&pool)
        .await
        .unwrap();
    }
    let elsewhere = async |machine| {
        let here = ferryx_hub_engine::cron_pin::Pinning::of(machine);
        jobs_elsewhere(&pool, &here).await.unwrap()
    };
    assert_eq!(elsewhere(Some("m-a")).await, ["away"]);
    assert!(elsewhere(None).await.is_empty());
}

/// The standby reads the holder's decision and hands it its own, as over the link. Both end
/// with the same one, and a second exchange changes nothing. Returns whether they are stopped.
async fn exchange(standby: &SqlitePool, holder: &SqlitePool) -> bool {
    for repeated in [false, true] {
        let holders = stop_state(holder).await.unwrap();
        let news = take_holder_stop(standby, &holders).await.unwrap();
        assert!(!repeated || news.is_none(), "{news:?}");
        if let Some(news) = news {
            take_standby_stop(holder, &news).await.unwrap();
        }
    }
    let last = stop_state(holder).await.unwrap();
    assert_eq!(stop_state(standby).await.unwrap(), last);
    for pool in [standby, holder] {
        assert_eq!(is_stopped(pool).await.unwrap(), last.stopped());
    }
    last.stopped()
}

/// The lines the computers have for the owner.
async fn told<const N: usize>(pools: [&SqlitePool; N]) -> usize {
    let mut lines = 0;
    for pool in pools {
        let waiting = ferryx_hub_engine::spend_guard::waiting_notices(pool)
            .await
            .unwrap();
        lines += waiting.len();
    }
    lines
}

/// The holder is stopped while it is offline, and another computer takes the bot over without
/// having heard: the stop stays, and reaches the new holder when the first one is back.
#[tokio::test]
async fn a_stop_said_on_an_offline_holder_reaches_the_holder_after_it() {
    let former = ferryx_hub_engine::storage::memory().await.unwrap();
    let holder = ferryx_hub_engine::storage::memory().await.unwrap();
    stop_all(&former).await.unwrap();
    assert!(exchange(&former, &holder).await);
    assert_eq!(told([&former, &holder]).await, 0);
}

/// "stop everything", then "resume" said to one computer while it is out of reach, and "stop
/// everything" to another one: they stay stopped whichever of the two holds the bot and
/// whatever the times of the stops say, the owner is told once, and his "resume" then counts.
#[tokio::test]
async fn a_stop_wins_over_a_resume_said_out_of_reach_of_it() {
    for stopped_at in ["2026-01-01T00:00:00+00:00", "2036-01-01T00:00:00+00:00"] {
        for resumed_holds in [true, false] {
            let resumed = ferryx_hub_engine::storage::memory().await.unwrap();
            let stopped = ferryx_hub_engine::storage::memory().await.unwrap();
            stop_all(&resumed).await.unwrap();
            assert!(resume(&resumed).await.unwrap());
            stop_all(&stopped).await.unwrap();
            sqlx::query("UPDATE supervisor_stop SET stopped_at = ?")
                .bind(stopped_at)
                .execute(&stopped)
                .await
                .unwrap();
            let (standby, holder) = if resumed_holds {
                (&stopped, &resumed)
            } else {
                (&resumed, &stopped)
            };
            assert!(exchange(standby, holder).await);
            assert_eq!(told([standby, holder]).await, 1);
            assert!(resume(holder).await.unwrap());
            assert!(!exchange(standby, holder).await);
            assert_eq!(told([standby, holder]).await, 0, "the line is taken back");
        }
    }
}

/// "resume" on a new holder that knew the stop is the owner's last word for the computer the
/// stop was said to, and the old stop offered late changes nothing.
#[tokio::test]
async fn a_resume_after_a_take_over_wins_over_the_stop_it_knew() {
    let former = ferryx_hub_engine::storage::memory().await.unwrap();
    let holder = ferryx_hub_engine::storage::memory().await.unwrap();
    stop_all(&former).await.unwrap();
    let stop = stop_state(&former).await.unwrap();
    take_standby_stop(&holder, &stop).await.unwrap();
    assert!(resume(&holder).await.unwrap());
    assert!(!exchange(&former, &holder).await);
    take_standby_stop(&holder, &stop).await.unwrap();
    assert!(!is_stopped(&holder).await.unwrap());
    assert_eq!(told([&former, &holder]).await, 0);
}

/// A computer that was off while the owner stopped and resumed another one for years does not
/// bring back the stop it still has.
#[tokio::test]
async fn a_stop_lifted_long_ago_stays_lifted_on_a_computer_that_was_off() {
    for holder_was_off in [true, false] {
        let off = ferryx_hub_engine::storage::memory().await.unwrap();
        let on = ferryx_hub_engine::storage::memory().await.unwrap();
        let mut conn = on.acquire().await.unwrap();
        owner_decision::say(&mut conn, true).await.unwrap();
        drop(conn);
        assert!(exchange(&off, &on).await);
        let mut conn = on.acquire().await.unwrap();
        for _ in 0..1000 {
            assert!(owner_decision::say(&mut conn, false).await.unwrap());
            assert!(owner_decision::say(&mut conn, true).await.unwrap());
        }
        assert!(owner_decision::say(&mut conn, false).await.unwrap());
        drop(conn);
        let (standby, holder) = if holder_was_off {
            (&on, &off)
        } else {
            (&off, &on)
        };
        assert!(!exchange(standby, holder).await);
        assert_eq!(told([&off, &on]).await, 0);
        assert_eq!(stop_state(&off).await.unwrap().known.len(), 1);
    }
}

/// A harness fenced on either computer starts again there after a "resume" said to either of
/// them, once the one it was said to had heard of the fence.
#[tokio::test]
async fn a_resume_said_to_either_computer_lifts_the_fence_of_the_other() {
    use ferryx_hub_engine::spend_guard::{fence_overage, hold};
    for holder_fenced in [true, false] {
        for said_to_holder in [true, false] {
            let holder = ferryx_hub_engine::storage::memory().await.unwrap();
            let standby = ferryx_hub_engine::storage::memory().await.unwrap();
            let fenced = if holder_fenced { &holder } else { &standby };
            assert!(fence_overage(fenced, "harness:omo", "overage", 1)
                .await
                .unwrap());
            assert!(!exchange(&standby, &holder).await);
            assert!(hold(fenced, "omo", None).await.unwrap().is_some());
            let said_to = if said_to_holder { &holder } else { &standby };
            assert!(resume(said_to).await.unwrap());
            assert!(!exchange(&standby, &holder).await);
            assert_eq!(hold(fenced, "omo", None).await.unwrap(), None);
            assert_eq!(told([&holder, &standby]).await, 0, "the line is taken back");
        }
    }
}

/// The quota block of a lane ends with a "resume" said to either computer, wherever it stands.
/// Nothing else the two tell each other lifts it.
#[tokio::test]
async fn a_resume_said_to_either_computer_lifts_the_quota_block_of_a_lane() {
    use ferryx_hub_engine::spend_guard::{lane_quota_blocked, mark_quota_blocked};
    for holder_blocked in [true, false] {
        for said_to_holder in [true, false] {
            let holder = ferryx_hub_engine::storage::memory().await.unwrap();
            let standby = ferryx_hub_engine::storage::memory().await.unwrap();
            let blocked = if holder_blocked { &holder } else { &standby };
            ferryx_hub_engine::lanes::state::insert_lane(blocked, "l", "l", "lead", "/tmp", "done")
                .await
                .unwrap();
            mark_quota_blocked(blocked, "l", "429", 1).await.unwrap();
            assert!(is_immediate(blocked, "resume").await);
            assert!(!exchange(&standby, &holder).await);
            assert!(lane_quota_blocked(blocked, "l").await);
            let said_to = if said_to_holder { &holder } else { &standby };
            let here = said_to_holder == holder_blocked;
            assert_eq!(resume(said_to).await.unwrap(), here);
            assert!(!exchange(&standby, &holder).await);
            assert!(!lane_quota_blocked(blocked, "l").await);
            assert!(!is_immediate(blocked, "resume").await);
        }
    }
}

/// "stop everything" said to two computers out of reach of each other, and a "resume" that knew
/// one of the two: whichever meets the third first, it stays stopped and the owner is told once.
#[tokio::test]
async fn a_resume_that_knew_one_of_two_stops_does_not_lift_the_other() {
    for resume_first in [true, false] {
        let holder = ferryx_hub_engine::storage::memory().await.unwrap();
        let resumed = ferryx_hub_engine::storage::memory().await.unwrap();
        let asleep = ferryx_hub_engine::storage::memory().await.unwrap();
        stop_all(&resumed).await.unwrap();
        assert!(exchange(&asleep, &resumed).await);
        assert!(resume(&resumed).await.unwrap());
        stop_all(&holder).await.unwrap();
        let order = if resume_first {
            [&resumed, &asleep, &resumed]
        } else {
            [&asleep, &resumed, &asleep]
        };
        for standby in order {
            assert!(exchange(standby, &holder).await);
        }
        assert_eq!(told([&holder, &resumed, &asleep]).await, 1);
        assert!(resume(&holder).await.unwrap());
        for standby in order {
            assert!(!exchange(standby, &holder).await);
        }
        assert_eq!(told([&holder, &resumed, &asleep]).await, 0);
    }
}
