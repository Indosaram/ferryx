//! What every messenger's inbound message goes through before a turn: the owner check, one
//! handling per message however often or in whatever order it is redelivered ([`take`], the one
//! dedupe store of all messengers), forwards as
//! quoted text, and a reply to a notice as that pane's answer. The turn itself, question
//! matching and delivery are [`super::owner_turn`]'s.
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, PoisonError};

use sqlx::SqlitePool;

use super::adapter::ChannelAdapter;
use super::owner_turn::quote_forwarded;
use crate::agent_control::AgentControl;

/// How long a taken message is remembered; no messenger redelivers after this.
const SEEN_DAYS: i64 = 7;
/// This process, in the record of a message it is still handling.
static INSTANCE: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());

/// Taken messages this process gave back ([`release`]), each with the database that records it: the
/// bots of two hubs in one process may read the same chat.
static RELEASED: LazyLock<Mutex<HashSet<(PathBuf, String)>>> = LazyLock::new(Mutex::default);

/// One inbound message, normalized by its messenger.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Incoming {
    pub chat: String,
    pub message_id: String,
    pub sender: String,
    pub sender_is_bot: bool,
    /// A one-to-one chat with the bot.
    pub private: bool,
    pub text: String,
    /// The message this one replies to.
    pub reply_to: Option<String>,
    /// Who wrote it, when the sender forwarded it.
    pub forwarded_from: Option<String>,
}

/// What became of one inbound message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intake {
    /// Not the owner's, or empty.
    Ignored,
    /// Already taken.
    Duplicate,
    /// A reply to a notice, delivered to that notice's pane.
    NoticeReply,
    /// The owner's message for a turn. `prompt` is what the engine reads; a forward is quoted
    /// and not `owner_authored`. The message is taken but not yet kept: the caller calls
    /// [`keep`] once its request is durable or it is answered.
    Turn {
        prompt: String,
        owner_authored: bool,
    },
}

pub async fn intake(
    pool: &SqlitePool,
    control: Option<&dyn AgentControl>,
    adapter: &dyn ChannelAdapter,
    owner_id: &str,
    message: &Incoming,
) -> Intake {
    if !adapter.is_owner(message, owner_id) {
        return Intake::Ignored;
    }
    let text = message.text.trim();
    if text.is_empty() {
        return Intake::Ignored;
    }
    let platform = adapter.id();
    if !take(pool, platform, &message.chat, &message.message_id).await {
        return Intake::Duplicate;
    }
    // Someone else's words never reach a pane, even as a reply to a notice.
    if let Some(origin) = &message.forwarded_from {
        return Intake::Turn {
            prompt: quote_forwarded(origin, text),
            owner_authored: false,
        };
    }
    if let (Some(control), Some(notice)) = (control, &message.reply_to) {
        if super::notice_reply::deliver_watch_reply(
            control,
            pool,
            platform,
            &message.chat,
            notice,
            text,
        )
        .await
        {
            keep(pool, platform, &message.chat, &message.message_id).await;
            return Intake::NoticeReply;
        }
    }
    Intake::Turn {
        prompt: text.to_owned(),
        owner_authored: true,
    }
}

/// The record id of a message. Slack keeps `channel/ts`, the form checkpoint imports write.
fn record_id(platform: &str, chat: &str, message_id: &str) -> String {
    if platform == "slack" {
        format!("{chat}/{message_id}")
    } else {
        format!("{platform}:{chat}/{message_id}")
    }
}

fn database(pool: &SqlitePool) -> PathBuf {
    pool.connect_options().get_filename().to_owned()
}

/// Takes the message for this process; false when it is already kept or being handled here. A
/// message another process took and never [`keep`]-ed (it crashed) is taken again. When the
/// record cannot be written the message is taken anyway, so the owner is not left unanswered.
pub async fn take(pool: &SqlitePool, platform: &str, chat: &str, message_id: &str) -> bool {
    let id = record_id(platform, chat, message_id);
    let released = RELEASED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&(database(pool), id.clone()));
    let now = chrono::Utc::now();
    // `<time>` once kept, `<time> <instance>` while in flight.
    let mine = format!("{} {}", now.to_rfc3339(), *INSTANCE);
    let written = async {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS slack_inbound_seen (id TEXT PRIMARY KEY NOT NULL, seen_at TEXT NOT NULL)",
        )
        .execute(pool)
        .await?;
        sqlx::query("DELETE FROM slack_inbound_seen WHERE seen_at < ?")
            .bind((now - chrono::Duration::days(SEEN_DAYS)).to_rfc3339())
            .execute(pool)
            .await?;
        sqlx::query(
            "INSERT INTO slack_inbound_seen(id, seen_at) VALUES(?, ?)
             ON CONFLICT(id) DO UPDATE SET seen_at = excluded.seen_at
             WHERE instr(seen_at, ' ') > 0 AND instr(seen_at, ?) = 0",
        )
        .bind(&id)
        .bind(&mine)
        .bind(INSTANCE.as_str())
        .execute(pool)
        .await
    }
    .await;
    match written {
        Ok(result) => released || result.rows_affected() == 1,
        Err(error) => {
            tracing::warn!(%error, platform, "an inbound message was not recorded as taken");
            true
        }
    }
}

