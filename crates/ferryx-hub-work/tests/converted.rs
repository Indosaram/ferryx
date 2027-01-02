//! Every converted row can be loaded by the store and brought to an end.

#[path = "../../ferryx-hub-core/tests/support/old_states.rs"]
mod old_states;
mod support;

use ferryx_hub_core::storage;
use ferryx_hub_work::store::{self, StoreError};
use ferryx_hub_work::{
    Attempt, BlockKind, BlockRef, Command, Phase, Releaser, RunOutcome, SendResolution, Work,
};
use old_states::{fill, goal_id, old_database};
use support::{Db, NOW};

/// What the world and the owner can do next for a goal, most wanted first.
fn moves(work: &Work, send: SendResolution) -> Vec<Command> {
    let revision = work.revision;
    let attempt = work.attempt().and_then(|d| {
        Some(Attempt {
            request: d.request,
            generation: d.generation,
            run_id: d.run_id.clone()?,
        })
    });
    let mut moves = Vec::new();
    for block in &work.blocks {
        let (kind, reference) = (block.kind, block.reference.clone());
        match kind {
            BlockKind::OwnerPause | BlockKind::CeilingPause => {
                moves.push(Command::Resume { revision });
            }
            BlockKind::UnknownSend => moves.push(Command::ResolveSend {
                revision,
                resolution: send,
            }),
            BlockKind::WorkerQuestion => {
                if let Some(BlockRef::Request(request)) = reference {
                    moves.push(Command::Answer {
                        revision,
                        request,
                        text: "this one".to_owned(),
                    });
                }
            }
            BlockKind::ChildGoal | BlockKind::ExternalEvent => {
                if let Some(BlockRef::Dependency(dependency)) = reference {
                    moves.push(Command::DependencyEnded {
                        dependency,
                        failed: false,
                    });
                }
            }
            BlockKind::HostUnreachable => moves.push(Command::CloseBlock { kind, reference }),
            // The host is mapped again.
            BlockKind::OwnerDecision if reference == Some(BlockRef::RemoteHostUnmapped) => {
                moves.push(Command::CloseBlock { kind, reference });
            }
            BlockKind::ObjectionWindow => moves.push(Command::Overdue { block_id: block.id }),
            _ => {}
        }
    }
    if work
        .blocks
        .iter()
        .any(|b| b.kind.releaser() == Releaser::Owner)
    {
        moves.push(Command::Approve {
            revision,
            grant_present: true,
        });
        moves.push(Command::Retry {
            revision,
            grant_present: true,
        });
        moves.push(Command::Correct {
            revision,
            text: "do it this way".to_owned(),
        });
    }
    match work.phase {
        Phase::Queued if work.blocks.is_empty() && work.ready().is_some() => {
            moves.push(Command::Claim {
                run_id: format!("run-{}-{}", work.goal_id, work.run_attempts + 1),
                harness_id: "omo".to_owned(),
                account_id: String::new(),
            });
        }
        Phase::Sending => {
            if let Some(attempt) = attempt {
                moves.push(Command::Started {
                    attempt,
                    session: "pane".to_owned(),
                });
            }
        }
        Phase::Running => match (attempt, &work.binding) {
            (Some(attempt), _) => moves.push(Command::RunEnded {
                attempt,
                outcome: RunOutcome::Ok {
                    response: "done".to_owned(),
                    waits: Vec::new(),
                },
                usage: None,
            }),
            (None, Some(binding)) if binding.observed => moves.push(Command::ObservedEnded {
                request: binding.request,
                generation: work.generation,
                pane_gone: false,
            }),
            (None, _) => {}
        },
        Phase::Checking => {
            moves.push(Command::CheckPassed {
                request_revision: work.request_revision,
                evidence_id: "evidence".to_owned(),
            });
            moves.push(Command::Finish {
                request_revision: work.request_revision,
            });
        }
        Phase::Queued | Phase::Done | Phase::Cancelled => {}
    }
    moves
}

/// `None` once the goal is finished or waits on the owner; otherwise where it stopped.
async fn drive(db: &Db, goal: &str, send: SendResolution) -> Option<String> {
    let mut steps = Vec::new();
    for day in 1..=30 {
        let work = db.load(goal).await;
        if work.phase.is_final() {
            return None;
        }
        let mut moved = false;
        for command in moves(&work, send) {
            // A day passes with every step, so an open window or limit is due at the next.
            let later = db.context(NOW + day * 86_400_000);
            match store::apply(&db.pool, &later, goal, command.clone()).await {
                Ok(_) if db.load(goal).await != work => {
                    steps.push(format!("{command:?}"));
                    moved = true;
                    break;
                }
                Err(StoreError::Refused(refusal))
                    if matches!(command, Command::ResolveSend { .. }) =>
                {
                    return Some(format!("{command:?} refused: {refusal:?}; after {steps:?}"));
                }
                Ok(_) | Err(StoreError::Refused(_)) => {}
                Err(error) => return Some(format!("{command:?}: {error}; after {steps:?}")),
            }
        }
        if !moved {
            let owner = work
                .blocks
                .iter()
                .any(|b| b.kind.releaser() == Releaser::Owner && !b.kind.is_pause());
            return (!owner).then(|| {
                format!(
                    "stuck in {:?} under {:?}; after {steps:?}",
                    work.phase, work.blocks
                )
            });
        }
    }
    Some(format!("never ends: {steps:?}"))
}

