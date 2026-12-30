//! Behavioral tests for the owner answer obligations: the 60s holding line of a message queued
//! behind a running turn, the app transcript line, a restart re-arming pending rows, and the
//! delivery outcomes that close (or must not close) an obligation.
#[cfg(feature = "hub-slack")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;

use super::*;

#[derive(Default)]
struct Recorder {
    count: AtomicUsize,
    last_text: std::sync::Mutex<Option<String>>,
    waits: AtomicUsize,
    last_wait: std::sync::Mutex<Option<Duration>>,
    waiting: tokio::sync::Notify,
    release: tokio::sync::Notify,
    holding: tokio::sync::Notify,
    inner: Option<AppTranscriptNotifier>,
}

#[async_trait]
impl ObligationNotifier for Recorder {
    async fn send_holding(&self, ob: &Obligation, text: &str) -> crate::error::Result<bool> {
        let res = match &self.inner {
            Some(inner) => inner.send_holding(ob, text).await,
            None => Ok(true),
        };
        self.count.fetch_add(1, Ordering::SeqCst);
        *self.last_text.lock().unwrap() = Some(text.to_owned());
        self.holding.notify_one();
        res
    }

    async fn wait_for(&self, duration: Duration) {
        *self.last_wait.lock().unwrap() = Some(duration);
        self.waits.fetch_add(1, Ordering::SeqCst);
        self.waiting.notify_one();
        self.release.notified().await;
    }
}

impl Recorder {
    /// Blocks until `n` timers are parked in `wait_for`, checks the 60s schedule, then lets
    /// them all wake.
    async fn release_after_waits(&self, n: usize) {
        while self.waits.load(Ordering::SeqCst) < n {
            self.waiting.notified().await;
        }
        let wait = self.last_wait.lock().unwrap().expect("a scheduled wait");
        assert!(
            wait > Duration::from_secs(50) && wait <= Duration::from_secs(61),
            "scheduled wait {wait:?}"
        );
        self.release.notify_waiters();
    }
}

/// An in-memory pool whose acquire timeout cannot trip under load.
async fn memory_pool_long_timeout() -> SqlitePool {
    let options = <SqliteConnectOptions as std::str::FromStr>::from_str("sqlite::memory:")
        .unwrap()
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .acquire_timeout(Duration::from_secs(3600))
        .connect_with(options)
        .await
        .unwrap();
    crate::storage::migrate(&pool).await.unwrap();
    pool
}

async fn setup() -> (SqlitePool, i64) {
    let pool = memory_pool_long_timeout().await;
    let id = open_obligation(&pool, "slack", "C1", "M1", Some("C1"), Some("T1"))
        .await
        .unwrap();
    (pool, id)
}

#[tokio::test]
async fn an_unanswered_owner_message_gets_a_holding_line_at_60s() {
    let (pool, id) = setup().await;
    let recorder = Arc::new(Recorder::default());
    let mut task = tokio::spawn(run_obligation_timer(pool.clone(), id, recorder.clone()));
    recorder.release_after_waits(1).await;
    tokio::select! {
        () = recorder.holding.notified() => {}
        res = &mut task => panic!("obligation timer exited before sending holding line: {res:?}"),
    }
    assert_eq!(recorder.count.load(Ordering::SeqCst), 1);
    task.abort();
}

struct Refusing;

#[async_trait]
impl crate::chat::router::Outbound for Refusing {
    async fn send(
        &self,
        _session: &crate::chat::session::SessionKey,
        _text: &str,
    ) -> crate::error::Result<()> {
        Err(crate::error::HubError::message("ratelimited"))
    }
}

/// A refused holding line is never sent later, when the answer may already be in the thread, and
/// it does not end the request's timer.
#[tokio::test]
async fn a_refused_holding_line_is_dropped_and_the_next_slot_still_runs() {
    let (pool, id) = setup().await;
    let ob = load(&pool, id).await.unwrap().unwrap();
    let notifier = OwnerChatNotifier(pool.clone());
    let sent = crate::chat::reply::with_transport(
        Arc::new(Refusing),
        notifier.send_holding(&ob, "still thinking"),
    )
    .await
    .unwrap();
    assert!(sent);
    let rows: Vec<(bool, bool)> =
        sqlx::query_as("SELECT delivered_at IS NULL, cancelled_at IS NULL FROM chat_outbox")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(rows, [(true, false)], "one row, not posted and cancelled");
}

