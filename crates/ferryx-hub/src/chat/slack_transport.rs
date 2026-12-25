//! Slack in the adapter table: the Slack client's posting ([`super::slack::SlackAdapter`]) plus the
//! transport every messenger offers (connection, inbound events, edits, files).
use async_trait::async_trait;
use serde_json::Value;
use sqlx::SqlitePool;

use super::adapter::{
    Abilities, Attachment, Capabilities, ChannelAdapter, Delivery, DeliveryError, ListenContext,
    Listener, Received,
};
use super::intake::Incoming;
use super::reply::PostedMessage;
use super::session::SessionKey;
use super::slack::{SlackAdapter, SlackSend};
use crate::config::HubConfig;
#[cfg(feature = "hub-slack")]
use crate::error::HubError;
use crate::error::Result;
use crate::sessions::watch::ApprovalCard;
use crate::supervisor::ChannelProvider;

impl ChannelProvider {
    pub const SLACK: Self = Self::messenger(super::slack::PLATFORM);
}

pub struct SlackChannel;

#[async_trait]
impl ChannelAdapter for SlackChannel {
    fn provider(&self) -> ChannelProvider {
        SlackAdapter.provider()
    }

    fn available(&self) -> bool {
        SlackAdapter.available()
    }

    fn abilities(&self) -> Abilities {
        SlackAdapter.abilities()
    }

    fn configured_owner<'a>(&self, config: &'a HubConfig) -> Option<&'a str> {
        config.owner_slack_id.as_deref()
    }

    fn capabilities(&self) -> Capabilities {
        let built = self.available();
        Capabilities {
            edit: built,
            upload: built,
            download: built,
            typing: false,
        }
    }

    async fn connect(&self, context: &ListenContext) -> Option<Listener> {
        #[cfg(feature = "hub-slack")]
        {
            socket_mode(context)
        }
        #[cfg(not(feature = "hub-slack"))]
        {
            let _ = context;
            None
        }
    }

    /// A Socket Mode envelope or its `event`.
    fn receive(&self, event: &Value) -> Vec<Received> {
        let event = event.pointer("/payload/event").unwrap_or(event);
        let field = |key: &str| event.get(key).and_then(Value::as_str);
        if field("type") != Some("message") {
            return Vec::new();
        }
        let (Some(chat), Some(id)) = (field("channel"), field("ts")) else {
            return Vec::new();
        };
        let attachments = event
            .get("files")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|file| {
                let field = |key: &str| file.get(key).and_then(Value::as_str);
                Some(Attachment {
                    id: field("id")?.to_owned(),
                    name: field("name").unwrap_or("file").to_owned(),
                    url: field("url_private_download")
                        .or_else(|| field("url_private"))
                        .map(str::to_owned),
                })
            })
            .collect();
        let thread = field("thread_ts").map(str::to_owned);
        vec![Received {
            message: Incoming {
                chat: chat.to_owned(),
                message_id: id.to_owned(),
                sender: field("user").unwrap_or_default().to_owned(),
                sender_is_bot: field("bot_id").is_some(),
                private: field("channel_type") == Some("im"),
                text: field("text").unwrap_or_default().to_owned(),
                reply_to: thread.clone(),
                forwarded_from: None,
            },
            thread,
            attachments,
        }]
    }

    async fn deliver(&self, chat: &str, thread: Option<&str>, text: &str) -> Result<bool> {
        #[cfg(feature = "hub-slack")]
        {
            super::slack::deliver(chat, thread, text).await
        }
        #[cfg(not(feature = "hub-slack"))]
        {
            let _ = (chat, thread, text);
            Ok(false)
        }
    }

    async fn post_line(&self, chat: &str, thread: Option<&str>, text: &str) -> Result<bool> {
        #[cfg(feature = "hub-slack")]
        {
            let mut body = serde_json::json!({"channel": chat, "text": text});
            if let Some(thread) = thread {
                body["thread_ts"] = serde_json::json!(thread);
            }
            super::slack::call_method("chat.postMessage", body).await
        }
        #[cfg(not(feature = "hub-slack"))]
        {
            let _ = (chat, thread, text);
            Ok(false)
        }
    }

    async fn edit(&self, chat: &str, message_id: &str, text: &str) -> Delivery<bool> {
        #[cfg(feature = "hub-slack")]
        {
            if !crate::holder::is_holder_now() || super::slack::bot_token().is_none() {
                return Ok(false);
            }
            super::slack_web::update_message(chat, message_id, text).await?;
            Ok(true)
        }
        #[cfg(not(feature = "hub-slack"))]
        {
            let _ = (chat, message_id, text);
            Err(DeliveryError::Unsupported("edit a message"))
        }
    }

    async fn upload(
        &self,
        chat: &str,
        thread: Option<&str>,
        name: &str,
        bytes: Vec<u8>,
    ) -> Delivery<bool> {
        #[cfg(feature = "hub-slack")]
        {
            Ok(super::slack::upload_external(chat, thread, name, bytes, name).await?)
        }
        #[cfg(not(feature = "hub-slack"))]
        {
            let _ = (chat, thread, name, bytes);
            Err(DeliveryError::Unsupported("send a file"))
        }
    }

    async fn download(&self, attachment: &Attachment) -> Delivery<Vec<u8>> {
        #[cfg(feature = "hub-slack")]
        {
            let url = attachment.url.as_deref().ok_or_else(|| {
                DeliveryError::Permanent(HubError::message("the slack file has no URL"))
            })?;
            if !super::slack::file_host_allowed(url) {
                return Err(DeliveryError::Permanent(HubError::message(
                    "slack file host is not slack or loopback",
                )));
            }
            super::slack::refuse_live_endpoint(url)?;
            let token = super::slack::bot_token()
                .ok_or_else(|| HubError::config("SLACK_BOT_TOKEN is not set"))?;
            let failed = |error: reqwest::Error| HubError::message(error.to_string());
            let response = reqwest::Client::new()
                .get(url)
                .bearer_auth(token)
                .timeout(std::time::Duration::from_secs(60))
                .send()
                .await
                .map_err(failed)?;
            if !response.status().is_success() {
                return Err(DeliveryError::Retryable(HubError::message(format!(
                    "slack file download failed: {}",
                    response.status()
                ))));
            }
            Ok(response.bytes().await.map_err(failed)?.to_vec())
        }
        #[cfg(not(feature = "hub-slack"))]
        {
            let _ = attachment;
            Err(DeliveryError::Unsupported("read a file"))
        }
    }

    fn split(&self, text: &str, card: bool) -> Vec<String> {
        SlackAdapter.split(text, card)
    }

    fn posts_in_parts(&self) -> bool {
        SlackAdapter.posts_in_parts()
    }

    async fn send(&self, session: &SessionKey, text: &str) -> Result<Option<PostedMessage>> {
        SlackAdapter.send(session, text).await
    }

    async fn send_part(
        &self,
        session: &SessionKey,
        part: &str,
        buttons: Option<Value>,
    ) -> SlackSend {
        SlackAdapter.send_part(session, part, buttons).await
    }

    async fn reply(&self, channel: &str, message_id: &str, text: &str) -> Result<()> {
        SlackAdapter.reply(channel, message_id, text).await
    }

    fn buttons(&self, text: &str, card: &ApprovalCard) -> Option<Value> {
        SlackAdapter.buttons(text, card)
    }

    async fn delivered(
        &self,
        pool: &SqlitePool,
        id: i64,
        session: &SessionKey,
        posted: &PostedMessage,
        plain: bool,
    ) {
        SlackAdapter.delivered(pool, id, session, posted, plain).await;
    }
}

