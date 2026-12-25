//! The conversation scope the hub binds every supervisor session and tool call to.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// A conversation scope: the project and channel binding the hub resolved for the session.
/// It is derived by the hub, never from model or transcript text.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationScope {
    pub project_id: Option<String>,
    /// Provider, workspace, account and channel/thread of the binding, as one stable key.
    pub channel_key: String,
}

impl ConversationScope {
    /// Stable opaque key of the scope; the raw channel identifiers never reach the core.
    pub fn key(&self) -> String {
        let mut digest = Sha256::new();
        digest.update(self.project_id.as_deref().unwrap_or("").as_bytes());
        digest.update([0u8]);
        digest.update(self.channel_key.as_bytes());
        let hash = digest.finalize();
        hash.iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}
