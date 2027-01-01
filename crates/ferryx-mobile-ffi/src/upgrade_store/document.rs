//! What the store file holds, and which side wins when a device has two versions of a value.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::keys::{self, KeyScope, ATTACH_KEY, IDENTITY_KEY, TOKEN_KEY};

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
    /// Starts in a row at which the old web storage was needed and could not be read.
    #[serde(default)]
    pub web_failures: u32,
    /// The generation at the first of them, until that storage is read. What the new app wrote later
    /// is newer than it.
    #[serde(default)]
    pub waiting_since: Option<u64>,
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

/// What the page did to its session since the store last took one from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageSession {
    SignedIn,
    SignedOut,
}

impl PageSession {
    /// Reads the mark `upgradeSnapshot.ts` keeps in localStorage.
    pub fn from_mark(mark: &str) -> Option<Self> {
        match mark {
            "signedIn" => Some(Self::SignedIn),
            "signedOut" => Some(Self::SignedOut),
            _ => None,
        }
    }
}

/// What the page knows when it sends values.
#[derive(Clone, Default)]
pub struct Page {
    /// The state of the store its storage had taken.
    pub cursor: Option<String>,
    pub session: Option<PageSession>,
    /// The token it held before the change, while it still knows it.
    pub held: Option<String>,
}

