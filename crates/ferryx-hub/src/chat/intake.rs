//! What every messenger's inbound message goes through before a turn: the owner check, one
//! handling per message however often or in whatever order it is redelivered, forwards as
//! quoted text, and a reply to a notice as that pane's answer. The turn itself, question
//! matching and delivery are [`super::owner_turn`]'s.
use sqlx::SqlitePool;

use super::adapter::ChannelAdapter;
use super::owner_turn::quote_forwarded;
use crate::agent_control::AgentControl;

/// `hub_meta` key prefix of the messages already taken.
const SEEN_PREFIX: &str = "chat_seen:";
/// How long a taken message is remembered; no messenger redelivers after this.
const SEEN_DAYS: i64 = 7;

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
    /// and not `owner_authored`.
    Turn { prompt: String, owner_authored: bool },
}

pub async fn intake(
    pool: &SqlitePool,
    control: &dyn AgentControl,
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
    let platform = adapter.provider().as_str();
    if !claim(pool, platform, &message.chat, &message.message_id).await {
        return Intake::Duplicate;
    }
    // Someone else's words never reach a pane, even as a reply to a notice.
    if let Some(origin) = &message.forwarded_from {
        return Intake::Turn {
            prompt: quote_forwarded(origin, text),
            owner_authored: false,
        };
    }
    if let Some(notice) = &message.reply_to {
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
            return Intake::NoticeReply;
        }
    }
    Intake::Turn {
        prompt: text.to_owned(),
        owner_authored: true,
    }
}

/// Records that this message is being taken; false when it already was. When the record cannot
/// be written the message is taken anyway, so the owner is not left unanswered.
async fn claim(pool: &SqlitePool, platform: &str, chat: &str, message_id: &str) -> bool {
    let now = chrono::Utc::now();
    let written = async {
        sqlx::query("DELETE FROM hub_meta WHERE key >= ? AND key < ? AND value < ?")
            .bind(SEEN_PREFIX)
            // The first key after every key with the prefix.
            .bind("chat_seen;")
            .bind((now - chrono::Duration::days(SEEN_DAYS)).to_rfc3339())
            .execute(pool)
            .await?;
        sqlx::query("INSERT OR IGNORE INTO hub_meta(key, value) VALUES(?, ?)")
            .bind(format!("{SEEN_PREFIX}{platform}:{chat}:{message_id}"))
            .bind(now.to_rfc3339())
            .execute(pool)
            .await
    }
    .await;
    match written {
        Ok(result) => result.rows_affected() == 1,
        Err(error) => {
            tracing::warn!(%error, platform, "an owner message was not recorded as taken");
            true
        }
    }
}
