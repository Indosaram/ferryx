//! Every message the supervisor put in a messenger, whoever wrote it, with the questions it shows.
//!
//! The functions that send to a messenger's API record here ([`record`]) and nothing above them
//! does: Slack's two JSON calls, Telegram's `call` and file upload, and Discord's `post_one` and
//! file upload. A new sender goes through one of them, so [`crate::supervisor::questions`] always
//! knows the newest post of a conversation.
use sqlx::{SqliteConnection, SqlitePool};

use crate::running_bot::BotSlot;
use crate::storage::now_rfc3339;

/// The questions of a line that only says a turn is still at work ("Still thinking ...",
/// "Working on ..."), as a JSON list. It says nothing the owner answers, so it is no post and
/// hides no question. It names no question, so an older hub reads it as a post that shows none.
pub const STATUS_LINE: &str = r#"[""]"#;

static POOL: BotSlot<SqlitePool> = BotSlot::new();

tokio::task_local! {
    /// The store when the sender brings one, and the questions of the queued message being posted
    /// when they are known.
    static CARRIED: (Option<SqlitePool>, Option<String>);
}

/// The hub store every post of the running bot is recorded in.
pub fn install_pool(pool: SqlitePool) {
    POOL.set(pool);
}

/// Runs `post`, whose messages show the questions `asks` (a JSON list), or with `None` those
/// each message's own text asks. `post` is a whole delivery, so it is kept on the heap: the
/// callers that hold this future and each scope around it would copy it on their stack.
pub fn carrying<F: std::future::Future>(
    pool: &SqlitePool,
    asks: Option<String>,
    post: F,
) -> impl std::future::Future<Output = F::Output> {
    CARRIED.scope((Some(pool.clone()), asks), Box::pin(post))
}

/// Runs `post`, which sends a [`STATUS_LINE`].
pub fn status_line<F: std::future::Future>(
    post: F,
) -> impl std::future::Future<Output = F::Output> {
    CARRIED.scope((None, Some(STATUS_LINE.to_owned())), Box::pin(post))
}

/// The question ids `text` names.
pub fn question_ids(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_ascii_hexdigit() || c == '-'))
        .filter(|word| word.len() == 36 && uuid::Uuid::parse_str(word).is_ok())
}

/// The open questions `text` asks, as a JSON list: a question carries its id wherever it is shown
/// ([`render`]). Read when `text` is queued or posted, to link that post to them.
pub async fn asked_in(conn: &mut SqliteConnection, text: &str) -> sqlx::Result<String> {
    let named: Vec<&str> = question_ids(text).collect();
    if named.is_empty() {
        return Ok("[]".to_owned());
    }
    sqlx::query_scalar(
        "SELECT json_group_array(question_id) FROM supervisor_questions
          WHERE status = 'open' AND question_id IN (SELECT value FROM json_each(?))",
    )
    .bind(serde_json::json!(named).to_string())
    .fetch_one(conn)
    .await
}

/// Keeps `message` as the first one that showed each question of `asks`: an older hub, started
/// again after this one, reads it there.
pub async fn note_first_message(
    conn: &mut SqliteConnection,
    platform: &str,
    channel_id: &str,
    message: Option<&str>,
    asks: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE supervisor_questions SET question_message_ts = ?
          WHERE adapter = ? AND channel_id = ? AND question_message_ts IS NULL
            AND question_id IN (SELECT value FROM json_each(?))",
    )
    .bind(message)
    .bind(platform)
    .bind(channel_id)
    .bind(asks)
    .execute(conn)
    .await?;
    Ok(())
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

/// Records `post`, on a task of its own: a sender awaits this at the bottom of its whole delivery,
/// where the write would overflow the 2 MiB stack of a default thread, and a message the messenger
/// took is recorded even when its sender is dropped. Without a store the post is only not recorded.
pub async fn record(post: Post<'_>) {
    let (pool, asks) = CARRIED.try_with(Clone::clone).unwrap_or_default();
    if asks.as_deref() == Some(STATUS_LINE) {
        return;
    }
    let Some(pool) = pool.or_else(|| POOL.get()) else {
        return;
    };
    let platform = post.platform.to_owned();
    let channel = post.channel.to_owned();
    let thread = post.thread.map(str::to_owned);
    let message = post.message.map(str::to_owned);
    let text = post.text.to_owned();
    let recorded = crate::running_bot::spawn(async move {
        let post = Post {
            platform: &platform,
            channel: &channel,
            thread: thread.as_deref(),
            message: message.as_deref(),
            text: &text,
        };
        store(&pool, asks, &post).await
    });
    let error = match recorded.await {
        Ok(Ok(())) => return,
        Ok(Err(error)) => error.to_string(),
        Err(error) => error.to_string(),
    };
    tracing::error!(
        %error,
        platform = post.platform,
        channel = post.channel,
        "a supervisor post was not recorded"
    );
}

async fn store(pool: &SqlitePool, asks: Option<String>, post: &Post<'_>) -> crate::Result<()> {
    let mut conn = pool.acquire().await?;
    let asks = match asks {
        Some(asks) => asks,
        None => asked_in(&mut conn, post.text).await?,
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
    note_first_message(&mut conn, post.platform, post.channel, post.message, &asks)
        .await?;
    Ok(())
}

/// Forgets a message the supervisor deleted: nobody reads it any more. On a task of its own, as
/// [`record`].
pub async fn forget(platform: &str, channel: &str, message: &str) {
    let Some(pool) = CARRIED
        .try_with(|(pool, _)| pool.clone())
        .unwrap_or_default()
        .or_else(|| POOL.get())
    else {
        return;
    };
    let forgotten = (platform.to_owned(), channel.to_owned(), message.to_owned());
    let deleted = crate::running_bot::spawn(async move {
        let (platform, channel, message) = forgotten;
        sqlx::query(
            "DELETE FROM chat_posts WHERE platform = ? AND channel_id = ? AND message_id = ?",
        )
        .bind(platform)
        .bind(channel)
        .bind(message)
        .execute(&pool)
        .await
    });
    let error = match deleted.await {
        Ok(Ok(_)) => return,
        Ok(Err(error)) => error.to_string(),
        Err(error) => error.to_string(),
    };
    tracing::warn!(%error, platform, channel, "a deleted post was not forgotten");
}

/// Stores a message `message` of `channel` that shows `questions`, for a stand-in messenger that
/// returns no message id.
#[cfg(any(test, feature = "test-support"))]
pub async fn store_shown(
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