/// The regression the obligation exists for: a second owner message queued behind a turn that
/// still holds the session lock. Its holding line must fire on its own clock, because the turn
/// that would answer it has not even started.
#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn a_queued_message_behind_a_running_turn_still_gets_its_60s_line() {
    let pool = memory_pool_long_timeout().await;
    let key = "slack|C_OBL_QUEUED|T_OBL_QUEUED";
    let lock = crate::chat::owner_turn::session_lock(key);
    let holding_turn = lock.lock().await;
    // The queued message opens its obligation before it waits on the lock, exactly as
    // `try_handle` does.
    let id = open_obligation(&pool, "slack", "C1", "C1/900.2", Some("C1"), Some("T1"))
        .await
        .unwrap();
    let queued_ran = Arc::new(AtomicBool::new(false));
    let recorder = Arc::new(Recorder::default());
    let mut timer = tokio::spawn(run_obligation_timer(pool.clone(), id, recorder.clone()));
    let ran = Arc::clone(&queued_ran);
    let waiting_lock = Arc::clone(&lock);
    let waiting = tokio::spawn(async move {
        let _turn = waiting_lock.lock().await;
        ran.store(true, Ordering::SeqCst);
    });
    recorder.release_after_waits(1).await;
    tokio::select! {
        () = recorder.holding.notified() => {}
        res = &mut timer => panic!("obligation timer exited before sending holding line: {res:?}"),
    }
    assert_eq!(
        recorder.last_text.lock().unwrap().as_deref(),
        Some("메시지 받았어요. 앞의 대화를 마치는 대로 바로 답할게요."),
        "the queued message's own holding line"
    );
    assert!(
        !queued_ran.load(Ordering::SeqCst),
        "the holding line fired while the queued turn was still waiting for the lock"
    );
    drop(holding_turn);
    waiting.await.unwrap();
    timer.abort();
}

#[tokio::test]
async fn an_app_message_gets_its_60s_line_in_the_app_transcript() {
    let pool = memory_pool_long_timeout().await;
    let id = open_obligation(&pool, "desktop", "app", "req_app_1", None, None)
        .await
        .unwrap();
    let recorder = Arc::new(Recorder {
        inner: Some(AppTranscriptNotifier(pool.clone())),
        ..Default::default()
    });
    let mut task = tokio::spawn(run_obligation_timer(pool.clone(), id, recorder.clone()));
    recorder.release_after_waits(1).await;
    tokio::select! {
        () = recorder.holding.notified() => {}
        res = &mut task => panic!("obligation timer exited before sending holding line: {res:?}"),
    }
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT role, text FROM supervisor_app_transcript
         WHERE request_id LIKE 'holding:desktop:req_app_1:1:%'",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    let (role, text) = row.expect("a holding line in the app transcript");
    assert_eq!(role, "supervisor");
    assert_eq!(
        text,
        "메시지 받았어요. 앞의 대화를 마치는 대로 바로 답할게요."
    );
    task.abort();
}

#[tokio::test]
async fn pending_obligations_survive_a_hub_restart() {
    let (pool, _id) = setup().await;
    let recorder = Arc::new(Recorder::default());
    let timers = reconstruct_pending_obligations(&pool, recorder)
        .await
        .unwrap();
    assert_eq!(timers.len(), 1, "the open row is re-armed");
    // An answered row is not: the owner was already told.
    mark_answered(&pool, "slack", "M1").await.unwrap();
    let recorder = Arc::new(Recorder::default());
    assert_eq!(
        reconstruct_pending_obligations(&pool, recorder)
            .await
            .unwrap()
            .len(),
        0
    );
}

