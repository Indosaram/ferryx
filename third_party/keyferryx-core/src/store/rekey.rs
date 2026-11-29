//! Recipient rotation: every live blob is decrypted and re-sealed atomically.
use rusqlite::{params, OptionalExtension, TransactionBehavior};

use crate::store::{
    codec, now,
    types::{ItemId, Version},
    Store, StoreError,
};
impl Store<'_> {
    /// Re-encrypts every live item for the new recipient set in one transaction.
    ///
    /// All live blobs are decrypted with the current identity before any row is
    /// rewritten, so a corrupt blob aborts the rotation with no partial state.
    /// Versions rise by one per rotated item.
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
        let mut resealed = Vec::new();
        {
            let mut statement =
                transaction.prepare("SELECT id, blob FROM items WHERE deleted = 0 ORDER BY id")?;
            let rows = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?;
            for row in rows {
                let (id, blob) = row?;
                let id = ItemId::try_from(id).map_err(|_| StoreError::Integrity)?;
                let item = codec::unseal(&id, &blob, self.identity)?;
                version = version.checked_add(1).ok_or(StoreError::VersionOverflow)?;
                resealed.push((id, Version(version), codec::seal(&item, recipients)?));
            }
        }
        for (id, item_version, blob) in resealed {
            transaction.execute(
                "UPDATE items SET version = ?2, updated_at = ?3, blob = ?4 WHERE id = ?1",
                params![id.to_string(), item_version.value(), now().value(), blob],
            )?;
        }
        transaction.commit()?;
        self.recipients = recipients.to_vec();
        Ok(())
    }

}
