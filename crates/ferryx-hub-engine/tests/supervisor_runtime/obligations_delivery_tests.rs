//! An owner request stays open until its answer is delivered on Slack.
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ferryx_hub_engine::supervisor::obligations::*;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;
#[cfg(feature = "hub-slack")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{sleep_until, Instant};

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
    ferryx_hub_engine::storage::migrate(&pool).await.unwrap();
    pool
}

async fn setup() -> (SqlitePool, i64) {
    let pool = memory_pool_long_timeout().await;
    let id = open_obligation(&pool, "slack", "C1", "M1", Some("C1"), Some("T1"))
        .await
        .unwrap();
    (pool, id)
}

#[cfg(feature = "hub-slack")]
fn thread() -> ferryx_hub_engine::chat::session::SessionKey {
    ferryx_hub_engine::chat::session::SessionKey::new(
        "slack",
        None::<String>,
        "C1",
        Some("T1"),
        "owner",
    )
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

#[cfg(feature = "hub-slack")]
fn texts(calls: &ferryx_hub_engine::chat::slack_web::mock::Calls) -> Vec<String> {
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
    use ferryx_hub_engine::chat::slack::with_test_api;
    use ferryx_hub_engine::chat::slack_web::mock::serve_scripted;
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
    use ferryx_hub_engine::chat::slack::with_test_api;
    use ferryx_hub_engine::chat::slack_web::mock::serve_scripted;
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
        assert_eq!(
            ferryx_hub_engine::chat::reply::flush_pending(&pool)
                .await
                .unwrap(),
            1
        );
    })
    .await;
    let ob = load(&pool, id).await.unwrap().unwrap();
    assert!(ob.answered_at.is_some(), "{ob:?}");
    assert_eq!(ob.delivery_state, "delivered");
    assert_eq!(texts(&calls), ["the answer", "the answer"]);
}

/// A failed turn never answers the owner. He is told once, the turn runs again after its wait,
/// and he is told once more when the hub gives up.
#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn a_failed_turn_runs_again_and_tells_the_owner_twice_at_most() {
    use ferryx_hub_engine::chat::slack::with_test_api;
    use ferryx_hub_engine::chat::slack_web::mock::serve_scripted;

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

/// A request that waited past the retry window ends with a word to the owner, not in silence.
#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn a_request_past_its_window_is_given_up_aloud() {
    use ferryx_hub_engine::chat::slack::with_test_api;
    use ferryx_hub_engine::chat::slack_web::mock::serve_scripted;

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
            Some(&ferryx_hub_engine::chat::telegram::Telegram::session("42")),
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
    let session = ferryx_hub_engine::chat::telegram::Telegram::session("42");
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
    let resume = Resume::Telegram(Resume::stored(
        &ferryx_hub_engine::chat::telegram::OwnerText {
            chat: chat.into(),
            message_id,
            text: text.into(),
            owner_authored: true,
            files: Vec::new(),
            reply_to: None,
            bot: String::new(),
        },
    ));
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
    use ferryx_hub_engine::supervisor::owner_commands::SETTLE_WITHIN;
    let control: Arc<dyn ferryx_hub_engine::agent_control::AgentControl> =
        Arc::new(ferryx_hub_engine::agent_control::RecordingControl::default());
    let due = take_due(pool, Utc::now()).await.unwrap();
    let left = SETTLE_WITHIN
        .scope(Duration::ZERO, carry_out_commands(pool, &control, due))
        .await;
    assert!(left.is_empty(), "every request was a command");
}

