//! Authenticated payload codec. The item id lives inside the ciphertext.
use std::{collections::BTreeMap, fmt};

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{
    crypto,
    identity::Identity,
    store::{
        mvr::{ItemAncestor, ItemContent, ItemHead, ItemState},
        types::{Item, ItemId, ItemKind, SecretString},
        StoreError,
    },
};

/// Encrypted JSON payload for a live item.
///
/// The flat `Item` fields mirror the displayed head so older builds that deserialize
/// only `Item` continue reading items written by newer builds without modification.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct SealedPayload {
    pub id: ItemId,
    pub kind: ItemKind,
    pub title: String,
    pub username: Option<SecretString>,
    pub secret: SecretString,
    pub origin: Option<String>,
    pub fields: BTreeMap<String, SecretString>,
    pub tags: Vec<String>,
    pub totp: Option<SecretString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heads: Option<Vec<ItemHead>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ancestors: Vec<ItemAncestor>,
}

impl fmt::Debug for SealedPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedPayload")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("heads", &self.heads.as_ref().map(Vec::len))
            .field("ancestors", &self.ancestors.len())
            .finish()
    }
}

impl SealedPayload {
    /// Builds a payload from a normalized live [`ItemState`], mirroring the displayed
    /// head into the flat `Item` fields.
    pub(crate) fn from_live_state(id: &ItemId, state: &ItemState) -> Result<Self, StoreError> {
        let displayed = state.displayed_live_head().ok_or(StoreError::Integrity)?;
        let content = displayed.content.as_ref().ok_or(StoreError::Integrity)?;
        Ok(Self {
            id: id.clone(),
            kind: content.kind,
            title: content.title.clone(),
            username: content.username.clone(),
            secret: content.secret.clone(),
            origin: content.origin.clone(),
            fields: content.fields.clone(),
            tags: content.tags.clone(),
            totp: content.totp.clone(),
            heads: Some(state.heads.clone()),
            ancestors: state.ancestors.clone(),
        })
    }

    /// Builds a legacy payload without MVR `heads`/`ancestors` (used in tests for old-build
    /// compatibility).
    #[cfg(test)]
    pub(crate) fn legacy(item: &Item) -> Self {
        Self {
            id: item.id.clone(),
            kind: item.kind,
            title: item.title.clone(),
            username: item.username.clone(),
            secret: item.secret.clone(),
            origin: item.origin.clone(),
            fields: item.fields.clone(),
            tags: item.tags.clone(),
            totp: item.totp.clone(),
            heads: None,
            ancestors: Vec::new(),
        }
    }

    /// Extracts the flat `Item` fields as [`ItemContent`].
    pub(crate) fn flat_content(&self) -> ItemContent {
        ItemContent {
            kind: self.kind,
            title: self.title.clone(),
            username: self.username.clone(),
            secret: self.secret.clone(),
            origin: self.origin.clone(),
            fields: self.fields.clone(),
            tags: self.tags.clone(),
            totp: self.totp.clone(),
        }
    }

    /// Returns the displayed [`Item`] (greatest `(edited_at, rev)` head, or flat legacy fields).
    pub(crate) fn displayed_item(&self) -> Result<Item, StoreError> {
        match &self.heads {
            Some(heads) => {
                let (state, _) = ItemState::normalize(heads.clone(), self.ancestors.clone())?;
                let displayed = state.displayed_live_head().ok_or(StoreError::Integrity)?;
                let content = displayed.content.as_ref().ok_or(StoreError::Integrity)?;
                Ok(content.clone().into_item(self.id.clone()))
            }
            None => Ok(self.flat_content().into_item(self.id.clone())),
        }
    }
}

/// Encrypted JSON payload stored in `items.tombstone_blob` for a causal tombstone.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct SealedTombstone {
    pub id: ItemId,
    pub heads: Vec<ItemHead>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ancestors: Vec<ItemAncestor>,
}

