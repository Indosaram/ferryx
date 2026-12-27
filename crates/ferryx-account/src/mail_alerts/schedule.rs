//! What the relay's mail scheduler reads: the devices to pulse and the provider subscriptions
//! about to lapse.

use std::path::Path;

use rusqlite::params;

use super::storage::{sql_err, tables_ready, unavailable};
use crate::service::ApiError;
use crate::store::store_sqlite::{lease_read, lease_transaction};

/// A device that checked in within this long gets refresh pulses.
pub const PULSE_CHECKIN_WINDOW_SECS: u64 = 14 * 24 * 60 * 60;
/// A subscription with less than this left, and not renewed, is announced.
pub const EXPIRY_NOTICE_SECS: u64 = 24 * 60 * 60;

pub fn pulse_devices(dir: &Path, now: u64) -> Result<Vec<String>, ApiError> {
    let cutoff = now.saturating_sub(PULSE_CHECKIN_WINDOW_SECS) as i64;
    lease_read(dir, |conn| {
        if !tables_ready(conn)? {
            return Err(unavailable());
        }
        conn.prepare("SELECT device_id FROM mail_alert_devices WHERE last_checkin_at >= ?1")
            .map_err(sql_err("failed to prepare pulse list"))?
            .query_map(params![cutoff], |r| r.get(0))
            .and_then(|rows| rows.collect())
            .map_err(sql_err("failed to query pulse list"))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiringSubscription {
    pub device_id: String,
    pub mailbox_handle: String,
    pub expires_at: u64,
}

/// Subscriptions under 24 hours from their end whose current expiry was not announced yet.
pub fn expiring_subscriptions(
    dir: &Path,
    now: u64,
) -> Result<Vec<ExpiringSubscription>, ApiError> {
    let horizon = now.saturating_add(EXPIRY_NOTICE_SECS) as i64;
    lease_read(dir, |conn| {
        if !tables_ready(conn)? {
            return Err(unavailable());
        }
        conn.prepare(
            "SELECT m.device_id, m.mailbox_handle, m.expires_at
             FROM mail_alert_mailboxes m
             LEFT JOIN mail_alert_expiry_notices n ON n.mailbox_handle = m.mailbox_handle
             WHERE m.expires_at IS NOT NULL AND m.expires_at < ?1
               AND n.expires_at IS NOT m.expires_at",
        )
        .map_err(sql_err("failed to prepare expiry notice list"))?
        .query_map(params![horizon], |r| {
            Ok(ExpiringSubscription {
                device_id: r.get(0)?,
                mailbox_handle: r.get(1)?,
                expires_at: r.get::<_, i64>(2)? as u64,
            })
        })
        .and_then(|rows| rows.collect())
        .map_err(sql_err("failed to query expiry notices"))
    })
}

/// Records that the notice for these expiries reached the push provider.
pub fn mark_expiry_notified(
    dir: &Path,
    notified: &[ExpiringSubscription],
) -> Result<(), ApiError> {
    lease_transaction(dir, |tx| {
        for subscription in notified {
            tx.execute(
                "INSERT INTO mail_alert_expiry_notices (mailbox_handle, expires_at)
                 SELECT mailbox_handle, ?2 FROM mail_alert_mailboxes WHERE mailbox_handle = ?1
                 ON CONFLICT(mailbox_handle) DO UPDATE SET expires_at = excluded.expires_at",
                params![subscription.mailbox_handle, subscription.expires_at as i64],
            )
            .map_err(sql_err("failed to record expiry notice"))?;
        }
        Ok(())
    })
}