/// A stand-down aborts the task that owns the recovered timers; none may fire afterwards.
#[tokio::test]
async fn aborting_the_recovery_task_aborts_its_recovered_timers() {
    let (pool, _id) = setup().await;
    let recorder = Arc::new(Recorder::default());
    let mut timers = reconstruct_pending_obligations(&pool, recorder.clone())
        .await
        .unwrap();
    let serving = tokio::spawn(async move { while timers.join_next().await.is_some() {} });
    while recorder.waits.load(Ordering::SeqCst) < 1 {
        recorder.waiting.notified().await;
    }
    serving.abort();
    assert!(serving.await.unwrap_err().is_cancelled());
    recorder.release.notify_waiters();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(recorder.count.load(Ordering::SeqCst), 0);
}

/// Two overlapping timers for one obligation must claim the reminder slot once.
#[tokio::test]
async fn overlapping_timers_post_one_holding_line() {
    let (pool, id) = setup().await;
    let recorder = Arc::new(Recorder::default());
    let first = tokio::spawn(run_obligation_timer(pool.clone(), id, recorder.clone()));
    let second = tokio::spawn(run_obligation_timer(pool.clone(), id, recorder.clone()));
    recorder.release_after_waits(2).await;
    recorder.holding.notified().await;
    // The claim is atomic in SQL, so exactly one timer posts and the other's update matches no
    // row. Both are aborted here instead of awaited: the winner loops back and sleeps for its
    // next reminder line, so waiting for it to exit would only measure the clock.
    assert_eq!(recorder.count.load(Ordering::SeqCst), 1);
    let reminded: i64 =
        sqlx::query_scalar("SELECT reminded_count FROM owner_answer_obligations WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(reminded, 1);
    first.abort();
    second.abort();
}

/// A turn of request `source` that can run again. Tests share the process-wide list of running
/// requests, so each one names its own.
async fn resumable(pool: &SqlitePool, source: &str) -> OpenRequest {
    let resume = Resume::Telegram(serde_json::json!({
        "chat": "42",
        "message_id": 1,
        "text": "빌드 고쳐줘",
        "owner_authored": true,
        "files": [],
        "reply_to": null,
    }));
    open_owner_request(
        pool,
        &OwnerRequest {
            adapter: "slack",
            conversation_id: "C1",
            source_message_id: source,
            channel_id: Some("C1"),
            thread_id: Some("T1"),
            text: "빌드 고쳐줘",
            resume: Some(&resume),
        },
    )
    .await
    .unwrap();
    OpenRequest::hold(pool, "slack", source)
}

/// An explicit silence is the owner's answer: nothing is posted and health stays clean.
#[tokio::test]
async fn a_chosen_silence_answers_the_request() {
    use crate::supervisor::setup::{setup_status, CoreReading};

    let (pool, id) = setup().await;
    let request = OpenRequest::hold(&pool, "slack", "M1");
    assert!(request.settle(None, TurnEnd::Silence).await.is_none());
    let ob = load(&pool, id).await.unwrap().unwrap();
    assert!(ob.answered_at.is_some(), "the silence answered the owner");
    assert_eq!(ob.delivery_state, "delivered");
    let status = setup_status(&pool, CoreReading::default()).await.unwrap();
    assert!(status.supervisor_healthy);
}

/// A turn cut off by a crash runs again; one still running in this process does not. A row that
/// cannot be read does not hold back the others.
#[tokio::test]
async fn a_cut_off_turn_runs_again_once_nothing_runs_it() {
    let pool = memory_pool_long_timeout().await;
    let request = resumable(&pool, "cut-off").await;
    request.started().await;
    let broken = open_obligation(&pool, "slack", "C1", "M0", Some("C1"), None)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE owner_answer_obligations SET id = 0, resume_json = '{}', retry_at = admitted_at
          WHERE id = ?",
    )
    .bind(broken)
    .execute(&pool)
    .await
    .unwrap();
    let now = Utc::now();
    assert!(
        take_due(&pool, now).await.unwrap().is_empty(),
        "this process still runs it"
    );
    drop(request);
    let due = take_due(&pool, now).await.unwrap();
    assert_eq!(due.len(), 1);
    assert!(matches!(due[0].resume, Resume::Telegram(_)));
    assert!(
        take_due(&pool, now + chrono::Duration::hours(1))
            .await
            .unwrap()
            .is_empty(),
        "claimed and held"
    );
}

