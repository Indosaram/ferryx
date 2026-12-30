//! Additive encrypted-blob access and causal multi-value merge for multi-device sync.
//!
//! Sync peers exchange only opaque age ciphertext. This module verifies writer Ed25519
//! signatures, decrypts and merges multi-value register (`heads` / `ancestors`) payloads
//! inside the store, and persists sealed causal tombstones in `items.tombstone_blob`.
//!
//! A record is accepted only when it is signed by an enrolled, unrevoked device and
//! that signature verifies against the Ed25519 key this store has on file for the
//! named writer. The sealed tombstone payload, when present, carries its own separate
//! signature by the same writer while leaving [`SyncRecord::preimage`] byte-identical so
//! relays can strip the tombstone payload for older peers.

use ed25519_dalek::{Signature, VerifyingKey};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use sha2::{Digest as _, Sha256};

use crate::identity::Identity;
use crate::store::{
    codec::{self, SealedPayload, SealedRestorable, SealedTombstone},
    devices::{delete_meta, read_device, read_meta, write_meta},
    mvr::{legacy_head, ItemContent, ItemState},
    now, restorable_meta_key,
    types::{ItemId, Version},
    writer_meta_key, Store, StoreError,
};

/// Domain separator: a sync-record signature can never be replayed as another type.
const SIGNATURE_DOMAIN: &[u8] = b"keyferryx-sync-record-v1\0";
/// Domain separator for the separate signature over a sealed tombstone payload.
const TOMBSTONE_SIGNATURE_DOMAIN: &[u8] = b"keyferryx-sync-tombstone-v1\0";

/// Wire record carrying an item id, version, encrypted blob, and optional sealed tombstone.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyncRecord {
    pub id: ItemId,
    pub version: i64,
    pub updated_at: i64,
    pub deleted: bool,
    pub blob: Vec<u8>,
    pub writer_device_id: String,
    /// Ed25519 signature by `writer_device_id` over [`SyncRecord::preimage`].
    pub signature: Vec<u8>,
    /// Optional age-encrypted tombstone payload (`SealedTombstone`).
    pub tombstone_blob: Option<Vec<u8>>,
    /// Separate Ed25519 signature by `writer_device_id` over
    /// [`SyncRecord::tombstone_preimage`]. Required whenever `tombstone_blob` is `Some`.
    pub tombstone_signature: Option<Vec<u8>>,
}