/// A change in a running page.
#[derive(Clone)]
pub struct PageChange {
    pub key: String,
    pub value: Option<String>,
    /// The value the page had before, when it knows it.
    pub base: Option<String>,
}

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
            web_failures: 0,
            waiting_since: None,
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

    /// The new app wrote this record after the page last took something from the store.
    fn is_unseen(&self, key: &str, seen: u64) -> bool {
        self.records
            .get(key)
            .is_some_and(|record| record.writer == Writer::Native && record.generation > seen)
    }

    /// The page may not change this key: the new app did, and the page has not taken that.
    pub fn hides_from(&self, page: &Page, key: &str) -> bool {
        self.is_unseen(key, self.cursor_generation(page.cursor.as_deref()))
    }

    /// Applies changes of a running page, which may have started without taking what the new app
    /// changed: those records win, and only a sign-in counts against them. `true` when the store or
    /// its list of ended sessions changed.
    pub fn record_page(&mut self, page: &Page, changes: Vec<PageChange>) -> bool {
        let seen = self.cursor_generation(page.cursor.as_deref());
        let mut accepted = Vec::new();
        let mut ended = false;
        let mut signs_in = false;
        let mut foreign_sign_out = false;
        for PageChange { key, value, base } in &changes {
            if key != TOKEN_KEY {
                continue;
            }
            match value {
                Some(token) => signs_in = !self.signed_out.lists(token),
                None => {
                    ended = base.as_deref().is_some_and(|held| self.end_token(held));
                    foreign_sign_out = !self.is_session_of(base.as_deref(), seen);
                }
            }
        }
        for PageChange { key, value, base } in changes {
            let Some(scope) = keys::scope(&key) else {
                continue;
            };
            let knows = base.is_some() && base.as_deref() == self.value(&key);
            let accept = match scope {
                KeyScope::Session | KeyScope::Account if signs_in => true,
                KeyScope::Session | KeyScope::Account if foreign_sign_out => false,
                // Machines admit the stored one. A page makes another only when it lost that.
                KeyScope::AttachKey => {
                    !self.has_attach_key() || self.records[&key].generation <= seen
                }
                _ => knows || !self.is_unseen(&key, seen),
            };
            if accept {
                accepted.push((key, value));
            }
        }
        if signs_in {
            self.leave_unseen_session(seen, &mut accepted);
        }
        self.record(Writer::Web, accepted) || ended
    }

    /// A sign-in on a page that had not seen the session of the new app replaces all of it.
    fn leave_unseen_session(&self, seen: u64, changes: &mut Vec<Change>) {
        for key in self.account_keys() {
            if self.is_unseen(&key, seen) && !changes.iter().any(|(changed, _)| *changed == key) {
                changes.push((key, None));
            }
        }
    }

    /// Lists one token as signed out, whatever session is stored now. `false` when it was.
    fn end_token(&mut self, token: &str) -> bool {
        if self.signed_out.lists(token) {
            return false;
        }
        self.signed_out.add(SignOut {
            // Its account is not known here. Only the token counts.
            account: hash(token),
            generation: self.generation,
            tokens: BTreeSet::from([hash(token)]),
        });
        true
    }

    /// The page signed out of the stored session: of the token it held, or, when it does not know
    /// that any more, of one the new app did not put there unseen.
    fn is_session_of(&self, held: Option<&str>, seen: u64) -> bool {
        match (held, self.records.get(TOKEN_KEY)) {
            (_, None) => true,
            (Some(held), Some(record)) => {
                record.value.as_deref().is_none_or(|token| token == held)
                    || !self.is_unseen(TOKEN_KEY, seen) && record.history.contains(&hash(held))
            }
            (None, Some(_)) => !self.is_unseen(TOKEN_KEY, seen),
        }
    }

    fn has_attach_key(&self) -> bool {
        self.value(ATTACH_KEY)
            .is_some_and(|pair| super::parse_attach_key(pair).is_some())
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
    pub fn merge_web(&mut self, mut local: BTreeMap<String, String>, page: &Page) -> (Merge, bool) {
        local.retain(|key, _| keys::scope(key).is_some());
        let seen = self.cursor_generation(page.cursor.as_deref());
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
        // The page's own sign-in or sign-out, which no cursor can date.
        let ended = match page.held.as_deref() {
            Some(held) if page.session == Some(PageSession::SignedOut) => self.end_token(held),
            _ => false,
        };
        let unseen_since = self.waiting_since.unwrap_or(u64::MAX);
        let newer_in_new_app = self.is_unseen(TOKEN_KEY, unseen_since.max(seen));
        let page_session = match (page.session, local.get(TOKEN_KEY)) {
            // A token the store had is no new sign-in: the page may not know that it got here.
            (Some(PageSession::SignedIn), Some(token)) => {
                let token = hash(token);
                !newer_in_new_app
                    && self
                        .records
                        .get(TOKEN_KEY)
                        .is_none_or(|record| !record.history.contains(&token))
            }
            (Some(PageSession::SignedOut), None) => self.is_session_of(page.held.as_deref(), seen),
            _ => false,
        };
        let answered: BTreeSet<String> = merge.apply.iter().map(|(key, _)| key.clone()).collect();

        let read = self.waiting_since.take().is_some();
        // What belongs to a session follows its token.
        let token_side = if page_session {
            Side::Local
        } else {
            self.newer(TOKEN_KEY, local.get(TOKEN_KEY).map(String::as_str), seen)
        };
        let mut session = Vec::new();
        let mut take_local = Vec::new();
        let mut take_stored = Vec::new();
        let all: BTreeSet<String> = local.keys().chain(self.records.keys()).cloned().collect();
        for key in all.into_iter().filter(|key| !answered.contains(key)) {
            let side = self.newer(&key, local.get(&key).map(String::as_str), seen);
            if matches!(side, Side::Same) {
                continue;
            }
            if of_account(&key) && !matches!(token_side, Side::Same) {
                if matches!(token_side, Side::Local) {
                    take_local.push(key);
                } else {
                    take_stored.push(key);
                }
                continue;
            }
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

        let mut refused = false;
        for key in take_stored {
            refused |= self.remember(&key, local.get(&key));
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
        let changed = self.record(Writer::Web, changes) || ended || read || refused;
        (merge, changed)
    }

    /// Counts a value that lost against the stored one among its former values. Without this it would
    /// look new when the page brings it again. `false` when it was known.
    fn remember(&mut self, key: &str, lost: Option<&String>) -> bool {
        let (Some(lost), Some(record)) = (lost, self.records.get_mut(key)) else {
            return false;
        };
        let lost = hash(lost);
        let new = !record.history.contains(&lost);
        if new {
            record.history.insert(0, lost);
            record.history.truncate(HISTORY);
        }
        new
    }

    fn newer(&self, key: &str, local: Option<&str>, seen: u64) -> Side {
        let Some(record) = self.records.get(key) else {
            return match local {
                Some(_) => Side::Local,
                None => Side::Same,
            };
        };
        if record.value.as_deref() == local {
            return Side::Same;
        }
        // A missing value is a removal only when this storage had the value: localStorage can be
        // emptied, and the cursor does not say what IndexedDB kept.
        if local.is_none() && (keys::in_indexed_db(key) || record.generation > seen) {
            return Side::Stored;
        }
        // Machines admit the stored one. A page makes another only when it lost that.
        if key == ATTACH_KEY && self.has_attach_key() {
            return Side::Stored;
        }
        if record.generation <= seen {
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
