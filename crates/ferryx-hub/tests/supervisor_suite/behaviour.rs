//! Supervisor behaviour scenarios (plan todo 20): one test per scenario, named `s<NN>_<what>`.
//! Each drives the production path end to end on a real SQLite store: the real report gate and
//! outbox, the real admission and completion code, a scripted core host
//! or a scripted conversation where the surface takes one, and a recording agent
//! control instead of panes. Only the edges are stand-ins: the model, the Slack and Telegram
//! APIs (local stubs) and the `ferryx-cli` a cron verifier runs.
//! No test sleeps: clock-dependent rules take the `now` the code already accepts, and
//! asynchronous turns are awaited on their own settle signal under a bounded deadline.
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use sqlx::SqlitePool;
use tokio::time::timeout;

use ferryx_hub::inbox_prefilter::PrefilterRules;
use ferryx_hub::lanes::kibitzer::ModelTurn;
use ferryx_hub::owner_alert::{self, sweep_with, KAKAO_HOLD_MINUTES};
use ferryx_hub::supervisor::fake_core_host;
use ferryx_hub::supervisor::system_work::tests::{dm, owner_pool, queue_event};
use ferryx_hub::supervisor::system_work::SystemTurns;
use ferryx_hub::supervisor::RunState;

/// Bound on every awaited signal. Reaching it fails the test; it never makes one pass.
const DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// The owner DM session the hub's alerts are queued to.
const OWNER_DM: &str = "owner-dm";

async fn count(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// `(report_id, decision)` of every gate decision, in report id order.
async fn decisions(pool: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT report_id, decision FROM report_suppressions ORDER BY report_id")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// The owner's KakaoTalk names, as `inbox-filters.json` would set them.
fn owner_rules() -> PrefilterRules {
    PrefilterRules {
        owner_kakao_name: "Indo".into(),
        owner_kakao_authors: vec!["윤인도".into()],
        ..Default::default()
    }
}

/// One open owner item from KakaoTalk room `room` of type `room_type`: message log id `id`,
/// arrived (and judged the owner's) at `arrived`.
async fn kakao_item(
    pool: &SqlitePool,
    id: &str,
    room: &str,
    room_type: &str,
    snippet: &str,
    arrived: DateTime<Utc>,
) {
    sqlx::query(
        "INSERT INTO inbox_items(id, source, source_ref, thread_ref, author, title, snippet, received_at, raw_hash, collected_at, room_type)
         VALUES(?, 'kakao', ?, ?, 'Ada', 'Ada', ?, ?, 'h', ?, ?)",
    )
    .bind(format!("kakao:{id}"))
    .bind(id)
    .bind(room)
    .bind(snippet)
    .bind(arrived.to_rfc3339())
    .bind(arrived.to_rfc3339())
    .bind(room_type)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES(?, 'owner', 'needs you', 'open', ?)",
    )
    .bind(format!("kakao:{id}"))
    .bind(arrived.to_rfc3339())
    .execute(pool)
    .await
    .unwrap();
}

/// The owner's KakaoTalk app read room `room` up to message `last_read`.
async fn read_up_to(pool: &SqlitePool, room: &str, last_read: &str, unread: i64) {
    sqlx::query(
        "INSERT INTO kakao_room_reads(room_id, last_read_log_id, unread_count, updated_at) VALUES(?, ?, ?, 'now')",
    )
    .bind(room)
    .bind(last_read)
    .bind(unread)
    .execute(pool)
    .await
    .unwrap();
}

fn alert(item: &str) -> String {
    format!("{}kakao:{item}", owner_alert::OBLIGATION_PREFIX)
}

#[tokio::test]
async fn s01_an_open_chat_message_reaches_only_the_digest() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let arrived = Utc::now() - Duration::minutes(30);
    kakao_item(
        &pool,
        "101",
        "open-room",
        "OM",
        "윤인도님 이 링크 보셨어요?",
        arrived,
    )
    .await;
    let after_hold = arrived + Duration::minutes(KAKAO_HOLD_MINUTES);
    assert_eq!(
        sweep_with(&pool, OWNER_DM, after_hold, &owner_rules())
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM chat_outbox").await,
        0,
        "no owner message"
    );
    assert_eq!(
        decisions(&pool).await,
        [(alert("101"), "digest".to_owned())]
    );
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM report_digest_pending").await,
        1
    );
}

#[tokio::test]
async fn s02_an_unread_direct_chat_is_one_action_alert_after_the_hold() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let arrived = Utc::now() - Duration::minutes(30);
    kakao_item(
        &pool,
        "201",
        "direct-room",
        "DirectChat",
        "내일 시간 돼?",
        arrived,
    )
    .await;
    read_up_to(&pool, "direct-room", "150", 1).await;
    let before_hold = arrived + Duration::minutes(KAKAO_HOLD_MINUTES - 1);
    assert_eq!(
        sweep_with(&pool, OWNER_DM, before_hold, &owner_rules())
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM chat_outbox").await,
        0,
        "held for 15 minutes"
    );
    let after_hold = arrived + Duration::minutes(KAKAO_HOLD_MINUTES);
    assert_eq!(
        sweep_with(&pool, OWNER_DM, after_hold, &owner_rules())
            .await
            .unwrap(),
        1
    );
    // A later sweep does not repeat it.
    assert_eq!(
        sweep_with(
            &pool,
            OWNER_DM,
            after_hold + Duration::minutes(1),
            &owner_rules()
        )
        .await
        .unwrap(),
        0
    );
    let rows: Vec<String> = sqlx::query_scalar("SELECT session_key FROM chat_outbox")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(rows, [OWNER_DM]);
    let salience: (String, String) =
        sqlx::query_as("SELECT salience, decision FROM report_suppressions")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(salience, ("action".to_owned(), "sent".to_owned()));
}

