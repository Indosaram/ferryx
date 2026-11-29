//! Additive encrypted-blob access for multi-device sync.
//!
//! Sync peers exchange only opaque age ciphertext. This module reads and writes the exact
//! blob bytes the store owns; no private key or plaintext is exposed.

use rusqlite::{params, OptionalExtension};

use crate::store::{
    next_version, now,
    types::{ItemId, Version},
    Store, StoreError,
};

/// Wire record carrying an item id, version and encrypted blob.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyncRecord {
    pub id: ItemId,
    pub version: i64,
    pub updated_at: i64,
    pub deleted: bool,
    pub blob: Vec<u8>,
    pub writer_device_id: String,
}

/// Key prefix for the per-item writer device id, stored in the opaque metadata table.
const WRITER_KEY_PREFIX: &str = "sync_writer:";

impl Store<'_> {
    /// Reads the raw encrypted blob and metadata for one item.
    ///
    /// # Errors
    /// Returns [`StoreError::Integrity`] when a malformed id is stored.
    pub fn sync_blob(&self, id: &ItemId) -> Result<Option<crate::store::SyncBlob>, StoreError> {
        let row = self
            .connection
            .query_row(
                "SELECT version, updated_at, deleted, blob FROM items WHERE id = ?1",
                [id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, Option<Vec<u8>>>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((version, updated_at, deleted, blob)) = row else {
            return Ok(None);
        };
        let writer = self
            .get_meta(&format!("{WRITER_KEY_PREFIX}{id}"))?
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .unwrap_or_default();
        Ok(Some((version, updated_at, deleted, writer, blob)))
    }

    /// Applies one encrypted blob from an approved peer without decrypting it.
    ///
    /// Lamport versions never decrease; a lower version is a no-op. Conflict resolution is the
    /// caller's responsibility, so this method only enforces monotonicity at the storage seam.
    ///
    /// # Errors
    /// Returns [`StoreError::Integrity`] for a malformed id and SQLite errors on write.
    pub fn apply_sync_blob(
        &mut self,
        id: &ItemId,
        record: &SyncRecord,
    ) -> Result<(), StoreError> {
        if let Some((current, _, _, _, _)) = self.sync_blob(id)? {
            if current > record.version {
                return Ok(());
            }
        }
        if record.deleted {
            if self
                .connection
                .execute(
                    "UPDATE items SET version = ?2, updated_at = ?3, deleted = 1, blob = NULL \
                     WHERE id = ?1",
                    params![id.to_string(), record.version, record.updated_at],
                )? == 0
            {
                self.connection.execute(
                    "INSERT INTO items (id, version, updated_at, deleted, blob) \
                     VALUES (?1, ?2, ?3, 1, NULL)",
                    params![id.to_string(), record.version, record.updated_at],
                )?;
            }
        } else {
            let next = next_version(&self.connection)?.max(record.version);
            self.connection.execute(
                "INSERT INTO items (id, version, updated_at, deleted, blob) \
                 VALUES (?1, ?2, ?3, 0, ?4) \
                 ON CONFLICT(id) DO UPDATE SET version = excluded.version, \
                 updated_at = excluded.updated_at, deleted = 0, blob = excluded.blob",
                params![
                    id.to_string(),
                    next,
                    record.updated_at.max(now().value()),
                    record.blob
                ],
            )?;
        }
        self.set_meta(
            &format!("{WRITER_KEY_PREFIX}{id}"),
            record.writer_device_id.as_bytes(),
        )
    }
}
