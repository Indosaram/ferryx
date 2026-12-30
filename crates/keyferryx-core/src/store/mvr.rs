//! Multi-value register (MVR) model for concurrent item versions and causal merges.
//!
//! Every item's encrypted payload carries normalized `heads` and `ancestors` lists.
//! Neither heads nor content hashes ever appear in clear SQLite columns.
use std::{cmp::Ordering, collections::BTreeMap, fmt, str::FromStr};

use base64::{
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
    Engine as _,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

use crate::store::{
    types::{Item, ItemId, ItemKind, SecretString},
    StoreError,
};

/// Maximum concurrent heads retained per item; older heads beyond this cap are trimmed.
pub const MAX_HEADS: usize = 16;
/// Maximum causal ancestors retained per item after sorting by `(edited_at, rev)` descending.
pub const MAX_ANCESTORS: usize = 200;

const CONTENT_HASH_DOMAIN: &[u8] = b"keyferryx-item-content-v1\0";
const LEGACY_REV_DOMAIN: &[u8] = b"keyferryx-legacy-rev-v1\0";

/// 16-byte causal revision identifier, encoded as compact unpadded base64 in JSON.
#[derive(Clone, Copy, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Rev([u8; 16]);

impl Rev {
    /// Generates a fresh cryptographically random 16-byte revision id.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] if OS randomness fails.
    pub fn random() -> Result<Self, StoreError> {
        let mut bytes = [0_u8; 16];
        getrandom::fill(&mut bytes)
            .map_err(|error| StoreError::Io(std::io::Error::other(error.to_string())))?;
        Ok(Self(bytes))
    }

    /// Constructs a revision id from its raw 16 bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Borrows the raw 16 bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl fmt::Display for Rev {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&URL_SAFE_NO_PAD.encode(self.0))
    }
}

impl fmt::Debug for Rev {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Rev").field(&self.to_string()).finish()
    }
}

impl FromStr for Rev {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        decode_b64_exact::<16>(value).map(Self)
    }
}

impl Serialize for Rev {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Rev {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::from_str(&text).map_err(serde::de::Error::custom)
    }
}

/// 32-byte SHA-256 content hash, encoded as compact unpadded base64 in JSON.
#[derive(Clone, Copy, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ContentHash([u8; 32]);

impl ContentHash {
    /// Constructs a content hash from its raw 32 bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Borrows the raw 32 bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&URL_SAFE_NO_PAD.encode(self.0))
    }
}

impl fmt::Debug for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ContentHash")
            .field(&self.to_string())
            .finish()
    }
}

impl FromStr for ContentHash {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        decode_b64_exact::<32>(value).map(Self)
    }
}

impl Serialize for ContentHash {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ContentHash {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::from_str(&text).map_err(serde::de::Error::custom)
    }
}

/// Encrypted payload fields of one item version (all [`Item`] fields except `id`).
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ItemContent {
    pub kind: ItemKind,
    pub title: String,
    pub username: Option<SecretString>,
    pub secret: SecretString,
    pub origin: Option<String>,
    pub fields: BTreeMap<String, SecretString>,
    pub tags: Vec<String>,
    pub totp: Option<SecretString>,
}

impl fmt::Debug for ItemContent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ItemContent")
            .field("kind", &self.kind)
            .field("payload", &"[REDACTED]")
            .finish()
    }
}

impl ItemContent {
    /// Extracts the versioned content fields from an [`Item`].
    #[must_use]
    pub fn from_item(item: &Item) -> Self {
        Self {
            kind: item.kind,
            title: item.title.clone(),
            username: item.username.clone(),
            secret: item.secret.clone(),
            origin: item.origin.clone(),
            fields: item.fields.clone(),
            tags: item.tags.clone(),
            totp: item.totp.clone(),
        }
    }

    /// Reconstructs an [`Item`] bound to `id`.
    #[must_use]
    pub fn into_item(self, id: ItemId) -> Item {
        Item {
            id,
            kind: self.kind,
            title: self.title,
            username: self.username,
            secret: self.secret,
            origin: self.origin,
            fields: self.fields,
            tags: self.tags,
            totp: self.totp,
        }
    }

    /// Computes the canonical domain-separated SHA-256 hash of this content.
    ///
    /// # Errors
    /// Returns [`StoreError::Encode`] if JSON serialization fails.
    pub fn content_hash(&self) -> Result<ContentHash, StoreError> {
        let bytes = Zeroizing::new(serde_json::to_vec(self).map_err(StoreError::Encode)?);
        let mut hasher = Sha256::new();
        hasher.update(CONTENT_HASH_DOMAIN);
        hasher.update(bytes.as_slice());
        let digest = hasher.finalize();
        let mut hash = [0_u8; 32];
        hash.copy_from_slice(&digest);
        Ok(ContentHash::from_bytes(hash))
    }
}

/// One concurrent head in an item's multi-value register.
///
/// A live head carries `content: Some(...)`; a delete head carries `content: None`.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemHead {
    pub rev: Rev,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<ItemContent>,
    pub edited_at: i64,
    pub writer: String,
}

