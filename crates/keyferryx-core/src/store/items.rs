//! Item CRUD, tombstones, version inspection, resolution, restoration, and metadata summaries.
use rusqlite::{params, Connection, ErrorCode, OptionalExtension, TransactionBehavior};

use crate::store::{
    codec::{self, SealedPayload, SealedTombstone},
    devices::{delete_meta, read_meta},
    mvr::{
        legacy_head, ItemContent, ItemHead, ItemState, ItemVersionSummary, ResolveMode,
        ResolveOutcome, Rev,
    },
    next_version, now, restorable_meta_key,
    types::{Item, ItemId, ItemSummary, StoredItem, UnixSeconds, Version},
    writer_meta_key, Store, StoreError,
};

impl Store<'_> {
    /// Inserts a new live item with a fresh causal revision and returns its first Lamport version.
    ///
    /// # Errors
    /// Returns [`StoreError::AlreadyExists`] when the id was ever used, plus
    /// SQLite or encryption failures.
    pub fn add(&mut self, item: &Item) -> Result<Version, StoreError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = next_version(&transaction)?;
        let edited_at = now().value();
        let head = ItemHead {
            rev: Rev::random()?,
            content: Some(ItemContent::from_item(item)),
            edited_at,
            writer: self.identity.device_id().to_string(),
        };
        let (state, _) = ItemState::normalize(vec![head], Vec::new())?;
        let payload = SealedPayload::from_live_state(&item.id, &state)?;
        let blob = codec::seal_payload(&payload, &self.recipients)?;
        let inserted = transaction.execute(
            "INSERT INTO items (id, version, updated_at, deleted, blob, tombstone_blob) \
             VALUES (?1, ?2, ?3, 0, ?4, NULL)",
            params![item.id.to_string(), version, edited_at, blob],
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

    /// Re-seals a live item's displayed head with a fresh random revision, moving only the
    /// edited head into ancestors while keeping any other concurrent heads intact.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the id is absent or tombstoned.
    pub fn update(&mut self, item: &Item) -> Result<Version, StoreError> {
        self.update_head(item, None)
    }

    /// Re-seals a live item by editing `base_rev` (or the displayed head when `None`),
    /// removing only the edited head and moving it into ancestors.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the item or `base_rev` is absent or tombstoned.
    pub fn update_head(
        &mut self,
        item: &Item,
        base_rev: Option<Rev>,
    ) -> Result<Version, StoreError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row = transaction
            .query_row(
                "SELECT version, updated_at, deleted, blob, tombstone_blob FROM items WHERE id = ?1",
                [item.id.to_string()],
                ItemRow::from_row,
            )
            .optional()?;
        let row = row.ok_or(StoreError::NotFound)?;
        if row.deleted {
            return Err(StoreError::NotFound);
        }
        let blob = row.blob.as_deref().ok_or(StoreError::Integrity)?;
        let payload = codec::unseal_payload(&item.id, blob, self.identity)?;
        let mut state = live_state_from_row(&transaction, &item.id, &row, payload)?;
        let target_index = match base_rev {
            Some(rev) => state
                .heads
                .iter()
                .position(|head| head.rev == rev && head.content.is_some())
                .ok_or(StoreError::NotFound)?,
            None => state
                .heads
                .iter()
                .position(|head| head.content.is_some())
                .ok_or(StoreError::Integrity)?,
        };
        let edited_head = state.heads.remove(target_index);
        let version = next_version(&transaction)?;
        state.ancestors.push(edited_head.to_ancestor(version)?);
        let edited_at = now().value().max(edited_head.edited_at);
        state.heads.push(ItemHead {
            rev: Rev::random()?,
            content: Some(ItemContent::from_item(item)),
            edited_at,
            writer: self.identity.device_id().to_string(),
        });
        let (normalized, _) = ItemState::normalize(state.heads, state.ancestors)?;
        let new_payload = SealedPayload::from_live_state(&item.id, &normalized)?;
        let new_blob = codec::seal_payload(&new_payload, &self.recipients)?;
        let changed = transaction.execute(
            "UPDATE items SET version = ?2, updated_at = ?3, blob = ?4, tombstone_blob = NULL \
             WHERE id = ?1 AND deleted = 0",
            params![item.id.to_string(), version, edited_at, new_blob],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        delete_meta(&transaction, &writer_meta_key(&item.id))?;
        delete_meta(&transaction, &restorable_meta_key(&item.id))?;
        transaction.commit()?;
        Ok(Version(version))
    }

    /// Tombstones a live item: clears `blob`, moves current heads to ancestors, and writes a
    /// sealed causal tombstone payload in `tombstone_blob`.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the id is absent or already tombstoned.
    pub fn delete(&mut self, id: &ItemId) -> Result<Version, StoreError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row = transaction
            .query_row(
                "SELECT version, updated_at, deleted, blob, tombstone_blob FROM items WHERE id = ?1",
                [id.to_string()],
                ItemRow::from_row,
            )
            .optional()?;
        let row = row.ok_or(StoreError::NotFound)?;
        if row.deleted {
            return Err(StoreError::NotFound);
        }
        let blob = row.blob.as_deref().ok_or(StoreError::Integrity)?;
        let payload = codec::unseal_payload(id, blob, self.identity)?;
        let mut state = live_state_from_row(&transaction, id, &row, payload)?;
        let version = next_version(&transaction)?;
        let deleted_at = now().value();
        for head in state.heads.drain(..) {
            state.ancestors.push(head.to_ancestor(version)?);
        }
        let delete_head = ItemHead {
            rev: Rev::random()?,
            content: None,
            edited_at: deleted_at,
            writer: self.identity.device_id().to_string(),
        };
        let (normalized, _) = ItemState::normalize(vec![delete_head], state.ancestors)?;
        let tombstone = SealedTombstone::from_state(id, &normalized);
        let tombstone_blob = codec::seal_tombstone(&tombstone, &self.recipients)?;
        let changed = transaction.execute(
            "UPDATE items SET version = ?2, updated_at = ?3, deleted = 1, blob = NULL, \
             tombstone_blob = ?4 WHERE id = ?1 AND deleted = 0",
            params![id.to_string(), version, deleted_at, tombstone_blob],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        delete_meta(&transaction, &writer_meta_key(id))?;
        delete_meta(&transaction, &restorable_meta_key(id))?;
        transaction.commit()?;
        Ok(Version(version))
    }

    /// Decrypts one live item (its displayed head) after proving the payload id matches the row id.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] for absent or tombstoned rows and
    /// [`StoreError::Integrity`] for tampered or mis-bound ciphertext.
    pub fn get(&self, id: &ItemId) -> Result<StoredItem, StoreError> {
        let row = self
            .connection
            .query_row(
                "SELECT version, updated_at, deleted, blob, tombstone_blob FROM items WHERE id = ?1",
                [id.to_string()],
                ItemRow::from_row,
            )
            .optional()?;
        let row = row.ok_or(StoreError::NotFound)?;
        if row.deleted {
            return Err(StoreError::NotFound);
        }
        let blob = row.blob.ok_or(StoreError::Integrity)?;
        let payload = codec::unseal_payload(id, &blob, self.identity)?;
        Ok(StoredItem {
            item: payload.displayed_item()?,
            version: Version(row.version),
            updated_at: UnixSeconds::new(row.updated_at),
        })
    }

    /// Lists live items as metadata projections without secret-bearing fields.
    ///
    /// # Errors
    /// Propagates [`StoreError::Integrity`] when any live blob fails authentication.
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
            let payload = codec::unseal_payload(&id, &blob, self.identity)?;
            let item = payload.displayed_item()?;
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

    /// Returns metadata-only summaries for all current version heads of `id` (or restorable
    /// local heads when a deleted item came from a legacy tombstone).
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when `id` does not exist and [`StoreError::Integrity`]
    /// when stored ciphertext fails authentication.
    pub fn item_versions(&self, id: &ItemId) -> Result<Vec<ItemVersionSummary>, StoreError> {
        let row = self
            .connection
            .query_row(
                "SELECT version, updated_at, deleted, blob, tombstone_blob FROM items WHERE id = ?1",
                [id.to_string()],
                ItemRow::from_row,
            )
            .optional()?;
        let row = row.ok_or(StoreError::NotFound)?;
        if !row.deleted {
            let blob = row.blob.as_deref().ok_or(StoreError::Integrity)?;
            let payload = codec::unseal_payload(id, blob, self.identity)?;
            let state = live_state_from_row(&self.connection, id, &row, payload)?;
            return Ok(state
                .heads
                .iter()
                .map(|head| ItemVersionSummary::from_head(head, false, false))
                .collect());
        }
        if let Some(restorable_bytes) = read_meta(&self.connection, &restorable_meta_key(id))? {
            let restorable = codec::unseal_restorable(id, &restorable_bytes, self.identity)?;
            let (state, _) = ItemState::normalize(restorable.heads, Vec::new())?;
            return Ok(state
                .heads
                .iter()
                .filter(|head| head.content.is_some())
                .map(|head| ItemVersionSummary::from_head(head, true, true))
                .collect());
        }
        if let Some(tombstone_blob) = row.tombstone_blob.as_deref() {
            let tombstone = codec::unseal_tombstone(id, tombstone_blob, self.identity)?;
            let (state, _) = ItemState::normalize(tombstone.heads, tombstone.ancestors)?;
            return Ok(state
                .heads
                .iter()
                .map(|head| ItemVersionSummary::from_head(head, true, false))
                .collect());
        }
        Ok(Vec::new())
    }

    /// Resolves concurrent versions of a live item by keeping `rev` (`ResolveMode::One`) or
    /// keeping `rev` on `id` and splitting every other live head into a new item id
    /// (`ResolveMode::Both`).
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when `id` or `rev` is absent or deleted.
    pub fn resolve_item(
        &mut self,
        id: &ItemId,
        rev: Rev,
        mode: ResolveMode,
    ) -> Result<ResolveOutcome, StoreError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row = transaction
            .query_row(
                "SELECT version, updated_at, deleted, blob, tombstone_blob FROM items WHERE id = ?1",
                [id.to_string()],
                ItemRow::from_row,
            )
            .optional()?;
        let row = row.ok_or(StoreError::NotFound)?;
        if row.deleted {
            return Err(StoreError::NotFound);
        }
        let blob = row.blob.as_deref().ok_or(StoreError::Integrity)?;
        let payload = codec::unseal_payload(id, blob, self.identity)?;
        let mut state = live_state_from_row(&transaction, id, &row, payload)?;
        let kept_index = state
            .heads
            .iter()
            .position(|head| head.rev == rev && head.content.is_some())
            .ok_or(StoreError::NotFound)?;
        let kept = state.heads.remove(kept_index);
        let others = std::mem::take(&mut state.heads);

        let mut version = next_version(&transaction)?;
        let now_ts = now().value();
        let mut created_ids = Vec::new();

        if mode == ResolveMode::Both {
            for other in &others {
                let Some(content) = &other.content else {
                    continue;
                };
                let new_id = ItemId::new();
                let new_head = ItemHead {
                    rev: Rev::random()?,
                    content: Some(content.clone()),
                    edited_at: other.edited_at,
                    writer: other.writer.clone(),
                };
                let (new_state, _) = ItemState::normalize(vec![new_head], Vec::new())?;
                let new_payload = SealedPayload::from_live_state(&new_id, &new_state)?;
                let new_blob = codec::seal_payload(&new_payload, &self.recipients)?;
                transaction.execute(
                    "INSERT INTO items (id, version, updated_at, deleted, blob, tombstone_blob) \
                     VALUES (?1, ?2, ?3, 0, ?4, NULL)",
                    params![new_id.to_string(), version, now_ts, new_blob],
                )?;
                version = version.checked_add(1).ok_or(StoreError::VersionOverflow)?;
                created_ids.push(new_id);
            }
        }

        for other in others {
            state.ancestors.push(other.to_ancestor(version)?);
        }
        let (normalized, _) = ItemState::normalize(vec![kept], state.ancestors)?;
        let new_payload = SealedPayload::from_live_state(id, &normalized)?;
        let new_blob = codec::seal_payload(&new_payload, &self.recipients)?;
        transaction.execute(
            "UPDATE items SET version = ?2, updated_at = ?3, blob = ?4, tombstone_blob = NULL \
             WHERE id = ?1 AND deleted = 0",
            params![id.to_string(), version, now_ts, new_blob],
        )?;
        delete_meta(&transaction, &writer_meta_key(id))?;
        transaction.commit()?;
        Ok(ResolveOutcome {
            kept_id: id.clone(),
            created_ids,
            version,
        })
    }

    /// Restores a deleted item from a locally preserved restorable head as a fresh owner edit
    /// with a brand-new random revision id.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when `id` is not deleted or `rev` is not restorable.
    pub fn restore_item(&mut self, id: &ItemId, rev: Rev) -> Result<Version, StoreError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row = transaction
            .query_row(
                "SELECT version, updated_at, deleted, blob, tombstone_blob FROM items WHERE id = ?1",
                [id.to_string()],
                ItemRow::from_row,
            )
            .optional()?;
        let row = row.ok_or(StoreError::NotFound)?;
        if !row.deleted {
            return Err(StoreError::NotFound);
        }
        let restorable_bytes =
            read_meta(&transaction, &restorable_meta_key(id))?.ok_or(StoreError::NotFound)?;
        let restorable = codec::unseal_restorable(id, &restorable_bytes, self.identity)?;
        let chosen_index = restorable
            .heads
            .iter()
            .position(|head| head.rev == rev && head.content.is_some())
            .ok_or(StoreError::NotFound)?;

        let version = next_version(&transaction)?;
        let restored_at = now().value();
        let mut ancestors = Vec::new();
        if let Some(tombstone_blob) = row.tombstone_blob.as_deref() {
            let tombstone = codec::unseal_tombstone(id, tombstone_blob, self.identity)?;
            ancestors.extend(tombstone.ancestors);
            for head in tombstone.heads {
                ancestors.push(head.to_ancestor(version)?);
            }
        }
        let mut restorable_heads = restorable.heads;
        let chosen = restorable_heads.remove(chosen_index);
        let content = chosen.content.clone().ok_or(StoreError::NotFound)?;
        ancestors.push(chosen.to_ancestor(version)?);
        for other in restorable_heads {
            ancestors.push(other.to_ancestor(version)?);
        }

        let fresh_head = ItemHead {
            rev: Rev::random()?,
            content: Some(content),
            edited_at: restored_at,
            writer: self.identity.device_id().to_string(),
        };
        let (normalized, _) = ItemState::normalize(vec![fresh_head], ancestors)?;
        let payload = SealedPayload::from_live_state(id, &normalized)?;
        let blob = codec::seal_payload(&payload, &self.recipients)?;
        transaction.execute(
            "UPDATE items SET version = ?2, updated_at = ?3, deleted = 0, blob = ?4, \
             tombstone_blob = NULL WHERE id = ?1 AND deleted = 1",
            params![id.to_string(), version, restored_at, blob],
        )?;
        delete_meta(&transaction, &restorable_meta_key(id))?;
        delete_meta(&transaction, &writer_meta_key(id))?;
        transaction.commit()?;
        Ok(Version(version))
    }

    /// Reads the raw normalized MVR state of a live or tombstone item (test helper).
    #[cfg(test)]
    pub(crate) fn debug_state(&self, id: &ItemId) -> Result<Option<(bool, ItemState)>, StoreError> {
        let row = self
            .connection
            .query_row(
                "SELECT version, updated_at, deleted, blob, tombstone_blob FROM items WHERE id = ?1",
                [id.to_string()],
                ItemRow::from_row,
            )
            .optional()?;
        let Some(row) = row else {
            return Ok(None);
        };
        if !row.deleted {
            let blob = row.blob.as_deref().ok_or(StoreError::Integrity)?;
            let payload = codec::unseal_payload(id, blob, self.identity)?;
            let state = live_state_from_row(&self.connection, id, &row, payload)?;
            return Ok(Some((false, state)));
        }
        if let Some(tombstone_blob) = row.tombstone_blob.as_deref() {
            let tombstone = codec::unseal_tombstone(id, tombstone_blob, self.identity)?;
            let (state, _) = ItemState::normalize(tombstone.heads, tombstone.ancestors)?;
            return Ok(Some((true, state)));
        }
        Ok(Some((true, ItemState::default())))
    }
}

