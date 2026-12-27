//! Wire types of the mail decision sync store (`/api/account/v1/mail-sync`), shared by the
//! account service and the client in `ferryx-mail`.
//!
//! The service holds opaque ciphertext per random-looking record id. It learns how many records
//! exist, their sizes, when they changed and which are tombstones, and nothing about mail.

use serde::{Deserialize, Serialize};

/// Header naming the key id the writer encrypted with.
pub const MAIL_SYNC_KEY_HEADER: &str = "x-ferryx-mail-sync-key-id";
/// Largest single ciphertext.
pub const MAIL_SYNC_MAX_RECORD_BYTES: usize = 64 * 1024;
/// Most records in one write batch.
pub const MAIL_SYNC_MAX_BATCH_RECORDS: usize = 100;
/// Most changes one feed page returns.
pub const MAIL_SYNC_MAX_FEED_PAGE: usize = 200;
/// Default storage quota of one account.
pub const MAIL_SYNC_QUOTA_BYTES: u64 = 8 * 1024 * 1024;
/// Default record quota of one account, tombstones included.
pub const MAIL_SYNC_QUOTA_RECORDS: u64 = 20_000;
/// How long a deletion is remembered.
pub const MAIL_SYNC_TOMBSTONE_SECS: u64 = 90 * 24 * 60 * 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailSyncMeta {
    pub account_id: String,
    /// `None` until a first device created the sync key.
    pub key_id: Option<String>,
    /// Highest sequence number written so far.
    pub cursor: i64,
    pub used_bytes: u64,
    pub record_count: u64,
    pub quota_bytes: u64,
    pub quota_records: u64,
}

/// Creates the account's sync key. The service accepts it only while none exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateMailSyncKey {
    pub key_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MailSyncWrite {
    pub id: String,
    /// The version this write replaces; 0 for a new record.
    pub expected_version: i64,
    /// Standard base64 of the ciphertext.
    pub ciphertext: String,
    /// A tombstone: the service drops it after [`MAIL_SYNC_TOMBSTONE_SECS`].
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MailSyncBatch {
    pub records: Vec<MailSyncWrite>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailSyncWritten {
    pub id: String,
    pub version: i64,
    pub seq: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailSyncWriteResult {
    pub cursor: i64,
    pub written: Vec<MailSyncWritten>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailSyncChange {
    pub id: String,
    pub version: i64,
    pub seq: i64,
    pub ciphertext: String,
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailSyncChanges {
    pub changes: Vec<MailSyncChange>,
    /// Pass back as `since` to continue.
    pub cursor: i64,
    pub more: bool,
}
