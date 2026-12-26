//! A user's own computer as the watcher of one mailbox. The phone registers the hash of a
//! delivery capability; the computer presents the capability to check in and to send sealed
//! envelopes. Removing the hash revokes it. A computer that stays silent for 45 minutes is lost.
//!
//! The state shares the mailbox's watch state and number, so the phone learns it at check-in.

use std::path::Path;

use axum::http::StatusCode;
use rusqlite::{params, OptionalExtension as _};

use super::auth::VerifiedSignature;
use super::storage::{
    mailbox_not_found, record_nonce_and_check_confirmed, sql_err, tables_ready, unavailable,
};
use crate::service::ApiError;
use crate::store::store_sqlite::{lease_read, lease_transaction};

/// How long after its last request a watching computer counts as lost.
pub const HOST_LOSS_SECS: u64 = 45 * 60;

fn conflict(code: &'static str, message: &'static str) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, code, message)
}

/// The same answer for an unknown mailbox, a removed watcher and a wrong capability.
fn revoked() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "HOST_WATCH_REVOKED",
        "this delivery capability is not valid",
    )
}

pub(super) fn has_host_watcher(
    conn: &rusqlite::Connection,
    mailbox_handle: &str,
) -> Result<bool, ApiError> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM mail_alert_host_watchers WHERE mailbox_handle = ?1)",
        params![mailbox_handle],
        |r| r.get(0),
    )
    .map_err(sql_err("failed to query host watcher"))
}

pub(super) fn host_watcher_active() -> ApiError {
    conflict(
        "HOST_WATCHER_ACTIVE",
        "a computer watches this mailbox; revoke it first",
    )
}

/// Selects a computer as the watcher of the device's mailbox. Refused while any server watch
/// record exists, including one that waits for its deletion. Returns the watch state number.
pub fn register_host_watcher(
    dir: &Path,
    signed: &VerifiedSignature,
    mailbox_handle: &str,
    capability_hash: &[u8; 32],
    now: u64,
) -> Result<i64, ApiError> {
    lease_transaction(dir, |tx| {
        record_nonce_and_check_confirmed(tx, signed, now)?;
        let (server_record, deletion_pending): (bool, bool) = tx
            .query_row(
                "SELECT watcher_capability_hash IS NOT NULL,
                        EXISTS(SELECT 1 FROM mail_alert_pending_watcher_deletions
                               WHERE mailbox_handle = ?1)
                 FROM mail_alert_mailboxes WHERE mailbox_handle = ?1 AND device_id = ?2",
                params![mailbox_handle, signed.device_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(sql_err("failed to query mailbox for a host watcher"))?
            .ok_or_else(mailbox_not_found)?;
        if server_record {
            return Err(conflict(
                "SERVER_WATCH_ACTIVE",
                "turn the server fast alert off first",
            ));
        }
        if deletion_pending {
            return Err(conflict(
                "WATCH_DELETION_PENDING",
                "the server watcher has not deleted its record yet",
            ));
        }
        tx.execute(
            "INSERT INTO mail_alert_host_watchers (mailbox_handle, capability_hash, last_seen_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(mailbox_handle) DO UPDATE SET
                 capability_hash = excluded.capability_hash,
                 last_seen_at = excluded.last_seen_at",
            params![mailbox_handle, capability_hash.as_slice(), now as i64],
        )
        .map_err(sql_err("failed to store host watcher"))?;
        set_state(tx, mailbox_handle, "active", now)
    })
}

/// Revokes the capability. Repeating it succeeds.
pub fn remove_host_watcher(
    dir: &Path,
    signed: &VerifiedSignature,
    mailbox_handle: &str,
    now: u64,
) -> Result<(), ApiError> {
    lease_transaction(dir, |tx| {
        record_nonce_and_check_confirmed(tx, signed, now)?;
        let owned: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM mail_alert_mailboxes
                               WHERE mailbox_handle = ?1 AND device_id = ?2)",
                params![mailbox_handle, signed.device_id],
                |r| r.get(0),
            )
            .map_err(sql_err("failed to query mailbox owner"))?;
        if !owned {
            return Err(mailbox_not_found());
        }
        let removed = tx
            .execute(
                "DELETE FROM mail_alert_host_watchers WHERE mailbox_handle = ?1",
                params![mailbox_handle],
            )
            .map_err(sql_err("failed to remove host watcher"))?;
        if removed > 0 {
            // The number stays, so the phone ignores actions about the removed watch.
            tx.execute(
                "UPDATE mail_alert_mailboxes SET server_watch_state = NULL, updated_at = ?2
                 WHERE mailbox_handle = ?1",
                params![mailbox_handle, now as i64],
            )
            .map_err(sql_err("failed to clear host watch state"))?;
        }
        Ok(())
    })
}

