use chrono::{DateTime, Duration, Utc};
use ferryx_hub_engine::chat::adapter::{adapter_for, adapters, default_home, imported_home};
use ferryx_hub_engine::error::Result;
use ferryx_hub_engine::owner_alert::*;
use ferryx_hub_engine::storage::WriteTx;
use sqlx::SqlitePool;

/// A direct-chat KakaoTalk owner item decided at `at`, which arrived one hold earlier.
async fn chat_item(pool: &SqlitePool, id: &str, thread: &str, snippet: &str, at: DateTime<Utc>) {
    sqlx::query(
        "INSERT INTO inbox_items(id, source, source_ref, thread_ref, author, title, snippet, received_at, link, raw_hash, collected_at, room_type)
         VALUES(?,'kakao',?,?,'여신님','여신님',?,?,NULL,'h',?,'DirectChat')",
    )
    .bind(id).bind(id).bind(thread).bind(snippet)
    .bind((at - Duration::minutes(KAKAO_HOLD_MINUTES)).to_rfc3339()).bind(at.to_rfc3339())
    .execute(pool).await.unwrap();
    sqlx::query(
        "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES(?,'owner','needs you','open',?)",
    )
    .bind(id).bind(at.to_rfc3339())
    .execute(pool).await.unwrap();
}

/// A conversation's alert already posted to Slack is edited in place with the new message.
#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn e2e_a_posted_conversation_alert_is_edited_not_reposted() {
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve("B1").await;
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let now = Utc::now();
    let owner = ferryx_hub_engine::chat::session::SessionKey::new(
        "slack",
        None::<String>,
        "UOWNER",
        None::<String>,
        "UOWNER",
    );
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
        chat_item(&pool, "k1", "room-a", "빨대 있으면 가져다주세요", now).await;
        assert_eq!(sweep(&pool, &owner.storage_key(), now).await.unwrap(), 1);
        chat_item(&pool, "k2", "room-a", "잠옷도 먼저 주세요", now).await;
        assert_eq!(sweep(&pool, &owner.storage_key(), now).await.unwrap(), 1);
    })
    .await;
    let calls = calls.lock().unwrap().clone();
    let posts: Vec<_> = calls
        .iter()
        .filter(|(method, _)| method == "chat.postMessage")
        .collect();
    let edits: Vec<_> = calls
        .iter()
        .filter(|(method, _)| method == "chat.update")
        .collect();
    assert_eq!(posts.len(), 1, "{calls:?}");
    assert_eq!(edits.len(), 1, "{calls:?}");
    let posted_ts: String = sqlx::query_scalar("SELECT posted_ts FROM chat_outbox")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(edits[0].1["ts"], posted_ts.as_str());
    assert!(edits[0].1["text"]
        .as_str()
        .unwrap()
        .ends_with("↳ 잠옷도 먼저 주세요"));
    assert!(delivered(&pool, "k2").await.unwrap());
    // A reply to the edited message names the conversation's alerts.
    let refs: Vec<String> = sqlx::query_scalar(
        "SELECT alert_ref FROM delivered_alerts WHERE channel = 'UOWNER' AND message_id = ? ORDER BY alert_ref",
    )
    .bind(&posted_ts)
    .fetch_all(&pool).await.unwrap();
    assert_eq!(
        refs,
        vec![
            format!("{OBLIGATION_PREFIX}k1"),
            format!("{OBLIGATION_PREFIX}k2")
        ]
    );
}

async fn owner_item(pool: &SqlitePool, id: &str, now: DateTime<Utc>) {
    sqlx::query(
        "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, received_at, link, raw_hash, collected_at)
         VALUES(?,'imessage',?,'Bob','','call me',?,NULL,'h',?)",
    )
    .bind(id)
    .bind(format!("ref-{id}"))
    .bind(now.to_rfc3339())
    .bind(now.to_rfc3339())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES(?,'owner','needs you','open',?)",
    )
    .bind(id)
    .bind(now.to_rfc3339())
    .execute(pool)
    .await
    .unwrap();
}

