//! The contract every registered messenger keeps with the shared intake and outbox.
use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use serde_json::Value;
use sqlx::SqlitePool;

use ferryx_hub_core::agent_control::RecordingControl;
use ferryx_hub_core::HubError;
#[cfg(all(
    feature = "hub-telegram",
    feature = "hub-discord",
    feature = "hub-slack"
))]
use ferryx_hub_engine::chat::adapter::Attachment;
use ferryx_hub_engine::chat::adapter::{
    adapter_for, adapters, available, Abilities, ChannelAdapter,
};
use ferryx_hub_engine::chat::intake::{intake, Incoming, Intake};
use ferryx_hub_engine::chat::memory_adapter::{owner_turn, Room, ROOM};
use ferryx_hub_engine::chat::owner_turn::{Ended, Engine, TEST_CONVERSATION};
use ferryx_hub_engine::chat::reply::{
    deliver_stored_posted, enqueue, note_owner_address, PostedMessage, STAND_IN,
};
use ferryx_hub_engine::chat::session::SessionKey;
use ferryx_hub_engine::chat::slack::SlackSend;
use ferryx_hub_engine::supervisor::fake_core_host;
use ferryx_hub_engine::supervisor::obligations::{run_again, take_due};
use ferryx_hub_engine::supervisor::system_work::tests::owner_pool;
use ferryx_hub_engine::supervisor::ChannelProvider;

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
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    for &adapter in adapters() {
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
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    for &adapter in adapters() {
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
    for &adapter in adapters() {
        let abilities = adapter.abilities();
        let parts = adapter.split(&text, false);
        assert!(parts.len() > 1);
        assert_eq!(
            parts.concat().chars().filter(|ch| *ch == '가').count(),
            10_000
        );
        for part in parts {
            let units = match abilities.unit {
                ferryx_hub_engine::chat::adapter::LengthUnit::Bytes => part.len(),
                ferryx_hub_engine::chat::adapter::LengthUnit::Chars => part.chars().count(),
                ferryx_hub_engine::chat::adapter::LengthUnit::Utf16 => part.encode_utf16().count(),
            };
            assert!(units <= abilities.max_text);
        }
    }
}

#[tokio::test]
async fn a_message_that_was_not_sent_stays_queued() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    for &adapter in adapters() {
        let platform = adapter.id();
        let session = SessionKey::new(platform, None::<String>, "4242", None::<String>, "4242");
        let id = enqueue(
            &mut pool.acquire().await.unwrap(),
            &session,
            "report",
            false,
        )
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

    fn label(&self) -> (&'static str, &'static str) {
        self.messenger.label()
    }

    fn owner_variable(&self) -> &'static str {
        self.messenger.owner_variable()
    }

    fn abilities(&self) -> Abilities {
        self.messenger.abilities()
    }

    fn split(&self, text: &str, card: bool) -> Vec<String> {
        self.messenger.split(text, card)
    }

    async fn send(
        &self,
        _: &SessionKey,
        _: &str,
    ) -> ferryx_hub_core::error::Result<Option<PostedMessage>> {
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

    async fn reply(&self, _: &str, _: &str, _: &str) -> ferryx_hub_core::error::Result<()> {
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
) -> ferryx_hub_core::error::Result<Option<PostedMessage>> {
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
    for &adapter in adapters() {
        for failure in [Outcome::Transient, Outcome::Offline] {
            let pool = ferryx_hub_core::storage::memory().await.unwrap();
            let transport = StandIn::of(adapter, [Outcome::Posted, failure]);
            let id = queue(&pool, adapter.id(), "4242", &text).await;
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
    for &adapter in adapters() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let platform = adapter.id();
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
    for &adapter in adapters() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let platform = adapter.id();
        let owner = SessionKey::new(platform, None::<String>, "4242", None::<String>, "4242");
        note_owner_address(&pool, &owner.storage_key())
            .await
            .unwrap();

        // A chat that will never take it: the owner gets it in his own.
        let transport = StandIn::of(adapter, [Outcome::BadAddress]);
        let id = queue(&pool, platform, "gone", "report").await;
        assert!(attempt(&pool, transport, id).await.is_err());
        assert!(attempt(&pool, transport, id).await.unwrap().is_some());
        assert_eq!(
            transport.taken(),
            [("4242".to_owned(), "report".to_owned())]
        );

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

/// Receive, the owner's turn on the core, the reply with its table, an edit, the received file,
/// a refused post and a failed turn that runs again, on the in-memory messenger: nothing but its
/// adapter and table entry takes part.
#[tokio::test]
async fn a_table_entry_is_a_whole_messenger() {
    let room = std::sync::Mutex::new(Room {
        files: vec![("a.txt".into(), b"abc".to_vec())],
        ..Room::default()
    });
    ROOM.scope(room, async {
        let pool = owner_pool().await;
        let (core, host, _data) = fake_core_host::core(&pool).await;
        let engine = Engine::Fixed(core.clone());
        let adapter = adapter_for("memory").expect("registered by its table entry");
        let message = |id: &str, text: &str| {
            serde_json::json!({
                "chat": "4242", "id": id, "sender": OWNER, "text": text, "file": "a.txt",
            })
        };

        // Receive, turn and reply.
        let event = message("1", "hello");
        let received = adapter.receive(&event).remove(0);
        assert_eq!(take(&pool, adapter, &received.message).await, turn("hello"));
        assert_eq!(
            take(&pool, adapter, &received.message).await,
            Intake::Duplicate
        );
        host.reply("hello", "|a|b|\n|-|-|\n|1|2|");
        let ended = owner_turn(&pool, &event, &engine).await;
        assert_eq!(ended, Some(Ended::Answered { posted: true }));
        assert!(
            host.messages()[0].contains("0-a.txt"),
            "{:?}",
            host.messages()
        );
        ROOM.with(|room| {
            let room = room.lock().unwrap();
            assert_eq!(room.posted.len(), 1);
            assert!(room.typing > 0);
            // The reply's table went up as a file of its own.
            assert_eq!(room.files.len(), 2);
        });

        assert!(adapter.edit("4242", "1", "better answer").await.unwrap());
        ROOM.with(|room| assert_eq!(room.lock().unwrap().posted, ["better answer"]));

        // A permanent refusal: the reply is not posted.
        ROOM.with(|room| room.lock().unwrap().refuse_next = true);
        host.reply("refused", "lost");
        let ended = owner_turn(&pool, &message("2", "refused"), &engine).await;
        assert_eq!(ended, Some(Ended::Answered { posted: false }));
        ROOM.with(|room| assert!(!room.lock().unwrap().posted.contains(&"lost".to_owned())));

        // A retryable failure: the stored turn runs again through the adapter.
        let (failing, failing_host, _failing_data) = fake_core_host::core(&pool).await;
        failing_host.fail_runs();
        let ended = owner_turn(&pool, &message("3", "again"), &Engine::Fixed(failing)).await;
        assert!(matches!(ended, Some(Ended::Failed { .. })), "{ended:?}");
        host.reply("again", "recovered");
        let due = take_due(&pool, chrono::Utc::now() + chrono::Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(due.len(), 1);
        let control = std::sync::Arc::new(RecordingControl::default());
        TEST_CONVERSATION
            .scope(core, async {
                for due in due {
                    run_again(&pool, control.clone(), due).await;
                }
            })
            .await;
        ROOM.with(|room| {
            let room = room.lock().unwrap();
            assert!(
                room.posted.contains(&"recovered".to_owned()),
                "{:?}",
                room.posted
            );
        });
    })
    .await;
}

/// A stand-in for the Telegram and Discord REST APIs: every call succeeds.
#[cfg(all(
    feature = "hub-telegram",
    feature = "hub-discord",
    feature = "hub-slack"
))]
async fn fake_api() -> (String, std::sync::Arc<Mutex<Vec<String>>>) {
    let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
    let record = std::sync::Arc::clone(&calls);
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        let record = std::sync::Arc::clone(&record);
        async move {
            let path = uri.path().to_owned();
            record
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(path.clone());
            let answer = if path.ends_with("/getFile") {
                serde_json::json!({"ok": true, "result": {"file_path": "f/a.txt"}})
            } else {
                serde_json::json!({"ok": true, "id": "9", "result": {"message_id": 9}})
            };
            match path.ends_with("a.txt") {
                true => "abc".to_owned(),
                false => answer.to_string(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (base, calls)
}

#[cfg(all(
    feature = "hub-telegram",
    feature = "hub-discord",
    feature = "hub-slack"
))]
async fn edits_and_files(adapter: &dyn ChannelAdapter, message: &str, file_url: Option<String>) {
    let file = Attachment {
        id: "F1".into(),
        name: "a.txt".into(),
        url: file_url,
    };
    assert!(adapter.capabilities().edit && adapter.capabilities().download);
    assert!(
        adapter.edit("4242", message, "new").await.unwrap(),
        "{}",
        adapter.id()
    );
    assert_eq!(
        adapter.download(&file).await.unwrap(),
        b"abc",
        "{}",
        adapter.id()
    );
}

#[cfg(all(
    feature = "hub-telegram",
    feature = "hub-discord",
    feature = "hub-slack"
))]
#[tokio::test]
async fn the_real_messengers_edit_and_read_files_over_their_apis() {
    let (base, calls) = fake_api().await;
    ferryx_hub_engine::chat::telegram::with_test_api(base.clone(), "123456:stub".into(), async {
        let adapter = adapter_for("telegram").unwrap();
        edits_and_files(adapter, "123456:9", None).await;
        assert!(adapter
            .upload("4242", None, "a.txt", b"abc".to_vec())
            .await
            .unwrap());
        assert!(adapter.typing("4242").await.unwrap());
    })
    .await;
    ferryx_hub_engine::chat::discord::with_test_api(base.clone(), "token".into(), async {
        let adapter = adapter_for("discord").unwrap();
        edits_and_files(adapter, "9", Some(format!("{base}/cdn/a.txt"))).await;
        assert!(adapter
            .upload("4242", None, "a.txt", b"abc".to_vec())
            .await
            .unwrap());
        assert!(adapter.typing("4242").await.unwrap());
    })
    .await;
    ferryx_hub_engine::chat::slack::with_test_api(base.clone(), "xoxb-test".into(), async {
        let adapter = adapter_for("slack").unwrap();
        edits_and_files(adapter, "9", Some(format!("{base}/files/a.txt"))).await;
    })
    .await;
    let calls = calls.lock().unwrap_or_else(PoisonError::into_inner);
    for expected in [
        "editMessageText",
        "sendDocument",
        "/channels/4242/messages/9",
        "chat.update",
    ] {
        assert!(
            calls.iter().any(|path| path.ends_with(expected)),
            "{expected}: {calls:?}"
        );
    }
}

