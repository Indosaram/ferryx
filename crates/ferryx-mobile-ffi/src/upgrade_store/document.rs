//! What the store file holds.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::keys::{self, Databases, KeyScope, TOKEN_KEY};

const QUEUE_PREFIXES: [&str; 2] = [
    "ferryx.referenceChat.queue:",
    "ferryx.referenceChat.followUp:",
];
const QUEUE_DRAFT_PREFIX: &str = "ferryx.referenceChat.draft:";
const HELD_PREFIX: &str = "ferryx.supervisorPane.outbox.";
/// The chat shows this beside a held message. One with a reason is not sent by itself.
const HELD_OLDER: &str = "From older data on this phone. Ferryx did not send it again.";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlobRef {
    pub sha256: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<BlobRef>,
    /// What a newer build added.
    #[serde(flatten)]
    pub rest: serde_json::Map<String, Value>,
}

impl Entry {
    pub fn new(value: String, blob: Option<BlobRef>) -> Self {
        Self {
            value,
            blob,
            rest: serde_json::Map::new(),
        }
    }
}

/// Hashes of the tokens whose session has ended. They are random, so the hashes give nothing away.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ended {
    pub tokens: BTreeSet<String>,
}

impl Ended {
    /// `false` when the token was listed.
    pub fn add(&mut self, token: &str) -> bool {
        self.tokens.insert(hash(token))
    }

    pub fn lists(&self, token: &str) -> bool {
        self.tokens.contains(&hash(token))
    }
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Document {
    pub entries: BTreeMap<String, Entry>,
    /// The same list as `signed-out.json`, for when that file is damaged.
    #[serde(default)]
    pub ended: Ended,
    /// The machine keys still have to go to the native pin file.
    #[serde(default)]
    pub pins_pending: bool,
    /// Databases the page could never read, so nothing is known about them.
    #[serde(default)]
    pub never_read: Databases,
    #[serde(flatten)]
    pub rest: serde_json::Map<String, Value>,
}

/// The first 16 bytes of the SHA-256 of a value, in hex.
pub fn hash(value: &str) -> String {
    super::hex(&Sha256::digest(value.as_bytes())[..16])
}

/// A change of one key; without a value it removes the key.
pub type Change = (String, Option<String>);

impl Document {
    pub fn value(&self, key: &str) -> Option<&str> {
        Some(self.entries.get(key)?.value.as_str())
    }

    /// Removes a session that has ended, and what belongs to its account.
    pub fn drop_ended_session(&mut self) {
        if self
            .value(TOKEN_KEY)
            .is_some_and(|token| self.ended.lists(token))
        {
            self.remove_session();
        }
    }

    fn remove_session(&mut self) {
        self.entries.retain(|key, _| !of_account(key));
    }

    /// Applies what the user changed in the new app. Unlisted keys and ended tokens are left out,
    /// and a removed or replaced token has ended.
    pub fn change(&mut self, changes: Vec<Change>) {
        for (key, value) in changes {
            let native = key
                .starts_with(keys::NATIVE_PREFIX)
                .then_some(KeyScope::Other);
            let Some(scope) = keys::scope(&key).or(native) else {
                continue;
            };
            if key == TOKEN_KEY && self.value(&key) != value.as_deref() {
                if let Some(old) = self.value(&key).map(str::to_string) {
                    self.ended.add(&old);
                }
                if value.is_none() {
                    self.remove_session();
                }
            }
            match value {
                // A background comes with its bytes: see `UpgradeStore::put_blob`.
                Some(_) if scope == KeyScope::Blob => {}
                Some(token) if key == TOKEN_KEY && self.ended.lists(&token) => {}
                Some(value) => {
                    self.entries.insert(key, Entry::new(value, None));
                }
                None => {
                    self.entries.remove(&key);
                }
            }
        }
    }

    /// What the page's localStorage would need, in bytes of UTF-16.
    pub fn page_size(&self) -> usize {
        self.entries
            .iter()
            .filter(|(key, _)| !keys::in_indexed_db(key))
            .map(|(key, entry)| {
                2 * (key.encode_utf16().count() + entry.value.encode_utf16().count())
            })
            .sum()
    }
}

fn of_account(key: &str) -> bool {
    matches!(
        keys::scope(key),
        Some(KeyScope::Session | KeyScope::Account)
    )
}

/// Turns the messages that wait to be sent into unsent ones. Older data can hold messages that were
/// sent since, and none may go out twice.
pub fn hold_messages(entries: &mut BTreeMap<String, String>) {
    for prefix in QUEUE_PREFIXES {
        let queues: Vec<String> = entries
            .keys()
            .filter(|key| key.starts_with(prefix))
            .cloned()
            .collect();
        for key in queues {
            let Some(texts) = entries.get(&key).and_then(|value| queued_texts(value)) else {
                continue;
            };
            entries.remove(&key);
            let draft = format!("{QUEUE_DRAFT_PREFIX}{}", &key[prefix.len()..]);
            let parts: Vec<String> = entries
                .get(&draft)
                .cloned()
                .into_iter()
                .chain(texts)
                .collect();
            if !parts.is_empty() {
                entries.insert(draft, parts.join("\n\n"));
            }
        }
    }
    for (key, value) in entries.iter_mut() {
        if !key.starts_with(HELD_PREFIX) {
            continue;
        }
        let Ok(Value::Array(mut rows)) = serde_json::from_str(value) else {
            continue;
        };
        for row in rows.iter_mut().filter_map(Value::as_object_mut) {
            row.entry("reason").or_insert_with(|| json!(HELD_OLDER));
        }
        *value = Value::Array(rows).to_string();
    }
}

fn queued_texts(value: &str) -> Option<Vec<String>> {
    let Ok(stored @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str(value) else {
        // An old queue was one plain text.
        return Some(vec![value.to_string()]);
    };
    let rows = stored.get("messages").unwrap_or(&stored).as_array()?;
    Some(
        rows.iter()
            .filter_map(|row| row.get("text")?.as_str().map(str::to_string))
            .collect(),
    )
}
