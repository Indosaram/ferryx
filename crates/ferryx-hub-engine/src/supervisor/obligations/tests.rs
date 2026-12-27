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

#[cfg(feature = "hub-slack")]
fn thread() -> crate::chat::session::SessionKey {
    crate::chat::session::SessionKey::new("slack", None::<String>, "C1", Some("T1"), "owner")
}

/// A turn of request `source` that can run again. Tests share the process-wide list of running
/// requests, so each one names its own.
async fn resumable(pool: &SqlitePool, source: &str) -> OpenRequest {
    let resume = Resume::Telegram(crate::chat::telegram::OwnerText {
        chat: "42".into(),
        message_id: 1,
        text: "빌드 고쳐줘".into(),
        owner_authored: true,
        files: Vec::new(),
        reply_to: None,
        bot: String::new(),
    });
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

#[cfg(feature = "hub-slack")]
fn texts(calls: &crate::chat::slack_web::mock::Calls) -> Vec<String> {
    calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _)| method == "chat.postMessage")
        .map(|(_, body)| body["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// An answer Slack will never take does not answer the owner: the request stays open and health
/// names it.
#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn an_answer_slack_refuses_keeps_the_request_open() {
    use crate::chat::slack::with_test_api;
    use crate::chat::slack_web::mock::serve_scripted;
    use serde_json::json;

    let (pool, id) = setup().await;
    let request = OpenRequest::hold(&pool, "slack", "M1");
    let rejected = json!({"ok": false, "error": "channel_not_found"});
    let (base, _calls) = serve_scripted("UBOT", vec![("chat.postMessage", vec![rejected])]).await;
    let posted = with_test_api(base, "xoxb-test".into(), async {
        request
            .settle(Some(&thread()), TurnEnd::Answer("the answer"))
            .await
    })
    .await;
    assert!(posted.is_none());
    let ob = load(&pool, id).await.unwrap().unwrap();
    assert!(ob.answered_at.is_none(), "{ob:?}");
    assert_eq!(ob.delivery_state, "failed");
    assert!(
        ob.last_error
            .as_deref()
            .is_some_and(|error| error.contains("channel_not_found")),
        "{ob:?}"
    );
    assert_eq!(undelivered_answers(&pool).await.unwrap().len(), 1);
}

/// An answer that could not be posted at once closes its request when the outbox posts it.
#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn a_late_delivery_of_the_answer_closes_the_request() {
    use crate::chat::slack::with_test_api;
    use crate::chat::slack_web::mock::serve_scripted;
    use serde_json::json;

    let (pool, id) = setup().await;
    let request = OpenRequest::hold(&pool, "slack", "M1");
    let busy = json!({"ok": false, "error": "ratelimited"});
    let taken = json!({"ok": true, "channel": "C9", "ts": "9.1"});
    let script = vec![("chat.postMessage", vec![busy, taken])];
    let (base, calls) = serve_scripted("UBOT", script).await;
    with_test_api(base, "xoxb-test".into(), async {
        let posted = request
            .settle(Some(&thread()), TurnEnd::Answer("the answer"))
            .await;
        assert!(posted.is_none());
        let open = load(&pool, id).await.unwrap().unwrap();
        assert!(open.answered_at.is_none(), "{open:?}");
        assert_eq!(crate::chat::reply::flush_pending(&pool).await.unwrap(), 1);
    })
    .await;
    let ob = load(&pool, id).await.unwrap().unwrap();
    assert!(ob.answered_at.is_some(), "{ob:?}");
    assert_eq!(ob.delivery_state, "delivered");
    assert_eq!(texts(&calls), ["the answer", "the answer"]);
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

/// A failed turn never answers the owner. He is told once, the turn runs again after its wait,
/// and he is told once more when the hub gives up.
#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn a_failed_turn_runs_again_and_tells_the_owner_twice_at_most() {
    use crate::chat::slack::with_test_api;
    use crate::chat::slack_web::mock::serve_scripted;

    let pool = memory_pool_long_timeout().await;
    let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
    let fail = TurnEnd::Failed {
        error: "ENGINE_CLOSED",
        notice: "failed",
    };
    with_test_api(base, "xoxb-test".into(), async {
        let request = resumable(&pool, "failing").await;
        request.settle(Some(&thread()), fail).await;
        drop(request);
        let mut now = Utc::now();
        assert!(
            take_due(&pool, now).await.unwrap().is_empty(),
            "its wait is not over"
        );
        for attempt in 1..=5 {
            now += chrono::Duration::hours(2);
            let due = take_due(&pool, now).await.unwrap();
            assert_eq!(due.len(), 1, "attempt {attempt}");
            let request = resumable(&pool, "failing").await;
            request.settle(Some(&thread()), fail).await;
            drop((request, due));
        }
        now += chrono::Duration::hours(2);
        assert!(take_due(&pool, now).await.unwrap().is_empty());
    })
    .await;
    let row: (Option<String>, String) =
        sqlx::query_as("SELECT answered_at, turn_status FROM owner_answer_obligations")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row, (None, FAILED.to_owned()));
    let texts = texts(&calls);
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(texts[0].contains("이어서 다시 시도"), "{texts:?}");
    assert!(texts[1].contains("다시 보내 주세요"), "{texts:?}");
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

