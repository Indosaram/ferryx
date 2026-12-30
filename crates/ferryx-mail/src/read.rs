// Copyright 2026 Maho Browser. All rights reserved.

use std::sync::Arc;

use ferryx_mail_core::models::account::AccountSummary;
use ferryx_mail_core::models::email::{EmailDetailResponse, EmailSummary};
use ferryx_mail_core::models::folder::Folder;
use ferryx_mail_core::models::search::SearchResult;
use serde::{Deserialize, Serialize};

use rusqlite::OptionalExtension;

use crate::account::{connect_mailbox, safe_logout};
use crate::error::{MailFfiError, Result};
use crate::state::AppCtx;
use ferryx_mail_core::mailbox::{MailboxBackend, MessageRef};

/// Boundary input for [`search_emails`]. `query` carries the raw Gmail-style
/// string parsed by `ferryx_mail_core::services::search::parse_search_query`; the
/// remaining fields, when present, override whatever the parsed query produced.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchParams {
    pub query: String,
    pub account_id: Option<String>,
    pub folder_id: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub subject: Option<String>,
    pub has_attachment: Option<bool>,
    pub is_unread: Option<bool>,
    pub is_starred: Option<bool>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
}

pub fn list_accounts(ctx: &AppCtx) -> Result<Vec<AccountSummary>> {
    let conn = ctx
        .pool
        .get()
        .map_err(|e| MailFfiError::Pool(e.to_string()))?;
    ferryx_mail_core::services::account::list_accounts(&conn).map_err(Into::into)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountUnreadCount {
    pub account_id: String,
    pub unread: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnreadSummary {
    pub total_unread: u64,
    pub by_account: Vec<AccountUnreadCount>,
}

/// Fast inbox-only unread summary across all accounts for the desktop/remote shell badge.
/// Excludes drafts and actively snoozed messages so the rail badge always reflects actionable mail.
pub fn get_unread_summary(ctx: &AppCtx) -> Result<UnreadSummary> {
    ctx.with_db(|conn| {
        let mut stmt = conn.prepare(
            "SELECT e.account_id, COUNT(*)
             FROM emails e
             INNER JOIN folders f ON e.folder_id = f.id
             WHERE LOWER(f.folder_type) = 'inbox'
               AND e.is_read = 0
               AND e.is_draft = 0
               AND (e.snoozed_until IS NULL OR julianday(e.snoozed_until) <= julianday('now'))
               AND NOT EXISTS (
                   SELECT 1 FROM sender_screening ss
                   WHERE ss.account_id = e.account_id
                     AND ss.sender_email = LOWER(TRIM(e.from_address))
                     AND (
                         ss.status = 'blocked'
                         OR (
                             ss.status = 'pending'
                             AND COALESCE((SELECT value FROM app_settings WHERE key = 'mail.gatekeeper_enabled'), 'false') = 'true'
                         )
                     )
               )
             GROUP BY e.account_id
             ORDER BY e.account_id",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let account_id: String = row.get(0)?;
                let unread: i64 = row.get(1)?;
                Ok(AccountUnreadCount {
                    account_id,
                    unread: unread.max(0) as u64,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let total_unread = rows.iter().map(|entry| entry.unread).sum();
        Ok(UnreadSummary {
            total_unread,
            by_account: rows,
        })
    })
}

/// Total unread inbox messages across every account (excluding drafts, active snoozes, and screened senders).
pub fn total_inbox_unread(ctx: &AppCtx) -> Result<u64> {
    ctx.with_db(|conn| {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*)
             FROM emails e
             INNER JOIN folders f ON e.folder_id = f.id
             WHERE LOWER(f.folder_type) = 'inbox'
               AND e.is_read = 0
               AND e.is_draft = 0
               AND (e.snoozed_until IS NULL OR julianday(e.snoozed_until) <= julianday('now'))
               AND NOT EXISTS (
                   SELECT 1 FROM sender_screening ss
                   WHERE ss.account_id = e.account_id
                     AND ss.sender_email = LOWER(TRIM(e.from_address))
                     AND (
                         ss.status = 'blocked'
                         OR (
                             ss.status = 'pending'
                             AND COALESCE((SELECT value FROM app_settings WHERE key = 'mail.gatekeeper_enabled'), 'false') = 'true'
                         )
                     )
               )",
            [],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as u64)
    })
}

/// One inbox message of any account, with what the Ferryx inbox and the unified mail list show.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InboxMessage {
    pub id: String,
    pub account_id: String,
    pub account_email: String,
    pub folder_id: String,
    pub uid: i64,
    pub message_id: String,
    pub subject: String,
    pub from_address: String,
    pub from_name: Option<String>,
    pub date: String,
    pub snippet: String,
    pub is_read: bool,
    pub is_starred: bool,
    pub has_attachments: bool,
    pub smart_category: Option<String>,
    /// Local, monotonically increasing insert order of the stored row (SQLite rowid). The hub
    /// collector's cursor; unlike the sender's `Date` header it cannot be forged or late.
    #[serde(default)]
    pub seq: i64,
    /// When this store inserted the row (RFC 3339, UTC). A `date` later than this is a
    /// future-dated header; readers clamp to it.
    #[serde(default)]
    pub inserted_at: String,
}

/// The `app_settings` key holding a JSON array of account ids the owner keeps away from the
/// assistant: the hub inbox, its briefs, AI features, OTP lookup and agents never see their
/// mail.
pub const AI_EXCLUDED_KEY: &str = "mail.ai_excluded_accounts";

/// Error text prefix of a read refused because the account is kept from the assistant.
pub const ASSISTANT_EXCLUDED: &str = "ASSISTANT_EXCLUDED";

/// The account ids kept from the assistant. A missing or empty setting excludes nothing; a
/// malformed one is an error, so every caller fails closed instead of reading everything.
pub fn ai_excluded_accounts_conn(conn: &rusqlite::Connection) -> Result<Vec<String>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = ?1",
            [AI_EXCLUDED_KEY],
            |row| row.get(0),
        )
        .optional()?;
    match raw.as_deref().map(str::trim) {
        None | Some("") => Ok(Vec::new()),
        Some(raw) => serde_json::from_str::<Vec<String>>(raw).map_err(|e| {
            MailFfiError::InvalidRequest(format!(
                "{ASSISTANT_EXCLUDED}: {AI_EXCLUDED_KEY} is not a JSON array of account ids: {e}"
            ))
        }),
    }
}