#[tokio::test]
async fn s03_a_direct_chat_read_within_the_hold_goes_to_the_digest() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let arrived = Utc::now() - Duration::minutes(30);
    kakao_item(
        &pool,
        "301",
        "direct-room",
        "DirectChat",
        "내일 시간 돼?",
        arrived,
    )
    .await;
    let before_hold = arrived + Duration::minutes(KAKAO_HOLD_MINUTES - 1);
    assert_eq!(
        sweep_with(&pool, OWNER_DM, before_hold, &owner_rules())
            .await
            .unwrap(),
        0
    );
    // The owner reads the room in KakaoTalk before the hold ends.
    read_up_to(&pool, "direct-room", "301", 0).await;
    let after_hold = arrived + Duration::minutes(KAKAO_HOLD_MINUTES);
    assert_eq!(
        sweep_with(&pool, OWNER_DM, after_hold, &owner_rules())
            .await
            .unwrap(),
        1
    );
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM chat_outbox").await, 0);
    assert_eq!(
        decisions(&pool).await,
        [(alert("301"), "digest".to_owned())]
    );
}

#[tokio::test]
async fn s04_a_group_chat_naming_the_owner_is_an_action_alert() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let arrived = Utc::now() - Duration::minutes(30);
    kakao_item(
        &pool,
        "401",
        "team-room",
        "MultiChat",
        "윤인도님 확인 부탁해요",
        arrived,
    )
    .await;
    kakao_item(
        &pool,
        "402",
        "other-room",
        "MultiChat",
        "다들 점심 먹었어?",
        arrived,
    )
    .await;
    let after_hold = arrived + Duration::minutes(KAKAO_HOLD_MINUTES);
    assert_eq!(
        sweep_with(&pool, OWNER_DM, after_hold, &owner_rules())
            .await
            .unwrap(),
        2
    );
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM chat_outbox").await, 1);
    assert_eq!(
        decisions(&pool).await,
        [
            (alert("401"), "sent".to_owned()),
            (alert("402"), "digest".to_owned())
        ]
    );
}

/// A judge binary that answers `hold` to every call.
fn judge_bin() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("fx-behaviour-judge-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (name, contents) = if cfg!(windows) {
        ("typesafe-judge.cmd", "@echo off\r\necho hold\r\n")
    } else {
        ("typesafe-judge", "#!/bin/sh\necho hold\n")
    };
    let path = dir.join(name);
    std::fs::write(&path, contents).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