/// Two hubs in one process store the same source id: a turn of one holds back no request of the
/// other.
#[tokio::test]
async fn a_request_runs_again_while_another_hub_runs_one_of_the_same_id() {
    let mine = memory_pool_long_timeout().await;
    let other = memory_pool_long_timeout().await;
    for pool in [&mine, &other] {
        telegram_request(pool, "7205", 1, "status").await;
    }
    let source = "telegram:7205:1";
    let _running = OpenRequest::hold(&other, "telegram", source);
    let now = Utc::now();
    assert!(take_due(&other, now).await.unwrap().is_empty());
    assert_eq!(take_due(&mine, now).await.unwrap().len(), 1);
}

/// Stores the owner's Telegram message `text` in `chat` as a request nothing carried out yet.
async fn telegram_request(pool: &SqlitePool, chat: &str, message_id: i64, text: &str) {
    let resume = Resume::Telegram(crate::chat::telegram::OwnerText {
        chat: chat.into(),
        message_id,
        text: text.into(),
        owner_authored: true,
        files: Vec::new(),
        reply_to: None,
        bot: String::new(),
    });
    let conversation = format!("telegram:{chat}");
    open_owner_request(
        pool,
        &OwnerRequest {
            adapter: "telegram",
            conversation_id: &conversation,
            source_message_id: &format!("{conversation}:{message_id}"),
            channel_id: Some(chat),
            thread_id: None,
            text,
            resume: Some(&resume),
        },
    )
    .await
    .unwrap();
}

/// Carries out the due commands of `pool` as a pass without an engine does.
async fn run_due_commands(pool: &SqlitePool) {
    use crate::supervisor::owner_commands::SETTLE_WITHIN;
    let control: Arc<dyn crate::agent_control::AgentControl> =
        Arc::new(crate::agent_control::RecordingControl::default());
    let due = take_due(pool, Utc::now()).await.unwrap();
    let left = SETTLE_WITHIN
        .scope(
            Duration::ZERO,
            lifecycle::carry_out_commands(pool, &control, due),
        )
        .await;
    assert!(left.is_empty(), "every request was a command");
}

/// The hub ends with several commands still waiting: the next one carries them out in the order
/// the owner said them, so his last word stays.
#[tokio::test]
async fn commands_cut_off_together_are_carried_out_in_order() {
    use crate::supervisor::owner_commands::is_stopped;
    for (chat, said, stopped) in [
        ("7201", ["stop everything", "resume"].as_slice(), false),
        (
            "7202",
            ["stop everything", "resume", "stop everything"].as_slice(),
            true,
        ),
    ] {
        let pool = memory_pool_long_timeout().await;
        for (message_id, text) in (1..).zip(said) {
            telegram_request(&pool, chat, message_id, text).await;
        }
        run_due_commands(&pool).await;
        assert_eq!(is_stopped(&pool).await.unwrap(), stopped, "{said:?}");
    }
}