/// The hub ends with several commands still waiting: the next one carries them out in the order
/// the owner said them, so his last word stays.
#[tokio::test]
async fn commands_cut_off_together_are_carried_out_in_order() {
    use ferryx_hub_engine::supervisor::owner_commands::is_stopped;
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
    use ferryx_hub_engine::supervisor::owner_commands::is_stopped;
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
    let commands = take_due_commands(&pool, Utc::now()).await.unwrap();
    let texts: Vec<&str> = commands.iter().map(|due| due.text.as_str()).collect();
    assert_eq!(texts, ["status"]);
    let due = take_due(&pool, Utc::now()).await.unwrap();
    let conversations = by_conversation(due);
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
    use ferryx_hub_engine::chat::slack_turn::{install, Admitted, SlackTurnConfig};
    let pool = memory_pool_long_timeout().await;
    let resume = Resume::Slack(Resume::stored(&Admitted {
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
    let bot = ferryx_hub_engine::running_bot::BotScope::open(Default::default(), None);
    bot.scope(async {
        assert!(take_due(&pool, Utc::now()).await.unwrap().is_empty());
        let commands = take_due_commands(&pool, Utc::now());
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

/// A failure is told with the work its message had already registered, at the first failure and
/// when the hub gives up, and never asks for the message again.
#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn a_failed_request_names_the_work_it_registered() {
    use ferryx_hub_engine::chat::slack::with_test_api;
    use ferryx_hub_engine::chat::slack_web::mock::serve_scripted;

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
    use ferryx_hub_engine::supervisor::{admission, app_work, questions, ChannelProvider};

    let pool = memory_pool_long_timeout().await;
    admit_goal(&pool, "app:worked", "running").await;
    let owner = admission::installation_owner(&pool).await.unwrap();
    let identity = ferryx_hub_engine::supervisor::identity_of(&pool, &owner)
        .await
        .unwrap();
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
            ferryx_hub_engine::supervisor::work_call::WorkerPreference::Any,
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
                resume: Some(&Resume::Telegram(Resume::stored(
                    &ferryx_hub_engine::chat::telegram::OwnerText {
                        chat: "42".into(),
                        message_id: 1,
                        text: "other".into(),
                        owner_authored: true,
                        files: Vec::new(),
                        reply_to: None,
                        bot: String::new(),
                    },
                ))),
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
    use ferryx_hub_engine::supervisor::{
        admission, app_work, questions, transcript, ChannelProvider,
    };

    let pool = memory_pool_long_timeout().await;
    admit_goal(&pool, "app:earlier", "running").await;
    let owner = admission::installation_owner(&pool).await.unwrap();
    let identity = ferryx_hub_engine::supervisor::identity_of(&pool, &owner)
        .await
        .unwrap();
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
            ferryx_hub_engine::supervisor::work_call::WorkerPreference::Any,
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
        settle_cut_off(&pool).await.unwrap();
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

/// A goal the request admitted, with its lane title, in `run_state`.
async fn admit_goal(pool: &SqlitePool, source_message_id: &str, run_state: &str) -> String {
    use ferryx_hub_engine::supervisor::{bind_project_host, create_project, ensure_identity};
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
    let actor = ferryx_hub_engine::supervisor::admission::ActorContext {
        principal: "desktop:owner".into(),
        source_adapter: ferryx_hub_engine::supervisor::ChannelProvider::DESKTOP,
        source_message_id: source_message_id.into(),
        source_body: "Fix the release build".into(),
        original_body: None,
        channel_binding_id: None,
        choices: ferryx_hub_engine::supervisor::admission::OwnerChoices {
            project_id: Some(project),
            ..Default::default()
        },
    };
    let work = ferryx_hub_engine::supervisor::app_work::submit_from_call(
        "Fix the release build",
        &[r#"the release build passes | check: command ["cargo","build","--release"]"#.to_owned()],
        &[],
        ferryx_hub_engine::supervisor::work_call::WorkerPreference::Any,
        &actor,
    )
    .unwrap();
    let outcome = ferryx_hub_engine::supervisor::admission::handle_message(
        pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        &actor,
        Some(&work),
        false,
    )
    .await
    .unwrap();
    let goal_id = match outcome {
        ferryx_hub_engine::supervisor::admission::SubmitOutcome::Admitted(work)
        | ferryx_hub_engine::supervisor::admission::SubmitOutcome::AwaitingOwner(work) => {
            work.receipt.goal_id
        }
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
