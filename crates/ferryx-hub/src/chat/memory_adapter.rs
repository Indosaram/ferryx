//! A messenger that exists only in memory. Its one registration is the table entry in
//! [`super::adapter`], which is all a new messenger adds beside its adapter.
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use serde_json::Value;

use super::adapter::{
    Abilities, Attachment, Capabilities, ChannelAdapter, Delivery, DeliveryError, LengthUnit,
    Received,
};
use super::intake::Incoming;
use super::reply::PostedMessage;
use super::session::SessionKey;
use super::slack::SlackSend;
use crate::error::{HubError, Result};
use crate::supervisor::ChannelProvider;

/// What one test's memory messenger holds.
#[derive(Default)]
pub(super) struct Room {
    /// Posted messages; a message's id is its position, counted from 1.
    pub(super) posted: Vec<String>,
    pub(super) files: Vec<(String, Vec<u8>)>,
    /// Refuse the next post for good.
    pub(super) refuse_next: bool,
}

tokio::task_local! {
    pub(super) static ROOM: Mutex<Room>;
}

fn with_room<T>(change: impl FnOnce(&mut Room) -> T) -> Option<T> {
    ROOM.try_with(|room| change(&mut room.lock().unwrap_or_else(PoisonError::into_inner)))
        .ok()
}

pub(super) struct MemoryAdapter;

#[async_trait]
impl ChannelAdapter for MemoryAdapter {
    fn provider(&self) -> ChannelProvider {
        ChannelProvider::messenger("memory")
    }

    fn label(&self) -> (&'static str, &'static str) {
        ("메모리", "Memory")
    }

    fn owner_variable(&self) -> &'static str {
        "FERRYX_HUB_MEMORY_OWNER"
    }

    /// Never listed or started outside the tests that ask for it by name.
    fn available(&self) -> bool {
        false
    }

    fn abilities(&self) -> Abilities {
        Abilities {
            buttons: false,
            max_text: 100,
            unit: LengthUnit::Chars,
        }
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            edit: true,
            upload: true,
            download: true,
            typing: false,
        }
    }

    fn receive(&self, event: &Value) -> Vec<Received> {
        let field = |key: &str| event.get(key).and_then(Value::as_str).map(str::to_owned);
        let (Some(chat), Some(id)) = (field("chat"), field("id")) else {
            return Vec::new();
        };
        vec![Received {
            message: Incoming {
                chat,
                message_id: id,
                sender: field("sender").unwrap_or_default(),
                private: true,
                text: field("text").unwrap_or_default(),
                ..Incoming::default()
            },
            thread: field("thread"),
            attachments: field("file")
                .into_iter()
                .map(|name| Attachment {
                    id: name.clone(),
                    name,
                    url: None,
                })
                .collect(),
        }]
    }

    async fn send(&self, session: &SessionKey, text: &str) -> Result<Option<PostedMessage>> {
        Ok(with_room(|room| {
            room.posted.push(text.to_owned());
            PostedMessage {
                channel: session.channel_id.clone(),
                ts: Some(room.posted.len().to_string()),
            }
        }))
    }

    async fn send_part(&self, session: &SessionKey, part: &str, _: Option<Value>) -> SlackSend {
        if with_room(|room| std::mem::take(&mut room.refuse_next)) == Some(true) {
            return SlackSend::Rejected(HubError::TelegramRefused {
                code: 400,
                description: "refused".into(),
            });
        }
        match self.send(session, part).await {
            Ok(Some(posted)) => SlackSend::Posted(posted),
            Ok(None) => SlackSend::NotSent,
            Err(error) => SlackSend::Rejected(error),
        }
    }

    async fn reply(&self, channel: &str, _: &str, text: &str) -> Result<()> {
        let session = SessionKey::new("memory", None::<String>, channel, None::<String>, channel);
        self.send(&session, text).await.map(drop)
    }

    async fn edit(&self, _: &str, message_id: &str, text: &str) -> Delivery<bool> {
        let index = message_id
            .parse::<usize>()
            .ok()
            .and_then(|id| id.checked_sub(1));
        with_room(|room| -> Delivery<bool> {
            let slot = index.and_then(|index| room.posted.get_mut(index));
            let slot = slot.ok_or_else(|| {
                DeliveryError::Permanent(HubError::message("no such message"))
            })?;
            *slot = text.to_owned();
            Ok(true)
        })
        .unwrap_or(Ok(false))
    }

    async fn upload(
        &self,
        _: &str,
        _: Option<&str>,
        name: &str,
        bytes: Vec<u8>,
    ) -> Delivery<bool> {
        Ok(with_room(|room| room.files.push((name.to_owned(), bytes))).is_some())
    }

    async fn download(&self, attachment: &Attachment) -> Delivery<Vec<u8>> {
        with_room(|room| {
            room.files
                .iter()
                .find(|(name, _)| *name == attachment.id)
                .map(|(_, bytes)| bytes.clone())
        })
        .flatten()
        .ok_or_else(|| DeliveryError::Permanent(HubError::message("no such file")))
    }
}
