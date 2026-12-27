use ferryx_hub_core::agent_control::AgentControl as _;
use ferryx_hub_engine::chat::adapter::ChannelAdapter as _;
use ferryx_hub_engine::chat::intake::*;

#[tokio::test]
async fn a_held_slack_message_is_abandoned_only_by_a_process_that_is_gone() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    hold_pending(&pool, "C1", "1.000001", "first").await;
    assert!(abandoned(&pool).await.unwrap().is_empty());
    sqlx::query("UPDATE slack_inbound_pending SET instance = 'dead-process'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(abandoned(&pool).await.unwrap(), ["first"]);
    keep(&pool, "slack", "C1", "1.000001").await;
    assert!(abandoned(&pool).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_message_given_back_is_taken_once_more() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    assert!(take(&pool, "slack", "C-back", "1.000001").await);
    release(&pool, "slack", "C-back", "1.000001");
    // Another hub in this process read the same chat and still handles its own.
    let other = ferryx_hub_core::storage::memory().await.unwrap();
    assert!(take(&other, "slack", "C-back", "1.000001").await);
    assert!(!take(&other, "slack", "C-back", "1.000001").await);
    assert!(take(&pool, "slack", "C-back", "1.000001").await);
    assert!(!take(&pool, "slack", "C-back", "1.000001").await);
}

#[tokio::test]
async fn a_message_is_taken_once_until_the_process_that_never_kept_it_is_gone() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    assert!(take(&pool, "slack", "C1", "1.000001").await);
    assert!(!take(&pool, "slack", "C1", "1.000001").await);
    assert!(take(&pool, "slack", "C2", "1.000001").await);
    assert!(take(&pool, "telegram", "C1", "1.000001").await);
    // A crash left this one in flight: the next process answers it.
    sqlx::query("UPDATE slack_inbound_seen SET seen_at = ? WHERE id = 'C1/1.000001'")
        .bind(format!("{} dead-process", chrono::Utc::now().to_rfc3339()))
        .execute(&pool)
        .await
        .unwrap();
    assert!(take(&pool, "slack", "C1", "1.000001").await);
    // A kept message is never replayed, by this process or a later one.
    keep(&pool, "slack", "C1", "1.000001").await;
    assert!(!take(&pool, "slack", "C1", "1.000001").await);
    let kept: String =
        sqlx::query_scalar("SELECT seen_at FROM slack_inbound_seen WHERE id = 'C1/1.000001'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!kept.contains(' '), "{kept}");
}