/// Holding lines read like a person wrote them, in the owner's language, and never show a raw
/// status name.
#[test]
fn holding_lines_are_sentences_in_the_owners_language() {
    assert_eq!(OwnerLanguage::detect("빌드 고쳐줘"), OwnerLanguage::Korean);
    assert_eq!(
        OwnerLanguage::detect("<@UBOT> fix the build"),
        OwnerLanguage::English
    );
    assert_eq!(
        OwnerLanguage::detect("<@UBOT> 빌드 fix 해줘"),
        OwnerLanguage::Korean
    );
    assert_eq!(
        OwnerLanguage::detect(""),
        OwnerLanguage::Korean,
        "this owner's default"
    );
    assert_eq!(OwnerLanguage::detect("👍"), OwnerLanguage::Korean);
    let states = [
        "ready",
        "dispatching",
        "running",
        "waiting_children",
        "waiting_event",
        "awaiting_owner",
        "verifying",
        "paused",
        "degraded",
        "delivery_uncertain",
        "completed",
        "cancelled",
    ];
    for language in [OwnerLanguage::Korean, OwnerLanguage::English] {
        for status in ["queued", "running", "unanswered"] {
            let line = holding_line(language, status, None);
            assert!(!line.contains(status), "{line}");
        }
        for state in states {
            let goal = GoalProgress {
                title: "Fix the release build".into(),
                run_state: state.into(),
                hold: None,
            };
            for line in [
                holding_line(language, "running", Some(&goal)),
                progress_line(language, &goal),
            ] {
                assert!(line.contains("Fix the release build"), "{line}");
                assert!(!line.contains(state), "a raw run state leaked: {line}");
            }
        }
    }
    assert_eq!(
        holding_line(OwnerLanguage::Korean, "running", None),
        "생각 중이에요. 정리되는 대로 바로 답할게요."
    );
    let running = GoalProgress {
        title: "릴리스 빌드 고치기".into(),
        run_state: "running".into(),
        hold: None,
    };
    assert_eq!(
        holding_line(OwnerLanguage::Korean, "running", Some(&running)),
        "'릴리스 빌드 고치기' 작업은 지금 작업자가 진행하고 있어요. 끝나면 여기에 알려드릴게요."
    );
    assert_eq!(
        progress_line(
            OwnerLanguage::English,
            &GoalProgress {
                title: "Fix CI".into(),
                run_state: "verifying".into(),
                hold: None,
            }
        ),
        "Progress on 'Fix CI': its result is being verified."
    );
}

#[test]
fn a_launch_hold_reads_as_waiting_on_setup_or_failed_never_as_running() {
    let held = |detail: &str| GoalProgress {
        title: "릴리스 빌드 고치기".into(),
        run_state: "degraded".into(),
        hold: crate::supervisor::launch_hold(detail),
    };
    let setup = held("LAUNCH_FAILED_CONFIG: the host has 2 GB of free disk");
    assert!(!setup.active(), "a held launch is not running");
    assert_eq!(
        holding_line(OwnerLanguage::Korean, "running", Some(&setup)),
        "'릴리스 빌드 고치기' 작업: ⏸ 설정 대기: the host has 2 GB of free disk"
    );
    assert_eq!(
        holding_line(OwnerLanguage::English, "running", Some(&setup)),
        "'릴리스 빌드 고치기': ⏸ waiting on setup: the host has 2 GB of free disk"
    );
    let failed = held("LAUNCH_FAILED: lane sv-x is missing");
    assert_eq!(
        holding_line(OwnerLanguage::Korean, "running", Some(&failed)),
        "'릴리스 빌드 고치기' 작업: ⛔ 실행 실패: lane sv-x is missing"
    );
    // Another failure is not a retry in progress: only a configuration hold retries itself.
    let verifier = held("VERIFIER_FAILED: verify.sh exited 1");
    let line = holding_line(OwnerLanguage::Korean, "running", Some(&verifier));
    assert_eq!(
        line,
        "'릴리스 빌드 고치기' 작업은 지금 문제가 생겨 멈춰 있어요. 끝나면 여기에 알려드릴게요."
    );
    for line in [
        holding_line(OwnerLanguage::Korean, "running", Some(&setup)),
        holding_line(OwnerLanguage::Korean, "running", Some(&failed)),
        line,
    ] {
        assert!(
            !line.contains("진행") && !line.contains("다시 시도하고"),
            "{line}"
        );
    }
}

