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
