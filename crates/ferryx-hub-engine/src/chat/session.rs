use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionKeyParseError {
    #[error("invalid storage key: input is empty")]
    EmptyInput,
    #[error("invalid storage key: malformed component at byte offset {0}: {1}")]
    MalformedComponent(usize, String),
    #[error("invalid storage key: expected '|' separator at byte offset {0}")]
    ExpectedSeparator(usize),
    #[error("invalid storage key: unexpected trailing data at byte offset {0}")]
    TrailingData(usize),
    #[error("invalid storage key: missing required field '{0}'")]
    MissingRequiredField(&'static str),
}

/// Stable routing identity for a conversation across supported platforms.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct SessionKey {
    pub platform: String,
    pub guild_id: Option<String>,
    pub channel_id: String,
    pub thread_id: Option<String>,
    pub user_id: String,
    /// Platform bot/application identity that received the conversation.
    ///
    /// This is optional for backward compatibility and for non-bot transports,
    /// but Discord ingress always populates it so replies can use the same bot.
    #[serde(default)]
    pub bot_id: Option<String>,
}

impl SessionKey {
    pub fn new(
        platform: impl Into<String>,
        guild_id: Option<impl Into<String>>,
        channel_id: impl Into<String>,
        thread_id: Option<impl Into<String>>,
        user_id: impl Into<String>,
    ) -> Self {
        let guild_id = guild_id.map(Into::into);
        let user_id = if guild_id.is_some() {
            String::new()
        } else {
            user_id.into()
        };
        Self {
            platform: platform.into(),
            guild_id,
            channel_id: channel_id.into(),
            thread_id: thread_id.map(Into::into),
            user_id,
            bot_id: None,
        }
    }

    pub fn with_bot_id(mut self, bot_id: impl Into<String>) -> Self {
        self.bot_id = Some(bot_id.into());
        self
    }

    /// Returns the canonical, collision-resistant storage key.
    ///
    /// Each component is length-prefixed so embedded separators cannot make
    /// distinct session identities produce the same key. The optional bot ID is
    /// appended only when present, preserving storage keys created before
    /// identity-aware routing was introduced.
    ///
    /// Guild channel and thread lanes are permanent per-(bot, channel/thread) and
    /// deliberately exclude the sender identity, ensuring all participants in the
    /// channel share a single conversation lane.
    pub fn storage_key(&self) -> String {
        fn component(value: Option<&str>) -> String {
            match value {
                Some(value) => format!("{}:{value}", value.len()),
                None => "-".to_owned(),
            }
        }

        let user_comp = if self.guild_id.is_some() {
            Some("")
        } else {
            Some(self.user_id.as_str())
        };

        let mut components = vec![
            component(Some(&self.platform)),
            component(self.guild_id.as_deref()),
            component(Some(&self.channel_id)),
            component(self.thread_id.as_deref()),
            component(user_comp),
        ];
        if let Some(bot_id) = self.bot_id.as_deref() {
            components.push(component(Some(bot_id)));
        }
        components.join("|")
    }