/// [`ai_excluded_accounts_conn`] on the shared connection.
pub fn ai_excluded_accounts(ctx: &AppCtx) -> Result<Vec<String>> {
    ctx.with_db(ai_excluded_accounts_conn)
}

/// Whether the assistant (AI features, agents, the hub, OTP lookup) may read `account_id`.
pub fn assistant_may_read_conn(conn: &rusqlite::Connection, account_id: &str) -> Result<bool> {
    Ok(!ai_excluded_accounts_conn(conn)?
        .iter()
        .any(|excluded| excluded == account_id))
}

/// [`assistant_may_read_conn`] on the shared connection.
pub fn assistant_may_read(ctx: &AppCtx, account_id: &str) -> Result<bool> {
    ctx.with_db(|conn| assistant_may_read_conn(conn, account_id))
}

/// `Ok(())` when the assistant may read `account_id`, else an `ASSISTANT_EXCLUDED` error.
pub fn require_assistant_may_read(conn: &rusqlite::Connection, account_id: &str) -> Result<()> {
    if assistant_may_read_conn(conn, account_id)? {
        Ok(())
    } else {
        Err(MailFfiError::InvalidRequest(format!(
            "{ASSISTANT_EXCLUDED}: account {account_id} is kept from the assistant"
        )))
    }
}

/// How far back (by the message's own date) the hub collector looks: late mail a few days old
/// is still collected, a backfill of years-old mail is not.
pub const HUB_RECENT_DAYS: i64 = 14;

const INBOX_COLUMNS: &str =
    "e.id, e.account_id, a.email, e.folder_id, e.uid, e.message_id, e.subject,
                    e.from_address, e.from_name, e.date, e.snippet, e.is_read, e.is_starred,
                    e.has_attachments, e.smart_category, e.rowid,
                    strftime('%Y-%m-%dT%H:%M:%SZ', e.created_at)";

fn inbox_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<InboxMessage> {
    Ok(InboxMessage {
        id: row.get(0)?,
        account_id: row.get(1)?,
        account_email: row.get(2)?,
        folder_id: row.get(3)?,
        uid: row.get(4)?,
        message_id: row.get(5)?,
        subject: row.get(6)?,
        from_address: row.get(7)?,
        from_name: row.get(8)?,
        date: row.get(9)?,
        snippet: row.get(10)?,
        is_read: row.get(11)?,
        is_starred: row.get(12)?,
        has_attachments: row.get(13)?,
        smart_category: row.get(14)?,
        seq: row.get(15)?,
        inserted_at: row.get::<_, Option<String>>(16)?.unwrap_or_default(),
    })
}

fn normalize_utc_rfc3339(value: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(value)
        .or_else(|_| chrono::DateTime::parse_from_rfc2822(value))
        .map(|dt| {
            dt.with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        })
        .unwrap_or_else(|_| value.to_string())
}

/// Inbox messages the assistant may read that this store inserted after `after_seq` (see
/// [`InboxMessage::seq`]), in insert order, at most `limit`. Only messages dated within
/// [`HUB_RECENT_DAYS`] are returned, so a backfill of old mail does not flood the hub; a
/// message is never skipped for a same-second tie or for arriving late, because the cursor is
/// the local insert order rather than the sender's `Date` header. `not_before` (RFC 3339) also
/// drops messages dated at or before it: a migration aid for a cursor stored as a date.
pub fn inbox_after_seq(
    ctx: &AppCtx,
    after_seq: i64,
    not_before: Option<&str>,
    limit: i64,
) -> Result<Vec<InboxMessage>> {
    let recent_cutoff = (chrono::Utc::now() - chrono::Duration::days(HUB_RECENT_DAYS))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let not_before_norm = not_before.map(normalize_utc_rfc3339);
    ctx.with_db(|conn| {
        let sql = format!(
            "SELECT {INBOX_COLUMNS}
             FROM emails e
             JOIN folders f ON f.id = e.folder_id
             JOIN accounts a ON a.id = e.account_id
             WHERE f.folder_type = 'inbox' AND e.is_draft = 0
               AND e.rowid > ?1
               AND e.account_id NOT IN (SELECT value FROM json_each(COALESCE(
                   (SELECT value FROM app_settings WHERE key = '{AI_EXCLUDED_KEY}'), '[]')))
               AND (e.snoozed_until IS NULL OR julianday(e.snoozed_until) <= julianday('now'))
               AND e.date >= ?2
               AND (?3 IS NULL OR e.date > ?3)
             ORDER BY e.rowid ASC
             LIMIT ?4"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params![after_seq, recent_cutoff, not_before_norm, limit],
            inbox_row,
        )?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    })
}

