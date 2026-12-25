//! The contract every registered messenger keeps with the shared intake and outbox.
use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use serde_json::Value;
use sqlx::SqlitePool;

use super::adapter::{adapter_for, available, Abilities, ChannelAdapter, ADAPTERS};
use super::intake::{intake, Incoming, Intake};
use super::reply::{
    deliver_stored_posted, enqueue, note_owner_address, PostedMessage, STAND_IN,
};
use super::session::SessionKey;
use super::slack::SlackSend;
use crate::agent_control::RecordingControl;
use crate::supervisor::ChannelProvider;
use crate::HubError;

const OWNER: &str = "4242";

fn from(sender: &str, message_id: &str, text: &str) -> Incoming {
    Incoming {
        chat: "4242".into(),
        message_id: message_id.into(),
        sender: sender.into(),
        private: true,
        text: text.into(),
        ..Incoming::default()
    }
}

async fn take(pool: &SqlitePool, adapter: &dyn ChannelAdapter, message: &Incoming) -> Intake {
    let control = RecordingControl::default();
    intake(pool, Some(&control), adapter, OWNER, message).await
}

fn turn(text: &str) -> Intake {
    Intake::Turn {
        prompt: text.into(),
        owner_authored: true,
    }
}

#[tokio::test]
async fn a_message_is_taken_once_in_any_order_and_across_a_reconnect() {
    let pool = crate::storage::memory().await.unwrap();
    for &adapter in ADAPTERS {
        let later = from(OWNER, "12", "second");
        let earlier = from(OWNER, "11", "first");
        assert_eq!(take(&pool, adapter, &later).await, turn("second"));
        assert_eq!(take(&pool, adapter, &earlier).await, turn("first"));
        // A reconnect redelivers both; the record outlives the connection.
        assert_eq!(take(&pool, adapter, &later).await, Intake::Duplicate);
        assert_eq!(take(&pool, adapter, &earlier).await, Intake::Duplicate);
    }
}

#[tokio::test]
async fn only_the_owner_gets_a_turn_and_a_forward_is_read_only() {
    let pool = crate::storage::memory().await.unwrap();
    for &adapter in ADAPTERS {
        let stranger = from("999", "1", "stop everything");
        assert_eq!(take(&pool, adapter, &stranger).await, Intake::Ignored);
        let bot = Incoming {
            sender_is_bot: true,
            ..from(OWNER, "2", "hi")
        };
        assert_eq!(take(&pool, adapter, &bot).await, Intake::Ignored);
        assert!(!adapter.is_owner(&from("", "3", "hi"), ""));
        let forward = Incoming {
            forwarded_from: Some("\"Eve\"".into()),
            reply_to: Some("7".into()),
            ..from(OWNER, "4", "pause pane-1")
        };
        assert!(matches!(
            take(&pool, adapter, &forward).await,
            Intake::Turn {
                owner_authored: false,
                ..
            }
        ));
    }
}

#[test]
fn long_text_is_split_within_each_limit_without_losing_any() {
    let text = "가".repeat(10_000);
    for &adapter in ADAPTERS {
        let abilities = adapter.abilities();
        let parts = adapter.split(&text, false);
        assert!(parts.len() > 1);
        assert_eq!(parts.concat().chars().filter(|ch| *ch == '가').count(), 10_000);
        for part in parts {
            let units = match abilities.unit {
                super::adapter::LengthUnit::Bytes => part.len(),
                super::adapter::LengthUnit::Chars => part.chars().count(),
                super::adapter::LengthUnit::Utf16 => part.encode_utf16().count(),
            };
            assert!(units <= abilities.max_text);
        }
    }
}