    /// Strict inverse parser that reconstructs the full `SessionKey` from a canonical storage key,
    /// preserving the exact `bot_id` and all routing dimensions.
    pub fn from_storage_key(raw: &str) -> Result<Self, SessionKeyParseError> {
        if raw.is_empty() {
            return Err(SessionKeyParseError::EmptyInput);
        }

        let mut rem = raw;
        let mut offset = 0;

        let parse_component =
            |rem: &mut &str, offset: &mut usize| -> Result<Option<String>, SessionKeyParseError> {
                if rem.starts_with('-') {
                    *rem = &rem[1..];
                    *offset += 1;
                    return Ok(None);
                }

                let colon_idx = rem.find(':').ok_or_else(|| {
                    SessionKeyParseError::MalformedComponent(
                        *offset,
                        "missing ':' length separator".to_owned(),
                    )
                })?;

                let len_str = &rem[..colon_idx];
                let len: usize = len_str.parse().map_err(|_| {
                    SessionKeyParseError::MalformedComponent(
                        *offset,
                        format!("invalid length prefix '{len_str}'"),
                    )
                })?;

                let after_colon = &rem[colon_idx + 1..];
                let prefix_len = colon_idx + 1;

                if after_colon.len() < len {
                    return Err(SessionKeyParseError::MalformedComponent(
                        *offset,
                        format!("expected {len} bytes, found {}", after_colon.len()),
                    ));
                }

                if !after_colon.is_char_boundary(len) {
                    return Err(SessionKeyParseError::MalformedComponent(
                        *offset,
                        "byte length does not align with UTF-8 character boundary".to_owned(),
                    ));
                }

                let val = &after_colon[..len];
                *rem = &after_colon[len..];
                *offset += prefix_len + len;

                Ok(Some(val.to_owned()))
            };

        // Component 0: platform (required)
        let platform = parse_component(&mut rem, &mut offset)?
            .ok_or(SessionKeyParseError::MissingRequiredField("platform"))?;

        if !rem.starts_with('|') {
            return Err(SessionKeyParseError::ExpectedSeparator(offset));
        }
        rem = &rem[1..];
        offset += 1;

        // Component 1: guild_id (optional)
        let guild_id = parse_component(&mut rem, &mut offset)?;

        if !rem.starts_with('|') {
            return Err(SessionKeyParseError::ExpectedSeparator(offset));
        }
        rem = &rem[1..];
        offset += 1;

        // Component 2: channel_id (required)
        let channel_id = parse_component(&mut rem, &mut offset)?
            .ok_or(SessionKeyParseError::MissingRequiredField("channel_id"))?;

        if !rem.starts_with('|') {
            return Err(SessionKeyParseError::ExpectedSeparator(offset));
        }
        rem = &rem[1..];
        offset += 1;

        // Component 3: thread_id (optional)
        let thread_id = parse_component(&mut rem, &mut offset)?;

        if !rem.starts_with('|') {
            return Err(SessionKeyParseError::ExpectedSeparator(offset));
        }
        rem = &rem[1..];
        offset += 1;

        // Component 4: user_id (required for DM/guild-less, excluded for guild sessions)
        let user_id = parse_component(&mut rem, &mut offset)?;
        let user_id = match user_id {
            Some(uid) => {
                if guild_id.is_some() {
                    String::new()
                } else {
                    uid
                }
            }
            None if guild_id.is_some() => String::new(),
            None => return Err(SessionKeyParseError::MissingRequiredField("user_id")),
        };

        // Component 5: optional bot_id
        let bot_id = if rem.is_empty() {
            None
        } else if rem.starts_with('|') {
            rem = &rem[1..];
            offset += 1;
            let bot = parse_component(&mut rem, &mut offset)?;
            if !rem.is_empty() {
                return Err(SessionKeyParseError::TrailingData(offset));
            }
            bot
        } else {
            return Err(SessionKeyParseError::ExpectedSeparator(offset));
        };

        Ok(Self {
            platform,
            guild_id,
            channel_id,
            thread_id,
            user_id,
            bot_id,
        })
    }
}

impl FromStr for SessionKey {
    type Err = SessionKeyParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_storage_key(s)
    }
}

impl TryFrom<&str> for SessionKey {
    type Error = SessionKeyParseError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        Self::from_storage_key(s)
    }
}

impl fmt::Display for SessionKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.storage_key())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionState {
    #[serde(default)]
    pub active_model: Option<String>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub enabled_toolsets: Option<Vec<String>>,
    #[serde(default)]
    pub yolo: bool,
    #[serde(default)]
    pub suspended: bool,
    #[serde(default)]
    pub metadata: HashMap<String, serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionContext {
    pub key: SessionKey,
    #[serde(default)]
    pub state: SessionState,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl SessionContext {
    pub fn new(key: SessionKey) -> Self {
        let now = Utc::now();
        Self {
            key,
            state: SessionState::default(),
            created_at: now,
            updated_at: now,
        }
    }
}