impl fmt::Debug for ItemHead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ItemHead")
            .field("rev", &self.rev)
            .field("live", &self.content.is_some())
            .field("edited_at", &self.edited_at)
            .field("writer", &self.writer)
            .finish()
    }
}

impl ItemHead {
    /// Converts this head into a causal ancestor entry superseded at `superseded_at_version`.
    ///
    /// # Errors
    /// Returns [`StoreError::Encode`] if content hashing fails.
    pub fn to_ancestor(&self, superseded_at_version: i64) -> Result<ItemAncestor, StoreError> {
        let content_hash = self
            .content
            .as_ref()
            .map(ItemContent::content_hash)
            .transpose()?;
        Ok(ItemAncestor {
            rev: self.rev,
            content_hash,
            edited_at: self.edited_at,
            superseded_at_version,
        })
    }
}

/// One superseded revision recorded inside an item's causal history.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemAncestor {
    pub rev: Rev,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<ContentHash>,
    pub edited_at: i64,
    pub superseded_at_version: i64,
}

/// Metadata-only summary of one version head; deliberately excludes secret-bearing fields.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ItemVersionSummary {
    pub rev: Rev,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub edited_at: i64,
    pub writer: String,
    pub deleted: bool,
    pub restorable: bool,
}

impl ItemVersionSummary {
    pub(crate) fn from_head(head: &ItemHead, deleted: bool, restorable: bool) -> Self {
        match &head.content {
            Some(content) => Self {
                rev: head.rev,
                kind: Some(content.kind),
                title: Some(content.title.clone()),
                origin: content.origin.clone(),
                tags: content.tags.clone(),
                edited_at: head.edited_at,
                writer: head.writer.clone(),
                deleted,
                restorable,
            },
            None => Self {
                rev: head.rev,
                kind: None,
                title: None,
                origin: None,
                tags: Vec::new(),
                edited_at: head.edited_at,
                writer: head.writer.clone(),
                deleted: true,
                restorable,
            },
        }
    }
}

/// How the owner resolves concurrent versions of an item.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolveMode {
    /// Keep only the chosen `rev` and supersede all other concurrent heads.
    One,
    /// Keep the chosen `rev` on this item and split every other concurrent live head into a
    /// new item id.
    Both,
}

/// Outcome of resolving concurrent versions of an item.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResolveOutcome {
    pub kept_id: ItemId,
    pub created_ids: Vec<ItemId>,
    pub version: i64,
}

/// Normalized multi-value register state for one item.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ItemState {
    pub heads: Vec<ItemHead>,
    pub ancestors: Vec<ItemAncestor>,
}

impl ItemState {
    /// Applies normal form:
    /// - deduplicates ancestors by `rev` keeping the greatest `superseded_at_version`,
    /// - drops any head whose `rev` appears in the deduplicated ancestor set,
    /// - deduplicates heads by `rev` keeping the greatest `(edited_at, writer)`,
    /// - if any live head exists, drops concurrent delete heads,
    /// - sorts both lists by `(edited_at, rev)` descending,
    /// - caps heads at [`MAX_HEADS`] (returning how many were dropped) and ancestors at
    ///   [`MAX_ANCESTORS`].
    pub(crate) fn normalize(
        heads: Vec<ItemHead>,
        ancestors: Vec<ItemAncestor>,
    ) -> Result<(Self, usize), StoreError> {
        let mut ancestor_map: BTreeMap<Rev, ItemAncestor> = BTreeMap::new();
        for ancestor in ancestors {
            match ancestor_map.entry(ancestor.rev) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(ancestor);
                }
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    let current = slot.get();
                    if (
                        ancestor.superseded_at_version,
                        ancestor.edited_at,
                        ancestor.content_hash,
                    ) > (
                        current.superseded_at_version,
                        current.edited_at,
                        current.content_hash,
                    ) {
                        slot.insert(ancestor);
                    }
                }
            }
        }

        let mut head_map: BTreeMap<Rev, ItemHead> = BTreeMap::new();
        for head in heads {
            if ancestor_map.contains_key(&head.rev) {
                continue;
            }
            match head_map.entry(head.rev) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(head);
                }
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    if head_wins(&head, slot.get())? {
                        slot.insert(head);
                    }
                }
            }
        }

        let mut heads: Vec<ItemHead> = head_map.into_values().collect();
        if heads.iter().any(|head| head.content.is_some()) {
            heads.retain(|head| head.content.is_some());
        }
        heads.sort_by(|left, right| (right.edited_at, right.rev).cmp(&(left.edited_at, left.rev)));
        let heads_dropped = heads.len().saturating_sub(MAX_HEADS);
        if heads_dropped > 0 {
            heads.truncate(MAX_HEADS);
        }

        let mut ancestors: Vec<ItemAncestor> = ancestor_map.into_values().collect();
        ancestors
            .sort_by(|left, right| (right.edited_at, right.rev).cmp(&(left.edited_at, left.rev)));
        if ancestors.len() > MAX_ANCESTORS {
            ancestors.truncate(MAX_ANCESTORS);
        }

        Ok((Self { heads, ancestors }, heads_dropped))
    }

    /// Merges two register states by unioning both ancestor sets and both head sets, removing
    /// any head whose `rev` appears in the union of ancestors, and normalizing.
    pub(crate) fn merge(&self, other: &Self) -> Result<(Self, usize), StoreError> {
        let mut heads = Vec::with_capacity(self.heads.len() + other.heads.len());
        heads.extend(self.heads.iter().cloned());
        heads.extend(other.heads.iter().cloned());
        let mut ancestors = Vec::with_capacity(self.ancestors.len() + other.ancestors.len());
        ancestors.extend(self.ancestors.iter().cloned());
        ancestors.extend(other.ancestors.iter().cloned());
        Self::normalize(heads, ancestors)
    }

    /// True when at least one live head exists.
    pub(crate) fn is_live(&self) -> bool {
        self.heads.iter().any(|head| head.content.is_some())
    }

    /// Returns the displayed live head (greatest `(edited_at, rev)`), assuming normal form.
    pub(crate) fn displayed_live_head(&self) -> Option<&ItemHead> {
        self.heads
            .iter()
            .filter(|head| head.content.is_some())
            .max_by(|left, right| (left.edited_at, left.rev).cmp(&(right.edited_at, right.rev)))
    }
}

