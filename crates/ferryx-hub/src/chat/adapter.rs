//! What differs between messengers, and nothing else. The outbox ([`super::reply`]), notices and
//! owner replies ask the adapter registered for a platform; a platform with no adapter here has
//! no messenger.
use async_trait::async_trait;
use serde_json::Value;
use sqlx::SqlitePool;

use super::intake::Incoming;
use super::reply::PostedMessage;
use super::session::SessionKey;
use super::slack::SlackSend;
use crate::error::Result;
use crate::sessions::watch::ApprovalCard;
use crate::supervisor::ChannelProvider;

/// What a messenger can do; the shared code uses only these to decide how to deliver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Abilities {
    pub threads: bool,
    /// Approval options can be posted as buttons; without them they are numbered.
    pub buttons: bool,
    pub edit: bool,
    pub files: bool,
    pub typing: bool,
    /// The longest one message may be, counted in [`Abilities::unit`].
    pub max_text: usize,
    pub unit: LengthUnit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LengthUnit {
    Bytes,
    Chars,
    Utf16,
}

impl LengthUnit {
    fn of(self, ch: char) -> usize {
        match self {
            Self::Bytes => ch.len_utf8(),
            Self::Chars => 1,
            Self::Utf16 => ch.len_utf16(),
        }
    }
}

/// Splits `text` into parts of at most `max` units, at the last line break of a full part when
/// one is in its second half, else exactly at the limit. Blank parts are dropped.
pub fn split_text(text: &str, max: usize, unit: LengthUnit) -> Vec<String> {
    let measure = |part: &str| part.chars().map(|ch| unit.of(ch)).sum::<usize>();
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut units = 0usize;
    for ch in text.chars() {
        let width = unit.of(ch);
        if units + width > max {
            match current.rfind('\n').filter(|at| *at > current.len() / 2) {
                Some(at) => {
                    let rest = current[at + 1..].to_owned();
                    current.truncate(at);
                    parts.push(std::mem::take(&mut current));
                    units = measure(&rest);
                    current = rest;
                }
                None => {
                    parts.push(std::mem::take(&mut current));
                    units = 0;
                }
            }
        }
        current.push(ch);
        units += width;
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts.retain(|part| !part.trim().is_empty());
    parts
}

/// One messenger's transport.
#[async_trait]
pub trait ChannelAdapter: Send + Sync {
    fn provider(&self) -> ChannelProvider;

    /// Whether this build carries the messenger's transport.
    fn available(&self) -> bool;

    fn abilities(&self) -> Abilities;

    /// Whether `message` was written by the owner, whose id on this messenger is `owner_id`.
    fn is_owner(&self, message: &Incoming, owner_id: &str) -> bool {
        !message.sender_is_bot && !owner_id.is_empty() && message.sender == owner_id
    }

    /// The parts an outbox text posts as. A `card` carries its own layout and stays whole.
    fn split(&self, text: &str, card: bool) -> Vec<String> {
        let _ = card;
        let abilities = self.abilities();
        split_text(text, abilities.max_text, abilities.unit)
    }

    /// Whether a reply is first posted through the claimed, part-by-part outbox path, so a
    /// failed part is retried without repeating the ones before it.
    fn posts_in_parts(&self) -> bool {
        true
    }

    /// Posts `text` into the session and names the first message it landed as. `None` when
    /// nothing was sent: no token, a standby, or a build without the transport.
    async fn send(&self, session: &SessionKey, text: &str) -> Result<Option<PostedMessage>>;

    /// Posts one outbox part with its stored buttons, saying whether a retry is safe.
    async fn send_part(&self, session: &SessionKey, part: &str, buttons: Option<Value>)
        -> SlackSend;

    /// Posts `text` where the owner wrote `message_id`.
    async fn reply(&self, channel: &str, message_id: &str, text: &str) -> Result<()>;

    /// The answer buttons of `card`, in the form [`ChannelAdapter::send_part`] takes them.
    fn buttons(&self, text: &str, card: &ApprovalCard) -> Option<Value> {
        let _ = (text, card);
        None
    }

    /// Remembers what a click on [`ChannelAdapter::buttons`] needs.
    async fn remember_buttons(
        &self,
        conn: &mut sqlx::SqliteConnection,
        card: &ApprovalCard,
    ) -> Result<()> {
        let _ = (conn, card);
        Ok(())
    }

    /// The notice text of `card`: where there are no buttons its options are numbered.
    fn notice_text(&self, text: &str, card: &ApprovalCard) -> String {
        if self.abilities().buttons || card.options.is_empty() {
            return text.to_owned();
        }
        let options: Vec<String> = card
            .options
            .iter()
            .enumerate()
            .map(|(index, option)| format!("{}. {option}", index + 1))
            .collect();
        format!("{text}\n\n{}", options.join("\n"))
    }

    /// Posts a notice with its approval options into the chat and settles outbox row `id`.
    async fn send_card(
        &self,
        pool: &SqlitePool,
        id: i64,
        session: &SessionKey,
        text: &str,
        card: &ApprovalCard,
    ) -> Result<()> {
        let text = self.notice_text(text, card);
        sqlx::query("UPDATE chat_outbox SET text = ? WHERE id = ?")
            .bind(crate::outbound_redact::redact(&text))
            .bind(id)
            .execute(pool)
            .await?;
        super::reply::deliver_in_parts(pool, id, session, &text).await;
        Ok(())
    }

    /// What follows outbox row `id` once every part of it is posted. Best effort: the text is
    /// delivered, so a failure is only logged.
    async fn delivered(
        &self,
        pool: &SqlitePool,
        id: i64,
        session: &SessionKey,
        posted: &PostedMessage,
        plain: bool,
    ) {
        let _ = (pool, id, session, posted, plain);
    }
}

/// Every messenger with an implementation.
pub(super) static ADAPTERS: &[&dyn ChannelAdapter] = &[
    &super::slack::SlackAdapter,
    &super::telegram::TelegramAdapter,
    &super::discord::DiscordAdapter,
];

/// The adapter of the messenger named `platform`.
pub fn adapter_for(platform: &str) -> Option<&'static dyn ChannelAdapter> {
    ADAPTERS
        .iter()
        .copied()
        .find(|adapter| platform.eq_ignore_ascii_case(adapter.provider().as_str()))
}

