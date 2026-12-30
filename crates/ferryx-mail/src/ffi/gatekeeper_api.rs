// Copyright 2026 Maho Browser. All rights reserved.

//! Gatekeeper sender screening engine (Spark / Hey / Roost Mail parity).
//!
//! Unknown first-time senders arriving in Inbox are held in `sender_screening`
//! (`status = 'pending'`) until the owner approves or blocks them. Known contacts,
//! self addresses, prior Sent recipients, replied threads, and baseline-sync senders
//! are auto-approved with zero false positives.

use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::decision_sync::journal::{self, Stamp};
use crate::error::{MailFfiError, Result};
use crate::state::AppCtx;

pub const GATEKEEPER_ENABLED_KEY: &str = "mail.gatekeeper_enabled";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreeningOutcome {
    Approved,
    Pending,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenedSender {
    pub account_id: String,
    pub sender_email: String,
    pub sender_name: Option<String>,
    pub status: String,
    pub first_email_id: Option<String>,
    pub first_seen_at: String,
    pub decided_at: Option<String>,
    pub email_count: i64,
    pub latest_subject: Option<String>,
    pub latest_date: Option<String>,
    pub latest_email_id: Option<String>,
}

/// Normalize an email header or bare address to a lowercase bare email address.
pub(crate) fn normalize_sender_email(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let addr = if let (Some(lt), Some(gt)) = (trimmed.rfind('<'), trimmed.rfind('>')) {
        if lt < gt {
            &trimmed[lt + 1..gt]
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    addr.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_ascii_lowercase()
}

/// True only when the owner explicitly enabled Gatekeeper screening via `mail.gatekeeper_enabled`.
/// Explicit `BlockSender` decisions and known-sender tracking remain active either way.
pub fn is_gatekeeper_enabled(conn: &rusqlite::Connection) -> bool {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = ?1",
            [GATEKEEPER_ENABLED_KEY],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    matches!(
        value
            .as_deref()
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref(),
        Some("true") | Some("1")
    )
}

pub fn set_gatekeeper_enabled(ctx: &AppCtx, enabled: bool) -> Result<bool> {
    let value = if enabled { "true" } else { "false" };
    ctx.with_db(|conn| {
        conn.execute(
            "INSERT INTO app_settings (key, value, updated_at)
             VALUES (?1, ?2, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = datetime('now')",
            params![GATEKEEPER_ENABLED_KEY, value],
        )?;
        Ok(())
    })?;
    crate::ffi::emit_behavior_prefs_changed_event();
    crate::ffi::emit_unread_changed_for_ctx(ctx);
    Ok(enabled)
}

pub fn pending_count_for_account(conn: &rusqlite::Connection, account_id: &str) -> u32 {
    conn.query_row(
        "SELECT COUNT(*) FROM sender_screening WHERE account_id = ?1 AND status = 'pending'",
        [account_id],
        |row| row.get::<_, i64>(0),
    )
    .unwrap_or(0)
    .max(0) as u32
}

/// Screen an incoming Inbox message sender inside the sync write transaction.
///
/// Auto-approves baseline rebuilds, self mail, known contacts, and direct replies
/// to messages sent by this account. Blocked senders stay blocked. Unknown senders
/// become `pending` when Gatekeeper is enabled.
#[allow(clippy::too_many_arguments)]
pub fn screen_incoming_sender(
    conn: &rusqlite::Connection,
    account_id: &str,
    from_address: &str,
    from_name: Option<&str>,
    in_reply_to: Option<&str>,
    email_id: &str,
    rebuilding_baseline: bool,
) -> Result<ScreeningOutcome> {
    let sender = normalize_sender_email(from_address);
    if sender.is_empty() {
        return Ok(ScreeningOutcome::Approved);
    }

    let existing_status: Option<String> = conn
        .query_row(
            "SELECT status FROM sender_screening WHERE account_id = ?1 AND sender_email = ?2",
            params![account_id, &sender],
            |row| row.get(0),
        )
        .optional()?;

    if let Some(status) = existing_status {
        return match status.as_str() {
            "approved" => Ok(ScreeningOutcome::Approved),
            "blocked" => Ok(ScreeningOutcome::Blocked),
            "pending" => {
                if rebuilding_baseline {
                    conn.execute(
                        "UPDATE sender_screening
                         SET status = 'approved',
                             decided_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                         WHERE account_id = ?1 AND sender_email = ?2",
                        params![account_id, &sender],
                    )?;
                    Ok(ScreeningOutcome::Approved)
                } else {
                    if let Some(name) = from_name.filter(|n| !n.trim().is_empty()) {
                        let _ = conn.execute(
                            "UPDATE sender_screening
                             SET sender_name = COALESCE(sender_name, ?1)
                             WHERE account_id = ?2 AND sender_email = ?3",
                            params![name, account_id, &sender],
                        );
                    }
                    Ok(ScreeningOutcome::Pending)
                }
            }
            _ => Ok(ScreeningOutcome::Approved),
        };
    }

    // No screening record yet — check zero-false-positive auto-approval rules.
    let is_self: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE id = ?1 AND LOWER(TRIM(email)) = ?2)",
            params![account_id, &sender],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
        != 0;

    let is_contact: bool = if is_self || rebuilding_baseline {
        false
    } else {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM contacts WHERE account_id = ?1 AND LOWER(TRIM(email)) = ?2)",
            params![account_id, &sender],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
            != 0
    };

    let is_reply_to_sent: bool = if is_self || is_contact || rebuilding_baseline {
        false
    } else if let Some(reply_id) = in_reply_to.map(str::trim).filter(|s| !s.is_empty()) {
        conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM emails e
                 INNER JOIN folders f ON f.id = e.folder_id
                 WHERE e.account_id = ?1
                   AND e.message_id = ?2
                   AND LOWER(f.folder_type) = 'sent'
             )",
            params![account_id, reply_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
            != 0
    } else {
        false
    };

    if rebuilding_baseline || is_self || is_contact || is_reply_to_sent {
        conn.execute(
            "INSERT OR IGNORE INTO sender_screening
                 (account_id, sender_email, sender_name, status, first_email_id, first_seen_at, decided_at)
             VALUES (?1, ?2, ?3, 'approved', ?4, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
            params![account_id, &sender, from_name, email_id],
        )?;
        return Ok(ScreeningOutcome::Approved);
    }

    if !is_gatekeeper_enabled(conn) {
        return Ok(ScreeningOutcome::Approved);
    }

    conn.execute(
        "INSERT OR IGNORE INTO sender_screening
             (account_id, sender_email, sender_name, status, first_email_id, first_seen_at)
         VALUES (?1, ?2, ?3, 'pending', ?4, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
        params![account_id, &sender, from_name, email_id],
    )?;
    Ok(ScreeningOutcome::Pending)
}

/// Auto-approve recipients the owner writes to (on SMTP send or Sent folder sync).
/// Never overrides an explicit `blocked` decision during historical Sent sync unless `override_blocked` is true.
pub fn auto_approve_recipients(
    conn: &rusqlite::Connection,
    account_id: &str,
    recipients: &[String],
    override_blocked: bool,
) -> Result<()> {
    let sql = if override_blocked {
        "INSERT INTO sender_screening
             (account_id, sender_email, status, first_seen_at, decided_at)
         VALUES (?1, ?2, 'approved', strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
         ON CONFLICT(account_id, sender_email) DO UPDATE SET
             status = 'approved',
             decided_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')"
    } else {
        "INSERT INTO sender_screening
             (account_id, sender_email, status, first_seen_at, decided_at)
         VALUES (?1, ?2, 'approved', strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
         ON CONFLICT(account_id, sender_email) DO UPDATE SET
             status = 'approved',
             decided_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
         WHERE sender_screening.status = 'pending'"
    };
    let mut stmt = conn.prepare(sql)?;
    for recipient in recipients {
        let normalized = normalize_sender_email(recipient);
        if normalized.is_empty() || !normalized.contains('@') {
            continue;
        }
        let _ = stmt.execute(params![account_id, &normalized]);
    }
    Ok(())
}

fn query_screened_senders(
    conn: &rusqlite::Connection,
    account_id: Option<&str>,
    status: Option<&str>,
) -> Result<Vec<ScreenedSender>> {
    // Unary `+ss.sender_email` strips TEXT column affinity so SQLite seeks directly
    // into the expression index `idx_emails_account_from_norm_date(account_id, LOWER(TRIM(from_address)), date DESC)`.
    // `MATERIALIZED` guarantees the two correlated subqueries execute once per screened sender
    // and the outer `LEFT JOIN` resolves `latest_subject` and `latest_date` via PK lookup.
    let mut sql = String::from(
        "WITH screened AS MATERIALIZED (
             SELECT ss.account_id,
                    ss.sender_email,
                    ss.sender_name,
                    ss.status,
                    ss.first_email_id,
                    ss.first_seen_at,
                    ss.decided_at,
                    (SELECT COUNT(*) FROM emails e
                     INNER JOIN folders f ON f.id = e.folder_id
                     WHERE e.account_id = ss.account_id
                       AND LOWER(TRIM(e.from_address)) = +ss.sender_email
                       AND LOWER(f.folder_type) = 'inbox') AS email_count,
                    (SELECT e.id FROM emails e
                     WHERE e.account_id = ss.account_id
                       AND LOWER(TRIM(e.from_address)) = +ss.sender_email
                     ORDER BY e.date DESC, e.rowid DESC LIMIT 1) AS latest_email_id
             FROM sender_screening ss
             WHERE 1 = 1",
    );
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(aid) = account_id.filter(|s| !s.trim().is_empty()) {
        values.push(rusqlite::types::Value::Text(aid.to_string()));
        sql.push_str(&format!(" AND ss.account_id = ?{}", values.len()));
    }
    if let Some(st) = status.filter(|s| !s.trim().is_empty()) {
        values.push(rusqlite::types::Value::Text(st.to_string()));
        sql.push_str(&format!(" AND ss.status = ?{}", values.len()));
    }
    sql.push_str(
        " )
         SELECT l.account_id,
                l.sender_email,
                l.sender_name,
                l.status,
                l.first_email_id,
                l.first_seen_at,
                l.decided_at,
                l.email_count,
                e.subject AS latest_subject,
                e.date AS latest_date,
                l.latest_email_id
         FROM screened l
         LEFT JOIN emails e ON e.id = l.latest_email_id
         ORDER BY COALESCE(e.date, l.first_seen_at) DESC, l.sender_email ASC",
    );

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(values), |row| {
            Ok(ScreenedSender {
                account_id: row.get(0)?,
                sender_email: row.get(1)?,
                sender_name: row.get(2)?,
                status: row.get(3)?,
                first_email_id: row.get(4)?,
                first_seen_at: row.get(5)?,
                decided_at: row.get(6)?,
                email_count: row.get::<_, i64>(7).unwrap_or(0),
                latest_subject: row.get(8)?,
                latest_date: row.get(9)?,
                latest_email_id: row.get(10)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn list_gatekeeper_pending(
    ctx: &AppCtx,
    account_id: Option<&str>,
) -> Result<Vec<ScreenedSender>> {
    ctx.with_db(|conn| query_screened_senders(conn, account_id, Some("pending")))
}

pub fn list_screened_senders(
    ctx: &AppCtx,
    account_id: Option<&str>,
    status: Option<&str>,
) -> Result<Vec<ScreenedSender>> {
    ctx.with_db(|conn| query_screened_senders(conn, account_id, status))
}

pub fn approve_sender(
    ctx: &AppCtx,
    account_id: &str,
    sender_email: &str,
) -> Result<ScreenedSender> {
    let normalized = normalize_sender_email(sender_email);
    if normalized.is_empty() {
        return Err(MailFfiError::InvalidRequest(
            "sender_email is required".into(),
        ));
    }
    let sender = ctx.with_db(|conn| {
        conn.execute(
            "INSERT INTO sender_screening
                 (account_id, sender_email, status, first_seen_at, decided_at)
             VALUES (?1, ?2, 'approved', strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
             ON CONFLICT(account_id, sender_email) DO UPDATE SET
                 status = 'approved',
                 decided_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')",
            params![account_id, &normalized],
        )?;
        journal::sender(conn, account_id, &normalized, Stamp::Now)?;
        let items = query_screened_senders(conn, Some(account_id), Some("approved"))?;
        items
            .into_iter()
            .find(|item| item.sender_email == normalized)
            .ok_or_else(|| MailFfiError::Internal("approved sender not found after upsert".into()))
    })?;
    crate::ffi::emit_unread_changed_for_ctx(ctx);
    Ok(sender)
}

/// Block a sender in Gatekeeper; optionally moves existing Inbox messages from that sender
/// into the account's Spam (or fallback Trash) folder and queues server IMAP moves.
pub fn block_sender(
    ctx: &AppCtx,
    account_id: &str,
    sender_email: &str,
    move_existing: bool,
) -> Result<usize> {
    let normalized = normalize_sender_email(sender_email);
    if normalized.is_empty() {
        return Err(MailFfiError::InvalidRequest(
            "sender_email is required".into(),
        ));
    }
    let moved_count = ctx.with_db(|conn| {
        conn.execute(
            "INSERT INTO sender_screening
                 (account_id, sender_email, status, first_seen_at, decided_at)
             VALUES (?1, ?2, 'blocked', strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
             ON CONFLICT(account_id, sender_email) DO UPDATE SET
                 status = 'blocked',
                 decided_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')",
            params![account_id, &normalized],
        )?;
        journal::sender(conn, account_id, &normalized, Stamp::Now)?;

        if !move_existing {
            return Ok(0usize);
        }

        // Prefer Spam folder, fall back to Trash folder if Spam doesn't exist.
        let target: Option<(String, String)> = conn
            .query_row(
                "SELECT id, path FROM folders
                 WHERE account_id = ?1 AND LOWER(folder_type) IN ('spam', 'trash')
                 ORDER BY CASE WHEN LOWER(folder_type) = 'spam' THEN 0 ELSE 1 END
                 LIMIT 1",
                [account_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        let Some((target_folder_id, target_folder_path)) = target else {
            return Ok(0usize);
        };

        let existing: Vec<(String, i64, String)> = {
            let mut stmt = conn.prepare(
                "SELECT e.id, e.uid, f.path
                 FROM emails e
                 INNER JOIN folders f ON f.id = e.folder_id
                 WHERE e.account_id = ?1
                   AND LOWER(f.folder_type) = 'inbox'
                   AND LOWER(TRIM(e.from_address)) = ?2",
            )?;
            let rows = stmt
                .query_map(params![account_id, &normalized], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };

        let mut moved = 0usize;
        for (email_id, uid, source_path) in existing {
            if ferryx_mail_core::services::email::move_email(conn, &email_id, &target_folder_id).is_ok() {
                if uid > 0 {
                    let _ = ferryx_mail_core::services::offline_queue::queue_mutation(
                        conn,
                        account_id,
                        uid,
                        &source_path,
                        "move",
                        Some(&target_folder_path),
                    );
                }
                moved += 1;
            }
        }
        Ok(moved)
    })?;

    crate::ffi::emit_unread_changed_for_ctx(ctx);
    Ok(moved_count)
}

pub fn unblock_sender(ctx: &AppCtx, account_id: &str, sender_email: &str) -> Result<()> {
    let normalized = normalize_sender_email(sender_email);
    if normalized.is_empty() {
        return Err(MailFfiError::InvalidRequest(
            "sender_email is required".into(),
        ));
    }
    ctx.with_db(|conn| {
        conn.execute(
            "UPDATE sender_screening
             SET status = 'approved',
                 decided_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE account_id = ?1 AND sender_email = ?2",
            params![account_id, &normalized],
        )?;
        journal::sender(conn, account_id, &normalized, Stamp::Now)?;
        Ok(())
    })?;
    crate::ffi::emit_unread_changed_for_ctx(ctx);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx_with_seeded_data() -> AppCtx {
        crate::test_support::ctx(crate::test_support::pool_with_seeded_data())
    }

    #[test]
    fn screen_incoming_sender_auto_approves_baseline_self_contacts_and_replies() {
        let ctx = test_ctx_with_seeded_data();
        let conn = ctx.pool.get().unwrap();
        // fold2 is the seeded Sent folder for acc1 (user@example.com)
        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, to_addresses, date)
             VALUES ('sent-msg', 'acc1', 'fold2', 1, '<my-out@example.com>', 'Hello', 'user@example.com', '[\"replier@example.com\"]', '2026-08-01T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO contacts (id, account_id, email, name) VALUES ('ct1', 'acc1', 'friend@example.com', 'Friend')",
            [],
        )
        .unwrap();

        // Self address auto-approved
        assert_eq!(
            screen_incoming_sender(
                &conn,
                "acc1",
                "user@example.com",
                None,
                None,
                "e-self",
                false
            )
            .unwrap(),
            ScreeningOutcome::Approved
        );
        // Contact auto-approved
        assert_eq!(
            screen_incoming_sender(
                &conn,
                "acc1",
                "Friend <friend@example.com>",
                Some("Friend"),
                None,
                "e-ct",
                false
            )
            .unwrap(),
            ScreeningOutcome::Approved
        );
        // Reply to Sent message auto-approved
        assert_eq!(
            screen_incoming_sender(
                &conn,
                "acc1",
                "replier@example.com",
                None,
                Some("<my-out@example.com>"),
                "e-rep",
                false
            )
            .unwrap(),
            ScreeningOutcome::Approved
        );
        // Baseline rebuild auto-approved
        assert_eq!(
            screen_incoming_sender(
                &conn,
                "acc1",
                "historical@example.com",
                None,
                None,
                "e-hist",
                true
            )
            .unwrap(),
            ScreeningOutcome::Approved
        );
    }

    #[test]
    fn screen_incoming_sender_holds_unknown_sender_and_hides_from_inbox_until_approved() {
        let ctx = test_ctx_with_seeded_data();
        set_gatekeeper_enabled(&ctx, true).unwrap();
        {
            let conn = ctx.pool.get().unwrap();
            conn.execute(
                "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, from_name, to_addresses, date, is_read)
                 VALUES ('e-stranger', 'acc1', 'fold1', 99, '<stranger@x.test>', 'Cold pitch', 'stranger@cold.test', 'Stranger', '[]', '2026-08-02T00:00:00Z', 0)",
                [],
            )
            .unwrap();
            let outcome = screen_incoming_sender(
                &conn,
                "acc1",
                "stranger@cold.test",
                Some("Stranger"),
                None,
                "e-stranger",
                false,
            )
            .unwrap();
            assert_eq!(outcome, ScreeningOutcome::Pending);

            // Hidden from inbox while pending
            let inbox =
                ferryx_mail_core::services::email::list_emails(&conn, "acc1", "fold1", 50, 0)
                    .unwrap();
            assert!(
                !inbox.iter().any(|e| e.id == "e-stranger"),
                "pending sender must be filtered out of inbox"
            );
        }

        let pending = list_gatekeeper_pending(&ctx, Some("acc1")).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].sender_email, "stranger@cold.test");
        assert_eq!(pending[0].latest_subject.as_deref(), Some("Cold pitch"));

        // Approving reveals message in Inbox
        approve_sender(&ctx, "acc1", "stranger@cold.test").unwrap();
        assert!(list_gatekeeper_pending(&ctx, Some("acc1"))
            .unwrap()
            .is_empty());

        let conn = ctx.pool.get().unwrap();
        let inbox =
            ferryx_mail_core::services::email::list_emails(&conn, "acc1", "fold1", 50, 0).unwrap();
        assert!(inbox.iter().any(|e| e.id == "e-stranger"));
    }

    #[test]
    fn block_sender_moves_existing_inbox_mail_and_suppresses_future_arrivals() {
        let ctx = test_ctx_with_seeded_data();
        {
            let conn = ctx.pool.get().unwrap();
            conn.execute(
                "INSERT INTO folders (id, account_id, name, path, folder_type) VALUES ('spam1', 'acc1', 'Spam', 'Spam', 'spam')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, to_addresses, date, is_read)
                 VALUES ('e-bad', 'acc1', 'fold1', 120, '<bad@spam.test>', 'Buy now', 'bad@spam.test', '[]', '2026-08-03T00:00:00Z', 0)",
                [],
            )
            .unwrap();
        }

        let moved = block_sender(&ctx, "acc1", "bad@spam.test", true).unwrap();
        assert_eq!(moved, 1);

        let conn = ctx.pool.get().unwrap();
        let folder_id: String = conn
            .query_row(
                "SELECT folder_id FROM emails WHERE id = 'e-bad'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(folder_id, "spam1");

        // Future arrivals remain blocked
        assert_eq!(
            screen_incoming_sender(&conn, "acc1", "bad@spam.test", None, None, "e-bad-2", false)
                .unwrap(),
            ScreeningOutcome::Blocked
        );

        // Unblocking restores to approved
        drop(conn);
        unblock_sender(&ctx, "acc1", "bad@spam.test").unwrap();
        let conn = ctx.pool.get().unwrap();
        assert_eq!(
            screen_incoming_sender(&conn, "acc1", "bad@spam.test", None, None, "e-bad-3", false)
                .unwrap(),
            ScreeningOutcome::Approved
        );
    }

    #[test]
    fn disabling_gatekeeper_reveals_pending_senders_in_inbox() {
        let ctx = test_ctx_with_seeded_data();
        set_gatekeeper_enabled(&ctx, true).unwrap();
        {
            let conn = ctx.pool.get().unwrap();
            conn.execute(
                "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, to_addresses, date, is_read)
                 VALUES ('e-pend', 'acc1', 'fold1', 130, '<p@x.test>', 'Pending', 'p@x.test', '[]', '2026-08-03T00:00:00Z', 0)",
                [],
            )
            .unwrap();
            assert_eq!(
                screen_incoming_sender(&conn, "acc1", "p@x.test", None, None, "e-pend", false)
                    .unwrap(),
                ScreeningOutcome::Pending
            );
        }

        set_gatekeeper_enabled(&ctx, false).unwrap();
        let conn = ctx.pool.get().unwrap();
        let inbox =
            ferryx_mail_core::services::email::list_emails(&conn, "acc1", "fold1", 50, 0).unwrap();
        assert!(inbox.iter().any(|e| e.id == "e-pend"));
    }

    #[test]
    fn query_screened_senders_matches_legacy_parity_and_uses_expression_index() {
        let ctx = test_ctx_with_seeded_data();
        let conn = ctx.pool.get().unwrap();
        conn.execute_batch(
            "INSERT INTO folders (id, account_id, name, path, folder_type)
                 VALUES ('arch1', 'acc1', 'Archive', 'Archive', 'archive');
             INSERT INTO emails (id, account_id, folder_id, uid, subject, from_address, date) VALUES
                 ('gk-1', 'acc1', 'fold1', 201, 'Old pitch', '  Alpha@Test.IO ', '2026-08-01T10:00:00Z'),
                 ('gk-2', 'acc1', 'fold1', 202, 'Tie first', 'alpha@test.io', '2026-08-02T10:00:00Z'),
                 ('gk-3', 'acc1', 'arch1', 203, 'Tie second in archive', 'ALPHA@TEST.IO', '2026-08-02T10:00:00Z'),
                 ('gk-4', 'acc1', 'fold1', 204, 'Beta latest', 'beta@test.io', '2026-08-03T10:00:00Z');
             INSERT INTO sender_screening (account_id, sender_email, sender_name, status, first_seen_at) VALUES
                 ('acc1', 'alpha@test.io', 'Alpha', 'pending', '2026-08-01T00:00:00Z'),
                 ('acc1', 'beta@test.io', 'Beta', 'pending', '2026-08-01T00:00:00Z'),
                 ('acc1', 'ghost@test.io', 'Ghost', 'pending', '2026-08-04T00:00:00Z');",
        )
        .unwrap();

        let rows = query_screened_senders(&conn, Some("acc1"), Some("pending")).unwrap();
        assert_eq!(rows.len(), 3);
        // ghost (2026-08-04 first_seen_at) > beta (2026-08-03) > alpha (2026-08-02)
        assert_eq!(rows[0].sender_email, "ghost@test.io");
        assert_eq!(rows[0].email_count, 0);
        assert_eq!(rows[0].latest_email_id, None);
        assert_eq!(rows[0].latest_subject, None);

        assert_eq!(rows[1].sender_email, "beta@test.io");
        assert_eq!(rows[1].email_count, 1);
        assert_eq!(rows[1].latest_email_id.as_deref(), Some("gk-4"));
        assert_eq!(rows[1].latest_subject.as_deref(), Some("Beta latest"));

        assert_eq!(rows[2].sender_email, "alpha@test.io");
        // Only the 2 inbox emails count toward email_count, while latest_email_id breaks the
        // same-second tie by rowid DESC (selecting gk-3 in archive).
        assert_eq!(rows[2].email_count, 2);
        assert_eq!(rows[2].latest_email_id.as_deref(), Some("gk-3"));
        assert_eq!(
            rows[2].latest_subject.as_deref(),
            Some("Tie second in archive")
        );

        let mut stmt = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 WITH screened AS MATERIALIZED (
                     SELECT ss.account_id, ss.sender_email, ss.first_seen_at,
                            (SELECT COUNT(*) FROM emails e
                             INNER JOIN folders f ON f.id = e.folder_id
                             WHERE e.account_id = ss.account_id
                               AND LOWER(TRIM(e.from_address)) = +ss.sender_email
                               AND LOWER(f.folder_type) = 'inbox') AS email_count,
                            (SELECT e.id FROM emails e
                             WHERE e.account_id = ss.account_id
                               AND LOWER(TRIM(e.from_address)) = +ss.sender_email
                             ORDER BY e.date DESC, e.rowid DESC LIMIT 1) AS latest_email_id
                     FROM sender_screening ss
                     WHERE ss.account_id = 'acc1' AND ss.status = 'pending'
                 )
                 SELECT l.sender_email, e.subject
                 FROM screened l
                 LEFT JOIN emails e ON e.id = l.latest_email_id
                 ORDER BY COALESCE(e.date, l.first_seen_at) DESC, l.sender_email ASC",
            )
            .unwrap();
        let plan = stmt
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
            .join("\n");
        assert!(
            plan.contains("idx_emails_account_from_norm_date"),
            "expected idx_emails_account_from_norm_date in plan:\n{plan}"
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_query_screened_senders_100k() {
        let ctx = test_ctx_with_seeded_data();
        let conn = ctx.pool.get().unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        {
            let mut ins_email = tx
                .prepare(
                    "INSERT INTO emails (id, account_id, folder_id, uid, subject, from_address, date)
                     VALUES (?1, 'acc1', 'fold1', ?2, 'Pitch', ?3, ?4)",
                )
                .unwrap();
            for i in 10..=100_009_i64 {
                let day = (i % 28) + 1;
                let sec = i % 60;
                ins_email
                    .execute(params![
                        format!("gk-bench-{i}"),
                        i,
                        format!("sender-{}@corp.com", i % 2000),
                        format!("2025-01-{day:02}T12:00:{sec:02}Z"),
                    ])
                    .unwrap();
            }
            let mut ins_screen = tx
                .prepare(
                    "INSERT OR REPLACE INTO sender_screening (account_id, sender_email, status)
                     VALUES ('acc1', ?1, 'pending')",
                )
                .unwrap();
            for s in 0..20 {
                ins_screen
                    .execute(params![format!("sender-{s}@corp.com")])
                    .unwrap();
            }
        }
        tx.commit().unwrap();

        let t0 = std::time::Instant::now();
        let rows = query_screened_senders(&conn, Some("acc1"), Some("pending")).unwrap();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(rows.len(), 20);
        eprintln!(
            "10WH_BENCH gatekeeper_query_screened_senders_100k: pending_20={elapsed_ms:.2}ms"
        );
    }
}
