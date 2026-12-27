//! Registry lookups of the provider webhooks. Nothing here takes or returns an address.

use std::path::Path;

use rusqlite::{params, OptionalExtension};

use super::storage::{sql_err, tables_ready, unavailable};
use crate::service::ApiError;
use crate::store::store_sqlite::lease_read;

/// The mailboxes of every registered device that watches the Gmail address behind `address_hmac`.
pub fn gmail_mailboxes(dir: &Path, address_hmac: &[u8; 32]) -> Result<Vec<String>, ApiError> {
    lease_read(dir, |conn| {
        if !tables_ready(conn)? {
            return Err(unavailable());
        }
        let mut statement = conn
            .prepare(
                "SELECT mailbox_handle FROM mail_alert_mailboxes
                 WHERE provider = 'gmail' AND gmail_address_hmac = ?1",
            )
            .map_err(sql_err("failed to prepare the Gmail lookup"))?;
        let handles = statement
            .query_map(params![address_hmac.as_slice()], |row| row.get(0))
            .and_then(|rows| rows.collect())
            .map_err(sql_err("failed to look up the Gmail mailbox"))?;
        Ok(handles)
    })
}

/// What a Graph notification for one mailbox is checked against.
pub struct OutlookMailbox {
    pub client_state_hash: Option<Vec<u8>>,
    pub subscription_id: Option<String>,
}

pub fn outlook_mailbox(dir: &Path, handle: &str) -> Result<Option<OutlookMailbox>, ApiError> {
    lease_read(dir, |conn| {
        if !tables_ready(conn)? {
            return Err(unavailable());
        }
        conn.query_row(
            "SELECT client_state_hash, provider_subscription_id FROM mail_alert_mailboxes
             WHERE mailbox_handle = ?1 AND provider = 'outlook'",
            params![handle],
            |row| {
                Ok(OutlookMailbox {
                    client_state_hash: row.get(0)?,
                    subscription_id: row.get(1)?,
                })
            },
        )
        .optional()
        .map_err(sql_err("failed to look up the Outlook mailbox"))
    })
}
