//! Authenticated payload codec. The item id lives inside the ciphertext.
use crate::{
    crypto,
    identity::Identity,
    store::{types::Item, ItemId, StoreError},
};

/// Encrypts one item payload for every current recipient.
pub(super) fn seal(
    item: &Item,
    recipients: &[age::x25519::Recipient],
) -> Result<Vec<u8>, StoreError> {
    let plaintext = serde_json::to_vec(item).map_err(StoreError::Encode)?;
    crypto::encrypt(&plaintext, recipients).map_err(StoreError::Crypto)
}

/// Decrypts and proves the payload belongs to `row_id`.
pub(super) fn unseal(
    row_id: &ItemId,
    blob: &[u8],
    identity: &Identity,
) -> Result<Item, StoreError> {
    let plaintext = crypto::decrypt(blob, identity).map_err(|_| StoreError::Integrity)?;
    let item: Item = serde_json::from_slice(&plaintext).map_err(|_| StoreError::Integrity)?;
    if item.id != *row_id {
        return Err(StoreError::Integrity);
    }
    Ok(item)
}
