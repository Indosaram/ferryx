use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::supervisor::core_agent::{save_settings, CoreChoice, CoreSettings};
use crate::supervisor::pane_host::tests::{launcher, FakeHost, TempDir};

struct Setup {
    pool: SqlitePool,
    launcher: Arc<PaneLauncher>,
    host: Arc<FakeHost>,
    dir: TempDir,
}

async fn setup(harness: &str) -> Setup {
    let pool = crate::storage::memory().await.unwrap();
    let settings = CoreSettings {
        core: CoreChoice {
            harness: harness.to_owned(),
            model: None,
        },
        fallback: None,
    };
    save_settings(&pool, &settings).await.unwrap();
    let dir = TempDir::new("job-pane");
    let host = Arc::new(FakeHost::default());
    let launcher = Arc::new(launcher(&pool, &dir, Arc::clone(&host)));
    Setup {
        pool,
        launcher,
        host,
        dir,
    }
}

async fn add_run(pool: &SqlitePool, job: &str, run: &str) {
    sqlx::query(
        "INSERT INTO cron_runs(id, job_id, status, started_at, output) VALUES(?, ?, 'running', '2026-12-29T00:00:00Z', '')",
    )
    .bind(run)
    .bind(job)
    .execute(pool)
    .await
    .unwrap();
}