/// The owner's answer to an unknown send that each goal of the old database accepts: "delivered"
/// wherever any row names the worker it went to, otherwise only "send again".
async fn accepted_answers(old: &sqlx::SqlitePool, goals: usize) -> Vec<SendResolution> {
    let named: Vec<String> = sqlx::query_scalar(
        "SELECT goal_id FROM supervisor_execution_bindings WHERE provider_session_id IS NOT NULL
         UNION SELECT goal_id FROM supervisor_dispatches WHERE provider_session_id IS NOT NULL",
    )
    .fetch_all(old)
    .await
    .expect("named sessions");
    (0..goals)
        .map(|index| {
            if named.contains(&goal_id(index)) {
                SendResolution::Delivered
            } else {
                SendResolution::Resend
            }
        })
        .collect()
}

/// The phase a combination converts into: what the goal would do if every hold were lifted.
fn expected_phase(state: &str, latest: &str, run: &str, session: &str, held: bool) -> Phase {
    match state {
        "completed" => return Phase::Done,
        "cancelled" => return Phase::Cancelled,
        _ => {}
    }
    let named = matches!(session, "dispatch" | "binding");
    // A run row that ended settles the attempt still in flight, before the old receipt did.
    let ended = match (latest, run) {
        ("claimed" | "accepted", "succeeded") => named,
        ("claimed" | "accepted", "failed" | "stopped") => true,
        ("started", "succeeded" | "failed" | "stopped") => named,
        ("uncertain", "failed" | "stopped") => true,
        _ => false,
    };
    let latest = match (ended, run) {
        (true, "succeeded") => "settled",
        (true, _) => return Phase::Queued,
        (false, _) => latest,
    };
    let succeeded = ended
        && matches!(
            state,
            "running" | "dispatching" | "delivery_uncertain" | "degraded"
        );
    // A paused goal's row says nothing about its work: only its dispatches do.
    let state = match (held, succeeded) {
        (true, _) => "paused",
        (false, true) => "verifying",
        (false, false) => state,
    };
    match (latest, state) {
        ("uncertain" | "claimed" | "accepted", _) => Phase::Sending,
        ("started", _) => Phase::Running,
        (_, "ready") => Phase::Queued,
        ("ready" | "superseded over ready" | "superseded" | "released", "verifying") => {
            Phase::Queued
        }
        (_, "verifying") => Phase::Checking,
        ("ready" | "superseded over ready" | "superseded" | "released", _) => Phase::Queued,
        (_, "waiting_children" | "waiting_event") => Phase::Checking,
        (_, "degraded") => Phase::Queued,
        ("settled", _) => Phase::Checking,
        _ => Phase::Queued,
    }
}