/// Whether the capability belongs to the watcher of this mailbox. Writes nothing, so callers
/// can authenticate before they spend the mailbox's rate limit.
pub fn verify_host_capability(
    dir: &Path,
    mailbox_handle: &str,
    capability_hash: &[u8; 32],
) -> Result<(), ApiError> {
    lease_read(dir, |conn| {
        if !tables_ready(conn)? {
            return Err(unavailable());
        }
        let stored: Vec<u8> = conn
            .query_row(
                "SELECT capability_hash FROM mail_alert_host_watchers WHERE mailbox_handle = ?1",
                params![mailbox_handle],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err("failed to query host capability"))?
            .ok_or_else(revoked)?;
        if ferryx_foundation::util::constant_time_eq(&stored, capability_hash) {
            Ok(())
        } else {
            Err(revoked())
        }
    })
}

/// Authenticates the watching computer and records that it is alive. Returns the new state
/// number when this brought a lost watcher back.
pub fn host_seen(
    dir: &Path,
    mailbox_handle: &str,
    capability_hash: &[u8; 32],
    now: u64,
) -> Result<Option<i64>, ApiError> {
    lease_transaction(dir, |tx| {
        if !tables_ready(tx)? {
            return Err(unavailable());
        }
        let (stored, state): (Vec<u8>, Option<String>) = tx
            .query_row(
                "SELECT h.capability_hash, m.server_watch_state
                 FROM mail_alert_host_watchers h
                 JOIN mail_alert_mailboxes m ON m.mailbox_handle = h.mailbox_handle
                 WHERE h.mailbox_handle = ?1",
                params![mailbox_handle],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(sql_err("failed to query host capability"))?
            .ok_or_else(revoked)?;
        if !ferryx_foundation::util::constant_time_eq(&stored, capability_hash) {
            return Err(revoked());
        }
        tx.execute(
            "UPDATE mail_alert_host_watchers SET last_seen_at = ?2 WHERE mailbox_handle = ?1",
            params![mailbox_handle, now as i64],
        )
        .map_err(sql_err("failed to record host check-in"))?;
        if state.as_deref() == Some("active") {
            return Ok(None);
        }
        set_state(tx, mailbox_handle, "active", now).map(Some)
    })
}

/// Marks every watcher silent for [`HOST_LOSS_SECS`] as lost, once. Returns each lost
/// mailbox with its new state number.
pub fn expire_host_watchers(dir: &Path, now: u64) -> Result<Vec<(String, i64)>, ApiError> {
    let cutoff = now.saturating_sub(HOST_LOSS_SECS) as i64;
    let query = "SELECT h.mailbox_handle FROM mail_alert_host_watchers h
                 JOIN mail_alert_mailboxes m ON m.mailbox_handle = h.mailbox_handle
                 WHERE h.last_seen_at <= ?1 AND m.server_watch_state IS 'active'";
    let silent = |conn: &rusqlite::Connection| -> Result<Vec<String>, ApiError> {
        conn.prepare(query)
            .map_err(sql_err("failed to prepare host loss query"))?
            .query_map(params![cutoff], |r| r.get(0))
            .and_then(|rows| rows.collect())
            .map_err(sql_err("failed to query lost host watchers"))
    };
    // Read first: most ticks find nothing and need no write lock.
    let any = lease_read(dir, |conn| {
        if !tables_ready(conn)? {
            return Err(unavailable());
        }
        silent(conn)
    })?;
    if any.is_empty() {
        return Ok(Vec::new());
    }
    lease_transaction(dir, |tx| {
        silent(tx)?
            .into_iter()
            .map(|handle| {
                let number = set_state(tx, &handle, "unreachable", now)?;
                Ok((handle, number))
            })
            .collect()
    })
}

fn set_state(
    tx: &rusqlite::Connection,
    mailbox_handle: &str,
    state: &str,
    now: u64,
) -> Result<i64, ApiError> {
    tx.query_row(
        "UPDATE mail_alert_mailboxes
         SET server_watch_state = ?2,
             server_watch_state_num = server_watch_state_num + (server_watch_state IS NOT ?2),
             updated_at = ?3
         WHERE mailbox_handle = ?1
         RETURNING server_watch_state_num",
        params![mailbox_handle, state, now as i64],
        |r| r.get(0),
    )
    .map_err(sql_err("failed to record host watch state"))
}