#[tokio::test]
async fn s05_a_breaker_trip_writes_no_chat_row_and_status_shows_it() {
    use ferryx_hub::judge::{Judge, Purpose};
    let pool = ferryx_hub::storage::memory().await.unwrap();
    // 26 of the last 49 calls failed: the fiftieth trips the breaker.
    let outcomes = std::iter::repeat_n("failed", 26).chain(std::iter::repeat_n("ok", 23));
    for outcome in outcomes {
        sqlx::query(
            "INSERT INTO judge_calls(id, purpose, kind, ms, outcome, used_fallback, created_at) VALUES(?, 'inbox_class', 'choice', 1, ?, 0, ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(outcome)
        .bind(Utc::now().to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    }
    let bin = judge_bin();
    let judge = Judge::bare()
        .with_pool(pool.clone())
        .with_bin(&bin)
        .with_caps(1000, 1000);
    judge
        .choice(Purpose::InboxClass, "s", "i", &["owner_must_act", "hold"])
        .await
        .unwrap();
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM chat_outbox").await,
        0,
        "no owner notice"
    );
    let status =
        ferryx_hub::control::status_report(&pool, &ferryx_hub::control::LiveHub::default()).await;
    let breakers = status["judgeBreakers"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(breakers.len(), 1, "{status}");
    assert_eq!(breakers[0]["purpose"], "inbox_class");
    assert!(breakers[0]["openUntil"].is_string(), "{status}");
    let _ = std::fs::remove_dir_all(bin.parent().unwrap());
}

/// A model turn that answers one fixed text.
struct Fixed(&'static str);

#[async_trait]
impl ModelTurn for Fixed {
    async fn complete(&self, _prompt: &str) -> ferryx_hub::error::Result<String> {
        Ok(self.0.to_owned())
    }
}

#[tokio::test]
async fn s06_a_kibitzer_wake_reaches_only_the_digest() {
    use ferryx_hub::lanes::kibitzer::{ensure_lead, ensure_schema, evaluate_at};
    let pool = ferryx_hub::storage::memory().await.unwrap();
    ensure_schema(&pool).await.unwrap();
    let lead = dm();
    ensure_lead(&pool, &lead).await.unwrap();
    let supervisor = "00000000-0000-4000-8000-000000000020";
    sqlx::query("INSERT INTO supervisor_identity(supervisor_id, owner_principal, created_at) VALUES(?, 'slack:T1:U0OWNER', '2026-10-21T00:00:00Z')")
        .bind(supervisor)
        .execute(&pool)
        .await
        .unwrap();
    // Legacy history on the hub never brings back the old owner lead wake.
    ferryx_hub::supervisor::cutover::note_import(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO inbox_items(id, source, source_ref, snippet, received_at, raw_hash, collected_at) VALUES('i1','mail','r1','please sign today','2026-10-21T02:00:00Z','h','2026-10-21T02:00:00Z')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let now = DateTime::parse_from_rfc3339("2026-10-21T02:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let model = Fixed(
        r#"{"wake":true,"reason":"sign","suggested":"계약서 서명: 오늘 마감, 아직 미서명","target_lane":null}"#,
    );
    assert!(evaluate_at(&pool, &lead, &model, now).await.unwrap());
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM chat_outbox").await, 0);
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM lane_events WHERE delivered_at IS NULL"
        )
        .await,
        0
    );
    let digest: Vec<String> = sqlx::query_scalar("SELECT topic_key FROM report_digest_pending")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(digest, [format!("kibitzer:open-items:{lead}")]);
}

#[tokio::test]
async fn s07_the_same_notice_twice_in_ten_minutes_is_one_row() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let text = "허브 저장소가 가득 찼습니다.";
    owner_alert::notify_owner(&pool, OWNER_DM, text)
        .await
        .unwrap();
    owner_alert::notify_owner(&pool, OWNER_DM, text)
        .await
        .unwrap();
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM chat_outbox").await, 1);
    let verdicts: Vec<String> =
        sqlx::query_scalar("SELECT decision FROM report_suppressions ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(verdicts, ["sent", "duplicate"]);
}

/// `(goal_id, lane_key, run_state, state_detail)` of the hub's one goal.
async fn the_goal(pool: &SqlitePool) -> (String, String, String, Option<String>) {
    sqlx::query_as("SELECT goal_id, lane_key, run_state, state_detail FROM supervisor_goals")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn s08_a_cron_problem_is_one_system_goal_with_a_runnable_verifier() {
    use ferryx_hub::cron_remediate::tests::{goal_hub, job_checkout, quiet_hub};
    let checkout = job_checkout(true);
    let cwd = checkout.join("jobs");
    let (pool, id) = goal_hub(&checkout, &cwd, "nightly-report").await;
    let remediator = quiet_hub(&pool, &checkout);
    ferryx_hub::lanes::dispatch::enqueue(
        &pool,
        "nightly-report",
        "meta",
        "cron_problem",
        &json!({"problem_id": id}).to_string(),
    )
    .await
    .unwrap();
    assert_eq!(
        ferryx_hub::cron_remediate::dispatch_once(&pool, &remediator)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM supervisor_goals").await,
        1
    );
    let (goal_id, lane_key, state, _) = the_goal(&pool).await;
    assert_eq!(state, "ready");
    let (adapter, source): (String, String) =
        sqlx::query_as("SELECT source_adapter, source_message_id FROM supervisor_requests")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (adapter.as_str(), source.as_str()),
        ("system", format!("system:cron-problem-{id}").as_str())
    );
    let verifier: String =
        sqlx::query_scalar("SELECT verifier FROM lane_goal_requirements WHERE lane_key = ?")
            .bind(&lane_key)
            .fetch_one(&pool)
            .await
            .unwrap();
    let signal = ferryx_hub::goals::evidence::verifier_signal(&verifier);
    assert!(
        matches!(&signal, Some(ferryx_hub::lanes::signals::DoneSignal::Command { argv, .. })
            if *argv == ferryx_hub::cron_remediate::verifier_argv("nightly-report", &goal_id)),
        "{signal:?}"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM lanes WHERE key LIKE 'cron-fix-%'"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM lane_events WHERE body LIKE '%lane.drive%'"
        )
        .await,
        0
    );
    let instruction: String =
        sqlx::query_scalar("SELECT instruction FROM supervisor_dispatches WHERE goal_id = ?")
            .bind(&goal_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!instruction.contains("lane.drive"), "{instruction}");
    let _ = std::fs::remove_dir_all(checkout);
}

/// Cites the check Ferryx ran from the cron goal's verifier.
#[cfg(unix)]
const CRON_CONVERGED: &str =
    r#"{"requirements":[{"req_id":"r1","met":true,"evidence_refs":["sig:req:r1"]}]}"#;

/// A `ferryx-cli` stand-in in its own directory: `hub cron run-now ... --json` answers the
/// receipt of a successful run, as the hub does after running the job.
#[cfg(unix)]
fn ferryx_cli_stand_in() -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("fx-behaviour-cli-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let cli = dir.join("ferryx-cli");
    std::fs::write(
        &cli,
        "#!/bin/sh\necho '{\"runId\":\"v1\",\"status\":\"succeeded\"}'\n",
    )
    .unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

/// Intended behaviour (plan todo 14, completed by its follow-up fix): the worker edits the job's
/// script in the live checkout, the run settles, the verifier's run-now succeeds, and the goal
/// completes with one result report. The edit stays uncommitted in that checkout, which is
/// where the job runs; a later scheduled clean run does not turn the fix into a recovery.
#[cfg(unix)]
#[tokio::test]
async fn s09_a_cron_goal_whose_verifier_passes_completes_with_one_report() {
    use super::completion::{
        epoch, git, idle_control, judge, reports_of, worker_reports, ScriptedModel,
        ASSESS_COMPLETE, EPOCH, PANE, REPORT_ROWS,
    };
    use std::sync::Arc;

    use ferryx_hub::agent_control::{FixedLauncher, LOCAL_HOST_ID};
    use ferryx_hub::cron_remediate::tests::{clean_run, goal_hub, job_checkout, quiet_hub};
    use ferryx_hub::supervisor::completion::{CompletionDriver, CompletionHandler};
    use ferryx_hub::supervisor::dispatcher::Dispatcher;
    use ferryx_hub::supervisor::receipts::{record_pty_settle, PtySettle};
    use ferryx_hub::supervisor::wakes::WakeScheduler;

    // The job's live checkout: a real repository whose committed script fails.
    let checkout = job_checkout(false);
    let cwd = checkout.join("jobs");
    git(&checkout, &["init", "-q"]);
    std::fs::write(cwd.join("run.sh"), "exit 1\n").unwrap();
    git(&checkout, &["add", "jobs/run.sh"]);
    git(&checkout, &["commit", "-q", "-m", "nightly job"]);
    let (pool, id) = goal_hub(&checkout, &cwd, "nightly-report").await;
    quiet_hub(&pool, &checkout)
        .on_problem(id, "meta")
        .await
        .unwrap();
    let (goal_id, _, state, _) = the_goal(&pool).await;
    assert_eq!(state, "ready");

    let control = idle_control();
    Dispatcher::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        control.clone(),
        Arc::new(FixedLauncher::new(PANE)),
        LOCAL_HOST_ID,
    )
    .drain()
    .await;
    // The worker fixes the script where the job runs, then its run settles.
    std::fs::write(cwd.join("run.sh"), "exit 0\n").unwrap();
    worker_reports(&pool, LOCAL_HOST_ID, PANE, &REPORT_ROWS.join("\n")).await;
    let settled = record_pty_settle(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        LOCAL_HOST_ID,
        PANE,
        EPOCH,
        1_000,
    )
    .await
    .unwrap();
    assert!(matches!(settled, PtySettle::Settled(_)), "{settled:?}");

    // The hub records the verifier's run-now as the job's run started by this goal's verifier;
    // the stand-in below only answers its receipt.
    clean_run(
        &pool,
        "nightly-report",
        "v1",
        &format!(
            "{}{goal_id}",
            ferryx_hub::schedule::STARTED_BY_VERIFIER_PREFIX
        ),
    )
    .await;

    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CRON_CONVERGED]);
    let driver = CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(&pool, model),
        control,
        LOCAL_HOST_ID,
    );
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        Arc::new(CompletionHandler::new(pool.clone(), driver)),
    );
    let cli = ferryx_cli_stand_in();
    ferryx_hub::child_env::TEST_BIN_DIR
        .scope(cli.clone(), scheduler.tick(epoch()))
        .await
        .unwrap();
    // The converged grading is a done claim; the settlement closes it on the job's verified run.
    let settled = ferryx_hub::child_env::TEST_BIN_DIR
        .scope(cli.clone(), super::completion::close_claims(&pool))
        .await;
    assert!(
        settled.iter().all(|settlement| settlement.passed()),
        "{settled:?}"
    );
    let goal = ferryx_hub::supervisor::goal_of(&pool, &goal_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        goal.run_state,
        RunState::Completed,
        "{:?}",
        goal.state_detail
    );
    let reports = reports_of(&pool, &goal_id).await;
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(
        reports[0].starts_with("완료: Fix cron nightly"),
        "{reports:?}"
    );

    // The job's next scheduled clean run neither reopens nor cancels the completed goal.
    clean_run(
        &pool,
        "nightly-report",
        "s1",
        ferryx_hub::schedule::STARTED_BY_SCHEDULED,
    )
    .await;
    ferryx_hub::cron_remediate::follow_goals(&pool)
        .await
        .unwrap();
    let goal = ferryx_hub::supervisor::goal_of(&pool, &goal_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        goal.run_state,
        RunState::Completed,
        "{:?}",
        goal.state_detail
    );
    let status: String = sqlx::query_scalar("SELECT status FROM cron_problems WHERE id = ?")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "fixed");
    assert_eq!(reports_of(&pool, &goal_id).await, reports, "reported once");
    let _ = std::fs::remove_dir_all(cli);
    let _ = std::fs::remove_dir_all(checkout);
}

