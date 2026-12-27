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
    /// When the message arrived, never later than when the store received it (a future
    /// `Date` header is clamped by the source).
    pub received_at: DateTime<Utc>,
    /// The backend's own classification (`promotion`, `newsletter`, `notification`, ...).
    pub category: Option<String>,
    /// The store's local, monotonically increasing insert order: the collection cursor.
    pub seq: i64,
}

/// Where the mail collector resumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailCursor {
    /// Nothing collected yet.
    Start,
    /// Past this local insert sequence (`seq:<n>`, the current format).
    Seq(i64),
    /// A cursor stored by an older collector as a message date (RFC 3339 or unix seconds).
    /// The source keeps only messages dated after it, in insert order, once; the next
    /// cursor is a [`MailCursor::Seq`].
    LegacyDate(DateTime<Utc>),
}

#[async_trait::async_trait]
pub trait MailSource: Send + Sync {
    /// Inbox messages of every account the assistant may read that the store received after
    /// `after`, in insert order, at most `limit`.
    async fn inbox_since(&self, after: MailCursor, limit: usize) -> Result<Vec<MailMessage>>;
    /// The plain-text body of one message, for the alert brief.
    async fn body(&self, email_id: &str) -> Result<Option<String>>;
    /// Resolves once when new inbox mail arrives on any account.
    async fn arrival(&self);
    /// Accounts the owner keeps from the assistant; their collected items are purged.
    async fn excluded_accounts(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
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

/// Turns new messages into inbox items, and the cursor (`seq:<n>`, the highest local insert
/// sequence among them) past them. `source_ref` is `<account id>:<email id>`, unique across
/// accounts.
pub fn items_from(messages: &[MailMessage], cursor: Option<&str>) -> (Vec<SourceItem>, String) {
    let mut highest = match mail_cursor(cursor) {
        MailCursor::Seq(seq) => Some(seq),
        _ => None,
    };
    let now = Utc::now();
    let items = messages
        .iter()
        .map(|message| {
            highest = Some(highest.map_or(message.seq, |seq| seq.max(message.seq)));
            SourceItem {
                source: "mail",
                source_ref: format!("{}:{}", message.account_id, message.email_id),
                snippet: message.snippet.clone(),
                // Defense in depth: a future date never sorts above real new mail.
                received_at: message.received_at.min(now),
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
    let next = match highest {
        Some(seq) if !messages.is_empty() => format!("{SEQ_PREFIX}{seq}"),
        _ => cursor.unwrap_or("").to_owned(),
    };
    (items, next)
}

const SEQ_PREFIX: &str = "seq:";

/// Reads a stored mail cursor: `seq:<n>` is current; RFC 3339 or unix seconds is a legacy
/// date cursor; missing, empty or unreadable starts over (the store bounds that to recent mail
/// and the inbox ignores items it already holds).
pub fn mail_cursor(cursor: Option<&str>) -> MailCursor {
    let Some(cursor) = cursor.map(str::trim).filter(|c| !c.is_empty()) else {
        return MailCursor::Start;
    };
    if let Some(seq) = cursor.strip_prefix(SEQ_PREFIX) {
        return seq
            .parse::<i64>()
            .map(MailCursor::Seq)
            .unwrap_or(MailCursor::Start);
    }
    match cursor_instant(Some(cursor)) {
        Some(at) => MailCursor::LegacyDate(at.min(Utc::now())),
        None => MailCursor::Start,
    }
}

/// Removes every collected mail item (and its triage decision) of `account_ids`, and expires
/// any still-pending approval proposal raised for them, so an account the owner keeps from the
/// assistant leaves nothing behind in the hub inbox. Returns how many items were removed.
pub async fn purge_accounts(pool: &sqlx::SqlitePool, account_ids: &[String]) -> Result<u64> {
    let mut removed = 0;
    for account_id in account_ids.iter().filter(|id| !id.is_empty()) {
        let prefix = format!("{account_id}:");
        let mut tx = pool.begin().await?;
        sqlx::query(
            "UPDATE action_proposals SET state = 'expired', decided_at = ?
              WHERE origin = 'inbox' AND state = 'pending'
                AND json_extract(payload_json, '$.item_id') IN (
                    SELECT id FROM inbox_items
                     WHERE source = 'mail' AND substr(source_ref, 1, length(?)) = ?)",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(&prefix)
        .bind(&prefix)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM inbox_decisions WHERE item_id IN (
                SELECT id FROM inbox_items
                 WHERE source = 'mail' AND substr(source_ref, 1, length(?)) = ?)",
        )
        .bind(&prefix)
        .bind(&prefix)
        .execute(&mut *tx)
        .await?;
        removed += sqlx::query(
            "DELETE FROM inbox_items WHERE source = 'mail' AND substr(source_ref, 1, length(?)) = ?",
        )
        .bind(&prefix)
        .bind(&prefix)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
    }
    Ok(removed)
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
    cursor
        .parse::<i64>()
        .ok()
        .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
}
