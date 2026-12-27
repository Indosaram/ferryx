//! Registry side of the server-side mailbox watcher: which mailboxes it watches and which of
//! its records still have to be deleted.
//!
//! A mailbox is watched while it has a watcher capability hash. Removing only the watch keeps the
//! mailbox, which other alerts may use.

use std::path::Path;

use axum::http::StatusCode;
use rusqlite::{params, OptionalExtension as _};
use serde::Serialize;
use uuid::Uuid;

use super::auth::VerifiedSignature;
use super::host_watch::{has_host_watcher, host_watcher_active};
use super::storage::{
    mailbox_not_found, record_nonce_and_check_confirmed, sql_err, tables_ready, unavailable,
};
use crate::service::ApiError;
use crate::store::store_sqlite::{lease_read, lease_transaction};

/// A mailbox marked as watched. Its state is `pending` until the watcher accepted or reported it,
/// which also covers an upload whose answer was lost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchedMailbox {
    pub mailbox_handle: String,
    /// The device's last check-in, which keeps the watcher's record alive.
    pub last_checkin_at: u64,
    pub watch_state: String,
}

fn deletion_pending(tx: &rusqlite::Connection, mailbox_handle: &str) -> Result<bool, ApiError> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM mail_alert_pending_watcher_deletions WHERE mailbox_handle = ?1)",
        params![mailbox_handle],
        |r| r.get(0),
    )
    .map_err(sql_err("failed to query pending watcher deletion"))
}

/// Marks the device's IMAP or POP3 mailbox as watched before its credentials are forwarded, so
/// that any later deletion reaches the watcher. Refused while an earlier deletion is pending,
/// which would otherwise remove the new record.
pub fn begin_watch(
    dir: &Path,
    signed: &VerifiedSignature,
    mailbox_handle: &str,
    now: u64,
) -> Result<(), ApiError> {
    lease_transaction(dir, |tx| {
        record_nonce_and_check_confirmed(tx, signed, now)?;
        let provider: String = tx
            .query_row(
                "SELECT provider FROM mail_alert_mailboxes WHERE mailbox_handle = ?1 AND device_id = ?2",
                params![mailbox_handle, signed.device_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err("failed to query mailbox for watching"))?
            .ok_or_else(mailbox_not_found)?;
        if !matches!(provider.as_str(), "imap" | "pop3") {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "WATCH_NOT_SUPPORTED",
                "only password IMAP and POP3 mailboxes can be watched",
            ));
        }
        if has_host_watcher(tx, mailbox_handle)? {
            return Err(host_watcher_active());
        }
        if deletion_pending(tx, mailbox_handle)? {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "WATCH_DELETION_PENDING",
                "the watcher has not deleted the previous record yet",
            ));
        }
        tx.execute(
            "UPDATE mail_alert_mailboxes
             SET watcher_capability_hash = COALESCE(watcher_capability_hash, randomblob(32)),
                 updated_at = ?2
             WHERE mailbox_handle = ?1",
            params![mailbox_handle, now as i64],
        )
        .map_err(sql_err("failed to mark mailbox as watched"))?;
        Ok(())
    })
}

/// Removes only the server watch of a mailbox. Returns whether the watcher has yet to
/// acknowledge; repeating the request keeps answering that until it did.
pub fn end_watch(
    dir: &Path,
    signed: &VerifiedSignature,
    mailbox_handle: &str,
    now: u64,
) -> Result<bool, ApiError> {
    lease_transaction(dir, |tx| {
        record_nonce_and_check_confirmed(tx, signed, now)?;
        let watcher: Option<Vec<u8>> = tx
            .query_row(
                "SELECT watcher_capability_hash FROM mail_alert_mailboxes
                 WHERE mailbox_handle = ?1 AND device_id = ?2",
                params![mailbox_handle, signed.device_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err("failed to query mailbox watch"))?
            .ok_or_else(mailbox_not_found)?;
        if let Some(capability) = watcher {
            tx.execute(
                "INSERT INTO mail_alert_pending_watcher_deletions (
                     deletion_id, mailbox_handle, watcher_capability_hash, created_at
                 ) VALUES (?1, ?2, ?3, ?4)",
                params![
                    Uuid::new_v4().simple().to_string(),
                    mailbox_handle,
                    capability,
                    now as i64
                ],
            )
            .map_err(sql_err("failed to record pending watcher deletion"))?;
            // The number stays, so the phone ignores actions about the removed watch.
            tx.execute(
                "UPDATE mail_alert_mailboxes
                 SET watcher_capability_hash = NULL, server_watch_state = NULL, updated_at = ?2
                 WHERE mailbox_handle = ?1",
                params![mailbox_handle, now as i64],
            )
            .map_err(sql_err("failed to remove mailbox watch"))?;
        }
        deletion_pending(tx, mailbox_handle)
    })
}

pub fn watched_mailboxes(dir: &Path) -> Result<Vec<WatchedMailbox>, ApiError> {
    lease_read(dir, |conn| {
        if !tables_ready(conn)? {
            return Err(unavailable());
        }
        let mut stmt = conn
            .prepare(
                "SELECT m.mailbox_handle, d.last_checkin_at,
                        COALESCE(m.server_watch_state, 'pending')
                 FROM mail_alert_mailboxes m
                 JOIN mail_alert_devices d ON d.device_id = m.device_id
                 WHERE m.watcher_capability_hash IS NOT NULL",
            )
            .map_err(sql_err("failed to prepare watched mailbox list"))?;
        let watched = stmt
            .query_map([], |r| {
                Ok(WatchedMailbox {
                    mailbox_handle: r.get(0)?,
                    last_checkin_at: r.get::<_, i64>(1)? as u64,
                    watch_state: r.get(2)?,
                })
            })
            .and_then(|rows| rows.collect())
            .map_err(sql_err("failed to query watched mailboxes"))?;
        Ok(watched)
    })
}

/// Queues the deletion of a record the watcher may hold for a mailbox that is no longer watched.
pub fn revoke_forwarded_watch(dir: &Path, mailbox_handle: &str, now: u64) -> Result<(), ApiError> {
    lease_transaction(dir, |tx| {
        tx.execute(
            "INSERT INTO mail_alert_pending_watcher_deletions (
                 deletion_id, mailbox_handle, watcher_capability_hash, created_at
             ) VALUES (lower(hex(randomblob(16))), ?1, randomblob(32), ?2)",
            params![mailbox_handle, now as i64],
        )
        .map_err(sql_err("failed to record pending watcher deletion"))?;
        Ok(())
    })
}

/// The watcher deleted these records.
pub fn ack_watcher_deletions(dir: &Path, deletion_ids: &[String]) -> Result<(), ApiError> {
    lease_transaction(dir, |tx| {
        if !tables_ready(tx)? {
            return Err(unavailable());
        }
        for id in deletion_ids {
            tx.execute(
                "DELETE FROM mail_alert_pending_watcher_deletions WHERE deletion_id = ?1",
                params![id],
            )
            .map_err(sql_err("failed to clear pending watcher deletion"))?;
        }
        Ok(())
    })
}