/// e2e with a mock Slack API: the alert is posted to the owner DM at once
/// and only then counts as delivered.
#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn e2e_an_owner_alert_is_posted_to_slack_and_then_delivered() {
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve("B1").await;
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let now = Utc::now();
    owner_item(&pool, "im-1", now).await;
    let owner = ferryx_hub_engine::chat::session::SessionKey::new(
        "slack",
        None::<String>,
        "UOWNER",
        None::<String>,
        "UOWNER",
    );
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
        assert_eq!(sweep(&pool, &owner.storage_key(), now).await.unwrap(), 1);
    })
    .await;
    let posted = calls.lock().unwrap().clone();
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert_eq!(posted[0].0, "chat.postMessage");
    assert_eq!(posted[0].1["channel"], "UOWNER");
    assert!(posted[0].1["text"]
        .as_str()
        .unwrap()
        .contains("[문자] Bob — call me"));
    assert!(delivered(&pool, "im-1").await.unwrap());
    assert!(ferryx_hub_engine::chat::reply::pending(&pool)
        .await
        .unwrap()
        .is_empty());
}

#[cfg(feature = "hub-slack")]
async fn delivered_alert_rows(pool: &SqlitePool) -> Vec<(String, String, String)> {
    sqlx::query_as("SELECT channel, message_id, alert_ref FROM delivered_alerts ORDER BY alert_ref")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Two owner items are two Slack messages, each remembered by its own ts, so a reply to
/// one names exactly that alert.
#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn each_owner_alert_is_its_own_message_and_is_remembered_by_its_ts() {
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve("B1").await;
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let now = Utc::now();
    owner_item(&pool, "im-a", now).await;
    owner_item(&pool, "im-b", now).await;
    let owner = ferryx_hub_engine::chat::session::SessionKey::new(
        "slack",
        None::<String>,
        "UOWNER",
        None::<String>,
        "UOWNER",
    );
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
        assert_eq!(sweep(&pool, &owner.storage_key(), now).await.unwrap(), 2);
    })
    .await;
    let posted: Vec<String> = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _)| method == "chat.postMessage")
        .map(|(_, body)| body["text"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(posted.len(), 2, "{posted:?}");
    assert!(
        posted.iter().all(|text| !text.contains("건\n")),
        "{posted:?}"
    );
    let rows = delivered_alert_rows(&pool).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows
        .iter()
        .all(|(channel, ts, _)| channel == "UOWNER" && ts.starts_with("1700000000.")));
    assert_ne!(rows[0].1, rows[1].1);
    let alert =
        ferryx_hub_engine::report_feedback::alert_for_thread(&pool, "slack", "UOWNER", &rows[0].1)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(alert.alert_ref, format!("{OBLIGATION_PREFIX}im-a"));
    assert_eq!(alert.topic_key.as_deref(), Some("inbox:im-a"));
    assert_eq!(alert.sender.as_deref(), Some("Bob"));
    assert!(delivered(&pool, "im-a").await.unwrap());
    assert!(delivered(&pool, "im-b").await.unwrap());
}

/// An alert no transport took at once is remembered when the outbox retry posts it.
#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn a_retried_owner_alert_is_remembered_when_the_retry_posts_it() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let now = Utc::now();
    owner_item(&pool, "im-r", now).await;
    let owner = ferryx_hub_engine::chat::session::SessionKey::new(
        "slack",
        None::<String>,
        "UOWNER",
        None::<String>,
        "UOWNER",
    );
    assert_eq!(sweep(&pool, &owner.storage_key(), now).await.unwrap(), 1);
    let queued = delivered_alert_rows(&pool).await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].0, "outbox");
    sqlx::query("UPDATE chat_outbox SET created_at = ? WHERE delivered_at IS NULL")
        .bind((now - Duration::hours(MAX_ALERT_AGE_HOURS + 1)).to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    let (base, _calls) = ferryx_hub_engine::chat::slack_web::mock::serve("B1").await;
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
        let sent = ferryx_hub_engine::chat::reply::flush_stale(
            &pool,
            chrono::Duration::zero(),
            Duration::hours(MAX_ALERT_AGE_HOURS),
        )
        .await
        .unwrap();
        assert_eq!(sent, 1);
    })
    .await;
    let rows = delivered_alert_rows(&pool).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, "UOWNER");
    assert_eq!(rows[0].2, format!("{OBLIGATION_PREFIX}im-r"));
}

fn kakao(room_type: Option<&str>, snippet: &str) -> PendingAlert {
    PendingAlert {
        item_id: "kakao:3991252053365784577".into(),
        source: "kakao".into(),
        source_ref: "3991252053365784577".into(),
        author: Some("Ada".into()),
        title: Some("Room".into()),
        snippet: snippet.into(),
        room_type: room_type.map(str::to_owned),
        ..Default::default()
    }
}