#[tokio::test]
async fn s10_a_cron_job_that_recovers_on_its_own_cancels_its_goal_silently() {
    use ferryx_hub::cron_remediate::tests::{clean_run, goal_hub, job_checkout, quiet_hub};
    let checkout = job_checkout(true);
    let cwd = checkout.join("jobs");
    let (pool, id) = goal_hub(&checkout, &cwd, "nightly-report").await;
    quiet_hub(&pool, &checkout)
        .on_problem(id, "meta")
        .await
        .unwrap();
    let posted = count(&pool, "SELECT COUNT(*) FROM chat_outbox").await;
    clean_run(
        &pool,
        "nightly-report",
        "s1",
        ferryx_hub::schedule::STARTED_BY_SCHEDULED,
    )
    .await;
    let (_, _, state, detail) = the_goal(&pool).await;
    assert_eq!(state, "cancelled");
    assert!(
        detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with(ferryx_hub::cron_remediate::CRON_RECOVERED)),
        "{detail:?}"
    );
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM chat_outbox").await,
        posted,
        "no message"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM supervisor_app_transcript WHERE request_id LIKE 'goal-report:%'"
        )
        .await,
        0,
        "no goal report"
    );
    let _ = std::fs::remove_dir_all(checkout);
}

#[cfg(feature = "hub-slack")]
mod slack {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use serde_json::Value;

    use super::*;
    use ferryx_hub::chat::owner_turn::{Conversation, TEST_CONVERSATION};
    use ferryx_hub::chat::slack::with_test_api;
    use ferryx_hub::chat::slack_supervisor::route;
    use ferryx_hub::chat::slack_turn::{admit, handle, known_thread, AllowBots, SlackTurnConfig};
    use ferryx_hub::chat::slack_web::mock::{serve_scripted, Calls};
    use ferryx_hub::chat::work_tools::ChatWorkTools;
    use ferryx_hub::supervisor::admission::SUPERVISOR_GOAL_LIVE;
    use ferryx_hub::supervisor::scope::ConversationScope;
    use ferryx_hub::supervisor::work_call::{
        WorkToolCall, WorkToolHandler, WorkToolRequest, WorkerPreference,
    };
    use ferryx_hub::supervisor::{bind_project_host, create_project, ensure_identity};

    pub(super) fn config() -> SlackTurnConfig {
        SlackTurnConfig {
            owner: Some("UOWNER".into()),
            allowed_users: vec!["UOWNER".into()],
            free_channels: Vec::new(),
            allowed_channels: Vec::new(),
            ignored_channels: Vec::new(),
            thread_require_mention: false,
            auto_thread: true,
            allow_bots: AllowBots::None,
            allow_all_users: false,
        }
    }

    /// A Slack installation: the owner `slack:T1:UOWNER` with one project on one host.
    pub(super) async fn slack_pool() -> SqlitePool {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let identity = ensure_identity(&pool, "slack:T1:UOWNER").await.unwrap();
        let project = create_project(
            &pool,
            &identity.supervisor_id,
            "ferryx",
            "github.com/example/ferryx",
        )
        .await
        .unwrap();
        bind_project_host(
            &pool,
            &project.project_id,
            "host-a",
            "/home/owner/code/ferryx/.git",
        )
        .await
        .unwrap();
        pool
    }

    pub(super) fn direct(channel: &str, ts: &str, text: &str) -> Value {
        json!({"team_id": "T1", "authorizations": [{"user_id": "UBOT"}], "event": {
            "type": "message", "channel_type": "im", "team": "T1", "user": "UOWNER",
            "channel": channel, "ts": ts, "text": text}})
    }

    fn mention(channel: &str, ts: &str, text: &str) -> Value {
        json!({"team_id": "T1", "authorizations": [{"user_id": "UBOT"}], "event": {
            "type": "app_mention", "team": "T1", "user": "UOWNER",
            "channel": channel, "ts": ts, "text": format!("<@UBOT> {text}")}})
    }

    fn in_thread(channel: &str, ts: &str, root: &str, text: &str) -> Value {
        json!({"team_id": "T1", "authorizations": [{"user_id": "UBOT"}], "event": {
            "type": "message", "team": "T1", "user": "UOWNER", "channel": channel,
            "ts": ts, "thread_ts": root, "text": text}})
    }

