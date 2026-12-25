//! The contract every registered messenger keeps with the shared intake and outbox.
use sqlx::SqlitePool;

use super::adapter::{adapter_for, available, ChannelAdapter, ADAPTERS};
use super::intake::{intake, Incoming, Intake};
use super::reply::{deliver_stored_posted, enqueue};
use super::session::SessionKey;
use crate::agent_control::RecordingControl;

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
