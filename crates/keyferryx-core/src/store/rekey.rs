//! Recipient rotation: every live blob, sealed tombstone, and local restorable payload is
//! decrypted and re-sealed atomically without altering `heads` or `ancestors`.
use rusqlite::{params, TransactionBehavior};

use crate::store::{
    codec,
    devices::{delete_meta, write_meta},
    now,
    types::{ItemId, Version},
    writer_meta_key, Store, StoreError, RESTORABLE_KEY_PREFIX,
};

impl Store<'_> {
    /// Re-encrypts every live item and sealed tombstone for the new recipient set in one
    /// transaction.
    ///
    /// All blobs are decrypted with the current identity before any row is rewritten, so a
    /// corrupt blob aborts the rotation with no partial state. Neither `heads` nor `ancestors`
    /// are changed; versions rise by one per rotated item or sealed tombstone. Legacy
    /// tombstones (`tombstone_blob IS NULL`) keep their version and remain unsealed, while
    /// any local restorable payload under `meta` is re-sealed in place.
    ///
    /// # Errors
    /// Returns [`StoreError::NoRecipients`] for an empty set and
    /// [`StoreError::Integrity`] when an existing blob fails authentication.
    pub fn rekey(&mut self, recipients: &[age::x25519::Recipient]) -> Result<(), StoreError> {
        if recipients.is_empty() {
            return Err(StoreError::NoRecipients);
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut version =
            transaction.query_row("SELECT COALESCE(MAX(version), 0) FROM items", [], |row| {
                row.get::<_, i64>(0)
            })?;
        let mut resealed_live = Vec::new();
        {
            let mut statement =
                transaction.prepare("SELECT id, blob FROM items WHERE deleted = 0 ORDER BY id")?;
            let rows = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?;
            for row in rows {
                let (id, blob) = row?;
                let id = ItemId::try_from(id).map_err(|_| StoreError::Integrity)?;
                let payload = codec::unseal_payload(&id, &blob, self.identity)?;
                version = version.checked_add(1).ok_or(StoreError::VersionOverflow)?;
                resealed_live.push((
                    id,
                    Version(version),
                    codec::seal_payload(&payload, recipients)?,
                ));
            }
        }
        let mut resealed_tombstones = Vec::new();
        {
            let mut statement = transaction.prepare(
                "SELECT id, tombstone_blob FROM items \
                 WHERE deleted = 1 AND tombstone_blob IS NOT NULL ORDER BY id",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?;
            for row in rows {
                let (id, blob) = row?;
                let id = ItemId::try_from(id).map_err(|_| StoreError::Integrity)?;
                let tombstone = codec::unseal_tombstone(&id, &blob, self.identity)?;
                version = version.checked_add(1).ok_or(StoreError::VersionOverflow)?;
                resealed_tombstones.push((
                    id,
                    Version(version),
                    codec::seal_tombstone(&tombstone, recipients)?,
                ));
            }
        }
        let mut resealed_restorable = Vec::new();
        {
            let mut statement = transaction
                .prepare("SELECT key, value FROM meta WHERE key LIKE ?1 ORDER BY key")?;
            let pattern = format!("{RESTORABLE_KEY_PREFIX}%");
            let rows = statement.query_map([pattern], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?;
            for row in rows {
                let (key, blob) = row?;
                let Some(id_str) = key.strip_prefix(RESTORABLE_KEY_PREFIX) else {
                    continue;
                };
                let id = ItemId::try_from(id_str.to_owned()).map_err(|_| StoreError::Integrity)?;
                let restorable = codec::unseal_restorable(&id, &blob, self.identity)?;
                resealed_restorable.push((key, codec::seal_restorable(&restorable, recipients)?));
            }
        }
        let rotated_at = now().value();
        for (id, item_version, blob) in resealed_live {
            transaction.execute(
                "UPDATE items SET version = ?2, updated_at = ?3, blob = ?4 WHERE id = ?1",
                params![id.to_string(), item_version.value(), rotated_at, blob],
            )?;
            delete_meta(&transaction, &writer_meta_key(&id))?;
        }
        for (id, item_version, blob) in resealed_tombstones {
            transaction.execute(
                "UPDATE items SET version = ?2, updated_at = ?3, tombstone_blob = ?4 WHERE id = ?1",
                params![id.to_string(), item_version.value(), rotated_at, blob],
            )?;
            delete_meta(&transaction, &writer_meta_key(&id))?;
        }
        for (key, blob) in resealed_restorable {
            write_meta(&transaction, &key, &blob)?;
        }
        transaction.commit()?;
        self.recipients = recipients.to_vec();
        Ok(())
    }
}