    pub(super) fn posted(calls: &Calls) -> Vec<Value> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method == "chat.postMessage")
            .map(|(_, body)| body.clone())
            .collect()
    }

    /// A conversation that follows the reply rules the way the engine is told to: it submits
    /// the owner's work, and when the thread's goal still runs (`SUPERVISOR_GOAL_LIVE`) it
    /// sends the message to that goal as `correct`.
    struct FollowsUp {
        tools: ChatWorkTools,
        turns: AtomicUsize,
        /// The one requirement of the work it submits.
        requirement: &'static str,
        /// Its first turn dies before it does anything.
        first_turn_fails: bool,
    }

    #[async_trait]
    impl Conversation for FollowsUp {
        async fn converse(
            &self,
            scope: &ConversationScope,
            turn: u64,
            message: &str,
        ) -> Result<String, String> {
            let n = self.turns.fetch_add(1, Ordering::SeqCst);
            if n == 0 && self.first_turn_fails {
                return Err("ENGINE_CLOSED".into());
            }
            let request = |call: WorkToolCall| WorkToolRequest {
                engine_corrects: true,
                request_id: format!("req-{n}"),
                scope: scope.clone(),
                turn: Some(turn),
                call,
            };
            let submit = WorkToolCall::Submit {
                title: "Write result.txt".into(),
                requirements: vec![self.requirement.into()],
                worker: WorkerPreference::Any,
                project: None,
                cwd: None,
                checks: Vec::new(),
            };
            match self.tools.handle(request(submit)).await {
                Ok(_) => Ok("On it.".into()),
                Err(refused) if refused.code == SUPERVISOR_GOAL_LIVE => {
                    let goal_id = refused
                        .message
                        .strip_prefix("goal ")
                        .and_then(|rest| rest.split_whitespace().next())
                        .ok_or_else(|| refused.message.clone())?
                        .to_owned();
                    let correct = WorkToolCall::Correct {
                        goal_id,
                        text: message.to_owned(),
                    };
                    self.tools
                        .handle(request(correct))
                        .await
                        .map_err(|refused| refused.message)?;
                    Ok("Passed it on.".into())
                }
                Err(refused) => Err(refused.message),
            }
        }

        fn runtime(&self) -> Arc<ferryx_hub::supervisor::SupervisorRuntime> {
            ferryx_hub::supervisor::SupervisorRuntime::of_test_thread()
        }
    }

    #[tokio::test]
    async fn s11_a_follow_up_in_a_bound_thread_corrects_the_running_goal() {
        let pool = slack_pool().await;
        let config = config();
        let engine = Arc::new(FollowsUp {
            tools: ChatWorkTools::new(
                pool.clone(),
                ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            ),
            turns: AtomicUsize::new(0),
            requirement: "result.txt contains READY | check: command [\"cargo\",\"test\"]",
            first_turn_fails: false,
        });
        let conversation: Arc<dyn Conversation> = engine.clone();
        let root = mention(
            "CBHV11",
            "8011.000001",
            "Create result.txt containing READY. Run the verifier.",
        );
        let follow = in_thread(
            "CBHV11",
            "8011.000002",
            "8011.000001",
            "and make it say DONE instead",
        );
        let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
        let (first, second) = with_test_api(base, "xoxb-test".into(), async {
            TEST_CONVERSATION
                .scope(conversation, async {
                    let first = admit(&config, &root, "UBOT", false).expect("owner mention");
                    let first_route = route(&pool, &first).await.expect("owner-led thread");
                    assert!(handle(&config, &pool, first).await);
                    let known = known_thread(&pool, &follow).await;
                    let second = admit(&config, &follow, "UBOT", known).expect("thread reply");
                    let second_route = route(&pool, &second).await.expect("bound thread");
                    assert!(handle(&config, &pool, second).await);
                    (first_route, second_route)
                })
                .await
        })
        .await;
        assert!(first.channel_binding_id.is_some());
        assert_eq!(
            first.channel_binding_id, second.channel_binding_id,
            "one bound thread"
        );
        assert_eq!(engine.turns.load(Ordering::SeqCst), 2);
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM supervisor_goals").await,
            1,
            "no second goal"
        );
        assert_eq!(
            count(&pool, "SELECT revision FROM supervisor_goals").await,
            2,
            "the follow-up corrected it"
        );
        let replies = posted(&calls);
        assert_eq!(replies.len(), 2, "{replies:?}");
        assert!(
            replies
                .iter()
                .all(|reply| reply["thread_ts"] == "8011.000001"),
            "{replies:?}"
        );
    }

    /// The whole way of one owner message: its first turn dies, so he is told and the request
    /// stays open; the turn runs again, hands the work to a worker and answers; the worker's
    /// result is checked; and the finished goal is reported in the thread he wrote in.
    #[tokio::test]
    async fn s21_an_owner_message_ends_in_a_report_though_its_first_turn_died() {
        use super::super::completion::{
            close_claims, completion_scheduler, dispatcher, epoch, idle_control, settle,
            use_clean_repo, ScriptedModel, ASSESS_COMPLETE, CONVERGED, PANE,
        };
        use ferryx_hub::supervisor::obligations::{take_due, Resume};

        async fn open(pool: &SqlitePool) -> Vec<(String, Option<String>)> {
            sqlx::query_as(
                "SELECT turn_status, last_error FROM owner_answer_obligations
                  WHERE answered_at IS NULL",
            )
            .fetch_all(pool)
            .await
            .unwrap()
        }

        let pool = slack_pool().await;
        let config = config();
        let engine = Arc::new(FollowsUp {
            tools: ChatWorkTools::new(
                pool.clone(),
                ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            ),
            turns: AtomicUsize::new(0),
            requirement: r#"result.txt contains READY | check: command ["sh","verify.sh"]"#,
            first_turn_fails: true,
        });
        let conversation: Arc<dyn Conversation> = engine.clone();
        let message = mention(
            "CBHV21",
            "8021.000001",
            "Create result.txt containing READY. Run the verifier.",
        );
        let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
        with_test_api(base, "xoxb-test".into(), async {
            TEST_CONVERSATION
                .scope(conversation, async {
                    let admitted = admit(&config, &message, "UBOT", false).expect("owner mention");
                    assert!(handle(&config, &pool, admitted).await);
                    assert_eq!(open(&pool).await.len(), 1, "a failure is not an answer");
                    let bot = ferryx_hub::running_bot::BotScope::open(Default::default(), None);
                    let due = bot
                        .scope(async {
                            ferryx_hub::chat::slack_turn::install(config.clone());
                            take_due(&pool, Utc::now() + Duration::minutes(2)).await
                        })
                        .await
                        .unwrap()
                        .pop()
                        .expect("the turn runs again");
                    let Resume::Slack(admitted) = due.resume.clone() else {
                        panic!("a Slack request");
                    };
                    let admitted = serde_json::from_value(admitted).unwrap();
                    ferryx_hub::chat::slack_turn::run_admitted_turn(&config, &pool, admitted).await;
                    assert_eq!(open(&pool).await, [], "answered");
                })
                .await;

            let (goal, lane): (String, String) =
                sqlx::query_as("SELECT goal_id, lane_key FROM supervisor_goals")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            let control = idle_control();
            dispatcher(&pool, control.clone(), PANE).drain().await;
            let _repo = use_clean_repo(&pool, &lane, "READY").await;
            settle(&pool, PANE, 1_000).await;
            let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
            completion_scheduler(&pool, model, control)
                .tick(epoch())
                .await
                .unwrap();
            let settled = close_claims(&pool).await;
            assert!(
                settled.iter().all(|settlement| settlement.passed()),
                "{settled:?}"
            );
            let goal = ferryx_hub::supervisor::goal_of(&pool, &goal)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(goal.run_state, RunState::Completed, "{goal:?}");
            ferryx_hub::chat::reply::flush_pending(&pool).await.unwrap();
        })
        .await;
        assert_eq!(engine.turns.load(Ordering::SeqCst), 2);
        let posts = posted(&calls);
        assert!(
            posts.iter().all(|post| post["thread_ts"] == "8021.000001"),
            "{posts:?}"
        );
        let texts: Vec<&str> = posts
            .iter()
            .map(|post| post["text"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(texts.len(), 3, "failure, answer, report: {texts:?}");
        assert!(texts[1].contains("On it."), "{texts:?}");
        assert!(texts[2].contains("Write result.txt"), "{texts:?}");
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM chat_outbox WHERE delivered_at IS NULL"
            )
            .await,
            0
        );
    }

    #[tokio::test]
    async fn s19_three_undeliverable_notices_in_a_minute_are_one_row() {
        use ferryx_hub::chat::session::SessionKey;
        use ferryx_hub::chat::slack_turn::{notify_ack_failure, AckNotice, SessionTurn};
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let turn = |ts: &str| SessionTurn {
            key: SessionKey::new("slack", None::<String>, "DBHV19", None::<String>, "UOWNER"),
            reply_channel: Some("DBHV19".into()),
            reply_thread: None,
            status_ts: Some(ts.into()),
            text: "deploy it".into(),
        };
        let never_acknowledged =
            || -> ferryx_hub::Result<ferryx_hub::chat::turn_outcome::TurnOutcome> {
                Err(ferryx_hub::HubError::message(
                    ferryx_hub::chat::turn_outcome::TURN_START_ACK_TIMEOUT,
                ))
            };
        assert!(matches!(
            notify_ack_failure(&pool, &turn("1.0"), &never_acknowledged()).await,
            Some(AckNotice::Queued(_))
        ));
        for ts in ["2.0", "3.0"] {
            assert_eq!(
                notify_ack_failure(&pool, &turn(ts), &never_acknowledged()).await,
                Some(AckNotice::Duplicate)
            );
        }
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM chat_outbox").await, 1);
    }
}

