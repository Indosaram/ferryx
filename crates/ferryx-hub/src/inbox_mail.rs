//! The mail the inbox collects, from the daemon-owned mail backend (`ferryx-mail`).
//!
//! The hub does not link the mail store; the daemon installs a [`MailSource`] at start
//! ([`install`]) and the inbox reads every account's new inbox mail and message bodies through
//! it. Until one is installed (a hub without a daemon, unit tests) the mail source is off.

use std::sync::OnceLock;

pub use chrono::{DateTime, Utc};

use crate::error::Result;
use crate::inbox_sources::SourceItem;

/// One message as the inbox needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailMessage {
    pub account_id: String,
    pub account_email: String,
    pub email_id: String,
    pub message_id: String,
    pub sender: String,
    pub subject: String,
    pub snippet: String,
    pub received_at: DateTime<Utc>,
    /// The backend's own classification (`promotion`, `newsletter`, `notification`, ...).
    pub category: Option<String>,
}

#[async_trait::async_trait]
pub trait MailSource: Send + Sync {
    /// Inbox messages of every account that arrived after `after` (all of them when `None`),
    /// oldest first, at most `limit`.
    async fn inbox_since(&self, after: Option<DateTime<Utc>>, limit: usize) -> Result<Vec<MailMessage>>;
    /// The plain-text body of one message, for the alert brief.
    async fn body(&self, email_id: &str) -> Result<Option<String>>;
    /// Resolves once when new inbox mail arrives on any account.
    async fn arrival(&self);
}

static SOURCE: OnceLock<Box<dyn MailSource>> = OnceLock::new();

/// Makes `source` the inbox's mail for the rest of the process. `false` if one is installed.
pub fn install(source: Box<dyn MailSource>) -> bool {
    SOURCE.set(source).is_ok()
}

pub fn installed() -> Option<&'static dyn MailSource> {
    SOURCE.get().map(Box::as_ref)
}

/// How many messages one collection reads.
pub const BATCH: usize = 200;

/// Maps the backend's categories onto the inbox prefilter's Gmail-style ones.
fn prefilter_categories(category: Option<&str>) -> Vec<String> {
    match category {
        Some("promotion") => vec!["promotions".into()],
        Some("newsletter") => vec!["promotions".into()],
        Some("social") => vec!["social".into()],
        Some("notification") => vec!["updates".into()],
        _ => Vec::new(),
    }
}

/// Turns new messages into inbox items, and the cursor (RFC 3339 of the newest message) past
/// them. `source_ref` is `<account id>:<email id>`, unique across accounts.
pub fn items_from(messages: &[MailMessage], cursor: Option<&str>) -> (Vec<SourceItem>, String) {
    let mut newest = cursor
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|at| at.with_timezone(&Utc));
    let items = messages
        .iter()
        .map(|message| {
            newest = Some(newest.map_or(message.received_at, |at| at.max(message.received_at)));
            SourceItem {
                source: "mail",
                source_ref: format!("{}:{}", message.account_id, message.email_id),
                snippet: message.snippet.clone(),
                received_at: message.received_at,
                thread_ref: Some(message.message_id.clone()),
                author: Some(message.sender.clone()).filter(|sender| !sender.is_empty()),
                title: Some(message.subject.clone()).filter(|subject| !subject.is_empty()),
                link: None,
                room_type: None,
                mail_categories: prefilter_categories(message.category.as_deref()),
            }
        })
        .collect();
    // An empty batch leaves the stored cursor exactly as it was.
    let next = if messages.is_empty() {
        cursor.unwrap_or("").to_owned()
    } else {
        newest.map(|at| at.to_rfc3339()).unwrap_or_default()
    };
    (items, next)
}

/// The email id inside an inbox item id (`mail:<account id>:<email id>`).
pub fn email_id_of(item_id: &str) -> Option<&str> {
    let rest = item_id.strip_prefix("mail:")?;
    let (_account, email) = rest.split_once(':')?;
    Some(email).filter(|email| !email.is_empty())
}

/// The cursor stored by the zele collector was unix seconds; it reads as that instant.
pub fn cursor_instant(cursor: Option<&str>) -> Option<DateTime<Utc>> {
    let cursor = cursor?.trim();
    if let Ok(at) = DateTime::parse_from_rfc3339(cursor) {
        return Some(at.with_timezone(&Utc));
    }
    cursor.parse::<i64>().ok().and_then(|seconds| DateTime::from_timestamp(seconds, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(email_id: &str, at: &str, category: Option<&str>) -> MailMessage {
        MailMessage {
            account_id: "acc".into(),
            account_email: "me@example.com".into(),
            email_id: email_id.into(),
            message_id: format!("<{email_id}@x>"),
            sender: "Sender <s@example.com>".into(),
            subject: "Subject".into(),
            snippet: "body".into(),
            received_at: DateTime::parse_from_rfc3339(at).unwrap().with_timezone(&Utc),
            category: category.map(str::to_owned),
        }
    }

    #[test]
    fn items_carry_the_account_in_their_ref_and_advance_the_cursor() {
        let (items, cursor) = items_from(
            &[message("e1", "2026-12-01T10:00:00Z", None), message("e2", "2026-12-01T11:00:00Z", Some("promotion"))],
            Some("2026-11-30T00:00:00Z"),
        );
        assert_eq!(items[0].source_ref, "acc:e1");
        assert_eq!(items[0].thread_ref.as_deref(), Some("<e1@x>"));
        assert_eq!(items[1].mail_categories, ["promotions"]);
        assert_eq!(cursor, "2026-12-01T11:00:00+00:00");
    }

    #[test]
    fn an_empty_batch_keeps_the_cursor() {
        assert_eq!(items_from(&[], Some("2026-11-30T00:00:00Z")).1, "2026-11-30T00:00:00Z");
        assert_eq!(items_from(&[], None).1, "");
    }

    #[test]
    fn item_ids_name_their_email() {
        assert_eq!(email_id_of("mail:acc:e1"), Some("e1"));
        assert_eq!(email_id_of("mail:legacy-thread"), None);
        assert_eq!(email_id_of("kakao:1"), None);
    }

    #[test]
    fn a_zele_cursor_reads_as_unix_seconds() {
        assert_eq!(cursor_instant(Some("1764583200")).unwrap().to_rfc3339(), "2025-12-01T10:00:00+00:00");
        assert_eq!(cursor_instant(Some("2026-12-01T11:00:00+00:00")).unwrap().to_rfc3339(), "2026-12-01T11:00:00+00:00");
        assert!(cursor_instant(None).is_none());
    }
}
