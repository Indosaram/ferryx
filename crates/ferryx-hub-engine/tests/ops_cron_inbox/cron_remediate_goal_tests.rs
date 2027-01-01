use async_trait::async_trait;
use ferryx_hub_engine::cron_remediate::*;
use ferryx_hub_engine::judge::{Judge, Purpose};
use ferryx_hub_engine::storage::now_rfc3339;
use ferryx_hub_engine::supervisor::goal_verdict::{self, AskState, Asker, Verdict};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};
use std::sync::Arc;

async fn status(pool: &SqlitePool, id: i64) -> (String, Detail) {
    let p = problem(pool, id).await.unwrap().unwrap();
    (p.status, Detail::parse(&p.detail))
}

/// `(goal_id, lane_key, run_state, state_detail)` of the one goal.
async fn the_goal(pool: &SqlitePool) -> (String, String, String, Option<String>) {
    sqlx::query_as("SELECT goal_id, lane_key, run_state, state_detail FROM supervisor_goals")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A real git checkout for a cron job, a repository of its own wherever the temp dir is: the
/// job's `jobs/run.sh` (exits 1, the bug) committed, and with `remote` that commit on
/// `origin/main`. Removed by the caller.
fn git_job_checkout(remote: bool) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("fx-cron-goal-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(dir.join("jobs")).unwrap();
    git_in(&dir, &["init", "-q"]);
    std::fs::write(dir.join("jobs/run.sh"), "exit 1\n").unwrap();
    git_in(&dir, &["add", "jobs/run.sh"]);
    git_in(&dir, &["commit", "-q", "-m", "job"]);
    if remote {
        git_in(
            &dir,
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/jobs.git",
            ],
        );
        git_in(&dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    }
    dir
}

/// Answers the completion driver's supervisor verdict ask with `Verdict::Complete`.
struct CompleteAsker(SqlitePool);

#[async_trait]
impl Asker for CompleteAsker {
    async fn state(&self, _id: &str) -> std::result::Result<Option<AskState>, String> {
        Ok(None)
    }

    async fn submit(
        &self,
        id: &str,
        goal_id: &str,
        _text: String,
    ) -> std::result::Result<(), String> {
        let attempt = id
            .strip_prefix(&format!("goal-verdict:{goal_id}:"))
            .and_then(|rest| rest.rsplit_once(":r"))
            .expect("an ask names its goal and revision")
            .0;
        goal_verdict::record(
            &self.0,
            &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            Some(id),
            goal_id,
            attempt,
            Verdict::Complete,
            "verified clean run",
            &[],
        )
        .await
        .map_err(|rejection| rejection.message)?;
        Ok(())
    }
}

/// The worker fixes the job's tracked script in its live checkout and leaves it uncommitted:
/// the edit is evidence, not a refusal, and the job's verified run completes the goal and fixes
/// the problem, even when a scheduled run succeeded before the grading.
async fn an_uncommitted_cron_fix_completes_its_goal(remote: bool) {
    use ferryx_hub_engine::agent_control::{RecordingControl, LOCAL_HOST_ID};
    use ferryx_hub_engine::supervisor::completion::{CompletionDriver, CompletionHandler};
    let checkout = git_job_checkout(remote);
    let cwd = checkout.join("jobs");
    let (pool, id) = goal_hub(&checkout, &cwd, "nightly-report").await;
    quiet_hub(&pool, &checkout)
        .on_problem(id, "meta")
        .await
        .unwrap();
    let (goal_id, lane_key, _, _) = the_goal(&pool).await;
    // The test has no ferryx-cli: the verifier stands in as the job's own script run live
    // (`sh -c` names no script to pin), and its run-now's record is written below.
    sqlx::query("UPDATE lane_goal_requirements SET verifier = ? WHERE lane_key = ?")
        .bind(format!("command {}", json!(["sh", "-c", "sh run.sh"])))
        .bind(&lane_key)
        .execute(&pool)
        .await
        .unwrap();
    let control = Arc::new(RecordingControl::observing());
    *control.result.lock().unwrap() = json!({
        "session": {"state": "idle", "stateSource": "provider", "tier": "provider", "pending": null,
                    "screen": {"revision": "r1", "text": "fixed run.sh"}}
    });
    // The worker pane the job's goal is typed into (a local goal's pane is the run queue's; the
    // queue keeps a cron goal in the live checkout, `run_queue::request_of`).
    let generation = ferryx_hub_engine::supervisor::execution_binding_of(&pool, &goal_id)
        .await
        .unwrap()
        .unwrap()
        .generation;
    ferryx_hub_engine::supervisor::attach_session(&pool, &goal_id, generation, "pane-cron")
        .await
        .unwrap();
    let runtime = ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread();
    ferryx_hub_engine::supervisor::dispatcher::Dispatcher::new(
        pool.clone(),
        std::sync::Arc::clone(&runtime),
        control.clone(),
        ferryx_hub_engine::supervisor::run_queue::RunQueue::new(pool.clone(), runtime),
        LOCAL_HOST_ID,
    )
    .drain()
    .await;
    let lane_cwd: String = sqlx::query_scalar("SELECT cwd FROM lanes WHERE key = ?")
        .bind(&lane_key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        lane_cwd,
        cwd.to_string_lossy(),
        "the worker runs in the live checkout"
    );

    std::fs::write(cwd.join("run.sh"), "exit 0\n").unwrap();
    // The worker files its typed final report, then its run settles.
    let reporter = ferryx_hub_engine::lanes::evidence::Reporter {
        host_id: LOCAL_HOST_ID.into(),
        session_id: "pane-cron".into(),
    };
    let report = ferryx_hub_engine::lanes::evidence::ReportInput {
        lane_key: &lane_key,
        kind: ferryx_hub_engine::lanes::evidence::ReportKind::Finished,
        text: "Result: run.sh exits 0\nChanges: jobs/run.sh\nChecks run: sh run.sh (exit 0)\nChecks not run: none\nHandoff: the fix stays uncommitted in the live checkout",
        files: &[],
        receipts: &[],
    };
    ferryx_hub_engine::lanes::evidence::report(
        &pool,
        &reporter,
        &ferryx_hub_engine::lanes::evidence::GitRemote,
        &report,
        chrono::Utc::now().timestamp_millis(),
    )
    .await
    .unwrap();
    let settled = ferryx_hub_engine::supervisor::receipts::record_pty_settle(
        &pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        LOCAL_HOST_ID,
        "pane-cron",
        RecordingControl::EPOCH,
        1_000,
    )
    .await
    .unwrap();
    assert!(
        matches!(
            settled,
            ferryx_hub_engine::supervisor::receipts::PtySettle::Settled(_)
        ),
        "{settled:?}"
    );
    let bundle = ferryx_hub_engine::goals::evidence::collect_for_run(
        &pool,
        control.as_ref(),
        &lane_key,
        None,
        None,
        &[],
    )
    .await
    .unwrap();
    let edit = bundle
        .get("git:dirty")
        .unwrap_or_else(|| panic!("{bundle:?}"));
    assert_eq!(edit.passed, None, "{edit:?}");
    assert!(edit.detail.contains("jobs/run.sh"), "{edit:?}");

    // The verifier's run-now succeeded, then a scheduled run did: the verified fix is not
    // cancelled as a recovery.
    clean_run(
        &pool,
        "nightly-report",
        "v1",
        &format!("verifier:{goal_id}"),
    )
    .await;
    clean_run(
        &pool,
        "nightly-report",
        "s1",
        ferryx_hub_engine::schedule::STARTED_BY_SCHEDULED,
    )
    .await;
    assert_eq!(
        the_goal(&pool).await.2,
        "verifying",
        "a verified fix is not cancelled as a recovery"
    );

    let windows = "SELECT COUNT(*) FROM work_blocks
                    WHERE kind = 'objection_window' AND closed_at_ms IS NULL";
    let open: i64 = sqlx::query_scalar(windows).fetch_one(&pool).await.unwrap();
    assert_eq!(open, 0, "nothing was graded before the tick");
    let judge = Arc::new(Judge::bare().with_pool(pool.clone()));
    let driver = CompletionDriver::new(
        pool.clone(),
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        judge,
        control.clone(),
        LOCAL_HOST_ID,
    )
    .with_asker(Arc::new(CompleteAsker(pool.clone())));
    // The scheduler's tick takes up the checking goal and grades it, as the daemon does.
    let tick = ferryx_hub_engine::supervisor::wakes::WakeScheduler::new(
        pool.clone(),
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        Arc::new(CompletionHandler::new(pool.clone(), driver)),
    )
    .tick(
        chrono::DateTime::parse_from_rfc3339("2026-10-27T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc),
    )
    .await
    .unwrap();
    assert!(tick.deferred.is_empty(), "{tick:?}");
    // The converged grading is a done claim; its window closes on the job's verified run.
    let open: i64 = sqlx::query_scalar(windows).fetch_one(&pool).await.unwrap();
    assert_eq!(open, 1, "the tick graded the goal");
    assert_eq!(the_goal(&pool).await.2, "verifying");
    let after = chrono::Utc::now()
        + chrono::Duration::seconds(ferryx_hub_engine::lanes::settle::OBJECTION_WINDOW_SECS + 1);
    let settled = ferryx_hub_engine::lanes::settle::settle_claim(
        &pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        ferryx_hub_engine::lanes::settle::SettleTarget {
            key: &lane_key,
            cwd: &lane_cwd,
        },
        after,
    )
    .await
    .unwrap();
    assert!(settled.passed(), "{settled:?}");
    let (_, _, state, detail) = the_goal(&pool).await;
    assert_eq!(state, "completed", "{detail:?}");
    follow_goals(&pool).await.unwrap();
    assert_eq!(status(&pool, id).await.0, "fixed");
    assert_eq!(
        std::fs::read_to_string(cwd.join("run.sh")).unwrap(),
        "exit 0\n",
        "the fix stays in place"
    );
    let _ = std::fs::remove_dir_all(checkout);
}

#[tokio::test]
async fn an_uncommitted_cron_fix_completes_with_a_remote() {
    an_uncommitted_cron_fix_completes_its_goal(true).await;
}

#[tokio::test]
async fn an_uncommitted_cron_fix_completes_without_a_remote() {
    an_uncommitted_cron_fix_completes_its_goal(false).await;
}

pub(super) async fn seeded(job: &str, payload: Value, detail: &str) -> (SqlitePool, i64) {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    sqlx::query(
        "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled) VALUES(?, 'every 1h', ?, 1)",
    )
    .bind(job)
    .bind(payload.to_string())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO cron_problems(id, job_id, summary, created_at, status, kind, signature, detail, run_id, updated_at) VALUES('1', ?, ?, ?, 'open', 'failed', 'sig', ?, 'r0', ?)")
        .bind(job)
        .bind(detail)
        .bind(now_rfc3339())
        .bind(detail)
        .bind(now_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    (pool, 1)
}

/// A hub with one owner, one project mapped at `checkout` on this machine, and one open
/// problem of job `job` whose working directory is `cwd`.
pub async fn goal_hub(checkout: &Path, cwd: &Path, job: &str) -> (SqlitePool, i64) {
    let (pool, id) = seeded(
        job,
        json!({"name": "nightly", "workdir": cwd.to_string_lossy(), "command": "true"}),
        "Traceback (most recent call last): KeyError 'x'",
    )
    .await;
    let identity = ferryx_hub_engine::supervisor::ensure_identity(&pool, "desktop:owner")
        .await
        .unwrap();
    let project = ferryx_hub_engine::supervisor::create_project(
        &pool,
        &identity.supervisor_id,
        "jobs",
        "github.com/example/jobs",
    )
    .await
    .unwrap();
    ferryx_hub_engine::supervisor::bind_project_host(
        &pool,
        &project.project_id,
        ferryx_hub_engine::agent_control::LOCAL_HOST_ID,
        &checkout.join(".git").to_string_lossy(),
    )
    .await
    .unwrap();
    (pool, id)
}

/// The hub runtime with the owner DM set, posting nothing (its gate still records decisions).
pub fn quiet_hub(pool: &SqlitePool, dir: &Path) -> Remediator {
    let mut hub = HubRuntime::new(pool.clone(), Some("owner-dm".into()));
    hub.briefs = dir.join("briefs");
    hub.log_paths = vec![dir.join("missing.log")];
    hub.transport = false;
    Remediator {
        pool: pool.clone(),
        judge: Judge::scripted(|purpose, _, _| match purpose {
            Purpose::CronOutcome => "completed".into(),
            _ => "script_bug_needs_fix".into(),
        }),
        runtime: Arc::new(hub),
    }
}

/// Records one clean run of `job` started by `by`, then settles the job as the scheduler does.
pub async fn clean_run(pool: &SqlitePool, job: &str, run: &str, by: &str) {
    let at = now_rfc3339();
    sqlx::query("INSERT INTO cron_runs(id, job_id, status, started_at, finished_at, output, started_by) VALUES(?, ?, 'succeeded', ?, ?, 'ok', ?)")
        .bind(run)
        .bind(job)
        .bind(&at)
        .bind(&at)
        .bind(by)
        .execute(pool)
        .await
        .unwrap();
    ferryx_hub_engine::schedule::resolve_after_success(pool, job, &now_rfc3339(), Some(run))
        .await
        .unwrap();
}

fn git_in(root: &Path, args: &[&str]) {
    let output = ferryx_hub_engine::child_env::std_command("git")
        .args([
            "-c",
            "user.name=qa",
            "-c",
            "user.email=qa@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-C",
        ])
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