/// An app request run again is answered under its own request id, and the stored reply is
/// announced to the open views.
#[tokio::test]
async fn an_app_request_run_again_is_answered_and_announced() {
    use ferryx_hub::supervisor::changes::Change;
    use ferryx_hub::supervisor::core_agent;
    use ferryx_hub::supervisor::transcript::{by_request, resume, ConverseInput};
    use ferryx_hub::supervisor::ChannelProvider;
    let pool = owner_pool().await;
    let (core, host, _data) = fake_core_host::core(&pool).await;
    let mut changes = core.runtime().changes().subscribe();
    let bot = ferryx_hub::running_bot::BotScope::open(Default::default(), None);
    bot.scope_sync(|| core_agent::install(core));
    let input = ConverseInput {
        text: "how is it going?".into(),
        mentions: Vec::new(),
        request_id: "app-again-1".into(),
        question_id: None,
    };
    bot.scope(resume(&pool, ChannelProvider::DESKTOP.as_str(), &input))
        .await;
    let reply = by_request(&pool, "reply:app-again-1")
        .await
        .unwrap()
        .expect("the request was answered");
    assert!(reply.text.starts_with("answer: "), "{}", reply.text);
    assert_eq!(host.messages().len(), 1);
    let last = std::iter::from_fn(|| changes.try_recv().ok()).last();
    assert_eq!(last, Some(Change::Converse("app-again-1".into())));
}

/// The app conversation takes the owner's direct commands without the engine, so a stopped
/// supervisor can be started again from the app.
#[tokio::test]
async fn a_direct_command_in_the_app_works_while_everything_is_stopped() {
    use ferryx_hub::supervisor::core_agent;
    use ferryx_hub::supervisor::owner_commands::is_stopped;
    use ferryx_hub::supervisor::transcript::{by_request, resume, ConverseInput};
    use ferryx_hub::supervisor::ChannelProvider;
    let pool = owner_pool().await;
    let (core, host, _data) = fake_core_host::core(&pool).await;
    let bot = ferryx_hub::running_bot::BotScope::open(Default::default(), None);
    bot.scope_sync(|| core_agent::install(core));
    for (id, text, stopped) in [
        ("app-stop", "stop everything", true),
        ("app-resume", "resume", false),
    ] {
        let input = ConverseInput {
            text: text.into(),
            mentions: Vec::new(),
            request_id: id.into(),
            question_id: None,
        };
        bot.scope(resume(&pool, ChannelProvider::DESKTOP.as_str(), &input))
            .await;
        assert_eq!(is_stopped(&pool).await.unwrap(), stopped, "{text}");
        assert!(by_request(&pool, &format!("reply:{id}"))
            .await
            .unwrap()
            .is_some());
    }
    assert!(host.messages().is_empty(), "no command reached the core");
}