fn head_wins(candidate: &ItemHead, current: &ItemHead) -> Result<bool, StoreError> {
    match (candidate.edited_at, candidate.writer.as_str())
        .cmp(&(current.edited_at, current.writer.as_str()))
    {
        Ordering::Greater => Ok(true),
        Ordering::Less => Ok(false),
        Ordering::Equal => {
            let candidate_hash = candidate
                .content
                .as_ref()
                .map(ItemContent::content_hash)
                .transpose()?;
            let current_hash = current
                .content
                .as_ref()
                .map(ItemContent::content_hash)
                .transpose()?;
            Ok((candidate.content.is_some(), candidate_hash)
                > (current.content.is_some(), current_hash))
        }
    }
}

/// Deterministic revision id derived for a legacy record without heads:
/// `H(contentHash, version, writer)` truncated to 16 bytes.
#[must_use]
pub(crate) fn legacy_rev(content_hash: ContentHash, version: i64, writer: &str) -> Rev {
    let mut hasher = Sha256::new();
    hasher.update(LEGACY_REV_DOMAIN);
    hasher.update(content_hash.as_bytes());
    hasher.update(version.to_be_bytes());
    hasher.update(writer.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    Rev(bytes)
}

/// Builds a synthetic [`ItemHead`] for a legacy live record.
pub(crate) fn legacy_head(
    content: ItemContent,
    version: i64,
    updated_at: i64,
    writer: &str,
) -> Result<ItemHead, StoreError> {
    let hash = content.content_hash()?;
    Ok(ItemHead {
        rev: legacy_rev(hash, version, writer),
        content: Some(content),
        edited_at: updated_at,
        writer: writer.to_owned(),
    })
}

fn decode_b64_exact<const N: usize>(text: &str) -> Result<[u8; N], String> {
    let bytes = decode_b64_bytes(text)?;
    <[u8; N]>::try_from(bytes.as_slice()).map_err(|_| format!("expected {N} bytes"))
}

fn decode_b64_bytes(text: &str) -> Result<Vec<u8>, String> {
    URL_SAFE_NO_PAD
        .decode(text)
        .or_else(|_| STANDARD_NO_PAD.decode(text))
        .or_else(|_| URL_SAFE.decode(text))
        .or_else(|_| STANDARD.decode(text))
        .map_err(|_| "invalid base64".to_owned())
}

/// Serde module encoding `[u8; 32]` as compact unpadded base64.
pub(crate) mod b64_32 {
    use super::{decode_b64_exact, Deserializer, Serializer, URL_SAFE_NO_PAD};
    use base64::Engine as _;
    use serde::Deserialize as _;

    pub fn serialize<S: Serializer>(bytes: &[u8; 32], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&URL_SAFE_NO_PAD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[u8; 32], D::Error> {
        let text = String::deserialize(deserializer)?;
        decode_b64_exact::<32>(&text).map_err(serde::de::Error::custom)
    }
}

/// Serde module encoding `Option<[u8; 32]>` as compact unpadded base64.
pub(crate) mod b64_32_opt {
    use super::{decode_b64_exact, Deserializer, Serializer, URL_SAFE_NO_PAD};
    use base64::Engine as _;
    use serde::Deserialize as _;

    pub fn serialize<S: Serializer>(
        bytes: &Option<[u8; 32]>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match bytes {
            Some(bytes) => serializer.serialize_some(&URL_SAFE_NO_PAD.encode(bytes)),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<[u8; 32]>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .map(|text| decode_b64_exact::<32>(&text).map_err(serde::de::Error::custom))
            .transpose()
    }
}

/// Serde module encoding `Vec<u8>` as compact unpadded base64.
pub(crate) mod b64_vec {
    use super::{decode_b64_bytes, Deserializer, Serializer, URL_SAFE_NO_PAD};
    use base64::Engine as _;
    use serde::Deserialize as _;

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&URL_SAFE_NO_PAD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        decode_b64_bytes(&text).map_err(serde::de::Error::custom)
    }
}