/// A command that runs again does not undo one the owner said after it.
#[tokio::test]
async fn a_stop_taken_back_since_is_not_carried_out_again() {
    use crate::supervisor::owner_commands::is_stopped;
    let pool = memory_pool_long_timeout().await;
    telegram_request(&pool, "7203", 1, "stop everything").await;
    telegram_request(&pool, "7203", 2, "resume").await;
    mark_answered(&pool, "telegram", "telegram:7203:2")
        .await
        .unwrap();
    run_due_commands(&pool).await;
    assert!(!is_stopped(&pool).await.unwrap());
    assert!(take_due(&pool, Utc::now() + chrono::Duration::hours(1))
        .await
        .unwrap()
        .is_empty());
}

/// Without an engine only commands are claimed. The other requests keep their attempts, and each
/// conversation runs its own in the order they came in.
#[tokio::test]
async fn due_requests_are_grouped_by_conversation_and_commands_need_no_engine() {
    let pool = memory_pool_long_timeout().await;
    for (chat, message_id, text) in [
        ("7204", 1, "first"),
        ("7205", 1, "elsewhere"),
        ("7204", 2, "status"),
        ("7204", 3, "second"),
    ] {
        telegram_request(&pool, chat, message_id, text).await;
    }
    let commands = lifecycle::take_due_commands(&pool, Utc::now())
        .await
        .unwrap();
    let texts: Vec<&str> = commands.iter().map(|due| due.text.as_str()).collect();
    assert_eq!(texts, ["status"]);
    let due = take_due(&pool, Utc::now()).await.unwrap();
    let conversations = lifecycle::by_conversation(due);
    let texts: Vec<Vec<&str>> = conversations
        .iter()
        .map(|requests| requests.iter().map(|due| due.text.as_str()).collect())
        .collect();
    assert_eq!(texts, [vec!["first", "second"], vec!["elsewhere"]]);
}

/// A Slack request is not claimed before this hub installed its Slack turns, which could not run it
/// yet: it keeps its attempts and is due in the first pass after.
#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn a_slack_request_waits_for_the_slack_turns_without_an_attempt() {
    use crate::chat::slack_turn::{install, Admitted, SlackTurnConfig};
    let pool = memory_pool_long_timeout().await;
    let resume = Resume::Slack(Box::new(Admitted {
        key: thread(),
        channel: "C1".into(),
        reply_thread: Some("T1".into()),
        message_ts: "7206.1".into(),
        user: "owner".into(),
        text: "status".into(),
        files: Vec::new(),
        event: serde_json::Value::Null,
        dm: false,
        bot_user: "UBOT".into(),
    }));
    open_owner_request(
        &pool,
        &OwnerRequest {
            adapter: "slack",
            conversation_id: "C1",
            source_message_id: "C1/7206.1",
            channel_id: Some("C1"),
            thread_id: Some("T1"),
            text: "status",
            resume: Some(&resume),
        },
    )
    .await
    .unwrap();
    let stored = async || {
        sqlx::query_as::<_, (i64, String)>(
            "SELECT attempts, retry_at FROM owner_answer_obligations",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let before = stored().await;
    let bot = crate::running_bot::BotScope::open(Default::default(), None);
    bot.scope(async {
        assert!(take_due(&pool, Utc::now()).await.unwrap().is_empty());
        let commands = lifecycle::take_due_commands(&pool, Utc::now());
        assert!(commands.await.unwrap().is_empty());
        assert_eq!(stored().await, before);
        install(SlackTurnConfig {
            allowed_users: Vec::new(),
            free_channels: Vec::new(),
            allowed_channels: Vec::new(),
            ignored_channels: Vec::new(),
            thread_require_mention: false,
            auto_thread: true,
            allow_bots: Default::default(),
            allow_all_users: false,
        });
        assert_eq!(take_due(&pool, Utc::now()).await.unwrap().len(), 1);
    })
    .await;
    assert_eq!(stored().await.0, before.0 + 1);
}

/// A request that waited past the retry window ends with a word to the owner, not in silence.
#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn a_request_past_its_window_is_given_up_aloud() {
    use crate::chat::slack::with_test_api;
    use crate::chat::slack_web::mock::serve_scripted;

    let pool = memory_pool_long_timeout().await;
    let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
    with_test_api(base, "xoxb-test".into(), async {
        drop(resumable(&pool, "past-window").await);
        let late = Utc::now() + chrono::Duration::hours(25);
        assert!(take_due(&pool, late).await.unwrap().is_empty());
        assert!(take_due(&pool, late).await.unwrap().is_empty());
    })
    .await;
    let texts = texts(&calls);
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("다시 보내 주세요"), "{texts:?}");
}

