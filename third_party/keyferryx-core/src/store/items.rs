//! Item CRUD, tombstones, and metadata summaries.
use rusqlite::{params, ErrorCode, OptionalExtension, TransactionBehavior};

use crate::store::{
    codec, next_version, now,
    types::{Item, ItemId, ItemSummary, StoredItem, UnixSeconds, Version},
    Store, StoreError,
};

impl Store<'_> {
    /// Inserts a new live item and returns its first Lamport version.
    ///
    /// # Errors
    /// Returns [`StoreError::AlreadyExists`] when the id was ever used, plus
    /// SQLite or encryption failures.
    pub fn add(&mut self, item: &Item) -> Result<Version, StoreError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = next_version(&transaction)?;
        let blob = codec::seal(item, &self.recipients)?;
        let inserted = transaction.execute(
            "INSERT INTO items (id, version, updated_at, deleted, blob) \
             VALUES (?1, ?2, ?3, 0, ?4)",
            params![item.id.to_string(), version, now().value(), blob],
        );
        match inserted {
            Ok(_) => {
                transaction.commit()?;
                Ok(Version(version))
            }
            Err(error) if error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) => {
                Err(StoreError::AlreadyExists)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Re-seals a live item's payload under a fresh Lamport version.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the id is absent or tombstoned.
    pub fn update(&mut self, item: &Item) -> Result<Version, StoreError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = next_version(&transaction)?;
        let blob = codec::seal(item, &self.recipients)?;
        let changed = transaction.execute(
            "UPDATE items SET version = ?2, updated_at = ?3, blob = ?4 \
             WHERE id = ?1 AND deleted = 0",
            params![item.id.to_string(), version, now().value(), blob],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        transaction.commit()?;
        Ok(Version(version))
    }

    /// Tombstones a live item: the blob is erased and the version still rises.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the id is absent or already
    /// tombstoned.
    pub fn delete(&mut self, id: &ItemId) -> Result<Version, StoreError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = next_version(&transaction)?;
        let changed = transaction.execute(
            "UPDATE items SET version = ?2, updated_at = ?3, deleted = 1, blob = NULL \
             WHERE id = ?1 AND deleted = 0",
            params![id.to_string(), version, now().value()],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        transaction.commit()?;
        Ok(Version(version))
    }

    /// Decrypts one live item after proving the payload id matches the row id.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] for absent or tombstoned rows and
    /// [`StoreError::Integrity`] for tampered or mis-bound ciphertext.
    pub fn get(&self, id: &ItemId) -> Result<StoredItem, StoreError> {
        let row = self
            .connection
            .query_row(
                "SELECT version, updated_at, deleted, blob FROM items WHERE id = ?1",
                [id.to_string()],
                ItemRow::from_row,
            )
            .optional()?;
        let row = row.ok_or(StoreError::NotFound)?;
        if row.deleted {
            return Err(StoreError::NotFound);
        }
        let blob = row.blob.ok_or(StoreError::Integrity)?;
        Ok(StoredItem {
            item: codec::unseal(id, &blob, self.identity)?,
            version: Version(row.version),
            updated_at: UnixSeconds::new(row.updated_at),
        })
    }

    /// Lists live items as metadata projections without secret-bearing fields.
    ///
    /// # Errors
    /// Propagates [`StoreError::Integrity`] when any live blob fails
    /// authentication.
    pub fn list(&self) -> Result<Vec<ItemSummary>, StoreError> {
        let mut statement = self
            .connection
            .prepare("SELECT id, version, blob FROM items WHERE deleted = 0 ORDER BY id")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })?;
        let mut summaries = Vec::new();
        for row in rows {
            let (id, version, blob) = row?;
            let id = ItemId::try_from(id).map_err(|_| StoreError::Integrity)?;
            let item = codec::unseal(&id, &blob, self.identity)?;
            summaries.push(ItemSummary {
                id,
                kind: item.kind,
                title: item.title,
                tags: item.tags,
                origin: item.origin,
                version: Version(version),
            });
        }
        Ok(summaries)
    }
}

/// Raw item row; decryption happens only after the row is fully read.
struct ItemRow {
    version: i64,
    updated_at: i64,
    deleted: bool,
    blob: Option<Vec<u8>>,
}
impl ItemRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            version: row.get(0)?,
            updated_at: row.get(1)?,
            deleted: row.get(2)?,
            blob: row.get(3)?,
        })
    }
}