/// The messengers this build can use.
pub fn available() -> impl Iterator<Item = &'static dyn ChannelAdapter> {
    ADAPTERS.iter().copied().filter(|adapter| adapter.available())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_split_at_the_limit_in_the_messengers_unit() {
        let parts = split_text(&"a".repeat(9000), 4096, LengthUnit::Utf16);
        assert_eq!(
            parts.iter().map(String::len).collect::<Vec<_>>(),
            [4096, 4096, 808]
        );
        // A line break in the second half of a full part is where it is cut.
        let text = format!("{}\n{}", "b".repeat(3000), "c".repeat(3000));
        let parts = split_text(&text, 4096, LengthUnit::Utf16);
        assert_eq!(parts, ["b".repeat(3000), "c".repeat(3000)]);
        // An emoji is two UTF-16 units and one character.
        let emoji = "😀".repeat(2049);
        let count = |unit, max| {
            split_text(&emoji, max, unit)
                .iter()
                .map(|part| part.chars().count())
                .collect::<Vec<_>>()
        };
        assert_eq!(count(LengthUnit::Utf16, 4096), [2048, 1]);
        assert_eq!(count(LengthUnit::Chars, 2000), [2000, 49]);
        assert!(split_text("  ", 10, LengthUnit::Chars).is_empty());
        assert_eq!(split_text("hi", 10, LengthUnit::Chars), ["hi"]);
    }
}