/// Inbox messages of every account the assistant may read (see [`AI_EXCLUDED_KEY`]), newest
/// first. `after` (RFC 3339) keeps only messages dated later; `oldest_first` reverses the
/// order, for a collector that walks forward from a cursor.
pub fn list_all_inboxes(
    ctx: &AppCtx,
    after: Option<&str>,
    oldest_first: bool,
    limit: i64,
    offset: i64,
) -> Result<Vec<InboxMessage>> {
    let after_norm = after.map(normalize_utc_rfc3339);
    ctx.with_db(|conn| {
        let order = if oldest_first { "ASC" } else { "DESC" };
        let sql = format!(
            "SELECT {INBOX_COLUMNS}
             FROM emails e
             JOIN folders f ON f.id = e.folder_id
             JOIN accounts a ON a.id = e.account_id
             WHERE f.folder_type = 'inbox' AND e.is_draft = 0
               AND e.account_id NOT IN (SELECT value FROM json_each(COALESCE(
                   (SELECT value FROM app_settings WHERE key = '{AI_EXCLUDED_KEY}'), '[]')))
               AND (e.snoozed_until IS NULL OR julianday(e.snoozed_until) <= julianday('now'))
               AND (?1 IS NULL OR e.date > ?1)
             ORDER BY e.date {order}, e.id {order}
             LIMIT ?2 OFFSET ?3"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params![after_norm, limit, offset], inbox_row)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    })
}

/// The plain-text body of one stored message, when it was fetched and its account is open to the
/// assistant (see [`AI_EXCLUDED_KEY`]).
pub fn body_text(ctx: &AppCtx, email_id: &str) -> Result<Option<String>> {
    ctx.with_db(|conn| {
        let body: Option<Option<String>> = conn
            .query_row(
                &format!(
                    "SELECT body_text FROM emails WHERE id = ?1
                       AND account_id NOT IN (SELECT value FROM json_each(COALESCE(
                           (SELECT value FROM app_settings WHERE key = '{AI_EXCLUDED_KEY}'), '[]')))"
                ),
                [email_id],
                |row| row.get(0),
            )
            .map(Some)
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })?;
        Ok(body.flatten())
    })
}

pub fn list_folders(ctx: &AppCtx, account_id: &str) -> Result<Vec<Folder>> {
    let conn = ctx
        .pool
        .get()
        .map_err(|e| MailFfiError::Pool(e.to_string()))?;
    ferryx_mail_core::services::folder::list_folders(&conn, account_id).map_err(Into::into)
}

pub fn list_local_emails(
    ctx: &AppCtx,
    account_id: &str,
    folder_id: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<EmailSummary>> {
    let conn = ctx
        .pool
        .get()
        .map_err(|e| MailFfiError::Pool(e.to_string()))?;
    ferryx_mail_core::services::email::list_emails(&conn, account_id, folder_id, limit, offset)
        .map_err(Into::into)
}

pub fn list_thread(ctx: &AppCtx, account_id: &str, message_id: &str) -> Result<Vec<EmailSummary>> {
    let conn = ctx
        .pool
        .get()
        .map_err(|e| MailFfiError::Pool(e.to_string()))?;
    ferryx_mail_core::services::email::list_thread_emails(&conn, account_id, message_id)
        .map_err(Into::into)
}

pub fn search_emails(ctx: &AppCtx, params: &SearchParams) -> Result<SearchResult> {
    let conn = ctx
        .pool
        .get()
        .map_err(|e| MailFfiError::Pool(e.to_string()))?;
    let mut query = ferryx_mail_core::services::search::parse_search_query(&params.query);
    if params.account_id.is_some() {
        query.account_id = params.account_id.clone();
    }
    if params.folder_id.is_some() {
        query.folder_id = params.folder_id.clone();
        query.mailbox = None;
    }
    if params.limit.is_some() {
        query.limit = params.limit;
    }
    if params.offset.is_some() {
        query.offset = params.offset;
    }
    query.from = params.from.clone().or(query.from);
    query.to = params.to.clone().or(query.to);
    query.subject = params.subject.clone().or(query.subject);
    query.has_attachment = params.has_attachment.or(query.has_attachment);
    query.is_unread = params.is_unread.or(query.is_unread);
    query.is_starred = params.is_starred.or(query.is_starred);
    query.date_from = params.date_from.clone().or(query.date_from);
    query.date_to = params.date_to.clone().or(query.date_to);
    ferryx_mail_core::services::search::search_emails(&conn, &query).map_err(Into::into)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteSearchResult {
    pub emails: Vec<EmailSummary>,
    pub total_count: i64,
    pub query: String,
    pub remote_matched: usize,
    pub hydrated_count: usize,
}

/// Hydrate envelopes discovered by remote IMAP `UID SEARCH` into SQLite without
/// advancing `last_synced_uid`, triggering incoming mail rules, or firing NewMail alerts.
pub(crate) fn hydrate_remote_search_envelopes(
    conn: &rusqlite::Connection,
    account_id: &str,
    folder_id: &str,
    envelopes: &[ferryx_mail_core::imap_client::ImapEnvelope],
) -> Result<usize> {
    if envelopes.is_empty() {
        return Ok(0);
    }
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut envelopes = envelopes.to_vec();
    let tx = if conn.is_autocommit() {
        Some(conn.unchecked_transaction()?)
    } else {
        None
    };
    let hydrated = {
        let db: &rusqlite::Connection = tx.as_deref().unwrap_or(conn);
        ferryx_mail_core::mailbox::store::assign_uids(db, folder_id, &mut envelopes)?;
        let mut email_stmt = db.prepare_cached(
            "INSERT OR IGNORE INTO emails
             (id, account_id, folder_id, uid, message_id, in_reply_to, subject,
              from_address, from_name, to_addresses, cc_addresses, date, snippet,
              is_read, is_starred, is_draft, has_attachments, raw_size, created_at, smart_category,
              remote_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 0, ?16, ?17, ?18, ?19, ?20)",
        )?;
        let mut att_stmt = db.prepare_cached(
            "INSERT OR IGNORE INTO attachments (id, email_id, part_id, filename, mime_type, size, content_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        let mut hydrated = 0usize;
        for env in &envelopes {
            let email_id = uuid::Uuid::new_v4().to_string();
            let smart_category =
                crate::ffi::organize_api::heuristic_classify(&env.from_address, &env.subject);
            let normalized_date = chrono::DateTime::parse_from_rfc2822(&env.date)
                .or_else(|_| chrono::DateTime::parse_from_rfc3339(&env.date))
                .map(|dt| {
                    dt.with_timezone(&chrono::Utc)
                        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                })
                .unwrap_or_else(|_| env.date.clone());
            let inserted = email_stmt.execute(rusqlite::params![
                email_id,
                account_id,
                folder_id,
                env.uid as i64,
                if env.message_id.is_empty() {
                    Option::<String>::None
                } else {
                    Some(env.message_id.clone())
                },
                env.in_reply_to,
                env.subject,
                env.from_address,
                env.from_name,
                serde_json::to_string(&env.to_addresses).unwrap_or_else(|_| "[]".to_string()),
                serde_json::to_string(&env.cc_addresses).unwrap_or_else(|_| "[]".to_string()),
                normalized_date,
                env.subject.chars().take(100).collect::<String>(),
                env.flags.iter().any(|f| f.contains("Seen")),
                env.flags.iter().any(|f| f.contains("Flagged")),
                env.has_attachments,
                env.size as i64,
                now,
                smart_category,
                env.remote_id,
            ])?;
            if inserted > 0 {
                hydrated += inserted;
                for att in &env.attachments {
                    let _ = att_stmt.execute(rusqlite::params![
                        uuid::Uuid::new_v4().to_string(),
                        email_id,
                        att.part_id,
                        att.filename,
                        att.mime_type,
                        att.size,
                        att.content_id.clone().or_else(|| Some(att.part_id.clone()))
                    ]);
                }
            }
        }
        hydrated
    };
    if let Some(tx) = tx {
        tx.commit()?;
    }
    Ok(hydrated)
}

/// Real server-side IMAP `UID SEARCH` via `EXAMINE` (read-only), hydrating uncached hits
/// into the local store and returning the merged, deduplicated `RemoteSearchResult`.
pub async fn search_emails_remote(
    ctx: Arc<AppCtx>,
    params: SearchParams,
) -> Result<RemoteSearchResult> {
    let mut parsed = ferryx_mail_core::services::search::parse_search_query(&params.query);
    if params.account_id.is_some() {
        parsed.account_id = params.account_id.clone();
    }
    if params.folder_id.is_some() {
        parsed.folder_id = params.folder_id.clone();
        parsed.mailbox = None;
    }
    parsed.from = params.from.clone().or(parsed.from);
    parsed.to = params.to.clone().or(parsed.to);
    parsed.subject = params.subject.clone().or(parsed.subject);
    parsed.is_unread = params.is_unread.or(parsed.is_unread);
    parsed.is_starred = params.is_starred.or(parsed.is_starred);
    parsed.date_from = params.date_from.clone().or(parsed.date_from);
    parsed.date_to = params.date_to.clone().or(parsed.date_to);

    let criteria = ferryx_mail_core::imap_client::ImapSearchCriteria {
        text: if parsed.query.trim().is_empty() {
            None
        } else {
            Some(parsed.query.clone())
        },
        from: parsed.from.clone(),
        to: parsed.to.clone(),
        subject: parsed.subject.clone(),
        since: parsed.date_from.clone(),
        before: parsed.date_to.clone(),
        is_unread: parsed.is_unread,
        is_starred: parsed.is_starred,
    };

    if ferryx_mail_core::imap_client::build_imap_search_query(&criteria).is_none() {
        let local = search_emails(&ctx, &params)?;
        return Ok(RemoteSearchResult {
            emails: local.emails,
            total_count: local.total_count,
            query: local.query,
            remote_matched: 0,
            hydrated_count: 0,
        });
    }

    let limit = params.limit.unwrap_or(50).clamp(1, 200) as usize;
    let target_account_id = parsed.account_id.clone();
    let target_folder_id = parsed.folder_id.clone();
    let target_mailbox = parsed.mailbox.clone();

    let (remote_matched, hydrated_count) = {
        let search_ctx = Arc::clone(&ctx);
        tokio::task::spawn_blocking(move || -> Result<(usize, usize)> {
            // Resolve target (account_id, folder_id, folder_path, uid_validity) tuples.
            let targets: Vec<(String, String, String, u32)> = search_ctx.with_db(|conn| {
                let account_ids: Vec<String> = if let Some(ref aid) = target_account_id {
                    vec![aid.clone()]
                } else {
                    let mut s = conn.prepare("SELECT id FROM accounts ORDER BY created_at ASC")?;
                    let rows = s
                        .query_map([], |row| row.get::<_, String>(0))?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    rows
                };

                let mut out = Vec::new();
                for aid in account_ids {
                    if let Some(ref fid) = target_folder_id {
                        if let Ok((id, path, uv)) = conn.query_row(
                            "SELECT id, path, COALESCE(uid_validity, 0) FROM folders WHERE id = ?1 AND account_id = ?2",
                            rusqlite::params![fid, &aid],
                            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, u32>(2)?)),
                        ) {
                            out.push((aid.clone(), id, path, uv));
                        }
                        continue;
                    }
                    if let Some(ref mb) = target_mailbox {
                        if let Ok((id, path, uv)) = conn.query_row(
                            "SELECT id, path, COALESCE(uid_validity, 0) FROM folders
                             WHERE account_id = ?1
                               AND (name = ?2 COLLATE NOCASE OR path = ?2 COLLATE NOCASE OR folder_type = ?2 COLLATE NOCASE)
                             LIMIT 1",
                            rusqlite::params![&aid, mb],
                            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, u32>(2)?)),
                        ) {
                            out.push((aid.clone(), id, path, uv));
                            continue;
                        }
                    }
                    // Default: prefer Archive/All Mail when present (covers full Gmail/IMAP history), plus Inbox.
                    let mut stmt = conn.prepare(
                        "SELECT id, path, COALESCE(uid_validity, 0) FROM folders
                         WHERE account_id = ?1 AND LOWER(folder_type) IN ('archive', 'inbox')
                         ORDER BY CASE WHEN LOWER(folder_type) = 'archive' THEN 0 ELSE 1 END
                         LIMIT 2",
                    )?;
                    let rows = stmt
                        .query_map([&aid], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, u32>(2)?))
                        })?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    for (id, path, uv) in rows {
                        out.push((aid.clone(), id, path, uv));
                    }
                }
                Ok(out)
            })?;

            let mut total_matched = 0usize;
            let mut total_hydrated = 0usize;

            // Group targets by account so we open at most one IMAP session per account.
            let mut by_account: std::collections::BTreeMap<String, Vec<(String, String, u32)>> =
                std::collections::BTreeMap::new();
            for (aid, fid, path, uv) in targets {
                by_account.entry(aid).or_default().push((fid, path, uv));
            }

            for (account_id, folders) in by_account {
                let mut auth = match crate::account::resolve_account_auth_pooled(
                    &search_ctx.pool,
                    &search_ctx.credential_key,
                    &account_id,
                ) {
                    Ok(auth) => auth,
                    Err(err) => {
                        log::warn!("[mail-search] remote search skipped for {account_id}: {err}");
                        continue;
                    }
                };
                let mut client = match crate::account::connect_mailbox_with_retry_pooled(
                    &search_ctx.pool,
                    &search_ctx.credential_key,
                    &mut auth,
                ) {
                    Ok(client) => client,
                    Err(err) => {
                        log::warn!("[mail-search] IMAP connect failed for {account_id}: {err}");
                        continue;
                    }
                };

                for (folder_id, folder_path, local_uid_validity) in folders {
                    let (matched, server_uid_validity) =
                        match client.search(&folder_path, &criteria, limit) {
                            Ok(res) => res,
                            Err(err) => {
                                log::warn!(
                                    "[mail-search] UID SEARCH failed on {account_id}/{folder_path}: {err}"
                                );
                                continue;
                            }
                        };
                    if matched.is_empty() {
                        continue;
                    }
                    total_matched += matched.len();

                    // Skip hydration if server UIDVALIDITY diverged (let normal sync reset epoch).
                    if local_uid_validity != 0
                        && server_uid_validity != 0
                        && server_uid_validity != local_uid_validity
                    {
                        continue;
                    }

                    // Filter to messages not yet cached in SQLite.
                    let missing: Vec<MessageRef> = search_ctx.with_db(|conn| {
                        let mut stmt = conn.prepare(
                            "SELECT EXISTS(SELECT 1 FROM emails WHERE folder_id = ?1
                             AND CASE WHEN ?3 IS NULL THEN uid = ?2 ELSE remote_id = ?3 END)",
                        )?;
                        let mut missing = Vec::new();
                        for message in &matched {
                            let cached: bool = stmt.query_row(
                                rusqlite::params![folder_id, message.uid, message.remote_id],
                                |row| row.get(0),
                            )?;
                            if !cached {
                                missing.push(message.clone());
                            }
                        }
                        Ok(missing)
                    })?;

                    if missing.is_empty() {
                        continue;
                    }

                    match client.fetch_envelopes(&folder_path, &missing) {
                        Ok(envelopes) => {
                            let hydrated = search_ctx.with_db(|conn| {
                                hydrate_remote_search_envelopes(
                                    conn,
                                    &account_id,
                                    &folder_id,
                                    &envelopes,
                                )
                            })?;
                            total_hydrated += hydrated;
                        }
                        Err(err) => {
                            log::warn!(
                                "[mail-search] UID FETCH failed on {account_id}/{folder_path}: {err}"
                            );
                        }
                    }
                }
                safe_logout(client);
            }

            Ok((total_matched, total_hydrated))
        })
        .await
        .map_err(|e| MailFfiError::Internal(format!("remote search join error: {e}")))??
    };

    let local = search_emails(&ctx, &params)?;
    Ok(RemoteSearchResult {
        emails: local.emails,
        total_count: local.total_count,
        query: local.query,
        remote_matched,
        hydrated_count,
    })
}