/// Gives a taken message back, so its next delivery to this process is taken again. This needs no
/// write: a message is given back when the database takes none.
pub fn release(pool: &SqlitePool, platform: &str, chat: &str, message_id: &str) {
    RELEASED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert((database(pool), record_id(platform, chat, message_id)));
}

const PENDING_TABLE: &str = "CREATE TABLE IF NOT EXISTS slack_inbound_pending (
    id TEXT PRIMARY KEY NOT NULL, instance TEXT NOT NULL, held_at TEXT NOT NULL, payload TEXT NOT NULL)";

/// Stores a taken Slack message until it is [`keep`]-ed. Slack's backfill cursor moves with
/// later messages, so a message cut off by a crash is replayed from here ([`abandoned`]).
pub async fn hold_pending(pool: &SqlitePool, chat: &str, message_id: &str, payload: &str) {
    let written = async {
        sqlx::query(PENDING_TABLE).execute(pool).await?;
        sqlx::query(
            "INSERT OR REPLACE INTO slack_inbound_pending(id, instance, held_at, payload)
             VALUES(?, ?, ?, ?)",
        )
        .bind(record_id("slack", chat, message_id))
        .bind(INSTANCE.as_str())
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(payload)
        .execute(pool)
        .await
    }
    .await;
    if let Err(error) = written {
        tracing::warn!(%error, "an inbound slack message was not held for replay");
    }
}

/// The held Slack messages an earlier process took and never finished, oldest first.
pub async fn abandoned(pool: &SqlitePool) -> crate::error::Result<Vec<String>> {
    sqlx::query(PENDING_TABLE).execute(pool).await?;
    sqlx::query("DELETE FROM slack_inbound_pending WHERE held_at < ?")
        .bind((chrono::Utc::now() - chrono::Duration::days(SEEN_DAYS)).to_rfc3339())
        .execute(pool)
        .await?;
    Ok(sqlx::query_scalar(
        "SELECT payload FROM slack_inbound_pending WHERE instance <> ? ORDER BY held_at, id",
    )
    .bind(INSTANCE.as_str())
    .fetch_all(pool)
    .await?)
}

/// Marks a taken message as handled for good: its request is durable or it was answered.
pub async fn keep(pool: &SqlitePool, platform: &str, chat: &str, message_id: &str) {
    if let Err(error) = sqlx::query("UPDATE slack_inbound_seen SET seen_at = ? WHERE id = ?")
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(record_id(platform, chat, message_id))
        .execute(pool)
        .await
    {
        tracing::warn!(%error, platform, "an inbound message was not recorded as handled");
    }
    if platform == "slack" {
        // No table yet means nothing was ever held.
        let released = sqlx::query("DELETE FROM slack_inbound_pending WHERE id = ?")
            .bind(record_id(platform, chat, message_id))
            .execute(pool)
            .await;
        if let Err(error) = released {
            if !error.to_string().contains("no such table") {
                tracing::warn!(%error, "a held slack message was not released");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_held_slack_message_is_abandoned_only_by_a_process_that_is_gone() {
        let pool = crate::storage::memory().await.unwrap();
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
        let pool = crate::storage::memory().await.unwrap();
        assert!(take(&pool, "slack", "C-back", "1.000001").await);
        release(&pool, "slack", "C-back", "1.000001");
        // Another hub in this process read the same chat and still handles its own.
        let other = crate::storage::memory().await.unwrap();
        assert!(take(&other, "slack", "C-back", "1.000001").await);
        assert!(!take(&other, "slack", "C-back", "1.000001").await);
        assert!(take(&pool, "slack", "C-back", "1.000001").await);
        assert!(!take(&pool, "slack", "C-back", "1.000001").await);
    }

    #[tokio::test]
    async fn a_message_is_taken_once_until_the_process_that_never_kept_it_is_gone() {
        let pool = crate::storage::memory().await.unwrap();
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
}