impl SyncRecord {
    /// Canonical, domain-separated bytes the writer signs and this store verifies.
    ///
    /// Every field that changes what the row becomes is bound: the item id, the
    /// version, the timestamp, the tombstone flag, a digest of the exact blob, and
    /// the writer id. This preimage deliberately excludes `tombstone_blob` so a relay
    /// can strip the sealed tombstone for older peers without invalidating `signature`.
    #[must_use]
    pub fn preimage(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(SIGNATURE_DOMAIN.len() + self.id.to_string().len() + 64);
        bytes.extend_from_slice(SIGNATURE_DOMAIN);
        bytes.extend_from_slice(self.id.to_string().as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(&self.version.to_be_bytes());
        bytes.extend_from_slice(&self.updated_at.to_be_bytes());
        bytes.push(u8::from(self.deleted));
        bytes.extend_from_slice(&Sha256::digest(&self.blob));
        bytes.extend_from_slice(self.writer_device_id.as_bytes());
        bytes
    }

    /// Canonical, domain-separated bytes signed by [`Self::tombstone_signature`] whenever
    /// [`Self::tombstone_blob`] is present.
    #[must_use]
    pub fn tombstone_preimage(&self) -> Option<Vec<u8>> {
        let tombstone_blob = self.tombstone_blob.as_deref()?;
        let mut bytes =
            Vec::with_capacity(TOMBSTONE_SIGNATURE_DOMAIN.len() + self.id.to_string().len() + 64);
        bytes.extend_from_slice(TOMBSTONE_SIGNATURE_DOMAIN);
        bytes.extend_from_slice(self.id.to_string().as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(&self.version.to_be_bytes());
        bytes.extend_from_slice(&self.updated_at.to_be_bytes());
        bytes.push(u8::from(self.deleted));
        bytes.extend_from_slice(&Sha256::digest(tombstone_blob));
        bytes.extend_from_slice(self.writer_device_id.as_bytes());
        Some(bytes)
    }

    /// Binds this record to `writer`: sets the writer id and signs [`Self::preimage`], plus
    /// [`Self::tombstone_preimage`] when a sealed tombstone payload is attached.
    pub fn seal(&mut self, writer: &Identity) {
        self.writer_device_id = writer.device_id().to_string();
        self.signature = writer.sign(&self.preimage()).to_bytes().to_vec();
        self.tombstone_signature = self
            .tombstone_preimage()
            .map(|preimage| writer.sign(&preimage).to_bytes().to_vec());
    }

    /// Strips the sealed tombstone payload and its signature so the record can be relayed
    /// to an older peer while keeping [`Self::signature`] valid.
    pub fn strip_tombstone(&mut self) {
        self.tombstone_blob = None;
        self.tombstone_signature = None;
    }
}

/// Raw encrypted row with routing metadata, including any sealed tombstone payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyncRow {
    pub id: ItemId,
    pub version: i64,
    pub updated_at: i64,
    pub deleted: bool,
    pub writer_device_id: String,
    pub blob: Option<Vec<u8>>,
    pub tombstone_blob: Option<Vec<u8>>,
}

/// Outcome of [`Store::merge_apply`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MergeApplyOutcome {
    /// Local state already matched the merge result at an equal or higher version.
    Unchanged,
    /// Incoming record matched the merge result at a higher version and was stored verbatim
    /// (or a legacy tombstone / restorable head was stored without re-sealing).
    Stored,
    /// Merged state differed from both local and incoming (or needed a higher version),
    /// so it was re-sealed locally at `max(local, incoming) + 1`.
    Resealed,
}

/// Detailed outcome of [`Store::merge_apply_detailed`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MergeApplyReport {
    pub outcome: MergeApplyOutcome,
    pub version: Version,
    /// Number of concurrent heads trimmed by the 16-head cap (`0` when uncapped).
    pub heads_dropped: usize,
}

