//! Store domain values and the encrypted JSON boundary.
use std::{collections::BTreeMap, fmt};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::Zeroizing;

use crate::identity::DeviceId;

/// UUID identifying one item, including inside its authenticated payload.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ItemId(String);

impl ItemId {
    /// Generates an item identifier.
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }
}
impl Default for ItemId {
    fn default() -> Self {
        Self::new()
    }
}
impl TryFrom<String> for ItemId {
    type Error = uuid::Error;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Ok(Self(uuid::Uuid::parse_str(&value)?.to_string()))
    }
}
impl From<ItemId> for String {
    fn from(id: ItemId) -> Self {
        id.0
    }
}
impl fmt::Display for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// SQLite-compatible Lamport counter.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Version(pub(super) i64);
impl Version {
    /// Returns the persisted counter.
    pub const fn value(self) -> i64 {
        self.0
    }
}

/// Unix timestamp in whole seconds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnixSeconds(i64);
impl UnixSeconds {
    /// Constructs a timestamp, including pre-epoch values.
    pub const fn new(value: i64) -> Self {
        Self(value)
    }
    /// Returns whole seconds since the Unix epoch.
    pub const fn value(self) -> i64 {
        self.0
    }
}

/// Secret text is wiped on drop; Debug always redacts it.
#[derive(Clone, Eq, PartialEq)]
pub struct SecretString(Zeroizing<String>);
impl SecretString {
    /// Takes ownership of text that must be wiped on drop.
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }
    /// Borrows plaintext for a broker-authorized operation.
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}
impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}
impl Serialize for SecretString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.expose_secret())
    }
}
impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::new)
    }
}

/// Closed set of supported item kinds.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    /// Username/password credential.
    Login,
    /// API token.
    ApiKey,
    /// Secure note.
    Note,
    /// SSH private key.
    SshKey,
}

/// Entire encrypted payload; none of these fields has a plaintext SQL column.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct Item {
    /// Authenticated row binding.
    pub id: ItemId,
    /// Credential kind.
    pub kind: ItemKind,
    /// Human-readable title.
    pub title: String,
    /// Optional login name.
    pub username: Option<SecretString>,
    /// Credential value.
    pub secret: SecretString,
    /// Exact origin or service reference.
    pub origin: Option<String>,
    /// Additional encrypted fields.
    pub fields: BTreeMap<String, SecretString>,
    /// Search/group labels.
    pub tags: Vec<String>,
    /// Optional TOTP seed.
    pub totp: Option<SecretString>,
}
impl Item {
    /// The login name. Items added or edited by the owner keep it in `fields`, imported ones in
    /// `username`; an edit wins.
    #[must_use]
    pub fn login_name(&self) -> Option<&str> {
        self.fields
            .get("username")
            .or(self.username.as_ref())
            .map(SecretString::expose_secret)
    }
}
impl fmt::Debug for Item {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Item")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("payload", &"[REDACTED]")
            .finish()
    }
}

/// Full broker-only read result.
#[derive(Debug)]
pub struct StoredItem {
    /// Decrypted item with zeroizing secret fields.
    pub item: Item,
    /// Lamport version.
    pub version: Version,
    /// Last mutation timestamp.
    pub updated_at: UnixSeconds,
}

/// Metadata projection deliberately excludes username, secret, fields and TOTP.
#[derive(Debug)]
pub struct ItemSummary {
    /// Item identifier.
    pub id: ItemId,
    /// Item kind.
    pub kind: ItemKind,
    /// Display title.
    pub title: String,
    /// Group labels.
    pub tags: Vec<String>,
    /// Service reference.
    pub origin: Option<String>,
    /// Lamport version.
    pub version: Version,
}

/// Public device enrollment record. Authorization belongs to the broker.
#[derive(Debug)]
pub struct Device {
    /// Stable device identifier.
    pub device_id: DeviceId,
    /// age recipient for encrypted item delivery.
    pub x25519_recipient: age::x25519::Recipient,
    /// Ed25519 verifying key bytes.
    pub ed25519_pub: [u8; 32],
    /// Display name.
    pub name: String,
    /// Enrollment timestamp.
    pub added_at: UnixSeconds,
    /// Optional revocation timestamp.
    pub revoked_at: Option<UnixSeconds>,
}
