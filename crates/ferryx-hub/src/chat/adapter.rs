//! Transport-agnostic channel adapter contract.
//!
//! Compiles unconditionally (including `--no-default-features`) so channel orchestration in
//! [`super::pipeline`] stays decoupled from platform SDK feature flags.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Normalized inbound chat event returned by [`ChannelAdapter::parse_inbound`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboundMessage {
    pub platform: String,
    pub channel_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub sender_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    pub text: String,
    #[serde(default)]
    pub is_public_channel: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}

impl InboundMessage {
    /// Stable dedupe key for this message once parsed (`None` when the platform supplied no id).
    pub fn dedupe_key(&self) -> Option<String> {
        let id = self.message_id.as_deref()?.trim();
        if id.is_empty() {
            return None;
        }
        Some(format!("{}:{}:{id}", self.platform, self.channel_id))
    }

    /// Outbound destination replying back into this inbound message's conversation.
    pub fn reply_target(&self) -> OutboundTarget {
        OutboundTarget {
            channel_id: self.channel_id.clone(),
            thread_id: self.thread_id.clone(),
            reply_to_message_id: self.message_id.clone(),
        }
    }
}

/// Destination for outbound text or typing indicators on a channel adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboundTarget {
    pub channel_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<String>,
}

/// Thin platform-independent adapter implemented by chat transports.
#[async_trait]
pub trait ChannelAdapter: Send + Sync {
    /// Stable lowercase identifier for this adapter (`"slack"`, `"discord"`, `"telegram"`, ...).
    fn channel_id(&self) -> &'static str;

    /// Parses a raw transport frame into a normalized [`InboundMessage`], returning `Ok(None)`
    /// for frames that should be ignored (heartbeats, bot echoes, non-message events).
    async fn parse_inbound(&self, raw: &Value) -> crate::Result<Option<InboundMessage>>;

    /// Posts a plain text reply to `target`.
    async fn send_text(&self, target: &OutboundTarget, text: &str) -> crate::Result<()>;

    /// Sends a best-effort typing indicator to `target`.
    async fn send_typing(&self, target: &OutboundTarget) -> crate::Result<()>;

    /// Tears down external channel state for `binding_id` before local DB cleanup.
    /// Callers ignore 404 / not-found errors ([`is_external_not_found`]) and abort local deletion
    /// on any other external failure.
    async fn disconnect_external(&self, binding_id: &str) -> crate::Result<()>;
}

/// Returns `true` when an error from [`ChannelAdapter::disconnect_external`] represents an
/// already-removed remote resource (HTTP 404 / not found), which the External-First disconnect
/// contract treats as safe to proceed with local DB cleanup.
pub fn is_external_not_found(error: &crate::HubError) -> bool {
    let lower = error.to_string().to_ascii_lowercase();
    lower.contains("404")
        || lower.contains("not found")
        || lower.contains("not_found")
        || lower.contains("channel_not_found")
        || lower.contains("unknown channel")
}
