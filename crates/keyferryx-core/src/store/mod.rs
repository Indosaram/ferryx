//! Encrypted item store: age ciphertext in SQLite, plaintext only for routing.
//!
//! Only `id`, `version`, `updated_at` and `deleted` are stored in the clear;
//! every payload field (kind, title, username, secret, origin, fields, tags,
//! totp, causal heads and ancestors) lives inside the age ciphertext, and the
//! item id inside that payload must equal the row id or reads fail with
//! [`StoreError::Integrity`].
//!
//! The caller supplies the current recipient set (the broker's live device
//! registry) and rotates it with [`Store::rekey`]. Every method is synchronous
//! and blocking: async callers must wrap calls in `spawn_blocking`.
use std::{fmt, path::Path};

use rusqlite::Connection;

use crate::{crypto::CryptoError, identity::Identity};

mod codec;
mod devices;
mod items;
mod mvr;
mod rekey;
mod schema;
mod sync;
mod types;

pub(crate) use mvr::{b64_32, b64_32_opt, b64_vec};
pub use mvr::{
    ContentHash, ItemAncestor, ItemContent, ItemHead, ItemVersionSummary, ResolveMode,
    ResolveOutcome, Rev, MAX_ANCESTORS, MAX_HEADS,
};
pub use schema::default_home;
pub use sync::{MergeApplyOutcome, MergeApplyReport, SyncRecord, SyncRow};

/// Raw encrypted blob with routing metadata from an item row.
pub type SyncBlob = (i64, i64, bool, String, Option<Vec<u8>>);
#[cfg(test)]
pub(crate) use schema::home_from;
pub use types::{
    Device, Item, ItemId, ItemKind, ItemSummary, SecretString, StoredItem, UnixSeconds, Version,
};

/// Key prefix for the per-item writer device id, stored in the opaque metadata table.
const WRITER_KEY_PREFIX: &str = "sync_writer:";
/// Key prefix for local-only sealed restorable heads preserved under a legacy tombstone.
pub(super) const RESTORABLE_KEY_PREFIX: &str = "restorable:";

pub(super) fn writer_meta_key(id: &ItemId) -> String {
    format!("{WRITER_KEY_PREFIX}{id}")
}

pub(super) fn restorable_meta_key(id: &ItemId) -> String {
    format!("{RESTORABLE_KEY_PREFIX}{id}")
}

/// Failures are deliberately opaque about key material and plaintext.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// Ciphertext, payload id, or row id failed authentication.
    #[error("item integrity check failed")]
    Integrity,
    /// The live item does not exist.
    #[error("item not found")]
    NotFound,
    /// The item id is already present.
    #[error("item already exists")]
    AlreadyExists,
    /// A sync record came from a device that is not enrolled and active.
    #[error("sync record writer is not an active device")]
    SyncUnauthenticated,
    /// Encryption needs at least one recipient.
    #[error("at least one recipient is required")]
    NoRecipients,
    /// No platform data directory is available.
    #[error("no data directory for the vault home")]
    NoHome,
    /// The Lamport counter reached `i64::MAX`.
    #[error("version counter exhausted")]
    VersionOverflow,
    /// A payload could not be serialized; this is a programming error.
    #[error("item serialization failed")]
    Encode(serde_json::Error),
    /// age encryption failed.
    #[error(transparent)]
    Crypto(#[from] CryptoError),
    /// SQLite failed.
    #[error("store database failed")]
    Sqlite(#[from] rusqlite::Error),
    /// Filesystem setup failed.
    #[error("store filesystem failed")]
    Io(#[from] std::io::Error),
}

/// Broker-owned handle to `<home>/vault.db`.
pub struct Store<'a> {
    connection: Connection,
    identity: &'a Identity,
    recipients: Vec<age::x25519::Recipient>,
}
impl fmt::Debug for Store<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Store([REDACTED])")
    }
}
impl<'a> Store<'a> {
    /// Opens or creates the database and remembers the encryption recipients.
    ///
    /// # Errors
    /// Returns [`StoreError::NoRecipients`] for an empty recipient set, plus
    /// filesystem or SQLite failures while creating the schema.
    pub fn open(
        home: &Path,
        identity: &'a Identity,
        recipients: &[age::x25519::Recipient],
    ) -> Result<Self, StoreError> {
        if recipients.is_empty() {
            return Err(StoreError::NoRecipients);
        }
        Ok(Self {
            connection: schema::connect(home)?,
            identity,
            recipients: recipients.to_vec(),
        })
    }
}

/// Next Lamport value: one past the highest version ever written.
fn next_version(connection: &Connection) -> Result<i64, StoreError> {
    let current: i64 =
        connection.query_row("SELECT COALESCE(MAX(version), 0) FROM items", [], |row| {
            row.get(0)
        })?;
    current.checked_add(1).ok_or(StoreError::VersionOverflow)
}

/// Wall-clock seconds; a pre-epoch clock collapses to the epoch, never panics.
fn now() -> UnixSeconds {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    UnixSeconds::new(i64::try_from(seconds).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests;