/// A goal the request admitted, with its lane title, in `run_state`.
pub async fn admit_goal(pool: &SqlitePool, source_message_id: &str, run_state: &str) -> String {
    use crate::supervisor::{bind_project_host, create_project, ensure_identity};
    let identity = ensure_identity(pool, "desktop:owner").await.unwrap();
    let project = match create_project(
        pool,
        &identity.supervisor_id,
        "ferryx",
        "github.com/example/ferryx",
    )
    .await
    {
        Ok(project) => {
            bind_project_host(
                pool,
                &project.project_id,
                "host-a",
                "/home/owner/code/ferryx/.git",
            )
            .await
            .unwrap();
            project.project_id
        }
        Err(_) => sqlx::query_scalar("SELECT project_id FROM supervisor_projects LIMIT 1")
            .fetch_one(pool)
            .await
            .unwrap(),
    };
    let actor = crate::supervisor::admission::ActorContext {
        principal: "desktop:owner".into(),
        source_adapter: crate::supervisor::ChannelProvider::DESKTOP,
        source_message_id: source_message_id.into(),
        source_body: "Fix the release build".into(),
        original_body: None,
        channel_binding_id: None,
        choices: crate::supervisor::admission::OwnerChoices {
            project_id: Some(project),
            ..Default::default()
        },
    };
    let work = crate::supervisor::app_work::submit_from_call(
        "Fix the release build",
        &[r#"the release build passes | check: command ["cargo","build","--release"]"#.to_owned()],
        &[],
        crate::supervisor::work_call::WorkerPreference::Any,
        &actor,
    )
    .unwrap();
    let outcome = crate::supervisor::admission::handle_message(
        pool,
        &crate::supervisor::SupervisorRuntime::of_test_thread(),
        &actor,
        Some(&work),
        false,
    )
    .await
    .unwrap();
    let goal_id = match outcome {
        crate::supervisor::admission::SubmitOutcome::Admitted(work)
        | crate::supervisor::admission::SubmitOutcome::AwaitingOwner(work) => work.receipt.goal_id,
        other => panic!("not admitted: {other:?}"),
    };
    sqlx::query("UPDATE supervisor_goals SET run_state = ? WHERE goal_id = ?")
        .bind(run_state)
        .bind(&goal_id)
        .execute(pool)
        .await
        .unwrap();
    goal_id
}

/// Dori: after the answer, a running goal gets a progress line every 15 minutes, one per
/// thread, until it settles.
#[tokio::test]
async fn a_running_goal_gets_a_progress_line_every_15_minutes_until_it_settles() {
    let pool = memory_pool_long_timeout().await;
    let id = open_obligation(&pool, "slack", "C9", "C9/1.1", Some("C9"), Some("1.1"))
        .await
        .unwrap();
    let goal_id = admit_goal(&pool, "C9/1.1", "running").await;
    mark_answered(&pool, "slack", "C9/1.1").await.unwrap();
    let recorder = Arc::new(Recorder::default());
    let task = tokio::spawn(run_obligation_timer(pool.clone(), id, recorder.clone()));
    // The first wait is the progress slot, 15 minutes after the answer.
    while recorder.waits.load(Ordering::SeqCst) < 1 {
        recorder.waiting.notified().await;
    }
    let wait = recorder
        .last_wait
        .lock()
        .unwrap()
        .expect("a scheduled wait");
    assert!(
        wait > Duration::from_secs(14 * 60) && wait <= Duration::from_secs(15 * 60),
        "{wait:?}"
    );
    // Pretend the 15 minutes passed: move the answer back, then wake the timer.
    let earlier = (Utc::now() - chrono::Duration::minutes(16)).to_rfc3339();
    sqlx::query(
        "UPDATE owner_answer_obligations SET answered_at = ?, admitted_at = ? WHERE id = ?",
    )
    .bind(&earlier)
    .bind(&earlier)
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    recorder.release.notify_waiters();
    recorder.holding.notified().await;
    assert_eq!(recorder.count.load(Ordering::SeqCst), 1);
    let line = recorder.last_text.lock().unwrap().clone().unwrap();
    assert!(line.starts_with("진행 상황:"), "{line}");
    // The next slot is 15 minutes after that line; the goal settles meanwhile, so it ends.
    while recorder.waits.load(Ordering::SeqCst) < 2 {
        recorder.waiting.notified().await;
    }
    let wait = recorder
        .last_wait
        .lock()
        .unwrap()
        .expect("a scheduled wait");
    assert!(
        wait > Duration::from_secs(14 * 60),
        "never more than one per 15 minutes: {wait:?}"
    );
    // The goal stops running (a settled goal needs its lane closed first; paused is not active).
    sqlx::query("UPDATE supervisor_goals SET run_state = 'paused' WHERE goal_id = ?")
        .bind(&goal_id)
        .execute(&pool)
        .await
        .unwrap();
    recorder.release.notify_waiters();
    task.await.unwrap().unwrap();
    assert_eq!(
        recorder.count.load(Ordering::SeqCst),
        1,
        "a goal that stopped running gets no more progress lines"
    );
}

/// One progress line per thread per 15 minutes, however many requests there watch running work.
#[tokio::test]
async fn a_thread_gets_at_most_one_progress_line_per_15_minutes() {
    let pool = memory_pool_long_timeout().await;
    let first = open_obligation(&pool, "slack", "C8", "C8/1.1", Some("C8"), Some("T8"))
        .await
        .unwrap();
    let second = open_obligation(&pool, "slack", "C8", "C8/1.2", Some("C8"), Some("T8"))
        .await
        .unwrap();
    // Both requests were admitted long ago, so only the thread's last line decides the slot.
    let admitted = (Utc::now() - chrono::Duration::minutes(20)).to_rfc3339();
    sqlx::query("UPDATE owner_answer_obligations SET admitted_at = ?")
        .bind(&admitted)
        .execute(&pool)
        .await
        .unwrap();
    let recent = (Utc::now() - chrono::Duration::minutes(2)).to_rfc3339();
    sqlx::query("UPDATE owner_answer_obligations SET last_progress_at = ? WHERE id = ?")
        .bind(&recent)
        .bind(first)
        .execute(&pool)
        .await
        .unwrap();
    let ob = load(&pool, second).await.unwrap().unwrap();
    let due = progress_due(&pool, &ob).await.unwrap();
    let from_thread = DateTime::parse_from_rfc3339(&recent)
        .unwrap()
        .with_timezone(&Utc)
        + chrono::Duration::minutes(15);
    assert_eq!(
        due, from_thread,
        "the second request waits for the thread's slot"
    );
}

async fn unanswered(
    pool: &SqlitePool,
    conversation: &str,
    source: &str,
    minutes_ago: i64,
    text: &str,
) -> i64 {
    let id = open_owner_request(
        pool,
        &OwnerRequest {
            adapter: "telegram",
            conversation_id: conversation,
            source_message_id: source,
            channel_id: Some("42"),
            thread_id: None,
            text,
            resume: None,
        },
    )
    .await
    .unwrap();
    let at = (Utc::now() - chrono::Duration::minutes(minutes_ago)).to_rfc3339();
    sqlx::query("UPDATE owner_answer_obligations SET admitted_at = ? WHERE id = ?")
        .bind(at)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    OpenRequest::hold(pool, "telegram", source)
        .settle(None, TurnEnd::Nothing)
        .await;
    id
}

/// Only the 200 newest obligations are reported, so a backlog never dredges up old work.
#[tokio::test]
async fn only_the_200_newest_obligations_count() {
    let pool = memory_pool_long_timeout().await;
    unanswered(&pool, "telegram:42", "telegram:42:oldest", 20, "the oldest").await;
    for n in 0..KEEP_NEWEST {
        open_obligation(&pool, "slack", "C1", &format!("C1/{n}"), Some("C1"), None)
            .await
            .unwrap();
    }
    assert!(
        take_continuation(&pool, "telegram", "telegram:42", None, Utc::now())
            .await
            .unwrap()
            .is_none()
    );
}

/// `owner_messages_answered_60s` counts the owner's messages from every surface.
#[tokio::test]
async fn owner_messages_answered_within_60s_count_on_every_adapter() {
    let pool = memory_pool_long_timeout().await;
    for (adapter, source) in [
        ("slack", "C1/1"),
        ("telegram", "telegram:42:1"),
        ("discord", "discord:9:1"),
        ("desktop", "req-1"),
        ("phone", "req-2"),
    ] {
        open_obligation(&pool, adapter, "c", source, None, None)
            .await
            .unwrap();
        mark_answered(&pool, adapter, source).await.unwrap();
    }
    // Answered after two minutes: counted as a message, not as answered within 60 seconds.
    open_obligation(&pool, "discord", "c", "discord:9:late", None, None)
        .await
        .unwrap();
    let late = (Utc::now() - chrono::Duration::minutes(2)).to_rfc3339();
    sqlx::query("UPDATE owner_answer_obligations SET admitted_at = ? WHERE source_message_id = 'discord:9:late'")
        .bind(late).execute(&pool).await.unwrap();
    mark_answered(&pool, "discord", "discord:9:late")
        .await
        .unwrap();
    let day = Utc::now().format("%Y-%m-%d").to_string();
    let measured = crate::supervisor::measurements::rollup_day(&pool, &day)
        .await
        .unwrap();
    assert_eq!(measured.owner_messages_answered_60s, 5);
}

#[tokio::test]
async fn hub_supervisor_runtime_indexes_and_started_line_plan() {
    let pool = memory_pool_long_timeout().await;
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'index'
          AND name IN (
            'idx_supervisor_requests_msg_id',
            'idx_supervisor_questions_open_status',
            'idx_supervisor_questions_asked_by',
            'idx_supervisor_goal_runs_running',
            'idx_supervisor_goal_runs_queued',
            'idx_supervisor_memory_sources_ingest_state'
          )
          ORDER BY name",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(names.len(), 6, "expected all 6 0962 indexes, got {names:?}");

    let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
        "EXPLAIN QUERY PLAN
         SELECT DISTINCT goal_id FROM supervisor_requests
          WHERE source_adapter = ?1
            AND (source_message_id = ?2
                 OR (source_message_id >= ?2 || '#' AND source_message_id < ?2 || '$'))",
    )
    .bind("slack")
    .bind("msg-1")
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(
        plan.iter()
            .any(|row| row.3.contains("sqlite_autoindex_supervisor_requests_1")),
        "expected unique index lookup in plan, got {plan:?}"
    );
    assert!(
        !plan
            .iter()
            .any(|row| row.3.contains("SCAN supervisor_requests")),
        "must not full-scan supervisor_requests: {plan:?}"
    );
}