/// A failure is told with the work its message had already registered, at the first failure and
/// when the hub gives up, and never asks for the message again.
#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn a_failed_request_names_the_work_it_registered() {
    use crate::chat::slack::with_test_api;
    use crate::chat::slack_web::mock::serve_scripted;

    let pool = memory_pool_long_timeout().await;
    let goal_id = admit_goal(&pool, "app:registered", "running").await;
    sqlx::query(
        "UPDATE supervisor_requests SET source_adapter = 'slack', source_message_id = 'registered'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
    let fail = TurnEnd::Failed {
        error: "ENGINE_CLOSED",
        notice: "failed",
    };
    with_test_api(base, "xoxb-test".into(), async {
        let request = resumable(&pool, "registered").await;
        request.settle(Some(&thread()), fail).await;
        drop(request);
        let late = Utc::now() + chrono::Duration::hours(25);
        assert!(take_due(&pool, late).await.unwrap().is_empty());
    })
    .await;
    let texts = texts(&calls);
    assert_eq!(texts.len(), 2, "{texts:?}");
    for text in &texts {
        assert!(text.contains(&goal_id), "{texts:?}");
        assert!(!text.contains("다시 보내 주세요"), "{texts:?}");
    }
}

/// A question the owner answered in a message that never became work is open again once that
/// message runs no further turn, and not before; an answer that admitted its goal stays given.
#[tokio::test]
async fn an_answer_left_without_work_is_open_again_when_its_message_ends() {
    use crate::supervisor::{admission, app_work, questions, ChannelProvider};

    let pool = memory_pool_long_timeout().await;
    admit_goal(&pool, "app:worked", "running").await;
    let owner = admission::installation_owner(&pool).await.unwrap();
    let identity = crate::supervisor::identity_of(&pool, &owner).await.unwrap();
    let supervisor_id = identity.unwrap().supervisor_id;
    let options = ["ferryx", "other"].map(|name| questions::QuestionOption {
        id: name.into(),
        name: name.into(),
        path: None,
    });
    let status = |question_id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT status FROM supervisor_questions WHERE question_id = ?",
            )
            .bind(question_id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    for (request_id, reopens) in [("lost", true), ("worked", false)] {
        let actor = app_work::APP_TURNS.actor(&owner, request_id, "other");
        let work = app_work::submit_from_call(
            "Fix the release build",
            &[
                r#"the release build passes | check: command ["cargo","build","--release"]"#
                    .to_owned(),
            ],
            &[],
            crate::supervisor::work_call::WorkerPreference::Any,
            &actor,
        )
        .unwrap();
        // A host question: its options need no project rows.
        let draft = questions::QuestionDraft {
            work,
            supervisor_id: supervisor_id.clone(),
            owner_principal: owner.clone(),
            adapter: ChannelProvider::DESKTOP,
            conversation_id: request_id.into(),
            channel_id: app_work::APP_CHANNEL.into(),
            thread_id: String::new(),
            missing: "host".into(),
            parts: Vec::new(),
            asked_by: None,
            follows: None,
        };
        let (question_id, _) = questions::ask(&pool, &draft, &options).await.unwrap();
        // The phone sends through the same app channel.
        open_owner_request(
            &pool,
            &OwnerRequest {
                adapter: "phone",
                conversation_id: app_work::APP_CHANNEL,
                source_message_id: request_id,
                channel_id: None,
                thread_id: None,
                text: "other",
                resume: Some(&Resume::Telegram(crate::chat::telegram::OwnerText {
                    chat: "42".into(),
                    message_id: 1,
                    text: "other".into(),
                    owner_authored: true,
                    files: Vec::new(),
                    reply_to: None,
                    bot: String::new(),
                })),
            },
        )
        .await
        .unwrap();
        questions::answer_question(&pool, &actor, &question_id, "other")
            .await
            .unwrap()
            .expect("the option answers the question");
        let request = OpenRequest::hold(&pool, "phone", request_id);
        let failed = TurnEnd::Failed {
            error: "engine",
            notice: "failed",
        };
        request.settle(None, failed).await;
        assert_eq!(status(question_id.clone()).await, "answered", "runs again");
        request.settle(None, TurnEnd::Answer("done")).await;
        let expected = if reopens { "open" } else { "answered" };
        assert_eq!(status(question_id).await, expected, "{request_id}");
    }
}