#[tokio::test]
async fn s12_no_reply_posts_nothing_on_slack_app_and_telegram() {
    use ferryx_hub::supervisor::transcript::{
        converse, page, Converse, ConverseInput, CoreAppTurn, Flights,
    };
    use ferryx_hub::supervisor::ChannelProvider;
    // The scripted core answers NO_REPLY to a message that needs no answer.
    // The app conversation stores the owner's message and no reply.
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let flights = Flights::default();
    let now = || 7_i64;
    let changed = || {};
    let input = ConverseInput {
        text: "SAY_NOTHING, thanks".into(),
        mentions: Vec::new(),
        request_id: "app-silent-1".into(),
        question_id: None,
    };
    let (core, _, _data) = fake_core_host::core(&pool).await;
    let app_turn = CoreAppTurn {
        core,
        pool: pool.clone(),
        input: input.clone(),
    };
    let done = converse(
        &Converse {
            pool: &pool,
            engine: &app_turn,
            adapter: ChannelProvider::DESKTOP,
            rules: None,
            flights: &flights,
            now: &now,
            changed: &changed,
            learning: None,
        },
        &input,
    )
    .await
    .unwrap();
    assert_eq!(done["silent"], true, "{done}");
    assert!(done["reply"].is_null(), "{done}");
    let messages = page(&pool, 0, 10).await.unwrap()["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(messages.len(), 1, "only the owner's row: {messages:?}");

    #[cfg(feature = "hub-slack")]
    {
        use std::sync::Arc;

        use ferryx_hub::chat::owner_turn::{Conversation, TEST_CONVERSATION};
        use ferryx_hub::chat::slack::with_test_api;
        use ferryx_hub::chat::slack_turn::{admit, handle};
        use ferryx_hub::chat::slack_web::mock::serve_scripted;
        let pool = slack::slack_pool().await;
        let config = slack::config();
        let (core, _, _data) = fake_core_host::core(&pool).await;
        let conversation: Arc<dyn Conversation> = core;
        let admitted = admit(
            &config,
            &slack::direct("DBHV12", "8012.000001", "SAY_NOTHING, thanks"),
            "UBOT",
            false,
        )
        .expect("the owner DM is admitted");
        let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
        let handled = with_test_api(base, "xoxb-test".into(), async {
            TEST_CONVERSATION
                .scope(conversation, handle(&config, &pool, admitted))
                .await
        })
        .await;
        assert!(handled, "the supervisor owned the message");
        assert!(
            slack::posted(&calls).is_empty(),
            "{:?}",
            slack::posted(&calls)
        );
    }

    #[cfg(feature = "hub-telegram")]
    {
        use std::sync::Arc;

        use ferryx_hub::chat::owner_turn::Engine;
        use ferryx_hub::chat::telegram::stub_tests::{
            calls_of, parsed, private, serve_stub, OWNER_ID, TOKEN,
        };
        use ferryx_hub::chat::telegram::{with_test_api, Handled, Telegram};
        let pool = owner_pool().await;
        let (base, calls) = serve_stub(Vec::new()).await;
        let (core, _, _data) = fake_core_host::core(&pool).await;
        let telegram = Telegram::new(
            pool.clone(),
            Arc::new(ferryx_hub::agent_control::RecordingControl::default()),
            &OWNER_ID.to_string(),
            Engine::Fixed(core),
        );
        let handled = with_test_api(base, TOKEN.into(), async {
            let message = parsed(&private(1, OWNER_ID, 5, "SAY_NOTHING, thanks"));
            telegram.handle_update(message).await.unwrap()
        })
        .await;
        assert_eq!(handled, Handled::Silent);
        assert!(calls_of(&calls, "sendMessage").is_empty());
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM chat_outbox").await, 0);
    }
}

#[tokio::test]
async fn s13_a_blocked_worker_waits_for_the_owner_with_one_question() {
    use super::completion::{
        admit, completion_scheduler, dispatcher, epoch, goal_state, idle_control, owner_pool,
        reports_of, settle_quietly, use_clean_repo, worker_asks, ScriptedModel, ASSESS_COMPLETE,
        CONVERGED, PANE,
    };
    use ferryx_hub::supervisor::completion::WORKER_BLOCKED;
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-blocked", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    // The worker asks through the typed lane_ask tool; screen text never asks.
    worker_asks(&pool, &lane, "Which staging token should the verifier use?").await;
    settle_quietly(&pool, PANE, 1_000).await;
    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    let scheduler = completion_scheduler(&pool, model.clone(), control);
    scheduler.tick(epoch()).await.unwrap();
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::AwaitingOwner, "{detail}");
    assert!(detail.starts_with(WORKER_BLOCKED), "{detail}");
    assert!(model.prompts().is_empty(), "a blocked run is never graded");
    let reports = reports_of(&pool, &goal).await;
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(
        reports[0].contains("Which staging token should the verifier use?"),
        "{reports:?}"
    );
    // A retried wake asks nothing again.
    scheduler
        .tick(epoch() + Duration::minutes(5))
        .await
        .unwrap();
    assert_eq!(reports_of(&pool, &goal).await, reports);
}

#[tokio::test]
async fn s14_the_worker_instruction_carries_the_contract() {
    use super::completion::{admit, dispatcher, idle_control, owner_pool, sends_text, PANE};
    use ferryx_hub::supervisor::admission::WORKER_CONTRACT;
    let pool = owner_pool().await;
    admit(&pool, "m-contract", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let sent = sends_text(&control);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].matches(WORKER_CONTRACT).count(), 1, "{}", sent[0]);
}