/// The Socket Mode connection, when an app token is configured.
#[cfg(feature = "hub-slack")]
fn socket_mode(context: &ListenContext) -> Option<Listener> {
    crate::config::configured_secret("SLACK_APP_TOKEN")?;
    let context = context.clone();
    Some(Listener {
        tokens: Box::new(|| {
            vec![
                crate::secret_from_env("SLACK_APP_TOKEN"),
                crate::secret_from_env("SLACK_BOT_TOKEN"),
            ]
        }),
        run: Box::new(move || {
            let context = context.clone();
            Box::pin(async move {
                let owner = context.config.owner_slack_id.clone().unwrap_or_default();
                let ended = super::slack::connect_socket_mode(move |text| {
                    let context = context.clone();
                    let owner = owner.clone();
                    async move {
                        if let Err(error) = super::slack::apply_frame_with(
                            &text,
                            &owner,
                            &context.meta_session_id,
                            &context.profiles,
                            context.control.as_ref(),
                            Some(&context.pool),
                            crate::hub_env::var("SLACK_BOT_USER_ID").ok().as_deref(),
                        )
                        .await
                        {
                            tracing::warn!(%error, "slack frame was not applied");
                        }
                    }
                })
                .await;
                if let Err(error) = ended {
                    tracing::warn!(%error, "slack socket mode stopped");
                }
            })
        }),
    })
}