impl Store<'_> {
    /// Reads the raw encrypted blob and metadata for one item.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] on database errors.
    pub fn sync_blob(&self, id: &ItemId) -> Result<Option<crate::store::SyncBlob>, StoreError> {
        let Some(row) = self.sync_row(id)? else {
            return Ok(None);
        };
        Ok(Some((
            row.version,
            row.updated_at,
            row.deleted,
            row.writer_device_id,
            row.blob,
        )))
    }

    /// Reads the raw encrypted row including any sealed tombstone payload.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] on database errors.
    pub fn sync_row(&self, id: &ItemId) -> Result<Option<SyncRow>, StoreError> {
        let row = self
            .connection
            .query_row(
                "SELECT version, updated_at, deleted, blob, tombstone_blob \
                 FROM items WHERE id = ?1",
                [id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, Option<Vec<u8>>>(3)?,
                        row.get::<_, Option<Vec<u8>>>(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((version, updated_at, deleted, blob, tombstone_blob)) = row else {
            return Ok(None);
        };
        let writer_device_id = self
            .get_meta(&writer_meta_key(id))?
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .unwrap_or_default();
        Ok(Some(SyncRow {
            id: id.clone(),
            version,
            updated_at,
            deleted,
            writer_device_id,
            blob,
            tombstone_blob,
        }))
    }

    /// Lists every item id in `items`, including tombstones, in stable sorted order.
    ///
    /// # Errors
    /// Returns [`StoreError::Integrity`] when a stored row id is malformed.
    pub fn all_item_ids(&self) -> Result<Vec<ItemId>, StoreError> {
        let mut statement = self
            .connection
            .prepare("SELECT id FROM items ORDER BY id")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(ItemId::try_from(row?).map_err(|_| StoreError::Integrity)?);
        }
        Ok(ids)
    }

    /// Verifies the writer signature (and tombstone signature when present), merges the
    /// incoming record causally with any local state, and stores the result:
    ///
    /// - nothing (`Unchanged`) if the merged state equals the local state and the local
    ///   version is not lower;
    /// - the incoming record verbatim (`Stored`) if the merged state equals its state and
    ///   its version is higher (or for legacy tombstones above the local version, keeping
    ///   local heads sealed on this device as restorable);
    /// - a local re-seal (`Resealed`) at `max(local, incoming) + 1` otherwise.
    ///
    /// # Errors
    /// Returns [`StoreError::SyncUnauthenticated`] when the writer or tombstone signature
    /// fails verification, [`StoreError::Integrity`] when ciphertext fails authentication,
    /// [`StoreError::VersionOverflow`] on counter overflow, and SQLite errors.
    pub fn merge_apply(&mut self, incoming: &SyncRecord) -> Result<MergeApplyOutcome, StoreError> {
        self.merge_apply_detailed(incoming)
            .map(|report| report.outcome)
    }

    /// Same as [`Self::merge_apply`] while also reporting the resulting version and whether
    /// more than 16 concurrent heads were trimmed (so a broker or sync caller can audit it).
    ///
    /// # Errors
    /// As [`Self::merge_apply`].
    pub fn merge_apply_detailed(
        &mut self,
        incoming: &SyncRecord,
    ) -> Result<MergeApplyReport, StoreError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        authorize_writer(&transaction, incoming)?;

        let decoded_incoming = decode_incoming(incoming, self.identity)?;
        let local_row = transaction
            .query_row(
                "SELECT version, updated_at, deleted, blob, tombstone_blob \
                 FROM items WHERE id = ?1",
                [incoming.id.to_string()],
                LocalRow::from_row,
            )
            .optional()?;

        let Some(local_row) = local_row else {
            return match decoded_incoming {
                IncomingDecoded::NewLive {
                    state,
                    was_normalized: false,
                    heads_dropped,
                }
                | IncomingDecoded::NewTombstone {
                    state,
                    was_normalized: false,
                    heads_dropped,
                } => {
                    let new_version = incoming
                        .version
                        .checked_add(1)
                        .ok_or(StoreError::VersionOverflow)?;
                    let updated_at = now().value().max(incoming.updated_at);
                    reseal_merged_state(
                        &transaction,
                        &incoming.id,
                        new_version,
                        updated_at,
                        &state,
                        &self.recipients,
                    )?;
                    delete_meta(&transaction, &writer_meta_key(&incoming.id))?;
                    delete_meta(&transaction, &restorable_meta_key(&incoming.id))?;
                    transaction.commit()?;
                    Ok(MergeApplyReport {
                        outcome: MergeApplyOutcome::Resealed,
                        version: Version(new_version),
                        heads_dropped,
                    })
                }
                IncomingDecoded::NewLive { heads_dropped, .. }
                | IncomingDecoded::NewTombstone { heads_dropped, .. } => {
                    store_incoming_verbatim(&transaction, incoming)?;
                    delete_meta(&transaction, &restorable_meta_key(&incoming.id))?;
                    transaction.commit()?;
                    Ok(MergeApplyReport {
                        outcome: MergeApplyOutcome::Stored,
                        version: Version(incoming.version),
                        heads_dropped,
                    })
                }
                IncomingDecoded::LegacyLive { .. } | IncomingDecoded::LegacyTombstone => {
                    store_incoming_verbatim(&transaction, incoming)?;
                    delete_meta(&transaction, &restorable_meta_key(&incoming.id))?;
                    transaction.commit()?;
                    Ok(MergeApplyReport {
                        outcome: MergeApplyOutcome::Stored,
                        version: Version(incoming.version),
                        heads_dropped: 0,
                    })
                }
            };
        };

        let local_writer = read_meta(&transaction, &writer_meta_key(&incoming.id))?
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .unwrap_or_default();

        // Incoming legacy tombstone (no sealed payload): store as is if newer (keeping local
        // heads restorable on this device), ignore at or below local version, never re-seal.
        if matches!(decoded_incoming, IncomingDecoded::LegacyTombstone) {
            if incoming.version <= local_row.version {
                return Ok(MergeApplyReport {
                    outcome: MergeApplyOutcome::Unchanged,
                    version: Version(local_row.version),
                    heads_dropped: 0,
                });
            }
            let mut restorable_heads =
                load_restorable_heads(&transaction, &incoming.id, self.identity)?;
            if !local_row.deleted {
                let blob = local_row.blob.as_deref().ok_or(StoreError::Integrity)?;
                let payload = codec::unseal_payload(&incoming.id, blob, self.identity)?;
                let (local_state, _) = decode_local_live(&local_row, &local_writer, payload)?;
                restorable_heads.extend(
                    local_state
                        .heads
                        .into_iter()
                        .filter(|head| head.content.is_some()),
                );
            }
            let (normalized_restorable, heads_dropped) =
                ItemState::normalize(restorable_heads, Vec::new())?;
            if !normalized_restorable.heads.is_empty() {
                let restorable = SealedRestorable {
                    id: incoming.id.clone(),
                    heads: normalized_restorable.heads,
                };
                let sealed = codec::seal_restorable(&restorable, &self.recipients)?;
                write_meta(&transaction, &restorable_meta_key(&incoming.id), &sealed)?;
            }
            store_incoming_verbatim(&transaction, incoming)?;
            transaction.commit()?;
            return Ok(MergeApplyReport {
                outcome: MergeApplyOutcome::Stored,
                version: Version(incoming.version),
                heads_dropped,
            });
        }

        // Locally stored legacy tombstone (deleted = 1, tombstone_blob IS NULL):
        // records at or below its version stay deleted (live content saved as restorable);
        // never re-seal in answer to a legacy tombstone.
        if local_row.deleted && local_row.tombstone_blob.is_none() {
            if incoming.version <= local_row.version {
                let incoming_live_heads = match decoded_incoming {
                    IncomingDecoded::LegacyLive { content } => vec![legacy_head(
                        content,
                        incoming.version,
                        incoming.updated_at,
                        &incoming.writer_device_id,
                    )?],
                    IncomingDecoded::NewLive { state, .. } => state
                        .heads
                        .into_iter()
                        .filter(|head| head.content.is_some())
                        .collect(),
                    IncomingDecoded::NewTombstone { .. } | IncomingDecoded::LegacyTombstone => {
                        Vec::new()
                    }
                };
                if incoming_live_heads.is_empty() {
                    return Ok(MergeApplyReport {
                        outcome: MergeApplyOutcome::Unchanged,
                        version: Version(local_row.version),
                        heads_dropped: 0,
                    });
                }
                let existing_heads =
                    load_restorable_heads(&transaction, &incoming.id, self.identity)?;
                let (existing_norm, _) = ItemState::normalize(existing_heads, Vec::new())?;
                let mut combined = existing_norm.heads.clone();
                combined.extend(incoming_live_heads);
                let (updated_norm, heads_dropped) = ItemState::normalize(combined, Vec::new())?;
                if updated_norm.heads == existing_norm.heads {
                    return Ok(MergeApplyReport {
                        outcome: MergeApplyOutcome::Unchanged,
                        version: Version(local_row.version),
                        heads_dropped,
                    });
                }
                let restorable = SealedRestorable {
                    id: incoming.id.clone(),
                    heads: updated_norm.heads,
                };
                let sealed = codec::seal_restorable(&restorable, &self.recipients)?;
                write_meta(&transaction, &restorable_meta_key(&incoming.id), &sealed)?;
                transaction.commit()?;
                return Ok(MergeApplyReport {
                    outcome: MergeApplyOutcome::Stored,
                    version: Version(local_row.version),
                    heads_dropped,
                });
            }
            // Incoming version is strictly above the locally stored legacy tombstone.
            delete_meta(&transaction, &restorable_meta_key(&incoming.id))?;
            return match decoded_incoming {
                IncomingDecoded::NewLive {
                    state,
                    was_normalized: false,
                    heads_dropped,
                }
                | IncomingDecoded::NewTombstone {
                    state,
                    was_normalized: false,
                    heads_dropped,
                } => {
                    let new_version = incoming
                        .version
                        .checked_add(1)
                        .ok_or(StoreError::VersionOverflow)?;
                    let updated_at = now()
                        .value()
                        .max(local_row.updated_at)
                        .max(incoming.updated_at);
                    reseal_merged_state(
                        &transaction,
                        &incoming.id,
                        new_version,
                        updated_at,
                        &state,
                        &self.recipients,
                    )?;
                    delete_meta(&transaction, &writer_meta_key(&incoming.id))?;
                    transaction.commit()?;
                    Ok(MergeApplyReport {
                        outcome: MergeApplyOutcome::Resealed,
                        version: Version(new_version),
                        heads_dropped,
                    })
                }
                IncomingDecoded::NewLive { heads_dropped, .. }
                | IncomingDecoded::NewTombstone { heads_dropped, .. } => {
                    store_incoming_verbatim(&transaction, incoming)?;
                    transaction.commit()?;
                    Ok(MergeApplyReport {
                        outcome: MergeApplyOutcome::Stored,
                        version: Version(incoming.version),
                        heads_dropped,
                    })
                }
                IncomingDecoded::LegacyLive { .. } | IncomingDecoded::LegacyTombstone => {
                    store_incoming_verbatim(&transaction, incoming)?;
                    transaction.commit()?;
                    Ok(MergeApplyReport {
                        outcome: MergeApplyOutcome::Stored,
                        version: Version(incoming.version),
                        heads_dropped: 0,
                    })
                }
            };
        }

        // Normal MVR merge (local is live or a sealed tombstone; incoming is live or a sealed tombstone).
        let (local_state, local_is_legacy) = if !local_row.deleted {
            let blob = local_row.blob.as_deref().ok_or(StoreError::Integrity)?;
            let payload = codec::unseal_payload(&incoming.id, blob, self.identity)?;
            decode_local_live(&local_row, &local_writer, payload)?
        } else {
            let tombstone_blob = local_row
                .tombstone_blob
                .as_deref()
                .ok_or(StoreError::Integrity)?;
            let tombstone = codec::unseal_tombstone(&incoming.id, tombstone_blob, self.identity)?;
            let (state, _) = ItemState::normalize(tombstone.heads, tombstone.ancestors)?;
            (state, false)
        };

        let (merged_state, heads_dropped, equals_incoming) = match decoded_incoming {
            IncomingDecoded::NewLive {
                state: in_state,
                was_normalized,
                heads_dropped: in_dropped,
            }
            | IncomingDecoded::NewTombstone {
                state: in_state,
                was_normalized,
                heads_dropped: in_dropped,
            } => {
                let (merged, merge_dropped) = local_state.merge(&in_state)?;
                if merged.heads.is_empty() {
                    return Err(StoreError::Integrity);
                }
                let equals_incoming = was_normalized && merged == in_state;
                (
                    merged,
                    in_dropped.saturating_add(merge_dropped),
                    equals_incoming,
                )
            }
            IncomingDecoded::LegacyLive { content } => {
                let incoming_hash = content.content_hash()?;
                let mut matches_head = false;
                for head in &local_state.heads {
                    if let Some(head_content) = &head.content {
                        if head_content.content_hash()? == incoming_hash {
                            matches_head = true;
                            break;
                        }
                    }
                }
                let matches_old_ancestor = !matches_head
                    && local_state.ancestors.iter().any(|ancestor| {
                        ancestor.content_hash == Some(incoming_hash)
                            && incoming.version <= ancestor.superseded_at_version
                    });
                if matches_head || matches_old_ancestor {
                    let equals_incoming = local_is_legacy && matches_head;
                    (local_state.clone(), 0, equals_incoming)
                } else {
                    let head = legacy_head(
                        content,
                        incoming.version,
                        incoming.updated_at,
                        &incoming.writer_device_id,
                    )?;
                    let incoming_state = ItemState {
                        heads: vec![head],
                        ancestors: Vec::new(),
                    };
                    let (merged, merge_dropped) = local_state.merge(&incoming_state)?;
                    if merged.heads.is_empty() {
                        return Err(StoreError::Integrity);
                    }
                    (merged, merge_dropped, false)
                }
            }
            IncomingDecoded::LegacyTombstone => unreachable!("handled above"),
        };

        let equals_local = merged_state == local_state;
        if equals_local && local_row.version >= incoming.version {
            return Ok(MergeApplyReport {
                outcome: MergeApplyOutcome::Unchanged,
                version: Version(local_row.version),
                heads_dropped,
            });
        }
        if equals_incoming && incoming.version > local_row.version {
            store_incoming_verbatim(&transaction, incoming)?;
            delete_meta(&transaction, &restorable_meta_key(&incoming.id))?;
            transaction.commit()?;
            return Ok(MergeApplyReport {
                outcome: MergeApplyOutcome::Stored,
                version: Version(incoming.version),
                heads_dropped,
            });
        }

        let new_version = local_row
            .version
            .max(incoming.version)
            .checked_add(1)
            .ok_or(StoreError::VersionOverflow)?;
        let updated_at = now()
            .value()
            .max(local_row.updated_at)
            .max(incoming.updated_at);
        reseal_merged_state(
            &transaction,
            &incoming.id,
            new_version,
            updated_at,
            &merged_state,
            &self.recipients,
        )?;
        delete_meta(&transaction, &writer_meta_key(&incoming.id))?;
        delete_meta(&transaction, &restorable_meta_key(&incoming.id))?;
        transaction.commit()?;
        Ok(MergeApplyReport {
            outcome: MergeApplyOutcome::Resealed,
            version: Version(new_version),
            heads_dropped,
        })
    }

    /// Legacy LWW encrypted-blob apply without decrypting the payload.
    ///
    /// Sync paths should use [`Self::merge_apply`] instead so concurrent versions,
    /// causal tombstones, and rekey dominance are handled safely.
    ///
    /// # Errors
    /// Returns [`StoreError::SyncUnauthenticated`] when the writer or tombstone signature
    /// fails verification or `record` was signed for a different item id, and SQLite errors.
    pub fn apply_sync_blob(&mut self, id: &ItemId, record: &SyncRecord) -> Result<(), StoreError> {
        if *id != record.id {
            return Err(StoreError::SyncUnauthenticated);
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        authorize_writer(&transaction, record)?;
        let current: Option<i64> = transaction
            .query_row(
                "SELECT version FROM items WHERE id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        if current.is_some_and(|current| current > record.version) {
            return Ok(());
        }
        store_incoming_verbatim(&transaction, record)?;
        transaction.commit()?;
        Ok(())
    }
}

enum IncomingDecoded {
    NewLive {
        state: ItemState,
        was_normalized: bool,
        heads_dropped: usize,
    },
    LegacyLive {
        content: ItemContent,
    },
    NewTombstone {
        state: ItemState,
        was_normalized: bool,
        heads_dropped: usize,
    },
    LegacyTombstone,
}

struct LocalRow {
    version: i64,
    updated_at: i64,
    deleted: bool,
    blob: Option<Vec<u8>>,
    tombstone_blob: Option<Vec<u8>>,
}

impl LocalRow {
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

fn decode_incoming(
    incoming: &SyncRecord,
    identity: &Identity,
) -> Result<IncomingDecoded, StoreError> {
    if incoming.deleted {
        if !incoming.blob.is_empty() {
            return Err(StoreError::Integrity);
        }
        let Some(tombstone_blob) = incoming.tombstone_blob.as_deref() else {
            return Ok(IncomingDecoded::LegacyTombstone);
        };
        let tombstone = codec::unseal_tombstone(&incoming.id, tombstone_blob, identity)?;
        let raw_state = ItemState {
            heads: tombstone.heads.clone(),
            ancestors: tombstone.ancestors.clone(),
        };
        let (state, heads_dropped) = ItemState::normalize(tombstone.heads, tombstone.ancestors)?;
        if state.heads.is_empty() || state.is_live() {
            return Err(StoreError::Integrity);
        }
        let was_normalized = raw_state == state;
        return Ok(IncomingDecoded::NewTombstone {
            state,
            was_normalized,
            heads_dropped,
        });
    }
    if incoming.blob.is_empty() {
        return Err(StoreError::Integrity);
    }
    let payload = codec::unseal_payload(&incoming.id, &incoming.blob, identity)?;
    match payload.heads {
        Some(heads) => {
            let raw_state = ItemState {
                heads: heads.clone(),
                ancestors: payload.ancestors.clone(),
            };
            let (state, heads_dropped) = ItemState::normalize(heads, payload.ancestors)?;
            if !state.is_live() {
                return Err(StoreError::Integrity);
            }
            let was_normalized = raw_state == state;
            Ok(IncomingDecoded::NewLive {
                state,
                was_normalized,
                heads_dropped,
            })
        }
        None => Ok(IncomingDecoded::LegacyLive {
            content: payload.flat_content(),
        }),
    }
}

fn decode_local_live(
    local_row: &LocalRow,
    local_writer: &str,
    payload: SealedPayload,
) -> Result<(ItemState, bool), StoreError> {
    match payload.heads {
        Some(heads) => {
            let (state, _) = ItemState::normalize(heads, payload.ancestors)?;
            if !state.is_live() {
                return Err(StoreError::Integrity);
            }
            Ok((state, false))
        }
        None => {
            let head = legacy_head(
                payload.flat_content(),
                local_row.version,
                local_row.updated_at,
                local_writer,
            )?;
            Ok((
                ItemState {
                    heads: vec![head],
                    ancestors: Vec::new(),
                },
                true,
            ))
        }
    }
}

fn load_restorable_heads(
    connection: &Connection,
    id: &ItemId,
    identity: &Identity,
) -> Result<Vec<crate::store::mvr::ItemHead>, StoreError> {
    match read_meta(connection, &restorable_meta_key(id))? {
        Some(bytes) => Ok(codec::unseal_restorable(id, &bytes, identity)?.heads),
        None => Ok(Vec::new()),
    }
}

fn store_incoming_verbatim(connection: &Connection, record: &SyncRecord) -> Result<(), StoreError> {
    if record.deleted {
        if connection.execute(
            "UPDATE items SET version = ?2, updated_at = ?3, deleted = 1, blob = NULL, \
             tombstone_blob = ?4 WHERE id = ?1",
            params![
                record.id.to_string(),
                record.version,
                record.updated_at,
                record.tombstone_blob,
            ],
        )? == 0
        {
            connection.execute(
                "INSERT INTO items (id, version, updated_at, deleted, blob, tombstone_blob) \
                 VALUES (?1, ?2, ?3, 1, NULL, ?4)",
                params![
                    record.id.to_string(),
                    record.version,
                    record.updated_at,
                    record.tombstone_blob,
                ],
            )?;
        }
    } else {
        connection.execute(
            "INSERT INTO items (id, version, updated_at, deleted, blob, tombstone_blob) \
             VALUES (?1, ?2, ?3, 0, ?4, NULL) \
             ON CONFLICT(id) DO UPDATE SET version = excluded.version, \
             updated_at = excluded.updated_at, deleted = 0, blob = excluded.blob, \
             tombstone_blob = NULL",
            params![
                record.id.to_string(),
                record.version,
                record.updated_at,
                record.blob,
            ],
        )?;
    }
    write_meta(
        connection,
        &writer_meta_key(&record.id),
        record.writer_device_id.as_bytes(),
    )?;
    Ok(())
}

fn reseal_merged_state(
    connection: &Connection,
    id: &ItemId,
    version: i64,
    updated_at: i64,
    state: &ItemState,
    recipients: &[age::x25519::Recipient],
) -> Result<(), StoreError> {
    if state.is_live() {
        let payload = SealedPayload::from_live_state(id, state)?;
        let blob = codec::seal_payload(&payload, recipients)?;
        connection.execute(
            "INSERT INTO items (id, version, updated_at, deleted, blob, tombstone_blob) \
             VALUES (?1, ?2, ?3, 0, ?4, NULL) \
             ON CONFLICT(id) DO UPDATE SET version = excluded.version, \
             updated_at = excluded.updated_at, deleted = 0, blob = excluded.blob, \
             tombstone_blob = NULL",
            params![id.to_string(), version, updated_at, blob],
        )?;
    } else {
        let tombstone = SealedTombstone::from_state(id, state);
        let tombstone_blob = codec::seal_tombstone(&tombstone, recipients)?;
        connection.execute(
            "INSERT INTO items (id, version, updated_at, deleted, blob, tombstone_blob) \
             VALUES (?1, ?2, ?3, 1, NULL, ?4) \
             ON CONFLICT(id) DO UPDATE SET version = excluded.version, \
             updated_at = excluded.updated_at, deleted = 1, blob = NULL, \
             tombstone_blob = excluded.tombstone_blob",
            params![id.to_string(), version, updated_at, tombstone_blob],
        )?;
    }
    Ok(())
}

/// Authenticates a record: the writer must be an active enrolled device, the body must
/// carry that device's signature over [`SyncRecord::preimage`], and any attached
/// `tombstone_blob` must carry that same device's signature over
/// [`SyncRecord::tombstone_preimage`].
fn authorize_writer(connection: &Connection, record: &SyncRecord) -> Result<(), StoreError> {
    let device_id = record
        .writer_device_id
        .parse::<crate::identity::DeviceId>()
        .map_err(|_| StoreError::SyncUnauthenticated)?;
    let device = read_device(connection, device_id)?
        .filter(|row| row.revoked_at.is_none())
        .ok_or(StoreError::SyncUnauthenticated)?;
    let key = VerifyingKey::from_bytes(&device.ed25519_pub)
        .map_err(|_| StoreError::SyncUnauthenticated)?;
    let signature =
        Signature::from_slice(&record.signature).map_err(|_| StoreError::SyncUnauthenticated)?;
    key.verify_strict(&record.preimage(), &signature)
        .map_err(|_| StoreError::SyncUnauthenticated)?;

    match (&record.tombstone_blob, &record.tombstone_signature) {
        (None, None) => Ok(()),
        (Some(_), Some(sig_bytes)) => {
            if !record.deleted {
                return Err(StoreError::SyncUnauthenticated);
            }
            let tombstone_sig =
                Signature::from_slice(sig_bytes).map_err(|_| StoreError::SyncUnauthenticated)?;
            let preimage = record
                .tombstone_preimage()
                .ok_or(StoreError::SyncUnauthenticated)?;
            key.verify_strict(&preimage, &tombstone_sig)
                .map_err(|_| StoreError::SyncUnauthenticated)
        }
        (Some(_), None) | (None, Some(_)) => Err(StoreError::SyncUnauthenticated),
    }
}