/// The engine is the only lane-event loop: a queued event is one system turn there, on a
/// fresh hub and on one with legacy history alike.
#[tokio::test]
async fn s15_a_lane_event_runs_once_in_the_engine() {
    let pool = owner_pool().await;
    queue_event(&pool, &dm(), "action_loop", "nightly build failed twice").await;
    let (core, host, _data) = ferryx_hub::supervisor::fake_core_host::core(&pool).await;
    let turns = SystemTurns::new(pool.clone(), core, dm());
    assert_eq!(turns.tick(Utc::now()).await.unwrap(), 1);
    assert_eq!(
        turns.tick(Utc::now()).await.unwrap(),
        0,
        "a delivered event is not taken twice"
    );
    timeout(DEADLINE, turns.settled())
        .await
        .expect("the lane event turn settles");
    let prompts = host.messages();
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert!(
        prompts[0].contains("[LANE_EVENT]") && prompts[0].contains("action_loop"),
        "{prompts:?}"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM lane_events WHERE delivered_at IS NULL"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn s16_on_an_upgraded_hub_lane_events_still_run_in_the_engine() {
    let pool = owner_pool().await;
    ferryx_hub::supervisor::cutover::note_import(&pool)
        .await
        .unwrap();
    queue_event(&pool, &dm(), "action_loop", "nightly build failed twice").await;
    let (core, host, _data) = ferryx_hub::supervisor::fake_core_host::core(&pool).await;
    let turns = SystemTurns::new(pool.clone(), core, dm());
    assert_eq!(
        turns.tick(Utc::now()).await.unwrap(),
        1,
        "no legacy loop takes the event"
    );
    timeout(DEADLINE, turns.settled())
        .await
        .expect("the lane event turn settles");
    assert_eq!(host.messages().len(), 1);
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM lane_events WHERE delivered_at IS NULL"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn s17_a_system_submit_with_push_waits_for_the_owner() {
    use ferryx_hub::supervisor::admission::{OperationClass, SubmitOutcome, SubmitWork};
    let pool = owner_pool().await;
    let work = SubmitWork {
        project_id: None,
        host_id: None,
        kind: None,
        title: "Ship the fix".into(),
        instruction: "Fix the build and push it.".into(),
        requirements: vec![ferryx_hub::supervisor::app_work::requirement_spec(
            0,
            "the build passes on main",
            &ferryx_hub::lanes::signals::DoneSignal::command(vec!["cargo".into(), "build".into()]),
        )],
        cwd: None,
        operations: vec![OperationClass::Edit, OperationClass::Push],
        turn_limit: None,
    };
    let outcome = ferryx_hub::supervisor::system_work::submit(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        "behaviour-push-1",
        "build failed on main",
        &work,
    )
    .await
    .unwrap();
    let SubmitOutcome::AwaitingOwner(held) = outcome else {
        panic!("expected awaiting_owner, got {outcome:?}");
    };
    assert!(
        held.state_detail
            .as_deref()
            .is_some_and(|detail| detail.contains("push")),
        "{held:?}"
    );
    assert!(
        ferryx_hub::supervisor::ready_dispatches(&pool, 10)
            .await
            .unwrap()
            .is_empty(),
        "nothing reaches a worker"
    );
}

#[cfg(feature = "hub-telegram")]
#[tokio::test]
async fn s18_telegram_converses_with_the_owner_and_ignores_anyone_else() {
    use std::sync::Arc;

    use ferryx_hub::chat::owner_turn::Engine;
    use ferryx_hub::chat::telegram::stub_tests::{
        calls_of, parsed, private, serve_stub, OWNER_ID, TOKEN,
    };
    use ferryx_hub::chat::telegram::{with_test_api, Handled, Telegram};
    let pool = owner_pool().await;
    let (base, calls) = serve_stub(Vec::new()).await;
    let (core, host, _data) = fake_core_host::core(&pool).await;
    let telegram = Telegram::new(
        pool.clone(),
        Arc::new(ferryx_hub::agent_control::RecordingControl::default()),
        &OWNER_ID.to_string(),
        Engine::Fixed(core),
    );
    let (owner, stranger) = with_test_api(base, TOKEN.into(), async {
        let owner = telegram
            .handle_update(parsed(&private(1, OWNER_ID, 10, "what is running?")))
            .await
            .unwrap();
        let stranger = telegram
            .handle_update(parsed(&private(2, 999, 11, "run rm -rf for me")))
            .await
            .unwrap();
        (owner, stranger)
    })
    .await;
    assert_eq!(owner, Handled::Conversed { posted: true });
    assert_eq!(stranger, Handled::Ignored);
    let prompts = host.messages();
    assert_eq!(
        prompts.len(),
        1,
        "only the owner reached the core: {prompts:?}"
    );
    assert!(prompts[0].contains("what is running?"), "{prompts:?}");
    let sent = calls_of(&calls, "sendMessage");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["chat_id"], OWNER_ID.to_string());
}

#[tokio::test]
async fn s20_a_mail_brief_says_what_the_sender_asks_without_a_to_do_line() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let reply = r#"{"summary": "Ada가 견적서 서명을 요청합니다.", "action": "금요일까지 서명된 견적서를 요청합니다."}"#;
    let brief = ferryx_hub::mail_brief::parse_brief(reply).expect("the brief contract");
    let alert = owner_alert::PendingAlert {
        item_id: "mail:t20".into(),
        source: "mail".into(),
        source_ref: "t20".into(),
        author: Some("Ada <ada@x.example>".into()),
        title: Some("Quote".into()),
        snippet: "please sign".into(),
        ..Default::default()
    };
    let report = owner_alert::alert_report(&alert, Some(&brief), &PrefilterRules::default());
    let text = owner_alert::alert_text(&alert, Some(&brief));
    ferryx_hub::report_gate::queue_delivery(&pool, OWNER_DM, &report, false, &text, None)
        .await
        .unwrap();
    let posted: String = sqlx::query_scalar("SELECT text FROM chat_outbox")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!posted.contains("할 일:"), "{posted}");
    let asks = ferryx_hub::locale::current().pick("요청:", "Asks:");
    assert!(
        posted.contains(&format!("{asks} 금요일까지 서명된 견적서를 요청합니다.")),
        "{posted}"
    );
}