/// A hub that died after a turn asked for the host takes that question back, whichever client sent
/// the message: the message runs again and asks anew. A question whose reply the transcript already
/// shows stays the owner's to answer.
#[tokio::test]
async fn a_dead_hubs_question_goes_unless_the_transcript_shows_it() {
    use crate::supervisor::{admission, app_work, questions, transcript, ChannelProvider};

    let pool = memory_pool_long_timeout().await;
    admit_goal(&pool, "app:earlier", "running").await;
    let owner = admission::installation_owner(&pool).await.unwrap();
    let identity = crate::supervisor::identity_of(&pool, &owner).await.unwrap();
    let supervisor_id = identity.unwrap().supervisor_id;
    let option = questions::QuestionOption {
        id: "ferryx".into(),
        name: "ferryx".into(),
        path: None,
    };
    for (adapter, shown) in [
        ("desktop", false),
        ("cli", false),
        ("mcp", false),
        ("phone", true),
    ] {
        let request_id = format!("dead-hub-{adapter}");
        let actor = app_work::APP_TURNS.actor(&owner, &request_id, "1");
        let check = r#"it builds | check: command ["cargo","build"]"#.to_owned();
        let work = app_work::submit_from_call(
            "Fix the release build",
            &[check],
            &[],
            crate::supervisor::work_call::WorkerPreference::Any,
            &actor,
        )
        .unwrap();
        let project = questions::QuestionDraft {
            work,
            supervisor_id: supervisor_id.clone(),
            owner_principal: owner.clone(),
            adapter: ChannelProvider::DESKTOP,
            conversation_id: request_id.clone(),
            channel_id: app_work::APP_CHANNEL.into(),
            thread_id: String::new(),
            missing: "project".into(),
            parts: Vec::new(),
            asked_by: None,
            follows: None,
        };
        let options = std::slice::from_ref(&option);
        let (project_question, _) = questions::ask(&pool, &project, options).await.unwrap();
        let resume = Resume::App {
            adapter: adapter.into(),
            input: transcript::ConverseInput {
                text: "1".into(),
                mentions: Vec::new(),
                request_id: request_id.clone(),
                question_id: None,
            },
        };
        open_owner_request(
            &pool,
            &OwnerRequest {
                adapter,
                conversation_id: app_work::APP_CHANNEL,
                source_message_id: &request_id,
                channel_id: None,
                thread_id: None,
                text: "1",
                resume: Some(&resume),
            },
        )
        .await
        .unwrap();
        questions::answer_question(&pool, &actor, &project_question, "1")
            .await
            .unwrap()
            .expect("the option answers the question");
        let host = questions::QuestionDraft {
            missing: "host".into(),
            asked_by: Some(questions::source_of(&actor)),
            follows: Some(project_question.clone()),
            ..project
        };
        let (host_question, asked) = questions::ask(&pool, &host, options).await.unwrap();
        if shown {
            let reply_id = format!("reply:{request_id}");
            transcript::append(
                &pool,
                transcript::Role::Supervisor,
                &asked,
                &[],
                &reply_id,
                1,
            )
            .await
            .unwrap();
        }
        lifecycle::settle_cut_off(&pool).await.unwrap();
        let left: Vec<(String, String)> = sqlx::query_as(
            "SELECT question_id, status FROM supervisor_questions
              WHERE question_id IN (?, ?) ORDER BY rowid",
        )
        .bind(&project_question)
        .bind(&host_question)
        .fetch_all(&pool)
        .await
        .unwrap();
        // The run that follows finds the answer it recorded.
        let mut expected = vec![(project_question, "answered".to_owned())];
        if shown {
            expected.push((host_question, "open".to_owned()));
        }
        assert_eq!(left, expected, "{adapter}");
    }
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
async fn admit_goal(pool: &SqlitePool, source_message_id: &str, run_state: &str) -> String {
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

/// Cataly rule 35: at most 5 requests in the notice and how many more, at most 3 continuations
/// per request, requests older than 30 minutes dropped, and only the 200 newest counted.
#[tokio::test]
async fn the_lead_continues_with_open_requests_under_catalys_limits() {
    let pool = memory_pool_long_timeout().await;
    for n in 0..7 {
        unanswered(
            &pool,
            "telegram:42",
            &format!("telegram:42:{n}"),
            7 - n,
            &format!("request {n}"),
        )
        .await;
    }
    // Too old, still waiting for its own turn, stopped by the owner, or possibly delivered:
    // none of them is listed.
    unanswered(&pool, "telegram:42", "telegram:42:old", 31, "old request").await;
    open_obligation(
        &pool,
        "telegram",
        "telegram:42",
        "telegram:42:queued",
        Some("42"),
        None,
    )
    .await
    .unwrap();
    let stopped = unanswered(&pool, "telegram:42", "telegram:42:stopped", 1, "stopped").await;
    sqlx::query("UPDATE owner_answer_obligations SET turn_status = ? WHERE id = ?")
        .bind(STOPPED)
        .bind(stopped)
        .execute(&pool)
        .await
        .unwrap();
    unanswered(&pool, "telegram:42", "telegram:42:doubt", 1, "in doubt").await;
    OpenRequest::hold(&pool, "telegram", "telegram:42:doubt")
        .settle(
            Some(&crate::chat::telegram::Telegram::session("42")),
            TurnEnd::Answer("maybe"),
        )
        .await;
    sqlx::query("UPDATE chat_outbox SET send_uncertain_at = created_at")
        .execute(&pool)
        .await
        .unwrap();
    // Another conversation's request is its own lead's.
    unanswered(&pool, "telegram:43", "telegram:43:1", 1, "elsewhere").await;

    let now = Utc::now();
    let first = take_continuation(&pool, "telegram", "telegram:42", None, now)
        .await
        .unwrap()
        .expect("a continuation");
    assert_eq!(first.requests.len(), 7);
    let listed: Vec<&str> = first
        .notice
        .lines()
        .filter(|line| line.starts_with("- "))
        .collect();
    assert_eq!(listed.len(), NOTICE_LIMIT, "{}", first.notice);
    assert!(
        listed[0].contains("\"request 6\""),
        "newest first: {}",
        first.notice
    );
    assert!(first.notice.ends_with("(+2 more)"), "{}", first.notice);
    for excluded in ["old request", "stopped", "in doubt", "elsewhere", "queued"] {
        assert!(
            !first.notice.contains(excluded),
            "{excluded}: {}",
            first.notice
        );
    }
    // Two more continuations, then each request has had its three.
    assert!(
        take_continuation(&pool, "telegram", "telegram:42", None, now)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        take_continuation(&pool, "telegram", "telegram:42", None, now)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        take_continuation(&pool, "telegram", "telegram:42", None, now)
            .await
            .unwrap()
            .is_none()
    );
    // A delivered continuation answers every request it listed.
    let pool = memory_pool_long_timeout().await;
    unanswered(&pool, "telegram:42", "telegram:42:a", 1, "a").await;
    let continuation = take_continuation(&pool, "telegram", "telegram:42", None, Utc::now())
        .await
        .unwrap()
        .unwrap();
    let session = crate::chat::telegram::Telegram::session("42");
    continuation
        .settle(&pool, &session, TurnEnd::Answer("here"))
        .await;
    sqlx::query("UPDATE chat_outbox SET delivered_at = created_at")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        take_continuation(&pool, "telegram", "telegram:42", None, Utc::now())
            .await
            .unwrap()
            .is_none()
    );
    let answered: Option<String> = sqlx::query_scalar("SELECT answered_at FROM owner_answer_obligations WHERE source_message_id = 'telegram:42:a'")
        .fetch_one(&pool).await.unwrap();
    assert!(answered.is_some());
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
