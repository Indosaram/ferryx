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
            received_at: DateTime::parse_from_rfc3339(at)
                .unwrap()
                .with_timezone(&Utc),
            category: category.map(str::to_owned),
            seq: email_id.trim_start_matches('e').parse().unwrap_or(0),
        }
    }

    #[test]
    fn items_carry_the_account_in_their_ref_and_advance_the_cursor() {
        let (items, cursor) = items_from(
            &[
                message("e1", "2026-12-01T10:00:00Z", None),
                message("e2", "2026-12-01T11:00:00Z", Some("promotion")),
            ],
            Some("2026-11-30T00:00:00Z"),
        );
        assert_eq!(items[0].source_ref, "acc:e1");
        assert_eq!(items[0].thread_ref.as_deref(), Some("<e1@x>"));
        assert_eq!(items[1].mail_categories, ["promotions"]);
        // A legacy date cursor becomes a sequence cursor.
        assert_eq!(cursor, "seq:2");
    }

    #[test]
    fn the_cursor_is_the_insert_sequence_not_the_date() {
        // e7 is future-dated and e9 is a late arrival dated before it: neither freezes nor
        // hides anything, and a later tie at the same second is not lost.
        let (items, cursor) = items_from(
            &[
                message("e7", "2099-01-01T00:00:00Z", None),
                message("e9", "2026-01-01T00:00:00Z", None),
            ],
            Some("seq:5"),
        );
        assert_eq!(cursor, "seq:9");
        assert!(
            items[0].received_at <= Utc::now(),
            "a future date is clamped"
        );
        assert_eq!(
            items_from(
                &[message("e3", "2026-01-01T00:00:00Z", None)],
                Some("seq:9")
            )
            .1,
            "seq:9"
        );
    }

    #[test]
    fn stored_cursors_parse_in_every_format() {
        assert_eq!(mail_cursor(None), MailCursor::Start);
        assert_eq!(mail_cursor(Some("")), MailCursor::Start);
        assert_eq!(mail_cursor(Some("seq:42")), MailCursor::Seq(42));
        assert_eq!(mail_cursor(Some("seq:x")), MailCursor::Start);
        assert_eq!(
            mail_cursor(Some("2026-12-01T11:00:00Z")),
            MailCursor::LegacyDate(
                DateTime::parse_from_rfc3339("2026-12-01T11:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );
        // A legacy cursor frozen in the future (a future-dated message) is pulled back to now.
        match mail_cursor(Some("2999-01-01T00:00:00Z")) {
            MailCursor::LegacyDate(at) => assert!(at <= Utc::now()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_empty_batch_keeps_the_cursor() {
        assert_eq!(
            items_from(&[], Some("2026-11-30T00:00:00Z")).1,
            "2026-11-30T00:00:00Z"
        );
        assert_eq!(items_from(&[], Some("seq:4")).1, "seq:4");
        assert_eq!(items_from(&[], None).1, "");
    }

    #[tokio::test]
    async fn purging_an_account_removes_its_items_and_decisions_only() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now().to_rfc3339();
        for (id, source, source_ref) in [
            ("mail:a:1", "mail", "a:1"),
            ("mail:ab:2", "mail", "ab:2"),
            ("mail:b:3", "mail", "b:3"),
            ("kakao:a:4", "kakao", "a:4"),
        ] {
            sqlx::query(
                "INSERT INTO inbox_items(id, source, source_ref, snippet, received_at, raw_hash, collected_at)
                 VALUES(?, ?, ?, 'x', ?, 'h', ?)",
            )
            .bind(id)
            .bind(source)
            .bind(source_ref)
            .bind(&now)
            .bind(&now)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES(?, 'fyi', 'r', 'open', ?)",
            )
            .bind(id)
            .bind(&now)
            .execute(&pool)
            .await
            .unwrap();
        }
        assert_eq!(purge_accounts(&pool, &["a".to_string()]).await.unwrap(), 1);
        let left: Vec<String> = sqlx::query_scalar("SELECT id FROM inbox_items ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(left, ["kakao:a:4", "mail:ab:2", "mail:b:3"]);
        let decisions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM inbox_decisions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(decisions, 3);
    }

    #[test]
    fn item_ids_name_their_email() {
        assert_eq!(email_id_of("mail:acc:e1"), Some("e1"));
        assert_eq!(email_id_of("mail:legacy-thread"), None);
        assert_eq!(email_id_of("kakao:1"), None);
    }

    fn sample(email_id: &str, sender: &str, subject: &str, category: Option<&str>) -> MailMessage {
        MailMessage {
            sender: sender.into(),
            subject: subject.into(),
            snippet: "see the message".into(),
            ..message(email_id, "2026-12-14T01:00:00Z", category)
        }
    }

    async fn decision_of(pool: &sqlx::SqlitePool, id: &str) -> Option<(String, String)> {
        sqlx::query_as("SELECT class, reason FROM inbox_decisions WHERE item_id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await
            .unwrap()
    }

    /// Collected mail with real sender and subject headers: a security or billing notice is an
    /// owner item, filed with no judge call; a newsletter is fyi; a mail the owner muted is left
    /// for triage, which applies his rule.
    #[tokio::test]
    async fn collected_security_mail_is_an_owner_item_and_a_newsletter_is_fyi() {
        let pool = crate::storage::memory().await.unwrap();
        let rules = crate::inbox_prefilter::PrefilterRules::default();
        let notification = Some("notification");
        let muted = "Muted Vendor <billing@vendor.example>";
        let (items, _) = items_from(
            &[
                sample(
                    "e1",
                    "Railway <team@railway.app>",
                    "Security Incident Notification",
                    notification,
                ),
                sample(
                    "e2",
                    "GitHub <noreply@github.com>",
                    "[GitHub] Payment failed for your account",
                    notification,
                ),
                sample(
                    "e3",
                    "Weekly <newsletter@brand.example>",
                    "This week in tools",
                    None,
                ),
                sample("e4", muted, "Invoice 42", None),
            ],
            None,
        );
        crate::report_rules::record(
            &pool,
            &crate::report_rules::scope_from_alert("mail", Some(muted), None, None),
            crate::report_rules::Effect::Mute,
            "stop these",
            None,
        )
        .await
        .unwrap();
        let committed = crate::inbox_sources::commit_with_rules(&pool, &items, &rules)
            .await
            .unwrap();
        assert_eq!(committed, 4);
        let owner = Some(("owner".to_owned(), "account-critical mail".to_owned()));
        assert_eq!(decision_of(&pool, "mail:acc:e1").await, owner);
        assert_eq!(decision_of(&pool, "mail:acc:e2").await, owner);
        assert_eq!(
            decision_of(&pool, "mail:acc:e3").await,
            Some(("fyi".to_owned(), "direct notification mail".to_owned()))
        );
        assert_eq!(
            decision_of(&pool, "mail:acc:e4").await,
            None,
            "the owner's mute decides in triage"
        );
    }

    /// "Surfaced to the owner" is recorded only once his alert went out: not while the item is
    /// only an owner decision, not when the report gate held the alert back, only after the
    /// transport delivered it.
    #[tokio::test]
    async fn a_vendor_reply_is_recorded_surfaced_only_after_its_alert_was_delivered() {
        let pool = crate::storage::memory().await.unwrap();
        let now = crate::storage::now_rfc3339();
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, received_at, raw_hash, collected_at)
             VALUES('mail:acc:v1', 'mail', 'acc:v1', 'Vendor <sales@vendor.example>', 'Re: purchase order', 'we can ship', ?, 'h', ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO action_loop_outcomes(item_key, kind, source, line, status, attempts, enqueued_at, updated_at)
             VALUES('inbox:mail:acc:v1', 'inbox', 'mail', 'Vendor reply', 'enqueued', 1, ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&pool)
        .await
        .unwrap();
        let record = |status: &'static str, detail: &'static str, told_owner: bool| {
            let pool = pool.clone();
            async move {
                crate::autonomy::record_outcome(
                    &pool,
                    "inbox:mail:acc:v1",
                    status,
                    None,
                    Some(detail),
                    told_owner,
                    &crate::autonomy::Readback::from_env(),
                )
                .await
            }
        };
        let set_state = |state: &'static str| {
            let pool = pool.clone();
            let now = now.clone();
            async move {
                sqlx::query(
                    "INSERT INTO delivery_obligations(id, state, body, updated_at)
                     VALUES(?, ?, 'held', ?) ON CONFLICT(id) DO UPDATE SET state = excluded.state",
                )
                .bind(format!(
                    "{}mail:acc:v1",
                    crate::owner_alert::OBLIGATION_PREFIX
                ))
                .bind(state)
                .bind(now)
                .execute(&pool)
                .await
                .unwrap();
            }
        };
        let told = |status| record(status, "surfaced to owner", true);
        assert!(told("executed").await.is_err(), "no alert at all");
        assert!(
            told("failed").await.is_err(),
            "the claim is checked whatever the status"
        );
        set_state("suppressed").await;
        assert!(told("executed").await.is_err(), "the gate held it back");
        set_state("pending").await;
        assert!(told("executed").await.is_err(), "queued, not delivered");
        // An honest outcome that does not claim the owner was told passes.
        record("failed", "owner not told: alert still queued", false)
            .await
            .unwrap();
        set_state("delivered").await;
        told("executed").await.unwrap();
        let detail: String = sqlx::query_scalar(
            "SELECT detail FROM action_loop_outcomes WHERE item_key = 'inbox:mail:acc:v1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(detail, "surfaced to owner");
    }

    #[test]
    fn a_zele_cursor_reads_as_unix_seconds() {
        assert_eq!(
            cursor_instant(Some("1764583200")).unwrap().to_rfc3339(),
            "2025-12-01T10:00:00+00:00"
        );
        assert_eq!(
            cursor_instant(Some("2026-12-01T11:00:00+00:00"))
                .unwrap()
                .to_rfc3339(),
            "2026-12-01T11:00:00+00:00"
        );
        assert!(cursor_instant(None).is_none());
    }
}
