//! Which web storage keys belong to the user and move with an upgrade. `keys.json` is the one list:
//! the exporter of the current app and the fallback page of the new one ask for it, and
//! `native-app/modules/ferryx-migration` checks it against the source of the current app.

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

/// The account token, whose removal is a sign-out.
pub const TOKEN_KEY: &str = "ferryx_remote_token_account";
pub const IDENTITY_KEY: &str = "ferryx.account.identity";
/// The X25519 pair of the web app, the one paired machines admit: `{ publicKey, privateKey }`.
pub const ATTACH_KEY: &str = "idb:ferryx.account/ferryx.account.attachKey";
/// Entries of the new app alone. They never leave the sealed store: the page keeps plain text.
pub const NATIVE_PREFIX: &str = "ferryx.native.";
pub const PIN_PREFIX: &str = "ferryx.account.machine_attach_key_pin.";
/// The databases of the page, by the start of their entries. An entry in IndexedDB is named
/// `idb:<database>/<record key>`.
const DATABASES: [&str; 2] = ["idb:ferryx.account/", "idb:ferryx.themeBackgrounds/"];

/// A set of the page's databases.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Databases(pub u8);

impl Databases {
    /// The databases these starts name. Others are ignored.
    pub fn named(names: &[String]) -> Self {
        let bit = |(index, name): (usize, &&str)| {
            let named = names.iter().any(|other| other == name);
            if named {
                1 << index
            } else {
                0
            }
        };
        Self(DATABASES.iter().enumerate().map(bit).sum())
    }

    pub fn names(self) -> Vec<String> {
        DATABASES
            .iter()
            .enumerate()
            .filter(|(index, _)| self.0 & (1 << index) != 0)
            .map(|(_, name)| (*name).to_string())
            .collect()
    }

    pub fn holds(self, key: &str) -> bool {
        DATABASES
            .iter()
            .enumerate()
            .any(|(index, name)| self.0 & (1 << index) != 0 && key.starts_with(name))
    }

    pub fn and(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub fn both(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
#[serde(rename_all = "camelCase")]
pub enum KeyScope {
    /// Token, issuer and identity: one session.
    Session,
    /// Belongs to the signed-in account and goes with it at sign-out.
    Account,
    /// The key a machine proved.
    Pin,
    AttachKey,
    /// Described by its value, with the bytes in a file of its own.
    Blob,
    Other,
}

/// One exported key, or every key with one prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct KeyRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default = "other")]
    pub scope: KeyScope,
}

fn other() -> KeyScope {
    KeyScope::Other
}

#[derive(Deserialize)]
struct KeyList {
    exported: Vec<KeyRule>,
}

static RULES: LazyLock<Vec<KeyRule>> = LazyLock::new(|| {
    serde_json::from_str::<KeyList>(include_str!("keys.json"))
        .expect("keys.json is part of the build")
        .exported
});

pub fn rules() -> &'static [KeyRule] {
    &RULES
}

/// The scope of an exported key, or `None` for one that must stay where it is. A full name comes
/// before a prefix, so the account token is not taken for the token of a host.
pub fn scope(key: &str) -> Option<KeyScope> {
    rules()
        .iter()
        .find(|rule| rule.key.as_deref() == Some(key))
        .or_else(|| {
            rules().iter().find(|rule| {
                rule.prefix
                    .as_deref()
                    .is_some_and(|prefix| key.starts_with(prefix) && key.len() > prefix.len())
            })
        })
        .map(|rule| rule.scope)
}

pub fn in_indexed_db(key: &str) -> bool {
    key.starts_with("idb:")
}