impl fmt::Debug for SealedTombstone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedTombstone")
            .field("id", &self.id)
            .field("heads", &self.heads.len())
            .field("ancestors", &self.ancestors.len())
            .finish()
    }
}

impl SealedTombstone {
    pub(crate) fn from_state(id: &ItemId, state: &ItemState) -> Self {
        Self {
            id: id.clone(),
            heads: state.heads.clone(),
            ancestors: state.ancestors.clone(),
        }
    }
}

/// Local-only encrypted restorable heads preserved when a legacy tombstone deletes an item.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct SealedRestorable {
    pub id: ItemId,
    pub heads: Vec<ItemHead>,
}

impl fmt::Debug for SealedRestorable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedRestorable")
            .field("id", &self.id)
            .field("heads", &self.heads.len())
            .finish()
    }
}

/// Encrypts one live item payload for every current recipient.
pub(super) fn seal_payload(
    payload: &SealedPayload,
    recipients: &[age::x25519::Recipient],
) -> Result<Vec<u8>, StoreError> {
    let plaintext = Zeroizing::new(serde_json::to_vec(payload).map_err(StoreError::Encode)?);
    crypto::encrypt(plaintext.as_slice(), recipients).map_err(StoreError::Crypto)
}

/// Decrypts a live item payload and proves it belongs to `row_id`.
pub(super) fn unseal_payload(
    row_id: &ItemId,
    blob: &[u8],
    identity: &Identity,
) -> Result<SealedPayload, StoreError> {
    let plaintext = crypto::decrypt(blob, identity).map_err(|_| StoreError::Integrity)?;
    let payload: SealedPayload =
        serde_json::from_slice(&plaintext).map_err(|_| StoreError::Integrity)?;
    if payload.id != *row_id {
        return Err(StoreError::Integrity);
    }
    Ok(payload)
}

/// Encrypts one sealed tombstone payload for every current recipient.
pub(super) fn seal_tombstone(
    tombstone: &SealedTombstone,
    recipients: &[age::x25519::Recipient],
) -> Result<Vec<u8>, StoreError> {
    let plaintext = Zeroizing::new(serde_json::to_vec(tombstone).map_err(StoreError::Encode)?);
    crypto::encrypt(plaintext.as_slice(), recipients).map_err(StoreError::Crypto)
}

/// Decrypts a sealed tombstone payload and proves it belongs to `row_id`.
pub(super) fn unseal_tombstone(
    row_id: &ItemId,
    blob: &[u8],
    identity: &Identity,
) -> Result<SealedTombstone, StoreError> {
    let plaintext = crypto::decrypt(blob, identity).map_err(|_| StoreError::Integrity)?;
    let tombstone: SealedTombstone =
        serde_json::from_slice(&plaintext).map_err(|_| StoreError::Integrity)?;
    if tombstone.id != *row_id {
        return Err(StoreError::Integrity);
    }
    Ok(tombstone)
}

/// Encrypts local restorable heads for every current recipient.
pub(super) fn seal_restorable(
    restorable: &SealedRestorable,
    recipients: &[age::x25519::Recipient],
) -> Result<Vec<u8>, StoreError> {
    let plaintext = Zeroizing::new(serde_json::to_vec(restorable).map_err(StoreError::Encode)?);
    crypto::encrypt(plaintext.as_slice(), recipients).map_err(StoreError::Crypto)
}

/// Decrypts local restorable heads and proves they belong to `row_id`.
pub(super) fn unseal_restorable(
    row_id: &ItemId,
    blob: &[u8],
    identity: &Identity,
) -> Result<SealedRestorable, StoreError> {
    let plaintext = crypto::decrypt(blob, identity).map_err(|_| StoreError::Integrity)?;
    let restorable: SealedRestorable =
        serde_json::from_slice(&plaintext).map_err(|_| StoreError::Integrity)?;
    if restorable.id != *row_id {
        return Err(StoreError::Integrity);
    }
    Ok(restorable)
}