#[tokio::test]
async fn started_line_matches_exact_and_hash_parts_only() {
    let pool = memory_pool_long_timeout().await;
    let sup_id = uuid::Uuid::new_v4().to_string();
    let proj_id = uuid::Uuid::new_v4().to_string();
    let g1 = uuid::Uuid::new_v4().to_string();
    let g2 = uuid::Uuid::new_v4().to_string();
    let g3 = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO supervisor_identity(supervisor_id, owner_principal, memory_name, created_at)
         VALUES (?, 'owner-1', 'ferryx-supervisor', 'now')",
    )
    .bind(&sup_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO supervisor_projects(project_id, supervisor_id, name, repo_identity, created_at)
         VALUES (?, ?, 'proj', 'repo', 'now')",
    )
    .bind(&proj_id)
    .bind(&sup_id)
    .execute(&pool)
    .await
    .unwrap();
    for (lane, goal) in [("lane-1", &g1), ("lane-2", &g2), ("lane-3", &g3)] {
        sqlx::query(
            "INSERT INTO lanes(key, title, lead_session_key, cwd, brief_path, session_key, status,
                done_signals, last_activity_at, created_at, updated_at)
             VALUES (?, ?, 'lead', '/tmp', '/tmp/brief.md', 'sess', 'working', '[]', 'now', 'now', 'now')",
        )
        .bind(lane)
        .bind(lane)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO lane_goal(lane_key, mode, turn_limit, turns_used, revision, converge_misses, updated_at)
             VALUES (?, 'supervised', 10, 0, 1, 0, 'now')",
        )
        .bind(lane)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key, owner_principal,
                run_state, revision, operation_grant, created_at, updated_at)
             VALUES (?, ?, ?, ?, 'owner-1', 'running', 1, '[]', 'now', 'now')",
        )
        .bind(goal)
        .bind(&sup_id)
        .bind(&proj_id)
        .bind(lane)
        .execute(&pool)
        .await
        .unwrap();
    }
    let sha = "a".repeat(64);
    for (adapter, msg_id, goal) in [
        ("slack", "m1", &g1),
        ("slack", "m1#part1", &g2),
        ("slack", "m1$other", &g3),
        ("slack", "m10", &g3),
    ] {
        sqlx::query(
            "INSERT INTO supervisor_requests(source_adapter, source_message_id, body, body_sha256,
                supervisor_id, goal_id, owner_principal, admitted_revision, created_at)
             VALUES (?, ?, 'body', ?, ?, ?, 'owner-1', 1, 'now')",
        )
        .bind(adapter)
        .bind(msg_id)
        .bind(&sha)
        .bind(&sup_id)
        .bind(goal)
        .execute(&pool)
        .await
        .unwrap();
    }

    let mut conn = pool.acquire().await.unwrap();
    let line = started_line(&mut conn, "slack", "m1", "en")
        .await
        .unwrap()
        .expect("started line");
    assert!(line.contains(&g1), "missing exact goal {g1}: {line}");
    assert!(line.contains(&g2), "missing #part goal {g2}: {line}");
    assert!(!line.contains(&g3), "must not match $ or 0 suffix: {line}");
    assert!(started_line(&mut conn, "slack", "missing", "en")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
#[ignore = "10WH benchmark"]
async fn bench_started_line_sargable_lookup() {
    let pool = memory_pool_long_timeout().await;
    let sup_id = uuid::Uuid::new_v4().to_string();
    let proj_id = uuid::Uuid::new_v4().to_string();
    let goal_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO supervisor_identity(supervisor_id, owner_principal, memory_name, created_at)
         VALUES (?, 'owner-1', 'ferryx-supervisor', 'now')",
    )
    .bind(&sup_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO supervisor_projects(project_id, supervisor_id, name, repo_identity, created_at)
         VALUES (?, ?, 'proj', 'repo', 'now')",
    )
    .bind(&proj_id)
    .bind(&sup_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO lanes(key, title, lead_session_key, cwd, brief_path, session_key, status,
            done_signals, last_activity_at, created_at, updated_at)
         VALUES ('bench-lane', 'bench', 'lead', '/tmp', '/tmp/brief.md', 'sess', 'working', '[]', 'now', 'now', 'now')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO lane_goal(lane_key, mode, turn_limit, turns_used, revision, converge_misses, updated_at)
         VALUES ('bench-lane', 'supervised', 10, 0, 1, 0, 'now')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key, owner_principal,
            run_state, revision, operation_grant, created_at, updated_at)
         VALUES (?, ?, ?, 'bench-lane', 'owner-1', 'running', 1, '[]', 'now', 'now')",
    )
    .bind(&goal_id)
    .bind(&sup_id)
    .bind(&proj_id)
    .execute(&pool)
    .await
    .unwrap();
    let sha = "a".repeat(64);
    for i in 0..500u32 {
        sqlx::query(
            "INSERT INTO supervisor_requests(source_adapter, source_message_id, body, body_sha256,
                supervisor_id, goal_id, owner_principal, admitted_revision, created_at)
             VALUES ('slack', ?, 'body', ?, ?, ?, 'owner-1', 1, 'now')",
        )
        .bind(format!("bench-{i}"))
        .bind(&sha)
        .bind(&sup_id)
        .bind(&goal_id)
        .execute(&pool)
        .await
        .unwrap();
    }
    let mut conn = pool.acquire().await.unwrap();
    let iterations = 200u32;
    let start = std::time::Instant::now();
    for i in 0..iterations {
        let _ = started_line(&mut conn, "slack", &format!("bench-{}", i % 500), "en")
            .await
            .unwrap();
    }
    let elapsed_us = start.elapsed().as_micros();
    println!(
        "10WH_BENCH ferryx_hub_supervisor.started_line iterations={iterations} rows=500 elapsed_us={elapsed_us}"
    );
}