/// Extracts normalized [`ItemState`] from a live row, synthesizing a legacy head when the
/// stored blob was written by an older build without `heads`.
fn live_state_from_row(
    connection: &Connection,
    id: &ItemId,
    row: &ItemRow,
    payload: SealedPayload,
) -> Result<ItemState, StoreError> {
    match payload.heads {
        Some(heads) => {
            let (state, _) = ItemState::normalize(heads, payload.ancestors)?;
            if !state.is_live() {
                return Err(StoreError::Integrity);
            }
            Ok(state)
        }
        None => {
            let writer = read_meta(connection, &writer_meta_key(id))?
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .unwrap_or_default();
            let head = legacy_head(payload.flat_content(), row.version, row.updated_at, &writer)?;
            Ok(ItemState {
                heads: vec![head],
                ancestors: Vec::new(),
            })
        }
    }
}

/// Raw item row; decryption happens only after the row is fully read.
struct ItemRow {
    version: i64,
    updated_at: i64,
    deleted: bool,
    blob: Option<Vec<u8>>,
    tombstone_blob: Option<Vec<u8>>,
}

impl ItemRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            version: row.get(0)?,
            updated_at: row.get(1)?,
            deleted: row.get(2)?,
            blob: row.get(3)?,
            tombstone_blob: row.get(4)?,
        })
    }
}
