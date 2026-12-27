//! The request to adopt a legacy card the bot already posted.
use serde::{Deserialize, Serialize};

use crate::{HubError, Result};

pub const MAX_FIELD: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub channel: String,
    pub ts: String,
    pub source: String,
    pub topic: String,
}

impl Request {
    pub fn validate(&self) -> Result<()> {
        let channel = (2..=32).contains(&self.channel.len())
            && self.channel.starts_with(['C', 'D', 'G'])
            && self
                .channel
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
        let ts = self.ts.len() <= 32
            && self.ts.split_once('.').is_some_and(|(secs, frac)| {
                !secs.is_empty()
                    && !frac.is_empty()
                    && secs.bytes().all(|b| b.is_ascii_digit())
                    && frac.bytes().all(|b| b.is_ascii_digit())
            });
        let named = |value: &str| {
            !value.is_empty()
                && value == value.trim()
                && value.len() <= MAX_FIELD
                && !value.chars().any(char::is_control)
        };
        if channel && ts && named(&self.source) && named(&self.topic) {
            Ok(())
        } else {
            Err(HubError::message(
                "adoption requires a Slack channel id, exact message ts, source and topic",
            ))
        }
    }

    pub fn report_id(&self) -> String {
        format!("adopt:{}:{}", self.channel, self.ts)
    }
}