/// [`search_emails`] for an agent or the assistant: an explicit `account_id` the owner kept
/// from the assistant is refused, and without one every excluded account's mail is dropped
/// from the result.
pub fn search_emails_for_assistant(ctx: &AppCtx, params: &SearchParams) -> Result<SearchResult> {
    let excluded = ai_excluded_accounts(ctx)?;
    if let Some(account_id) = params.account_id.as_deref() {
        if excluded.iter().any(|e| e == account_id) {
            return Err(MailFfiError::InvalidRequest(format!(
                "{ASSISTANT_EXCLUDED}: account {account_id} is kept from the assistant"
            )));
        }
    }
    let mut result = search_emails(ctx, params)?;
    retain_assistant_readable(&mut result, &excluded);
    Ok(result)
}

/// Drops excluded accounts' messages from a search result, keeping `total_count` honest.
pub fn retain_assistant_readable(result: &mut SearchResult, excluded: &[String]) {
    if excluded.is_empty() {
        return;
    }
    let before = result.emails.len();
    result
        .emails
        .retain(|email| !excluded.iter().any(|e| e == &email.account_id));
    let dropped = (before - result.emails.len()) as i64;
    if dropped > 0 {
        result.total_count = (result.total_count - dropped).max(result.emails.len() as i64);
    }
}