async fn pane_of(pool: &SqlitePool, run: &str) -> (Option<String>, Option<String>, Option<String>) {
    sqlx::query_as("SELECT pane_session, pane_state, pane_cwd FROM cron_runs WHERE id = ?")
        .bind(run)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn finish(pool: &SqlitePool, run: &str, status: &str) {
    sqlx::query("UPDATE cron_runs SET status = ? WHERE id = ?")
        .bind(status)
        .bind(run)
        .execute(pool)
        .await
        .unwrap();
}

fn turn<'a>(run: Option<&'a str>, cwd: &'a std::path::Path) -> JobTurn<'a> {
    JobTurn {
        job_id: "digest",
        run_id: run,
        prompt: "report",
        model: None,
        toolsets: &[],
        cwd: Some(cwd),
        timeout: None,
    }
}

fn finished(text: &str) -> TurnOutcome {
    TurnOutcome::Finished {
        text: text.to_owned(),
        truncated: false,
        usage: Some(11),
    }
}

/// The turn's result is answered as soon as the work is handed over.
fn answer_with(host: &FakeHost, run: &str, outcome: TurnOutcome) {
    host.state().results.insert(run.to_owned(), outcome);
}

#[tokio::test]
async fn a_job_runs_in_a_job_pane_of_its_folder_with_the_vault_off() {
    let s = setup("omo-compatible").await;
    add_run(&s.pool, "digest", "run-1").await;
    answer_with(&s.host, "run-1", finished("all good"));
    let text = run_job(
        &s.pool,
        &s.launcher,
        &turn(Some("run-1"), &s.dir.0),
        Duration::from_secs(60),
    )
    .await
    .unwrap();
    assert!(text.starts_with("all good"), "{text}");
    let launch = s.host.state().launches[0].clone();
    assert_eq!(launch.role, PaneRole::Job);
    assert_eq!(
        launch.agent, "maho",
        "the core saved on the earlier harness id runs as its pane agent"
    );
    assert!(!launch.vault);
    assert_eq!(launch.memory, AgentMemory::Folder);
    assert_eq!(launch.title, "digest", "the pane is named after the job");
    assert!(launch.args.is_empty());
    assert_eq!(launch.cwd, s.dir.0.to_string_lossy());
    assert_eq!(launch.launch_request, worker::launch_request("run-1"));
    assert!(launch.permission.is_some());
    let handed = s.host.state().handed.clone();
    assert_eq!(handed[0].1, "run-1", "the run id is the request id");
    let (session, state, cwd) = pane_of(&s.pool, "run-1").await;
    assert_eq!(session.as_deref(), Some(handed[0].0.as_str()));
    assert_eq!(
        state.as_deref(),
        Some("open"),
        "the pane is settled after the result is stored"
    );
    assert_eq!(cwd.as_deref(), Some(&*s.dir.0.to_string_lossy()));
}

#[tokio::test]
async fn a_failed_turn_fails_the_run_with_its_reason() {
    let s = setup("omo-compatible").await;
    add_run(&s.pool, "digest", "run-1").await;
    let failed = TurnOutcome::Failed {
        code: "TOOL_FAILED".to_owned(),
        message: "the build broke".to_owned(),
    };
    answer_with(&s.host, "run-1", failed);
    let error = run_job(
        &s.pool,
        &s.launcher,
        &turn(Some("run-1"), &s.dir.0),
        Duration::from_secs(60),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("TOOL_FAILED: the build broke"), "{error}");
}

#[tokio::test]
async fn a_turn_past_the_jobs_ceiling_is_interrupted_and_fails() {
    let s = setup("omo-compatible").await;
    add_run(&s.pool, "digest", "run-1").await;
    let error = run_job(
        &s.pool,
        &s.launcher,
        &turn(Some("run-1"), &s.dir.0),
        Duration::from_millis(50),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains(TURN_TIMED_OUT_TEXT), "{error}");
    let state = s.host.state();
    assert_eq!(state.interrupts.len(), 1);
    assert_eq!(state.interrupts[0].1, "run-1:stop");
    assert_eq!(
        state.stopped.len(),
        1,
        "the job's own pane closes as a stop"
    );
    drop(state);
    assert_eq!(pane_of(&s.pool, "run-1").await.1.as_deref(), Some("closed"));
}

#[tokio::test]
async fn a_succeeded_run_closes_its_pane_and_a_failed_one_keeps_it() {
    let s = setup("omo-compatible").await;
    for (run, status, kept) in [
        ("run-ok", "succeeded", "closed"),
        ("run-bad", "failed", "kept"),
    ] {
        add_run(&s.pool, "digest", run).await;
        answer_with(&s.host, run, finished("x"));
        run_job(
            &s.pool,
            &s.launcher,
            &turn(Some(run), &s.dir.0),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        finish(&s.pool, run, status).await;
        settle_job_pane(&s.pool, Some(&s.launcher), run)
            .await
            .unwrap();
        assert_eq!(
            pane_of(&s.pool, run).await.1.as_deref(),
            Some(kept),
            "{run}"
        );
    }
    assert_eq!(s.host.state().closed.len(), 1);
}

#[tokio::test]
async fn a_job_that_keeps_failing_keeps_only_its_newest_failed_pane() {
    let s = setup("omo-compatible").await;
    let mut sessions = Vec::new();
    for run in ["run-1", "run-2", "run-3"] {
        add_run(&s.pool, "digest", run).await;
        let failed = TurnOutcome::Failed {
            code: "TOOL_FAILED".to_owned(),
            message: "the build broke".to_owned(),
        };
        answer_with(&s.host, run, failed);
        run_job(
            &s.pool,
            &s.launcher,
            &turn(Some(run), &s.dir.0),
            Duration::from_secs(60),
        )
        .await
        .unwrap_err();
        finish(&s.pool, run, "failed").await;
        settle_job_pane(&s.pool, Some(&s.launcher), run)
            .await
            .unwrap();
        sessions.push(pane_of(&s.pool, run).await.0.unwrap());
    }
    // Each launch closed the kept panes older than the newest one before it.
    assert_eq!(s.host.state().closed, [sessions[0].clone()]);
    assert_eq!(pane_of(&s.pool, "run-1").await.1.as_deref(), Some("closed"));
    assert_eq!(pane_of(&s.pool, "run-2").await.1.as_deref(), Some("kept"));
    assert_eq!(pane_of(&s.pool, "run-3").await.1.as_deref(), Some("kept"));
}

#[tokio::test]
async fn the_next_run_waits_while_an_earlier_one_still_works_in_its_pane() {
    let s = setup("omo-compatible").await;
    add_run(&s.pool, "digest", "run-1").await;
    // A failed run keeps its pane for the owner (a run past its ceiling closes it as a stop).
    let failed = TurnOutcome::Failed {
        code: "TOOL_FAILED".to_owned(),
        message: "the build broke".to_owned(),
    };
    answer_with(&s.host, "run-1", failed);
    let error = run_job(
        &s.pool,
        &s.launcher,
        &turn(Some("run-1"), &s.dir.0),
        Duration::from_secs(60),
    )
    .await
    .unwrap_err();
    assert!(!error.to_string().starts_with(JOB_HELD));
    finish(&s.pool, "run-1", "failed").await;
    sqlx::query("UPDATE cron_runs SET pane_state = 'kept' WHERE id = 'run-1'")
        .execute(&s.pool)
        .await
        .unwrap();
    let session = pane_of(&s.pool, "run-1").await.0.unwrap();
    s.host.state().panes.get_mut(&session).unwrap().activity = PaneActivity::Working;

    add_run(&s.pool, "digest", "run-2").await;
    let error = run_job(
        &s.pool,
        &s.launcher,
        &turn(Some("run-2"), &s.dir.0),
        Duration::from_secs(60),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        error.starts_with(JOB_HELD) && error.contains(&session),
        "{error}"
    );
    assert_eq!(s.host.state().launches.len(), 1, "no second pane");

    s.host.state().panes.get_mut(&session).unwrap().activity = PaneActivity::Idle;
    answer_with(&s.host, "run-2", finished("done"));
    run_job(
        &s.pool,
        &s.launcher,
        &turn(Some("run-2"), &s.dir.0),
        Duration::from_secs(60),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_restart_interrupts_a_recovered_run_and_reconciles_its_pane() {
    let s = setup("omo-compatible").await;
    add_run(&s.pool, "digest", "run-1").await;
    add_run(&s.pool, "digest", "run-2").await;
    for run in ["run-1", "run-2"] {
        answer_with(&s.host, run, finished("x"));
        run_job(
            &s.pool,
            &s.launcher,
            &turn(Some(run), &s.dir.0),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    }
    // run-1 was failed by a recovery while its turn may run; run-2 stored its result but the
    // process ended before its pane was settled.
    finish(&s.pool, "run-1", "failed").await;
    // M1: the interrupt call fails; the job's pane is closed as a stop all the same.
    s.host.state().interrupt_fails = true;
    let failed = interrupt_job_panes(&s.pool, Some(&s.launcher), &["run-1".to_owned()])
        .await
        .unwrap();
    assert!(failed.is_empty());
    // The job's own pane is stopped like a worker pane: interrupted, then closed as a stop, so
    // what its turn started in the background ends too.
    assert_eq!(pane_of(&s.pool, "run-1").await.1.as_deref(), Some("closed"));
    assert_eq!(s.host.state().interrupts[0].1, "run-1:stop");
    assert_eq!(s.host.state().stopped.len(), 1);
    s.host.state().interrupt_fails = false;

    finish(&s.pool, "run-2", "succeeded").await;
    reconcile_job_panes(&s.pool, &s.launcher).await.unwrap();
    assert_eq!(pane_of(&s.pool, "run-2").await.1.as_deref(), Some("closed"));
}

#[tokio::test]
async fn a_job_whose_tools_the_agent_cannot_be_limited_to_is_refused_before_any_pane() {
    let s = setup("omo-compatible").await;
    let tools = ["no-such-toolset".to_owned()];
    let job = JobTurn {
        toolsets: &tools,
        ..turn(None, &s.dir.0)
    };
    let error = run_job(&s.pool, &s.launcher, &job, Duration::from_secs(60))
        .await
        .unwrap_err();
    assert!(error.to_string().starts_with(JOB_REFUSED), "{error}");
    assert!(s.host.state().launches.is_empty());
}

#[tokio::test]
async fn an_unproven_agent_is_refused_and_an_exhausted_quota_holds_the_job() {
    let s = setup("no-such-harness").await;
    let error = run_job(
        &s.pool,
        &s.launcher,
        &turn(None, &s.dir.0),
        Duration::from_secs(60),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().starts_with(JOB_REFUSED), "{error}");

    let s = setup("omo-compatible").await;
    crate::supervisor::usage_limits::use_up_today(&s.pool).await;
    let error = run_job(
        &s.pool,
        &s.launcher,
        &turn(None, &s.dir.0),
        Duration::from_secs(60),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        error.starts_with(JOB_HELD) && error.contains("usage limit"),
        "{error}"
    );
    assert!(s.host.state().launches.is_empty());
}

/// M-1, jobs: a job whose agent stands on its own dialog in front of the work tells the owner
/// once and waits in its own pane; when he answers, the work runs once and its result is the
/// job's. Meanwhile another job runs to its end. On the old code the job's pane was stopped at the
/// bound, nobody was told, and the run was skipped.
#[tokio::test]
async fn a_job_behind_its_agents_dialog_tells_the_owner_and_runs_once_answered() {
    let s = setup("omo-compatible").await;
    add_run(&s.pool, "digest", "run-1").await;
    add_run(&s.pool, "other", "run-2").await;
    s.host
        .state()
        .answers
        .push_back(crate::supervisor::pane_host::Handover::Queued {
            reason: "a prompt is open".to_owned(),
        });
    let digest = turn(Some("run-1"), &s.dir.0);
    let waiting = run_job(&s.pool, &s.launcher, &digest, Duration::from_secs(60));
    let driver = async {
        // The work is handed (and held by the queue) before the dialog shows.
        while s.host.state().handed.is_empty() {
            tokio::task::yield_now().await;
        }
        let pane = s.host.state().handed[0].0.clone();
        let mut dialog = FakeHost::live_reading(None);
        dialog.activity = crate::supervisor::pane_host::PaneActivity::Blocked;
        dialog.prompt_open = true;
        dialog.prompt_id = Some("p-1".to_owned());
        dialog.prompt = Some(crate::supervisor::pane_prompt::OpenPrompt {
            id: "p-1".to_owned(),
            screen_revision: "r-1".to_owned(),
            title: None,
            question: "Trust project folder?".to_owned(),
            options: vec!["Yes".to_owned(), "No".to_owned()],
            custom: None,
            approval: true,
        });
        s.host.set_reading(&pane, Some(dialog.clone()));
        // The dialog's bound is the behaviour under test; the same reading again wakes the
        // follow's read once the bound has passed.
        tokio::time::sleep(crate::supervisor::run_queue::pane::START_DIALOG_BOUND * 2).await;
        s.host.set_reading(&pane, Some(dialog));
        let notice = async {
            loop {
                let told: Vec<String> = sqlx::query_scalar(
                    "SELECT value FROM hub_meta WHERE key LIKE 'spend_notice:dialog-job:digest:%'",
                )
                .fetch_all(&s.pool)
                .await
                .unwrap();
                if !told.is_empty() {
                    return told;
                }
                tokio::task::yield_now().await;
            }
        };
        let told = tokio::time::timeout(Duration::from_secs(20), notice)
            .await
            .expect("the owner was told of the dialog");
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].contains("Trust project folder?"), "{}", told[0]);
        // Another job is not held by the waiting one.
        s.host.set_result("run-2", finished("other done"));
        let other = run_job(
            &s.pool,
            &s.launcher,
            &JobTurn {
                job_id: "other",
                ..turn(Some("run-2"), &s.dir.0)
            },
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert!(other.starts_with("other done"), "{other}");
        // The owner answers the dialog: the queue types the work and the agent finishes it.
        s.host.type_queued("run-1");
        s.host
            .set_reading(&pane, Some(FakeHost::live_reading(None)));
        s.host.set_result("run-1", finished("digest done"));
    };
    let (text, ()) = tokio::join!(waiting, driver);
    let text = text.unwrap();
    assert!(text.starts_with("digest done"), "{text}");
    let handed = s
        .host
        .state()
        .handed
        .iter()
        .filter(|(_, request, _)| request == "run-1")
        .count();
    assert_eq!(handed, 1, "the work is handed once");
}

/// 3b: a job whose pane went away under its turn (the daemon stopped) is cut short, so the owner
/// is told once and it is not run again. On the old code the error had no JOB_CUT lead and no
/// line reached him.
#[tokio::test]
async fn a_job_whose_pane_dies_under_its_turn_is_cut_short() {
    let s = setup("omo-compatible").await;
    add_run(&s.pool, "digest", "run-1").await;
    let digest = turn(Some("run-1"), &s.dir.0);
    let running = run_job(&s.pool, &s.launcher, &digest, Duration::from_secs(60));
    let driver = async {
        while s.host.state().handed.is_empty() {
            tokio::task::yield_now().await;
        }
        let pane = s.host.state().handed[0].0.clone();
        s.host.set_reading(&pane, None);
    };
    let (error, ()) = tokio::join!(running, driver);
    let error = error.unwrap_err().to_string();
    assert!(error.starts_with(JOB_CUT), "{error}");
    assert!(error.contains(worker::PANE_GONE), "{error}");
}
