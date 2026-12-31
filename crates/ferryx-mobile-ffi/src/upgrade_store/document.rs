//! What the store file holds, and which side wins when a device has two versions of a value.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::keys::{self, KeyScope, IDENTITY_KEY, TOKEN_KEY};

/// How many former values a record remembers by hash.
const HISTORY: usize = 16;
/// The hash that stands for "no value".
const ABSENT: &str = "-";

/// The app that made a change. Only one of them is installed at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Writer {
    /// The web app, whose own state is its localStorage and IndexedDB.
    Web,
    /// The React Native app, which has no state but this store.
    Native,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlobRef {
    pub sha256: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    pub generation: u64,
    pub writer: Writer,
    /// `None` once the key was removed.
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<BlobRef>,
    /// Hashes of the former values, newest first.
    #[serde(default)]
    pub history: Vec<String>,
    /// What a newer build added.
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

/// One signed-out session. The hashes are of random tokens, so they give nothing away.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignOut {
    pub account: String,
    pub generation: u64,
    pub tokens: BTreeSet<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignOuts {
    pub accounts: Vec<SignOut>,
}

impl SignOuts {
    /// Adds one sign-out; the entry of an account keeps its newest generation and all its tokens.
    fn add(&mut self, sign_out: SignOut) {
        match self
            .accounts
            .iter_mut()
            .find(|known| known.account == sign_out.account)
        {
            Some(known) => {
                known.generation = known.generation.max(sign_out.generation);
                known.tokens.extend(sign_out.tokens);
            }
            None => self.accounts.push(sign_out),
        }
    }

    pub fn merge(&mut self, other: Self) {
        for sign_out in other.accounts {
            self.add(sign_out);
        }
    }

    fn lists(&self, token: &str) -> bool {
        let token = hash(token);
        self.accounts
            .iter()
            .any(|account| account.tokens.contains(&token))
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Document {
    pub store_id: String,
    pub generation: u64,
    pub records: BTreeMap<String, Record>,
    #[serde(default)]
    pub signed_out: SignOuts,
    /// The new app has taken over what the web app left.
    #[serde(default)]
    pub imported: bool,
    /// Machine key pins up to this generation are in the native pin file.
    #[serde(default)]
    pub pins_generation: u64,
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

/// The first 16 bytes of the SHA-256 of a value, in hex.
pub fn hash(value: &str) -> String {
    Sha256::digest(value.as_bytes())[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn hash_of(value: Option<&str>) -> String {
    value.map_or_else(|| ABSENT.to_string(), hash)
}

/// A change of one key; without a value it removes the key.
pub type Change = (String, Option<String>);

enum Side {
    Same,
    Local,
    Stored,
}

/// The result of comparing the web app's own state with the store.
#[derive(Default)]
pub struct Merge {
    /// What the web app has to change in its own state.
    pub apply: Vec<Change>,
    /// Theme backgrounds whose bytes the store still needs.
    pub wanted_blobs: Vec<String>,
}

impl Document {
    pub fn new() -> Self {
        Self {
            store_id: uuid::Uuid::new_v4().to_string(),
            generation: 0,
            records: BTreeMap::new(),
            signed_out: SignOuts::default(),
            imported: false,
            pins_generation: 0,
            rest: serde_json::Map::new(),
        }
    }

    pub fn value(&self, key: &str) -> Option<&str> {
        self.records.get(key)?.value.as_deref()
    }

    pub fn cursor(&self) -> String {
        format!("{}:{}", self.store_id, self.generation)
    }

    /// The generation a cursor names, or 0 for one of another store.
    fn cursor_generation(&self, cursor: Option<&str>) -> u64 {
        cursor
            .and_then(|cursor| cursor.rsplit_once(':'))
            .filter(|(store, _)| *store == self.store_id)
            .and_then(|(_, generation)| generation.parse().ok())
            .filter(|generation| *generation <= self.generation)
            .unwrap_or(0)
    }

    fn put(&mut self, writer: Writer, key: String, value: Option<String>, blob: Option<BlobRef>) {
        let generation = self.generation;
        let (previous, mut history, rest) = match self.records.remove(&key) {
            Some(record) => (
                hash_of(record.value.as_deref()),
                record.history,
                record.rest,
            ),
            None => (ABSENT.to_string(), Vec::new(), serde_json::Map::new()),
        };
        history.insert(0, previous);
        history.truncate(HISTORY);
        self.records.insert(
            key,
            Record {
                generation,
                writer,
                value,
                blob,
                history,
                rest,
            },
        );
    }

    /// Applies changes a user just made, all at one new generation. Unlisted keys and tokens that
    /// were signed out are left out. `false` when nothing differs.
    pub fn record(&mut self, writer: Writer, mut changes: Vec<Change>) -> bool {
        // A removed token first: the sign-out reads the identity, which the same change may remove.
        changes.sort_by_key(|(key, _)| key != TOKEN_KEY);
        self.generation += 1;
        let mut changed = false;
        for (key, value) in changes {
            let Some(scope) = keys::scope(&key) else {
                continue;
            };
            // A background without its bytes is not recorded: see `record_blob`.
            if self.value(&key) == value.as_deref() || (scope == KeyScope::Blob && value.is_some())
            {
                continue;
            }
            if key == TOKEN_KEY {
                match &value {
                    None => {
                        self.sign_out(writer);
                        changed = true;
                        continue;
                    }
                    Some(token) if self.signed_out.lists(token) => continue,
                    Some(_) => {}
                }
            }
            self.put(writer, key, value, None);
            changed = true;
        }
        if !changed {
            self.generation -= 1;
        }
        changed
    }

    /// Records a theme background whose bytes are already on disk.
    pub fn record_blob(&mut self, writer: Writer, key: String, value: String, blob: BlobRef) {
        self.generation += 1;
        self.put(writer, key, Some(value), Some(blob));
    }

    /// Ends the session at the current generation: its tokens are listed, and the session and
    /// everything kept for the account is removed.
    fn sign_out(&mut self, writer: Writer) {
        let Some(token) = self.records.get(TOKEN_KEY) else {
            return;
        };
        let current = token.value.as_deref().map(hash);
        let tokens: BTreeSet<String> = current
            .iter()
            .chain(token.history.iter().filter(|hash| *hash != ABSENT))
            .cloned()
            .collect();
        let account = self
            .value(IDENTITY_KEY)
            .and_then(account_of)
            .or(current)
            .unwrap_or_default();
        self.signed_out.add(SignOut {
            account,
            generation: self.generation,
            tokens,
        });
        for key in self.account_keys() {
            self.put(writer, key, None, None);
        }
    }

    fn account_keys(&self) -> Vec<String> {
        self.records
            .iter()
            .filter(|(key, record)| record.value.is_some() && of_account(key))
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// Finishes a sign-out that was listed but whose session is still here: a crash came between
    /// the two writes, or the store is older than the list.
    pub fn finish_sign_out(&mut self) -> bool {
        let listed = self
            .value(TOKEN_KEY)
            .is_some_and(|token| self.signed_out.lists(token));
        if listed {
            let writer = self.records[TOKEN_KEY].writer;
            self.generation += 1;
            self.sign_out(writer);
        }
        listed
    }

    /// Compares the web app's state with the store and takes the newer side of each key.
    /// `true` when the store changed.
    pub fn merge_web(
        &mut self,
        mut local: BTreeMap<String, String>,
        cursor: Option<&str>,
    ) -> (Merge, bool) {
        local.retain(|key, _| keys::scope(key).is_some());
        let cursor = self.cursor_generation(cursor);
        let mut merge = Merge::default();

        // A session that was signed out is no session, whoever still has it.
        if local
            .get(TOKEN_KEY)
            .is_some_and(|token| self.signed_out.lists(token))
        {
            let stale: Vec<String> = local
                .keys()
                .filter(|key| of_account(key))
                .cloned()
                .collect();
            for key in stale {
                local.remove(&key);
                let stored = self.value(&key).map(str::to_string);
                merge.apply.push((key, stored));
            }
        }
        let answered: BTreeSet<String> = merge.apply.iter().map(|(key, _)| key.clone()).collect();

        let mut session = Vec::new();
        let mut take_local = Vec::new();
        let mut take_stored = Vec::new();
        let all: BTreeSet<String> = local.keys().chain(self.records.keys()).cloned().collect();
        for key in all.into_iter().filter(|key| !answered.contains(key)) {
            let side = self.newer(&key, local.get(&key).map(String::as_str), cursor);
            if keys::scope(&key) == Some(KeyScope::Session) {
                session.push((key, side));
                continue;
            }
            match side {
                Side::Same => {}
                Side::Local => take_local.push(key),
                Side::Stored => take_stored.push(key),
            }
        }
        let stored_session = session.iter().any(|(_, side)| matches!(side, Side::Stored));
        for (key, side) in session {
            match side {
                Side::Same => {}
                _ if stored_session => take_stored.push(key),
                _ => take_local.push(key),
            }
        }

        for key in take_stored {
            let value = self.value(&key).map(str::to_string);
            merge.apply.push((key, value));
        }
        let mut changes = Vec::new();
        for key in take_local {
            let value = local.remove(&key);
            if keys::scope(&key) == Some(KeyScope::Blob) && value.is_some() {
                merge.wanted_blobs.push(key);
            } else {
                changes.push((key, value));
            }
        }
        let changed = self.record(Writer::Web, changes);
        (merge, changed)
    }

    fn newer(&self, key: &str, local: Option<&str>, cursor: u64) -> Side {
        let Some(record) = self.records.get(key) else {
            return Side::Local;
        };
        if record.value.as_deref() == local {
            return Side::Same;
        }
        // The cursor says what localStorage had seen, not what IndexedDB kept.
        if local.is_none() && keys::in_indexed_db(key) {
            return Side::Stored;
        }
        if record.generation <= cursor {
            return Side::Local;
        }
        if record.writer == Writer::Native || record.history.contains(&hash_of(local)) {
            return Side::Stored;
        }
        Side::Local
    }
}

fn of_account(key: &str) -> bool {
    matches!(
        keys::scope(key),
        Some(KeyScope::Session | KeyScope::Account)
    )
}

/// The account a stored identity names, hashed with its issuer.
fn account_of(identity: &str) -> Option<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Identity {
        origin: String,
        account_id: String,
    }
    let identity: Identity = serde_json::from_str(identity).ok()?;
    Some(hash(&format!(
        "{}\n{}",
        identity.origin, identity.account_id
    )))
}
