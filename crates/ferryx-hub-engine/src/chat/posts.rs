//! Every message the supervisor put in a messenger, whoever wrote it, with the questions it shows.
//!
//! The functions that send to a messenger's API record here ([`record`]) and nothing above them
//! does: Slack's two JSON calls, Telegram's `call` and file upload, and Discord's `post_one` and
//! file upload. A new sender goes through one of them, so [`crate::supervisor::questions`] always
//! knows the newest post of a conversation.
use sqlx::SqlitePool;

use crate::running_bot::BotSlot;
use crate::storage::now_rfc3339;
use crate::supervisor::questions;

static POOL: BotSlot<SqlitePool> = BotSlot::new();

tokio::task_local! {
    /// The store, and the questions of the queued message being posted when they are known.
    static CARRIED: (SqlitePool, Option<String>);
}

/// The hub store every post of the running bot is recorded in.
pub fn install_pool(pool: SqlitePool) {
    POOL.set(pool);
}

/// Runs `post`, whose messages show the questions `asks` (a JSON list), or with `None` those
/// each message's own text asks.
pub async fn carrying<F: std::future::Future>(
    pool: &SqlitePool,
    asks: Option<String>,
    post: F,
) -> F::Output {
    CARRIED.scope((pool.clone(), asks), post).await
}

/// One message a messenger took.
pub struct Post<'a> {
    pub platform: &'a str,
    pub channel: &'a str,
    pub thread: Option<&'a str>,
    /// The id a reply to it names; `None` when the messenger returned none.
    pub message: Option<&'a str>,
    pub text: &'a str,
}

/// Records `post`.
pub async fn record(post: Post<'_>) {
    let (pool, asks) = match CARRIED.try_with(Clone::clone) {
        Ok(carried) => carried,
        Err(_) => match POOL.get() {
            Some(pool) => (pool, None),
            None => return,
        },
    };
    if let Err(error) = store(&pool, asks, &post).await {
        tracing::error!(
            %error,
            platform = post.platform,
            channel = post.channel,
            "a supervisor post was not recorded"
        );
    }
}

async fn store(pool: &SqlitePool, asks: Option<String>, post: &Post<'_>) -> crate::Result<()> {
    let mut conn = pool.acquire().await?;
    let asks = match asks {
        Some(asks) => asks,
        None => questions::asked_in(&mut conn, post.text).await?,
    };
    sqlx::query(
        "INSERT INTO chat_posts(platform, channel_id, thread_id, message_id, posted_at, asks_json)
         VALUES(?, ?, ?, ?, ?, ?)
         ON CONFLICT(platform, channel_id, message_id) DO UPDATE
            SET thread_id = excluded.thread_id, posted_at = excluded.posted_at,
                asks_json = excluded.asks_json",
    )
    .bind(post.platform)
    .bind(post.channel)
    .bind(post.thread)
    .bind(post.message)
    .bind(now_rfc3339())
    .bind(&asks)
    .execute(&mut *conn)
    .await?;
    questions::note_first_message(&mut conn, post.platform, post.channel, post.message, &asks)
        .await?;
    Ok(())
}

/// Forgets a message the supervisor deleted: nobody reads it any more.
pub async fn forget(platform: &str, channel: &str, message: &str) {
    let Some(pool) = CARRIED
        .try_with(|(pool, _)| pool.clone())
        .ok()
        .or_else(|| POOL.get())
    else {
        return;
    };
    let deleted = sqlx::query(
        "DELETE FROM chat_posts WHERE platform = ? AND channel_id = ? AND message_id = ?",
    )
    .bind(platform)
    .bind(channel)
    .bind(message)
    .execute(&pool)
    .await;
    if let Err(error) = deleted {
        tracing::warn!(%error, platform, channel, "a deleted post was not forgotten");
    }
}

/// Stores a message `message` of `channel` that shows `questions`, for a stand-in messenger that
/// returns no message id.
#[cfg(test)]
pub(crate) async fn store_shown(
    pool: &SqlitePool,
    platform: &str,
    channel: &str,
    thread: Option<&str>,
    message: &str,
    questions: &[String],
) {
    let post = Post {
        platform,
        channel,
        thread,
        message: Some(message),
        text: "",
    };
    let asks = serde_json::json!(questions).to_string();
    store(pool, Some(asks), &post).await.unwrap();
}