/// Every goal state x latest dispatch x run row x where the session is named x hold that the old
/// schema accepts, converted at once: each loads and reaches its end or an owner decision.
#[tokio::test]
async fn every_row_combination_the_old_schema_accepts_converts_and_ends() {
    const STATES: [&str; 11] = [
        "ready",
        "dispatching",
        "running",
        "waiting_children",
        "waiting_event",
        "awaiting_owner",
        "verifying",
        "degraded",
        "delivery_uncertain",
        "completed",
        "cancelled",
    ];
    const DISPATCHES: [&str; 10] = [
        "none",
        "ready",
        "claimed",
        "accepted",
        "started",
        "settled",
        "uncertain",
        "released",
        "superseded",
        "superseded over ready",
    ];
    const RUNS: [&str; 6] = [
        "none",
        "queued",
        "running",
        "succeeded",
        "failed",
        "stopped",
    ];
    const SESSIONS: [&str; 4] = ["dispatch", "binding", "none", "no binding"];
    const HOLDS: [&str; 3] = ["none", "goal", "lane"];
    let mut cases = Vec::new();
    let mut shapes = Vec::new();
    let mut phases = Vec::new();
    for state in STATES {
        for latest in DISPATCHES {
            for run in RUNS {
                for session in SESSIONS {
                    for hold in HOLDS {
                        if hold == "goal" && matches!(state, "completed" | "cancelled") {
                            continue;
                        }
                        let dispatches = match latest {
                            "none" => vec![],
                            "superseded over ready" => vec![("ready", 3), ("superseded", 3)],
                            one => vec![(one, 3)],
                        };
                        cases.push(old_states::Case {
                            name: format!(
                                "{state} / {latest} / run {run} / {session} / {hold} hold"
                            ),
                            state: if hold == "goal" { "paused" } else { state },
                            from: (hold == "goal").then_some(state),
                            lane_paused: (hold == "lane").then_some("owner"),
                            dispatches,
                            ..Default::default()
                        });
                        shapes.push((run, session));
                        phases.push(expected_phase(state, latest, run, session, hold == "goal"));
                    }
                }
            }
        }
    }
    let dir = tempfile::tempdir().expect("folder");
    let path = dir.path().join("hub.sqlite");
    let old = old_database(&path).await;
    fill(&old, &cases).await;
    let mut tx = old.begin().await.expect("shapes");
    let mut refused = vec![false; cases.len()];
    for (index, (run, session)) in shapes.iter().enumerate() {
        let id = goal_id(index);
        let (on_dispatch, on_binding) = match *session {
            "dispatch" => ("ses", "ses"),
            "binding" => ("", "ses"),
            _ => ("", ""),
        };
        let mut statements = vec![
            format!("UPDATE supervisor_dispatches SET provider_session_id = nullif('{on_dispatch}', '') WHERE goal_id = '{id}'"),
            format!("UPDATE supervisor_execution_bindings SET provider_session_id = nullif('{on_binding}', ''), updated_at = '2026-12-31T00:00:00Z' WHERE goal_id = '{id}'"),
        ];
        if *session == "no binding" {
            statements.push(format!(
                "DELETE FROM supervisor_execution_bindings WHERE goal_id = '{id}'"
            ));
        }
        if *run != "none" {
            statements.push(format!("UPDATE supervisor_dispatches SET run_id = 'row-{index}' WHERE id = (SELECT max(id) FROM supervisor_dispatches WHERE goal_id = '{id}') AND state NOT IN ('ready','superseded')"));
            statements.push(format!("INSERT INTO supervisor_goal_runs(run_id,goal_id,attempt,harness_id,state,created_at) VALUES('row-{index}','{id}',1,'omo','{run}','2026-12-01T00:00:00Z')"));
        }
        for sql in statements {
            // A combination the old constraints refuse cannot exist in a real database.
            refused[index] |= sqlx::query(&sql).execute(&mut *tx).await.is_err();
        }
    }
    tx.commit().await.expect("shapes");
    let answers = accepted_answers(&old, cases.len()).await;
    storage::close_fully(&old).await;

    let db = Db::over(storage::connect_for_hub(&path).await.expect("converted"));

    let mut stopped = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        if refused[index] {
            continue;
        }
        let work = db.load(&goal_id(index)).await;
        if work.phase != phases[index] {
            stopped.push(format!(
                "{}: phase {:?}, expected {:?}",
                case.name, work.phase, phases[index]
            ));
            continue;
        }
        // A send no row can name a worker for is never accepted as delivered.
        if answers[index] == SendResolution::Resend && work.has_block(BlockKind::UnknownSend) {
            let delivered = Command::ResolveSend {
                revision: work.revision,
                resolution: SendResolution::Delivered,
            };
            let context = db.context(NOW);
            let answer = store::apply(&db.pool, &context, &goal_id(index), delivered).await;
            if !matches!(answer, Err(StoreError::Refused(_))) {
                stopped.push(format!("{}: accepted as delivered: {answer:?}", case.name));
                continue;
            }
        }
        if let Some(why) = drive(&db, &goal_id(index), answers[index]).await {
            stopped.push(format!("{}: {why}", case.name));
        }
    }
    let accepted = refused.iter().filter(|r| !**r).count();
    println!(
        "COMBINATIONS {} ACCEPTED {accepted} STOPPED {}",
        cases.len(),
        stopped.len()
    );
    let mut groups = std::collections::BTreeMap::new();
    for line in &stopped {
        let (name, why) = line.split_once(": ").unwrap_or((line, ""));
        let shape: Vec<&str> = name.split(" / ").take(2).collect();
        let at = why.split(';').next().unwrap_or(why);
        let key = format!(
            "{} :: {}",
            shape.join(" / "),
            at.chars().take(110).collect::<String>()
        );
        groups.entry(key).or_insert_with(|| (0, line.clone())).0 += 1;
    }
    for (key, (count, example)) in groups.iter().take(40) {
        println!(
            "GROUP {count} {key} :: {}",
            example.chars().take(200).collect::<String>()
        );
    }
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM supervisor_goal_runs r JOIN supervisor_goals g USING(goal_id)
          WHERE r.state IN ('queued','running') AND g.phase IN ('done','cancelled')",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(live, 0, "live run rows left behind");
    stopped.truncate(30);
    assert!(stopped.is_empty(), "{}", stopped.join("\n"));
    storage::close_fully(&db.pool).await;
}