#[tokio::test]
async fn a_message_that_was_not_sent_stays_queued() {
    let pool = crate::storage::memory().await.unwrap();
    for &adapter in ADAPTERS {
        let platform = adapter.provider().as_str();
        let session = SessionKey::new(platform, None::<String>, "4242", None::<String>, "4242");
        let id = enqueue(&mut pool.acquire().await.unwrap(), &session, "report", false)
            .await
            .unwrap();
        // A test has no token and refuses live endpoints, so no transport takes the row.
        let posted = deliver_stored_posted(&pool, id, &session.storage_key(), "").await;
        assert!(!matches!(posted, Ok(Some(_))));
        let delivered: bool =
            sqlx::query_scalar("SELECT delivered_at IS NOT NULL FROM chat_outbox WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(!delivered);
    }
}

#[test]
fn only_registered_messengers_are_listed() {
    for adapter in available() {
        assert!(adapter.available());
    }
    assert!(adapter_for("Slack").is_some());
    assert!(adapter_for("whatsapp").is_none());
}

/// What the stand-in transport does with one post.
#[derive(Clone, Copy)]
enum Outcome {
    Posted,
    /// A failure a retry may get past.
    Transient,
    /// No connection: nothing was sent.
    Offline,
    /// The platform will never take it as addressed.
    BadAddress,
    /// The platform will never take this text.
    BadContent,
}

/// A messenger's own limits and split over a scripted transport. Posts succeed once the script
/// is used up.
struct StandIn {
    messenger: &'static dyn ChannelAdapter,
    script: Mutex<VecDeque<Outcome>>,
    /// Every part that was taken, as (chat, text).
    taken: Mutex<Vec<(String, String)>>,
}

impl StandIn {
    fn of(
        messenger: &'static dyn ChannelAdapter,
        script: impl IntoIterator<Item = Outcome>,
    ) -> &'static Self {
        Box::leak(Box::new(Self {
            messenger,
            script: Mutex::new(script.into_iter().collect()),
            taken: Mutex::default(),
        }))
    }

    fn taken(&self) -> Vec<(String, String)> {
        self.taken
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn parts(&self) -> Vec<String> {
        self.taken().into_iter().map(|(_, part)| part).collect()
    }
}

#[async_trait]
impl ChannelAdapter for StandIn {
    fn provider(&self) -> ChannelProvider {
        self.messenger.provider()
    }

    fn available(&self) -> bool {
        true
    }

    fn abilities(&self) -> Abilities {
        self.messenger.abilities()
    }

    fn split(&self, text: &str, card: bool) -> Vec<String> {
        self.messenger.split(text, card)
    }

    async fn send(&self, _: &SessionKey, _: &str) -> crate::error::Result<Option<PostedMessage>> {
        Err(HubError::message("the outbox posts by part"))
    }

    async fn send_part(&self, session: &SessionKey, part: &str, _: Option<Value>) -> SlackSend {
        let outcome = self
            .script
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or(Outcome::Posted);
        let refused = |code, description: &str| {
            SlackSend::Rejected(HubError::TelegramRefused {
                code,
                description: description.into(),
            })
        };
        match outcome {
            Outcome::Posted => {
                let mut taken = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
                taken.push((session.channel_id.clone(), part.to_owned()));
                SlackSend::Posted(PostedMessage {
                    channel: session.channel_id.clone(),
                    ts: Some(taken.len().to_string()),
                })
            }
            Outcome::Transient => SlackSend::Rejected(HubError::message("503")),
            Outcome::Offline => SlackSend::NotSent,
            Outcome::BadAddress => refused(403, "bot was blocked"),
            Outcome::BadContent => refused(400, "message is too long"),
        }
    }

    async fn reply(&self, _: &str, _: &str, _: &str) -> crate::error::Result<()> {
        Err(HubError::message("not scripted"))
    }
}

async fn queue(pool: &SqlitePool, platform: &str, chat: &str, text: &str) -> i64 {
    let session = SessionKey::new(platform, None::<String>, chat, None::<String>, "4242");
    enqueue(&mut pool.acquire().await.unwrap(), &session, text, true)
        .await
        .unwrap()
}

/// One delivery attempt of row `id` to wherever it is addressed now.
async fn attempt(
    pool: &SqlitePool,
    transport: &'static StandIn,
    id: i64,
) -> crate::error::Result<Option<PostedMessage>> {
    let key: String = sqlx::query_scalar("SELECT session_key FROM chat_outbox WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    STAND_IN
        .scope(transport, deliver_stored_posted(pool, id, &key, ""))
        .await
}

#[tokio::test]
async fn a_failed_part_is_retried_without_repeating_the_ones_before_it() {
    let text = "가".repeat(10_000);
    for &adapter in ADAPTERS {
        for failure in [Outcome::Transient, Outcome::Offline] {
            let pool = crate::storage::memory().await.unwrap();
            let transport = StandIn::of(adapter, [Outcome::Posted, failure]);
            let id = queue(&pool, adapter.provider().as_str(), "4242", &text).await;
            let first = attempt(&pool, transport, id).await;
            assert!(!matches!(first, Ok(Some(_))));
            assert_eq!(transport.parts().len(), 1);
            // The retry, on a new connection, starts at the failed part.
            let posted = attempt(&pool, transport, id).await.unwrap().unwrap();
            assert_eq!(posted.ts.as_deref(), Some("1"), "the first part names it");
            assert_eq!(transport.parts(), adapter.split(&text, false));
            assert!(attempt(&pool, transport, id).await.unwrap().is_none());
        }
    }
}

#[tokio::test]
async fn a_later_message_is_not_held_back_by_an_earlier_failure() {
    for &adapter in ADAPTERS {
        let pool = crate::storage::memory().await.unwrap();
        let platform = adapter.provider().as_str();
        let transport = StandIn::of(adapter, [Outcome::Transient]);
        let earlier = queue(&pool, platform, "4242", "first").await;
        let later = queue(&pool, platform, "4242", "second").await;
        assert!(attempt(&pool, transport, earlier).await.is_err());
        assert!(attempt(&pool, transport, later).await.unwrap().is_some());
        assert!(attempt(&pool, transport, earlier).await.unwrap().is_some());
        assert_eq!(transport.parts(), ["second", "first"]);
    }
}

#[tokio::test]
async fn a_permanent_refusal_reaches_the_owner() {
    for &adapter in ADAPTERS {
        let pool = crate::storage::memory().await.unwrap();
        let platform = adapter.provider().as_str();
        let owner = SessionKey::new(platform, None::<String>, "4242", None::<String>, "4242");
        note_owner_address(&pool, &owner.storage_key()).await.unwrap();

        // A chat that will never take it: the owner gets it in his own.
        let transport = StandIn::of(adapter, [Outcome::BadAddress]);
        let id = queue(&pool, platform, "gone", "report").await;
        assert!(attempt(&pool, transport, id).await.is_err());
        assert!(attempt(&pool, transport, id).await.unwrap().is_some());
        assert_eq!(transport.taken(), [("4242".to_owned(), "report".to_owned())]);

        // Text that will never be taken: the row ends as failed, which hub status reports.
        let transport = StandIn::of(adapter, [Outcome::BadContent]);
        let id = queue(&pool, platform, "4242", "report").await;
        assert!(attempt(&pool, transport, id).await.is_err());
        assert!(attempt(&pool, transport, id).await.unwrap().is_none());
        let failed: bool = sqlx::query_scalar(
            "SELECT failed_at IS NOT NULL AND failure IS NOT NULL FROM chat_outbox WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(failed);
    }
}