/// [`get_email`] for an agent or the assistant: refused for an account kept from it.
pub async fn get_email_for_assistant(
    ctx: Arc<AppCtx>,
    email_id: &str,
) -> Result<EmailDetailResponse> {
    let id = email_id.to_string();
    let check_ctx = Arc::clone(&ctx);
    tokio::task::spawn_blocking(move || {
        check_ctx.with_db(|conn| {
            let account_id: Option<String> = conn
                .query_row(
                    "SELECT account_id FROM emails WHERE id = ?1",
                    [&id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(account_id) = account_id else {
                return Err(MailFfiError::Core(
                    ferryx_mail_core::error::AppError::NotFound(format!("Email {id} not found")),
                ));
            };
            require_assistant_may_read(conn, &account_id)
        })
    })
    .await
    .map_err(|e| MailFfiError::Internal(format!("read join error: {e}")))??;
    get_email(ctx, email_id).await
}

/// Inbox messages of every account the assistant may read, newest first, without bodies: the
/// agent-facing `AgentListInbox` method.
pub fn list_inbox_for_assistant(
    ctx: &AppCtx,
    limit: i64,
    offset: i64,
) -> Result<Vec<InboxMessage>> {
    list_all_inboxes(ctx, None, false, limit.clamp(1, 200), offset.max(0))
}

/// Agent-facing reads (`ferryx-cli mail list/search/read`). Each one honors the per-account
/// "assistant can read" switch; the owner's own mail UI keeps using the unfiltered methods.
pub mod assistant {
    use super::*;

    async fn blocking<T, F>(work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<AppCtx>) -> Result<T> + Send + 'static,
    {
        let ctx = crate::state::ctx()?;
        tokio::task::spawn_blocking(move || work(ctx))
            .await
            .map_err(|e| MailFfiError::Internal(format!("read join error: {e}")))?
    }

    /// `AgentListInbox(limit, offset)`.
    pub async fn list_inbox(limit: i64, offset: i64) -> Result<serde_json::Value> {
        let rows = blocking(move |ctx| list_inbox_for_assistant(&ctx, limit, offset)).await?;
        Ok(serde_json::to_value(rows)?)
    }

    /// `AgentSearchEmails(query_json)`: the same JSON as `SearchEmails`.
    pub async fn search(query_json: String) -> Result<serde_json::Value> {
        let params: SearchParams = serde_json::from_str(&query_json)?;
        let result = blocking(move |ctx| search_emails_for_assistant(&ctx, &params)).await?;
        Ok(serde_json::to_value(result)?)
    }

    /// `AgentGetEmail(email_id)`.
    pub async fn get(email_id: String) -> Result<serde_json::Value> {
        let ctx = crate::state::ctx()?;
        Ok(serde_json::to_value(
            get_email_for_assistant(ctx, &email_id).await?,
        )?)
    }
}

pub async fn get_email(ctx: Arc<AppCtx>, email_id: &str) -> Result<EmailDetailResponse> {
    let email_id = email_id.to_string();
    tokio::task::spawn_blocking(move || get_email_blocking(&ctx, &email_id))
        .await
        .map_err(|e| MailFfiError::Internal(format!("read join error: {e}")))?
}

fn get_email_blocking(ctx: &AppCtx, email_id: &str) -> Result<EmailDetailResponse> {
    get_email_with_connector(ctx, email_id, connect_mailbox)
}

fn get_email_with_connector<B: Into<Box<dyn MailboxBackend>>>(
    ctx: &AppCtx,
    email_id: &str,
    connect: impl FnOnce(&crate::account::AccountAuth) -> Result<B>,
) -> Result<EmailDetailResponse> {
    // The database is one connection behind a mutex, so the guard is scoped to
    // each database step and released for the length of the IMAP fetch.
    let (mut email, attachments, needs_fetch) = ctx.with_db(|conn| {
        Ok(ferryx_mail_core::services::email::get_email_from_db(
            conn, email_id,
        )?)
    })?;
    if needs_fetch {
        let uid = u32::try_from(email.uid)
            .ok()
            .filter(|uid| *uid > 0)
            .ok_or(MailFfiError::InvalidArg("email has no valid IMAP UID"))?;
        let (folder_path, epoch) = ctx.with_db(|conn| {
            let (folder_path, epoch): (String, Option<u32>) = conn.query_row(
                "SELECT path, uid_validity FROM folders WHERE id = ?1 AND account_id = ?2",
                rusqlite::params![email.folder_id, email.account_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let epoch = epoch
                .filter(|epoch| *epoch > 0)
                .ok_or(MailFfiError::InvalidArg("mailbox epoch is unavailable"))?;
            Ok((folder_path, epoch))
        })?;
        let remote_id: Option<String> = ctx.with_db(|conn| {
            Ok(conn.query_row(
                "SELECT remote_id FROM emails WHERE id = ?1",
                [email_id],
                |row| row.get(0),
            )?)
        })?;
        let message = MessageRef { uid, remote_id };
        let resolved = crate::account::resolve_account_auth_pooled(
            &ctx.pool,
            &ctx.credential_key,
            &email.account_id,
        )?;
        let mut client: Box<dyn MailboxBackend> = connect(&resolved)?.into();
        let fetched = (|| -> Result<_> {
            if client.folder_epoch(&folder_path)? != epoch {
                return Err(MailFfiError::Internal(
                    "mailbox epoch changed before body fetch".into(),
                ));
            }
            Ok(client.fetch_body(&folder_path, &message)?)
        })();
        safe_logout(client);
        let fetched = fetched?;
        let mut conn = ctx
            .pool
            .get()
            .map_err(|e| MailFfiError::Pool(e.to_string()))?;
        let transaction =
            conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM emails e JOIN folders f ON e.folder_id=f.id
             AND e.account_id=f.account_id WHERE e.id=?1 AND e.account_id=?2
             AND e.folder_id=?3 AND e.uid=?4 AND f.path=?5 AND f.uid_validity=?6)",
            rusqlite::params![
                email_id,
                email.account_id,
                email.folder_id,
                uid,
                folder_path,
                epoch
            ],
            |row| row.get(0),
        )?;
        if !current {
            return Err(MailFfiError::Internal(
                "mailbox identity changed during body fetch".into(),
            ));
        }
        if let Some(fetched) = fetched {
            ferryx_mail_core::services::email::update_email_body_with_mdn(
                &transaction,
                email_id,
                fetched.body_text.clone(),
                fetched.body_html.clone(),
                fetched.mdn_requested,
            )?;
            email.body_text = fetched.body_text;
            email.body_html = fetched.body_html;
        }
        transaction.commit()?;
    }
    Ok(EmailDetailResponse { email, attachments })
}

#[cfg(test)]
#[path = "read_body_review_tests.rs"]
mod body_review_tests;

#[cfg(test)]
#[path = "read_query_tests.rs"]
mod read_query_tests;

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn body_reader_releases_database_during_oauth_refresh() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::time::Duration;

        let ctx = crate::test_support::ctx(crate::test_support::pool_with_seeded_data());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let token_url = format!("http://{}", listener.local_addr().unwrap());
        ctx.with_db(|conn| {
            conn.execute_batch(
                "UPDATE emails SET body_text=NULL,body_html=NULL,body_fetched_at=NULL WHERE id='em1';
                 UPDATE folders SET uid_validity=1234 WHERE id='fold1';",
            )?;
            conn.execute(
                "UPDATE accounts SET auth_type='oauth2_gmail',oauth2_client_id='review-loopback',
                 smtp_host=?1,oauth2_refresh_token='refresh',oauth2_access_token=NULL,
                 oauth2_expires_at='2000-01-01T00:00:00Z' WHERE id='acc1'",
                [token_url],
            )?;
            Ok(())
        }).unwrap();
        let pool = ctx.pool.clone();
        let token_server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut wire = BufReader::new(socket);
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert!(wire.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            wire.read_exact(&mut vec![0; length]).unwrap();
            let (done, received) = mpsc::channel();
            let database_reader = std::thread::spawn(move || {
                let conn = pool.get().unwrap();
                let count: i64 = conn
                    .query_row("SELECT COUNT(*) FROM emails", [], |row| row.get(0))
                    .unwrap();
                done.send(count).unwrap();
            });
            let available = received.recv_timeout(Duration::from_secs(2));
            let payload = r#"{"access_token":"fresh-token","expires_in":3600}"#;
            write!(wire.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", payload.len(), payload).unwrap();
            drop(wire);
            database_reader.join().unwrap();
            available
        });

        let result = get_email_with_connector(
            &ctx,
            "em1",
            |auth| -> Result<Box<dyn MailboxBackend>> {
                assert!(
                    matches!(&auth.auth, crate::account::ImapAuth::OAuth2 { access_token } if access_token == "fresh-token")
                );
                Err(MailFfiError::InvalidArg("test stops before IMAP"))
            },
        );

        assert!(matches!(
            result,
            Err(MailFfiError::InvalidArg("test stops before IMAP"))
        ));
        assert!(
            token_server.join().unwrap().is_ok(),
            "database must be available before the HTTP refresh responds"
        );
    }

    #[test]
    fn list_local_emails_returns_seeded_messages() {
        let pool = crate::test_support::pool_with_seeded_data();
        let ctx = crate::test_support::ctx(pool);
        let emails = list_local_emails(&ctx, "acc1", "fold1", 10, 0).unwrap();
        assert_eq!(emails.len(), 2);
    }

    #[test]
    fn list_accounts_returns_all_seeded_accounts() {
        let pool = crate::test_support::pool_with_seeded_data();
        let ctx = crate::test_support::ctx(pool);
        let accounts = list_accounts(&ctx).unwrap();
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].id, "acc1");
        assert_eq!(accounts[1].id, "acc2");
    }

    #[test]
    fn list_folders_returns_account_folders_ordered_by_name() {
        let pool = crate::test_support::pool_with_seeded_data();
        let ctx = crate::test_support::ctx(pool);
        let folders = list_folders(&ctx, "acc1").unwrap();
        assert_eq!(folders.len(), 2);
        assert_eq!(folders[0].name, "INBOX");
        assert_eq!(folders[1].name, "Sent");
    }

    #[test]
    fn list_thread_returns_full_thread_in_date_order() {
        let pool = crate::test_support::pool_with_seeded_data();
        let ctx = crate::test_support::ctx(pool);
        let thread = list_thread(&ctx, "acc1", "<msg1@example.com>").unwrap();
        assert_eq!(thread.len(), 2);
        assert_eq!(thread[0].id, "em1");
        assert_eq!(thread[1].id, "em2");
    }

    #[test]
    fn search_matches_subject_across_thread() {
        let pool = crate::test_support::pool_with_seeded_data();
        let ctx = crate::test_support::ctx(pool);
        let params = SearchParams {
            query: "Hello".to_string(),
            ..Default::default()
        };
        let result = search_emails(&ctx, &params).unwrap();
        assert_eq!(result.emails.len(), 2);
        assert_eq!(result.total_count, 2);
    }

    #[test]
    fn search_is_starred_operator_filters_to_starred_only() {
        let pool = crate::test_support::pool_with_seeded_data();
        let ctx = crate::test_support::ctx(pool);
        let params = SearchParams {
            query: "is:starred".to_string(),
            ..Default::default()
        };
        let result = search_emails(&ctx, &params).unwrap();
        assert_eq!(result.emails.len(), 1);
        assert_eq!(result.emails[0].id, "em2");
    }

    #[test]
    fn search_explicit_pagination_overlays_parsed_query() {
        let pool = crate::test_support::pool_with_seeded_data();
        let ctx = crate::test_support::ctx(pool);
        let page1 = search_emails(
            &ctx,
            &SearchParams {
                query: "Hello".to_string(),
                account_id: Some("acc1".to_string()),
                folder_id: None,
                limit: Some(1),
                offset: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
        let page2 = search_emails(
            &ctx,
            &SearchParams {
                query: "Hello".to_string(),
                account_id: Some("acc1".to_string()),
                folder_id: None,
                limit: Some(1),
                offset: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(page1.emails.len(), 1);
        assert_eq!(page1.total_count, 2);
        assert_eq!(page2.emails.len(), 1);
        assert_eq!(page2.total_count, 2);
        assert_ne!(page1.emails[0].id, page2.emails[0].id);
    }

    #[test]
    fn search_params_deserialize_from_json_boundary() {
        let params: SearchParams =
            serde_json::from_str(r#"{"query":"is:starred","account_id":"acc1","limit":5}"#)
                .unwrap();
        assert_eq!(params.query, "is:starred");
        assert_eq!(params.account_id.as_deref(), Some("acc1"));
        assert_eq!(params.limit, Some(5));
        assert_eq!(params.offset, None);
    }
}