#[test]
fn each_real_messenger_yields_the_same_inbound_form() {
    let events = [
        (
            "slack",
            serde_json::json!({"type": "message", "channel": "4242", "ts": "1", "user": OWNER,
                "text": "hi", "files": [{"id": "F1", "name": "a.txt"}]}),
        ),
        (
            "telegram",
            serde_json::json!({"update_id": 1, "message": {"message_id": 1,
                "chat": {"id": 4242, "type": "private"}, "from": {"id": 4242},
                "text": "hi", "document": {"file_id": "F1", "file_name": "a.txt"}}}),
        ),
        (
            "discord",
            serde_json::json!({"op": 0, "t": "MESSAGE_CREATE", "d": {"id": "1",
                "channel_id": "4242", "author": {"id": OWNER}, "content": "hi",
                "attachments": [{"id": "F1", "filename": "a.txt"}]}}),
        ),
    ];
    for (name, event) in events {
        let received = adapter_for(name).unwrap().receive(&event).remove(0);
        let message = received.message;
        assert_eq!(
            (
                message.chat.as_str(),
                message.message_id.as_str(),
                message.sender.as_str()
            ),
            ("4242", "1", OWNER),
            "{name}"
        );
        assert_eq!(message.text, "hi", "{name}");
        assert_eq!(received.attachments[0].name, "a.txt", "{name}");
    }
}