#[tokio::test]
async fn every_converted_goal_loads_and_can_be_brought_to_an_end() {
    let dir = tempfile::tempdir().expect("folder");
    let path = dir.path().join("hub.sqlite");
    let cases = old_states::all();
    let old = old_database(&path).await;
    fill(&old, &cases).await;
    let answers = accepted_answers(&old, cases.len()).await;
    storage::close_fully(&old).await;

    let db = Db::over(storage::connect_for_hub(&path).await.expect("converted"));

    let mut stopped = Vec::new();
    // Parts before the plan they belong to.
    for (index, case) in cases.iter().enumerate().rev() {
        if let Some(why) = drive(&db, &goal_id(index), answers[index]).await {
            stopped.push(format!("{}: {why}", case.name));
        }
    }
    assert!(
        stopped.is_empty(),
        "{}\n{}",
        stopped.len(),
        stopped.join("\n")
    );
    storage::close_fully(&db.pool).await;
}

/// Converts one named old situation after `sql` added run rows to it (`{g}` is its goal).
async fn converted_with(name: &str, sql: &str) -> (Db, String, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("folder");
    let path = dir.path().join("hub.sqlite");
    let cases = old_states::named();
    let index = cases
        .iter()
        .position(|case| case.name == name)
        .expect("a named case");
    let old = old_database(&path).await;
    fill(&old, &cases).await;
    let goal = goal_id(index);
    sqlx::raw_sql(&sql.replace("{g}", &goal))
        .execute(&old)
        .await
        .expect("rows the old schema takes");
    storage::close_fully(&old).await;
    let db = Db::over(storage::connect_for_hub(&path).await.expect("converted"));
    (db, goal, dir)
}

async fn run_row(db: &Db, run_id: &str) -> (String, String, String) {
    sqlx::query_as(
        "SELECT state, harness_id, account_id FROM supervisor_goal_runs WHERE run_id = ?",
    )
    .bind(run_id)
    .fetch_one(&db.pool)
    .await
    .expect("run row")
}

const CHOSEN: &str =
    "INSERT INTO supervisor_goal_runs(run_id,goal_id,attempt,harness_id,account_id,state,created_at)
     VALUES('chosen','{g}',1,'codex','acct','queued','2026-12-01T00:00:00Z');";

async fn run_ids(db: &Db, goal: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT run_id FROM supervisor_goal_runs WHERE goal_id = ? ORDER BY run_id")
        .bind(goal)
        .fetch_all(&db.pool)
        .await
        .expect("run rows")
}

#[tokio::test]
async fn the_harness_chosen_for_unsent_work_survives_the_conversion() {
    let (db, _goal, _dir) = converted_with("ready", CHOSEN).await;
    assert_eq!(
        run_row(&db, "chosen").await,
        ("queued".to_owned(), "codex".to_owned(), "acct".to_owned())
    );
}

#[tokio::test]
async fn a_claim_consumes_the_chosen_harness_row() {
    for run_id in ["chosen", "fresh"] {
        let (db, goal, _dir) = converted_with("ready", CHOSEN).await;
        db.apply(
            &goal,
            Command::Claim {
                run_id: run_id.to_owned(),
                harness_id: "codex".to_owned(),
                account_id: "acct".to_owned(),
            },
        )
        .await
        .expect("claim");
        assert_eq!(run_ids(&db, &goal).await, [run_id]);
    }
}

#[tokio::test]
async fn cancelled_work_keeps_no_chosen_harness_row() {
    let (db, goal, _dir) = converted_with("ready", CHOSEN).await;
    let revision = db.load(&goal).await.revision;
    db.apply(
        &goal,
        Command::Cancel {
            revision,
            cause: ferryx_hub_work::CancelCause::Owner,
            cancelled_with: Vec::new(),
        },
    )
    .await
    .expect("cancel");
    assert!(run_ids(&db, &goal).await.is_empty());
}

#[tokio::test]
async fn a_review_run_is_not_taken_for_the_claimed_attempt() {
    let (db, goal, _dir) = converted_with(
        "dispatching",
        "INSERT INTO supervisor_goal_runs(run_id,goal_id,attempt,harness_id,state,created_at)
         VALUES('review:{g}:r2:h:1','{g}',1,'reviewer','running','2026-12-01T00:00:00Z');",
    )
    .await;
    let attempt = db.load(&goal).await;
    let attempt = attempt.attempt().and_then(|d| d.run_id.clone());
    let attempt = attempt.expect("the claim is named by a run");
    assert!(!attempt.starts_with("review:"), "{attempt}");
    assert_eq!(run_row(&db, &attempt).await.1, "");
    assert_eq!(
        run_row(&db, &format!("review:{goal}:r2:h:1")).await.0,
        "stopped"
    );
}
