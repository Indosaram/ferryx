use chrono::{DateTime, Timelike, Utc};
use ferryx_hub_engine::autonomy::*;
use ferryx_hub_engine::effect::{classify_command, requires_always_ask, Effect};
use ferryx_hub_engine::error::{HubError, Result};
use ferryx_hub_engine::storage::now_rfc3339;
use serde_json::json;
use serde_json::Value;
use sqlx::SqlitePool;
use std::time::Duration;

#[tokio::test]
async fn action_loop_sets_quiet_wake_policy_for_bot_handled_items_while_owner_urgent_stays_wake() {
    // Given: a bot-handled inbox item and an owner-urgent item due within 24h.
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let now = DateTime::parse_from_rfc3339("2026-11-27T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let stamp = now.to_rfc3339();

    sqlx::query(
        "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, received_at, raw_hash, collected_at)
         VALUES('i-bot','imessage','m-bot','Ada','Bot Item','x',?,'h',?)",
    )
    .bind(&stamp)
    .bind(&stamp)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at)
         VALUES('i-bot','bot','r','open',?)",
    )
    .bind(&stamp)
    .execute(&pool)
    .await
    .unwrap();

    let action_loop = ActionLoop::new(pool.clone(), "lead").with_cap(24);

    // When: action_loop flushes the bot-handled item.
    let bot_event_id = action_loop.flush(now).await.unwrap();
    assert!(bot_event_id.is_some());

    // Then: action_loop sets wake_policy = 'quiet'.
    let bot_policy: String = sqlx::query_scalar("SELECT wake_policy FROM lane_events WHERE id = ?")
        .bind(bot_event_id.unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        bot_policy, "quiet",
        "bot-handled items must have quiet wake policy"
    );

    // When: an owner-urgent item arrives due within 24h.
    let soon = (now + chrono::Duration::hours(2)).to_rfc3339();
    ferryx_hub_engine::inbox::ingest(
        &pool,
        "i-urgent",
        "mail",
        "m-urgent",
        &format!("reply {soon}"),
        &stamp,
    )
    .await
    .unwrap();

    let judge = ferryx_hub_engine::judge::Judge::forced("owner_must_act");
    let _ = ferryx_hub_engine::inbox::classify_pending(
        &pool,
        &judge,
        now,
        "lead",
        |_id, class| async move {
            assert_eq!(class, ferryx_hub_engine::inbox::Class::Owner);
            Ok(None)
        },
    )
    .await
    .unwrap();

    // Then: owner-urgent lane event keeps wake policy.
    let urgent_policy: String =
        sqlx::query_scalar("SELECT wake_policy FROM lane_events WHERE kind = 'inbox_urgent'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        urgent_policy, "wake",
        "owner-urgent items must keep wake policy"
    );

    // When: action_loop flushes an enqueued item that is owner-urgent.
    let older = (now - chrono::Duration::minutes(35)).to_rfc3339();
    sqlx::query(
        "INSERT INTO action_loop_outcomes(item_key, kind, source, line, status, attempts, enqueued_at, updated_at)
         VALUES('inbox:stale-urgent', 'inbox_urgent', 'imessage', 'urgent item', 'enqueued', 1, ?, ?)",
    )
    .bind(&older)
    .bind(&older)
    .execute(&pool)
    .await
    .unwrap();
    let loop2 = ActionLoop::new(pool.clone(), "lead-urgent").with_cap(24);
    let urgent_event_id = loop2.flush(now).await.unwrap();
    assert!(urgent_event_id.is_some());
    let action_urgent_policy: String =
        sqlx::query_scalar("SELECT wake_policy FROM lane_events WHERE id = ?")
            .bind(urgent_event_id.unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        action_urgent_policy, "wake",
        "action_loop with owner-urgent items must set wake policy"
    );
}
