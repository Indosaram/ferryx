//! The data of the phone app while the React Native app replaces the Tauri one, and back again.
//!
//! One app owns the data at a time, and the head of the store file says which. While the web app
//! does, its own storage is the truth and the store is a copy of all of it. A change of owner copies
//! everything and then commits with one rename. Nothing is merged. The states, crash points and
//! notices are in the design note of todo 5 (`5-happy/design.md`).

pub mod api;
mod disk;
mod document;
pub mod keys;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::UNIX_EPOCH;

use ferryx_attach_core::{parse_attach_identity, AttachIdentity};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::attach_bridge::{self, BridgeError};
use crate::car_bridge::credentials::{CarStore, DeviceTokenCache};
use crate::mail::keystore::{load_or_create_secret, KeystoreError, MailKeyError, MailPlatform};
use disk::{Head, Key, Owner, Unsealed};
use document::{hold_messages, BlobRef, Change, Document, Ended, Entry};
use keys::{Databases, KeyScope, ATTACH_KEY, NATIVE_PREFIX, PIN_PREFIX, TOKEN_KEY};

const KEY_NAME: &str = "ferryx-upgrade-store-key";
const DIRECTORY: &str = "upgrade-store";
const STORE_FILE: &str = "store";
/// The last store that could not be read, as it was.
const UNREADABLE_FILE: &str = "store.unreadable";
/// The last store the user chose not to go on with.
const REPLACED_FILE: &str = "store.replaced";
const BEFORE_FILE: &str = "page.before";
const SIGNED_OUT_FILE: &str = "signed-out.json";
const PENDING_FILE: &str = "web-pending";
const BLOBS: &str = "blobs";
/// The largest theme background the app takes (`MAX_THEME_BACKGROUND_BYTES`).
const MAX_BLOB: usize = 16 * 1024 * 1024;
/// What the new app may keep, in bytes of UTF-16: WebKit gives a page 5 MiB, and its own caches need
/// some. More could not be handed back.
const PAGE_LIMIT: usize = 9 * 1024 * 1024 / 2;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum StoreError {
    /// The phone is locked or its keystore failed. Nothing is lost; try again later.
    #[error("the phone's key store cannot be used right now")]
    KeyUnavailable,
    /// A newer version of the app wrote the store. It was left as it is.
    #[error("a newer version of Ferryx wrote the saved data")]
    NewerFormat,
    /// The saved data is damaged. It was left as it is.
    #[error("the saved data is damaged")]
    Unreadable,
    /// The caller's app does not own the data, or has older data than the store.
    #[error("the saved data belongs to the other version of Ferryx")]
    NotOwner,
    /// Part of the old data could not be read and has no copy. The user has to decide.
    #[error("part of the earlier data could not be read")]
    Incomplete,
    /// The change would not fit the storage of the previous version.
    #[error("there is no room left for this change")]
    Full,
    #[error("the saved data could not be read or written ({kind})")]
    Storage { kind: String },
    #[error("the request was not valid")]
    InvalidRequest,
}

impl StoreError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::KeyUnavailable => "UPGRADE_KEY_UNAVAILABLE",
            Self::NewerFormat => "UPGRADE_NEWER_FORMAT",
            Self::Unreadable => "UPGRADE_UNREADABLE",
            Self::NotOwner => "UPGRADE_NOT_OWNER",
            Self::Incomplete => "UPGRADE_INCOMPLETE",
            Self::Full => "UPGRADE_FULL",
            Self::Storage { .. } => "UPGRADE_STORAGE",
            Self::InvalidRequest => "UPGRADE_INVALID_REQUEST",
        }
    }
}

impl From<std::io::Error> for StoreError {
    /// Only the kind: the message of an I/O error can carry a path.
    fn from(error: std::io::Error) -> Self {
        Self::Storage {
            kind: format!("{:?}", error.kind()),
        }
    }
}

impl From<MailKeyError> for StoreError {
    fn from(_: MailKeyError) -> Self {
        Self::KeyUnavailable
    }
}

impl From<KeystoreError> for StoreError {
    fn from(_: KeystoreError) -> Self {
        Self::KeyUnavailable
    }
}

/// Whose the data is, read without the key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebState {
    /// `none`, `web`, `native`, or `unknown` when the head of the store is damaged.
    pub owner: &'static str,
    pub id: Option<String>,
    pub edit: u64,
    /// Databases the page still has to take back.
    pub restore_pending: Vec<String>,
    /// The session the page has was ended elsewhere.
    pub ended: bool,
}

impl WebState {
    fn read(directory: &Path) -> Result<Self, StoreError> {
        let (owner, head) = match store_file(directory) {
            Ok(None) => ("none", None),
            Ok(Some((head, _))) => match head.owner {
                Owner::Web => ("web", Some(head)),
                Owner::Native => ("native", Some(head)),
            },
            Err(StoreError::Unreadable) => ("unknown", None),
            Err(error) => return Err(error),
        };
        Ok(Self {
            owner,
            id: head.map(|head| head.id.to_string()),
            edit: head.map_or(0, |head| head.edit),
            restore_pending: head.map_or_else(Vec::new, |head| head.restore_pending.names()),
            ended: false,
        })
    }

    /// For the shell, before it opens the page: notes that the page will run, and reads whose the
    /// data is. It takes no lock and needs no key, so what can stop the store cannot stop this.
    pub fn before_page(platform: &dyn MailPlatform) -> Self {
        let directory = match platform.data_dir() {
            Ok(directory) => directory.join(DIRECTORY),
            Err(error) => {
                eprintln!(
                    "the upgrade store has no directory: {}",
                    StoreError::from(error)
                );
                return Self::unknown();
            }
        };
        if let Err(error) = mark_pending(&directory) {
            eprintln!("the upgrade store could not be marked: {error}");
        }
        Self::read(&directory).unwrap_or_else(|error| {
            eprintln!("the owner of the upgrade store could not be read: {error}");
            Self::unknown()
        })
    }

    fn unknown() -> Self {
        Self {
            owner: "unknown",
            id: None,
            edit: 0,
            restore_pending: Vec::new(),
            ended: false,
        }
    }
}

/// All the page has.
#[derive(Clone, Default)]
pub struct PageCopy {
    /// Of the page's mark; nothing when it has none.
    pub id: Option<Uuid>,
    pub edit: u64,
    pub entries: BTreeMap<String, String>,
    /// Databases that could not be read: nothing is known about them.
    pub unread: Databases,
}

/// What a page takes over from the store.
pub struct Handover {
    pub id: Uuid,
    pub edit: u64,
    pub entries: BTreeMap<String, String>,
}

/// What the new app finds at its start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct Opened {
    /// The data is the new app's. Otherwise it has to take it over first.
    pub ready: bool,
    /// An earlier store could not be read and was set aside.
    pub unreadable: bool,
    /// The web app's own storage may exist. `false` on a new install.
    pub old_storage: bool,
    /// The web app left a copy that can be used, saved at this time (milliseconds since 1970).
    pub copy_saved_at: Option<u64>,
}

/// What a take-over would do.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TakeOverPlan {
    /// Theme backgrounds whose bytes have to be sent first.
    pub wanted_blobs: Vec<String>,
    /// Databases without a copy that could not be read. Going on without them is the user's choice.
    pub missing: Vec<String>,
    /// The data to take may be older than what the phone had last: the user has to choose. The old
    /// storage could not be read, or the store cannot say whose the data is.
    pub may_be_old: bool,
}

/// What the user chose when a take-over could not be completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum TakeOverChoice {
    Nothing,
    /// Go on with the saved copy, although it may be older.
    Copy,
    /// Go on without the databases that could not be read.
    WithoutMissing,
    /// Start empty.
    Fresh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct PinReport {
    /// Machine keys given to the native pin file.
    pub pins: u32,
    /// The pin file could not be used. They are tried again at the next start.
    pub pending: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum AttachKeyState {
    Missing,
    /// Its halves do not belong together, so no machine can admit it.
    Invalid,
    Valid,
}

/// The page's own data before a hand over began to replace it.
#[derive(Serialize, Deserialize)]
struct Before {
    /// The id of the store that was being handed over.
    from: Uuid,
    entries: BTreeMap<String, String>,
}

/// Where the Rust core keeps the key this phone opens tunnels with, and what was obtained with it.
pub struct PhoneKey {
    pub attach_dir: PathBuf,
    pub car: CarStore,
}

impl PhoneKey {
    /// A key that is lost anyway gives way to a new one; the phone has to be paired again.
    fn replace_damaged(&self) -> Result<(), StoreError> {
        attach_bridge::replace_damaged_identity(&self.attach_dir, || self.forget_car_tokens())
            .map_err(|_| StoreError::KeyUnavailable)
    }

    /// Makes the page's key the core's: it is the one paired machines admit. The car's device
    /// tokens go first, because a machine that gave one may admit only the former key.
    fn adopt(&self, key: &AttachIdentity) -> Result<(), StoreError> {
        attach_bridge::adopt_identity(&self.attach_dir, key, || self.forget_car_tokens())
            .map_err(|_| StoreError::KeyUnavailable)
    }

    fn forget_car_tokens(&self) -> Result<(), BridgeError> {
        self.car
            .save_device_tokens(&DeviceTokenCache::default())
            .map_err(|_| BridgeError::StoreFailed)
    }
}

type FindPhoneKey = Box<dyn Fn() -> Result<PhoneKey, StoreError> + Send + Sync>;

pub struct UpgradeStore {
    platform: Box<dyn MailPlatform>,
    phone_key: FindPhoneKey,
    directory: PathBuf,
    /// The keystore key once it was read, and the lock every operation holds.
    key: Mutex<Option<Key>>,
    /// Theme backgrounds on disk that the next commit will name, by key and description.
    staged: Mutex<HashMap<(String, String), BlobRef>>,
}

type Locked<'a> = MutexGuard<'a, Option<Key>>;

impl UpgradeStore {
    pub fn new(
        platform: Box<dyn MailPlatform>,
        phone_key: FindPhoneKey,
    ) -> Result<Self, StoreError> {
        let directory = platform.data_dir()?.join(DIRECTORY);
        Ok(Self {
            platform,
            phone_key,
            directory,
            key: Mutex::new(None),
            staged: Mutex::default(),
        })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.join(name)
    }

    fn blob_path(&self, blob: &BlobRef) -> PathBuf {
        self.path(BLOBS).join(&blob.sha256)
    }

    /// Takes the lock and prepares the directory, out of every backup.
    fn lock(&self) -> Result<Locked<'_>, StoreError> {
        let locked = self.key.lock().unwrap_or_else(PoisonError::into_inner);
        std::fs::create_dir_all(self.path(BLOBS))?;
        self.platform.exclude_from_backup(&self.directory)?;
        Ok(locked)
    }

    fn keystore_key(&self, locked: &mut Locked<'_>) -> Result<Key, StoreError> {
        if let Some(key) = locked.as_ref() {
            return Ok(key.clone());
        }
        let key = match load_or_create_secret(self.platform.as_ref(), KEY_NAME) {
            // It will never open anything again. The store it sealed is then set aside as unreadable.
            Err(MailKeyError::KeyMalformed) => {
                self.platform.delete(KEY_NAME)?;
                load_or_create_secret(self.platform.as_ref(), KEY_NAME)?
            }
            key => key?,
        };
        **locked = Some(key.clone());
        Ok(key)
    }

    fn ended(&self) -> Result<Ended, StoreError> {
        // A damaged list is made whole again from the copy in the store.
        Ok(disk::read(&self.path(SIGNED_OUT_FILE))?
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default())
    }

    fn save_ended(&self, ended: &Ended) -> Result<(), StoreError> {
        if self.ended()? == *ended {
            return Ok(());
        }
        let list = serde_json::to_vec(ended).map_err(|_| StoreError::InvalidRequest)?;
        disk::write(&self.path(SIGNED_OUT_FILE), &list)
    }

    fn file(&self) -> Result<Option<(Head, Vec<u8>)>, StoreError> {
        store_file(&self.directory)
    }

    /// The content of the store. An ended session is never part of it.
    fn open(&self, locked: &mut Locked<'_>, sealed: &[u8]) -> Result<Document, StoreError> {
        let plaintext = self.unseal(locked, STORE_FILE, true, sealed)?;
        let mut document: Document =
            serde_json::from_slice(&plaintext).map_err(|_| StoreError::Unreadable)?;
        document.ended.tokens.extend(self.ended()?.tokens);
        document.drop_ended_session();
        Ok(document)
    }

    fn unseal(
        &self,
        locked: &mut Locked<'_>,
        context: &str,
        has_head: bool,
        sealed: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        let opened = match disk::check_format(sealed) {
            // Before the key: a newer format may keep its key elsewhere.
            Err(error) => Err(error),
            Ok(()) => disk::unseal(&self.keystore_key(locked)?, context, has_head, sealed),
        };
        opened.map_err(|error| match error {
            Unsealed::Newer => StoreError::NewerFormat,
            Unsealed::Unreadable => StoreError::Unreadable,
        })
    }

    /// The commit: the list of ended sessions, then one rename of the store.
    fn save(
        &self,
        locked: &mut Locked<'_>,
        head: Head,
        document: &mut Document,
    ) -> Result<(), StoreError> {
        let key = self.keystore_key(locked)?;
        document.ended.tokens.extend(self.ended()?.tokens);
        document.drop_ended_session();
        self.save_ended(&document.ended)?;
        let plaintext =
            Zeroizing::new(serde_json::to_vec(document).map_err(|_| StoreError::InvalidRequest)?);
        let sealed = disk::seal(&key, STORE_FILE, Some(&head), &plaintext)?;
        disk::write(&self.path(STORE_FILE), &sealed)
    }

    /// Keeps the bytes of the store under another name before something replaces it.
    fn set_aside(&self, name: &str) -> Result<(), StoreError> {
        match disk::read(&self.path(STORE_FILE))? {
            Some(sealed) => disk::write(&self.path(name), &sealed),
            None => Ok(()),
        }
    }

    fn mark_pending(&self) -> Result<(), StoreError> {
        mark_pending(&self.directory)
    }

    /// Whose the data is. Needs no key, so it also answers while the phone is locked.
    pub fn web_state(&self, token: Option<&str>) -> Result<WebState, StoreError> {
        let _locked = self.lock()?;
        let ended = match token {
            Some(token) => self.ended()?.lists(token),
            None => false,
        };
        let state = WebState::read(&self.directory)?;
        Ok(WebState { ended, ..state })
    }

    /// The page signed out of this session or replaced it. Needs no key.
    pub fn end_session(&self, token: &str) -> Result<(), StoreError> {
        let _locked = self.lock()?;
        let mut ended = self.ended()?;
        if ended.add(token) {
            self.save_ended(&ended)?;
        }
        Ok(())
    }

    /// Copies all the page has. Returns the theme backgrounds whose bytes are missing; nothing was
    /// saved then, and the page sends them with [`Self::stage_blob`] and calls again.
    ///
    /// `replace`: the user chose this page's data over the store, which is kept aside.
    pub fn export_web(&self, page: PageCopy, replace: bool) -> Result<Vec<String>, StoreError> {
        let id = page.id.ok_or(StoreError::InvalidRequest)?;
        let mut locked = self.lock()?;
        let file = match self.file() {
            Ok(Some((head, _))) if !replace => {
                if head.owner != Owner::Web || head.id != id || page.edit < head.edit {
                    return Err(StoreError::NotOwner);
                }
                self.file()?
            }
            Ok(None) => None,
            Err(error) if !replace => return Err(error),
            _ => None,
        };
        let stored = match &file {
            None => None,
            Some((head, sealed)) => match self.open(&mut locked, sealed) {
                Ok(document) => Some((*head, document)),
                // The page is the owner and writes it again. Only a newer build can still give back
                // what the page never got.
                Err(StoreError::NewerFormat) if head.restore_pending != Databases::default() => {
                    return Err(StoreError::NewerFormat)
                }
                Err(StoreError::Unreadable | StoreError::NewerFormat) => {
                    self.set_aside(UNREADABLE_FILE)?;
                    None
                }
                Err(error) => return Err(error),
            },
        };
        let (mut document, wanted) = self.copy_of(
            &page,
            stored.as_ref().map(|(head, document)| (head, document)),
        );
        if !wanted.is_empty() {
            return Ok(wanted);
        }
        let pending = stored.as_ref().map(|(head, _)| head.restore_pending);
        let head = Head {
            owner: Owner::Web,
            id,
            edit: page.edit,
            restore_pending: pending.unwrap_or_default(),
        };
        if let Some((_, stored)) = &stored {
            self.end_replaced(stored, &mut document);
        }
        if stored.as_ref() != Some(&(head, document.clone())) {
            if replace {
                self.mark_pending()?;
                self.set_aside(REPLACED_FILE)?;
            }
            self.save(&mut locked, head, &mut document)?;
            self.collect_blobs(&document)?;
        }
        disk::remove(&self.path(BEFORE_FILE))?;
        Ok(Vec::new())
    }

    /// Lists the stored token as ended when the page has another one or none.
    fn end_replaced(&self, stored: &Document, page: &mut Document) {
        if let Some(token) = stored.value(TOKEN_KEY) {
            if page.value(TOKEN_KEY) != Some(token) {
                page.ended.add(token);
            }
        }
    }

    /// The page's data as a document. Databases it could not read, or never got back, come from the
    /// store. Also returns the theme backgrounds without bytes.
    fn copy_of(
        &self,
        page: &PageCopy,
        stored: Option<(&Head, &Document)>,
    ) -> (Document, Vec<String>) {
        let staged = self.staged.lock().unwrap_or_else(PoisonError::into_inner);
        let keep = match stored {
            Some((head, _)) => page.unread.and(head.restore_pending),
            None => page.unread,
        };
        let mut document = Document::default();
        let mut wanted = Vec::new();
        if let Some((_, stored)) = stored {
            document.ended = stored.ended.clone();
            document.rest = stored.rest.clone();
            document.never_read = stored.never_read.both(keep);
            let kept = stored.entries.iter().filter(|(key, _)| keep.holds(key));
            document
                .entries
                .extend(kept.map(|(key, entry)| (key.clone(), entry.clone())));
        } else {
            document.never_read = keep;
        }
        for (key, value) in &page.entries {
            let Some(scope) = keys::scope(key).filter(|_| !keep.holds(key)) else {
                continue;
            };
            let same = stored
                .and_then(|(_, stored)| stored.entries.get(key))
                .filter(|entry| entry.value == *value);
            let entry = match (same, scope) {
                (Some(entry), _) => entry.clone(),
                (None, KeyScope::Blob) => match staged.get(&(key.clone(), value.clone())) {
                    Some(blob) => Entry::new(value.clone(), Some(blob.clone())),
                    None => {
                        wanted.push(key.clone());
                        continue;
                    }
                },
                (None, _) => Entry::new(value.clone(), None),
            };
            document.entries.insert(key.clone(), entry);
        }
        (document, wanted)
    }

    /// Puts the bytes of a theme background on disk for the next commit that names it.
    pub fn stage_blob(&self, key: String, value: String, bytes: &[u8]) -> Result<(), StoreError> {
        let mut locked = self.lock()?;
        let blob = self.write_blob(&mut locked, &key, bytes)?;
        self.staged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((key, value), blob);
        Ok(())
    }

    fn write_blob(
        &self,
        locked: &mut Locked<'_>,
        key: &str,
        bytes: &[u8],
    ) -> Result<BlobRef, StoreError> {
        if keys::scope(key) != Some(KeyScope::Blob) || bytes.is_empty() || bytes.len() > MAX_BLOB {
            return Err(StoreError::InvalidRequest);
        }
        let blob = BlobRef {
            sha256: hex(&Sha256::digest(bytes)),
        };
        let sealed = disk::seal(&self.keystore_key(locked)?, &blob.sha256, None, bytes)?;
        disk::write(&self.blob_path(&blob), &sealed)?;
        Ok(blob)
    }

    /// Starts giving the store's data to the page: saves what the page has, and returns everything it
    /// has to take. The owner stays as it is until [`Self::commit_web`].
    pub fn begin_web(&self, page: PageCopy) -> Result<Handover, StoreError> {
        let mut locked = self.lock()?;
        let (head, sealed) = self.file()?.ok_or(StoreError::InvalidRequest)?;
        let document = self.open(&mut locked, &sealed)?;
        // What an interrupted hand over of the same store saved is from before it touched the page.
        if self.before(&mut locked, head.id)?.is_none() {
            let before = Before {
                from: head.id,
                entries: page.entries,
            };
            let plaintext = Zeroizing::new(
                serde_json::to_vec(&before).map_err(|_| StoreError::InvalidRequest)?,
            );
            let sealed = disk::seal(
                &self.keystore_key(&mut locked)?,
                BEFORE_FILE,
                None,
                &plaintext,
            )?;
            disk::write(&self.path(BEFORE_FILE), &sealed)?;
        }
        Ok(Handover {
            id: Uuid::new_v4(),
            edit: head.edit,
            entries: {
                let mut entries = values(&document);
                entries.retain(|key, _| !key.starts_with(NATIVE_PREFIX));
                entries
            },
        })
    }

    fn before(&self, locked: &mut Locked<'_>, from: Uuid) -> Result<Option<Before>, StoreError> {
        let Some(sealed) = disk::read(&self.path(BEFORE_FILE))? else {
            return Ok(None);
        };
        let before = match self.unseal(locked, BEFORE_FILE, false, &sealed) {
            Ok(plaintext) => serde_json::from_slice::<Before>(&plaintext).ok(),
            Err(StoreError::KeyUnavailable) => return Err(StoreError::KeyUnavailable),
            Err(_) => None,
        };
        Ok(before.filter(|before| before.from == from))
    }

    /// The page has everything except `not_written`: the data is the web app's from now on.
    pub fn commit_web(&self, id: Uuid, not_written: Databases) -> Result<(), StoreError> {
        let mut locked = self.lock()?;
        let (head, sealed) = self.file()?.ok_or(StoreError::InvalidRequest)?;
        let mut document = self.open(&mut locked, &sealed)?;
        self.mark_pending()?;
        let head = Head {
            owner: Owner::Web,
            id,
            restore_pending: not_written,
            ..head
        };
        self.save(&mut locked, head, &mut document)?;
        disk::remove(&self.path(BEFORE_FILE))
    }

    /// The values the page still has to take back, for a later try.
    pub fn restore_entries(&self) -> Result<BTreeMap<String, String>, StoreError> {
        let mut locked = self.lock()?;
        let Some((head, sealed)) = self.file()? else {
            return Ok(BTreeMap::new());
        };
        let mut entries = values(&self.open(&mut locked, &sealed)?);
        entries.retain(|key, _| head.restore_pending.holds(key));
        Ok(entries)
    }

    pub fn restored(&self, databases: Databases) -> Result<(), StoreError> {
        let mut locked = self.lock()?;
        let (head, sealed) = self.file()?.ok_or(StoreError::InvalidRequest)?;
        let mut document = self.open(&mut locked, &sealed)?;
        let head = Head {
            restore_pending: head.restore_pending.without(databases),
            ..head
        };
        self.save(&mut locked, head, &mut document)
    }

    /// The older data the page can start with instead of the store's: what it had before a hand over
    /// that did not finish, or what the caller still has. Messages that wait are made unsent.
    pub fn older_data(
        &self,
        mut page: BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, StoreError> {
        let mut locked = self.lock()?;
        let from = match self.file() {
            Ok(Some((head, _))) => Some(head.id),
            Ok(None) | Err(StoreError::Unreadable) => None,
            Err(error) => return Err(error),
        };
        if let Some(from) = from {
            if let Some(before) = self.before(&mut locked, from)? {
                page = before.entries;
            }
        }
        page.retain(|key, _| keys::scope(key).is_some());
        let ended = self.ended()?;
        if page.get(TOKEN_KEY).is_some_and(|token| ended.lists(token)) {
            page.retain(|key, _| {
                !matches!(
                    keys::scope(key),
                    Some(KeyScope::Session | KeyScope::Account)
                )
            });
        }
        hold_messages(&mut page);
        Ok(page)
    }

    /// The bytes of a theme background; nothing when there is none or its file is damaged.
    pub fn blob(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let mut locked = self.lock()?;
        let Some((_, sealed)) = self.file()? else {
            return Ok(None);
        };
        let document = self.open(&mut locked, &sealed)?;
        let Some(blob) = document
            .entries
            .get(key)
            .and_then(|entry| entry.blob.as_ref())
        else {
            return Ok(None);
        };
        let Some(sealed) = disk::read(&self.blob_path(blob))? else {
            return Ok(None);
        };
        match self.unseal(&mut locked, &blob.sha256, false, &sealed) {
            Ok(bytes) => Ok(Some(bytes.to_vec())),
            Err(StoreError::Unreadable) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Removes the background files the store does not name, also those of an interrupted write.
    fn collect_blobs(&self, document: &Document) -> Result<(), StoreError> {
        self.staged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        let named: BTreeSet<&str> = document
            .entries
            .values()
            .filter_map(|entry| Some(entry.blob.as_ref()?.sha256.as_str()))
            .collect();
        for entry in std::fs::read_dir(self.path(BLOBS))? {
            let entry = entry?;
            let kept = entry
                .file_name()
                .to_str()
                .is_some_and(|name| named.contains(name));
            if !kept {
                disk::remove(&entry.path())?;
            }
        }
        Ok(())
    }

    /// The page goes to the background with all of this state copied, or comes back.
    pub fn settle_web(&self, settled: bool, id: Uuid, edit: u64) -> Result<(), StoreError> {
        let _locked = self.lock()?;
        let whole = self.file().ok().flatten().is_some_and(|(head, _)| {
            head.owner == Owner::Web && head.id == id && head.edit == edit
        });
        if settled && whole {
            disk::remove(&self.path(PENDING_FILE))
        } else {
            self.mark_pending()
        }
    }

    /// The start of the new app. Its own store that cannot be read is set aside, and an empty one
    /// takes its place: the web app's storage is older than what was lost. When not even the owner can
    /// be read, the web app's storage may be older, and taking it is the user's choice.
    pub fn open_native(&self) -> Result<Opened, StoreError> {
        let mut locked = self.lock()?;
        let opened = |ready, unreadable, copy_saved_at| Opened {
            ready,
            unreadable,
            old_storage: old_web_storage(&self.directory, WEB_STORAGE),
            copy_saved_at,
        };
        match self.file() {
            Ok(None) => Ok(opened(false, false, None)),
            Ok(Some((head, sealed))) => match (self.open(&mut locked, &sealed), head.owner) {
                (Ok(document), Owner::Native) => {
                    self.repair_phone_key(document.value(ATTACH_KEY).and_then(parse_attach_key));
                    Ok(opened(true, false, None))
                }
                (Ok(_), Owner::Web) => Ok(opened(false, false, Some(self.saved_at()?))),
                // The page is the owner, and it is in its own storage.
                (Err(StoreError::Unreadable | StoreError::NewerFormat), Owner::Web) => {
                    Ok(opened(false, false, None))
                }
                (Err(StoreError::Unreadable), Owner::Native) => {
                    self.start_empty(&mut locked, UNREADABLE_FILE, head.edit)?;
                    self.repair_phone_key(None);
                    Ok(opened(true, true, None))
                }
                (Err(error), _) => Err(error),
            },
            Err(StoreError::Unreadable) => Ok(opened(false, true, None)),
            Err(error) => Err(error),
        }
    }

    /// The core's key can be damaged at any time. This runs at the start, when no tunnel is open. What
    /// cannot be repaired now is tried again at the next start, and never holds this one up.
    fn repair_phone_key(&self, stored: Option<AttachIdentity>) {
        let repaired = (self.phone_key)().and_then(|phone| match &stored {
            Some(key) => phone.adopt(key),
            None => phone.replace_damaged(),
        });
        if let Err(error) = repaired {
            eprintln!("the key of this phone could not be checked: {error}");
        }
    }

    fn saved_at(&self) -> Result<u64, StoreError> {
        let modified = std::fs::metadata(self.path(STORE_FILE))?.modified()?;
        let since = modified.duration_since(UNIX_EPOCH).unwrap_or_default();
        Ok(since.as_millis().try_into().unwrap_or(u64::MAX))
    }

    fn start_empty(
        &self,
        locked: &mut Locked<'_>,
        aside: &str,
        edit: u64,
    ) -> Result<(), StoreError> {
        self.set_aside(aside)?;
        let mut document = Document::default();
        self.save(locked, native_head(edit), &mut document)?;
        self.collect_blobs(&document)
    }

    /// What taking over from the web app would bring. `page` is what the hidden page read from the
    /// old storage, or nothing when it could not.
    pub fn plan_take_over(&self, page: Option<&PageCopy>) -> Result<TakeOverPlan, StoreError> {
        let mut locked = self.lock()?;
        Ok(self.take_over_from(&mut locked, page)?.0)
    }

    /// Chooses between the page and the store, whole. The page wins unless it was emptied or went
    /// back: then its mark is missing or older.
    fn take_over_from(
        &self,
        locked: &mut Locked<'_>,
        page: Option<&PageCopy>,
    ) -> Result<(TakeOverPlan, Document, u64), StoreError> {
        let mut owner_unknown = false;
        let mut never_read = Databases::default();
        let is_current =
            |page: &PageCopy, head: &Head| page.id == Some(head.id) && page.edit >= head.edit;
        let stored = match self.file() {
            Ok(Some((head, _))) if head.owner == Owner::Native => return Err(StoreError::NotOwner),
            Ok(Some((head, sealed))) => match self.open(locked, &sealed) {
                Ok(document) => Some((head, document)),
                Err(StoreError::Unreadable) => None,
                // The copy of a newer build is not needed when the page has all of it.
                Err(StoreError::NewerFormat)
                    if page.is_some_and(|page| is_current(page, &head)) =>
                {
                    never_read = head.restore_pending;
                    None
                }
                Err(error) => return Err(error),
            },
            Ok(None) => None,
            Err(StoreError::Unreadable) => {
                owner_unknown = true;
                None
            }
            Err(error) => return Err(error),
        };
        let edit = stored.as_ref().map_or(0, |(head, _)| head.edit);
        let mut plan = TakeOverPlan {
            wanted_blobs: Vec::new(),
            missing: Vec::new(),
            may_be_old: owner_unknown,
        };
        let current = page.filter(|page| match &stored {
            Some((head, _)) => is_current(page, head),
            None => true,
        });
        let document = match (current, stored) {
            (Some(page), stored) => {
                let (mut document, wanted) = self.copy_of(
                    page,
                    stored.as_ref().map(|(head, document)| (head, document)),
                );
                if let Some((_, stored)) = &stored {
                    self.end_replaced(stored, &mut document);
                }
                document.never_read = document.never_read.and(never_read);
                plan.wanted_blobs = wanted;
                plan.missing = document.never_read.names();
                document
            }
            (None, Some((_, document))) => {
                plan.may_be_old = page.is_none() && disk::exists(&self.path(PENDING_FILE))?;
                plan.missing = document.never_read.names();
                document
            }
            (None, None) => return Err(StoreError::Incomplete),
        };
        Ok((
            plan,
            document,
            edit.max(current.map_or(0, |page| page.edit)),
        ))
    }

    /// Takes everything over: the data is the new app's from now on, and the old storage is never
    /// read again.
    pub fn take_over(
        &self,
        page: Option<&PageCopy>,
        choice: TakeOverChoice,
    ) -> Result<(), StoreError> {
        let mut locked = self.lock()?;
        if choice == TakeOverChoice::Fresh {
            // Its own data is given up only when a newer version wrote it, which this one cannot read.
            let readable =
                |sealed: &[u8]| !matches!(disk::check_format(sealed), Err(Unsealed::Newer));
            if matches!(self.file(), Ok(Some((head, sealed)))
                if head.owner == Owner::Native && readable(&sealed))
            {
                return Err(StoreError::NotOwner);
            }
            self.start_empty(&mut locked, REPLACED_FILE, 0)?;
            self.repair_phone_key(None);
            return disk::remove(&self.path(PENDING_FILE));
        }
        let page = page.filter(|_| choice != TakeOverChoice::Copy);
        let (plan, mut document, edit) = self.take_over_from(&mut locked, page)?;
        let accepted = choice != TakeOverChoice::Nothing;
        if !plan.wanted_blobs.is_empty()
            || !accepted && (plan.may_be_old || !plan.missing.is_empty())
        {
            return Err(StoreError::Incomplete);
        }
        if plan.may_be_old {
            let mut entries = values(&document);
            hold_messages(&mut entries);
            document.entries.retain(|key, _| entries.contains_key(key));
            for (key, value) in entries {
                if document.value(&key) != Some(&value) {
                    document.entries.insert(key, Entry::new(value, None));
                }
            }
        }
        // Before anything is committed: a take-over without the key would leave computers that refuse
        // this phone, and nothing would try again.
        if let Some(page) = document.value(ATTACH_KEY).and_then(parse_attach_key) {
            (self.phone_key)()?.adopt(&page)?;
        } else {
            self.repair_phone_key(None);
        }
        let replaces_unread = match self.file() {
            Ok(file) => file.is_some_and(|(_, sealed)| disk::check_format(&sealed).is_err()),
            Err(error) => error == StoreError::Unreadable,
        };
        if replaces_unread {
            self.set_aside(UNREADABLE_FILE)?;
        }
        document.pins_pending = true;
        document.never_read = Databases::default();
        self.save(&mut locked, native_head(edit), &mut document)?;
        self.collect_blobs(&document)?;
        disk::remove(&self.path(PENDING_FILE))?;
        disk::remove(&self.path(BEFORE_FILE))
    }

    fn native(&self, locked: &mut Locked<'_>) -> Result<(Head, Document), StoreError> {
        match self.file()? {
            Some((head, sealed)) if head.owner == Owner::Native => {
                Ok((head, self.open(locked, &sealed)?))
            }
            _ => Err(StoreError::NotOwner),
        }
    }

    /// Gives the machine keys of the web app to the native pin file. They never hold up a start.
    pub fn add_pins(&self, attach_dir: &Path) -> Result<PinReport, StoreError> {
        let mut locked = self.lock()?;
        let (head, mut document) = self.native(&mut locked)?;
        let mut report = PinReport {
            pins: 0,
            pending: false,
        };
        if !document.pins_pending {
            return Ok(report);
        }
        for (key, entry) in &document.entries {
            let Some(machine) = key.strip_prefix(PIN_PREFIX) else {
                continue;
            };
            let Some(pin) = parse_pin(&entry.value) else {
                continue;
            };
            match attach_bridge::record_pin(
                attach_dir,
                machine,
                &pin.enrollment_epoch,
                &pin.attach_public_key,
            ) {
                Ok(()) => report.pins += 1,
                // The native app proved another key itself: its pin stays, and stays strict.
                Err(BridgeError::MachineKeyChanged) => {}
                // The pin file is damaged or cannot be written. It is not replaced, which would
                // trust any key again; connections go on refusing until it can be read.
                Err(_) => {
                    report.pending = true;
                    return Ok(report);
                }
            }
        }
        document.pins_pending = false;
        self.save(&mut locked, head, &mut document)?;
        Ok(report)
    }

    /// Changes the user just made in the new app, all or none.
    pub fn record(&self, changes: Vec<Change>) -> Result<(), StoreError> {
        self.change(|_, document| {
            document.change(changes);
            Ok(())
        })
    }

    /// Stores a theme background of the new app: the bytes first, then the entry that names them.
    pub fn put_blob(&self, key: String, value: String, bytes: &[u8]) -> Result<(), StoreError> {
        self.change(|locked, document| {
            let blob = self.write_blob(locked, &key, bytes)?;
            document.entries.insert(key, Entry::new(value, Some(blob)));
            Ok(())
        })
    }

    fn change(
        &self,
        edit: impl FnOnce(&mut Locked<'_>, &mut Document) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        let mut locked = self.lock()?;
        let (head, mut document) = self.native(&mut locked)?;
        let stored = document.clone();
        edit(&mut locked, &mut document)?;
        if document == stored {
            return Ok(());
        }
        let size = document.page_size();
        if size > PAGE_LIMIT && size > stored.page_size() {
            return Err(StoreError::Full);
        }
        let head = Head {
            edit: head.edit + 1,
            ..head
        };
        self.save(&mut locked, head, &mut document)?;
        self.collect_blobs(&document)
    }

    /// Every value the store holds.
    pub fn entries(&self) -> Result<BTreeMap<String, String>, StoreError> {
        let mut locked = self.lock()?;
        match self.file()? {
            Some((_, sealed)) => Ok(values(&self.open(&mut locked, &sealed)?)),
            None => Ok(BTreeMap::new()),
        }
    }

    pub fn attach_key_state(&self) -> Result<AttachKeyState, StoreError> {
        Ok(match self.entries()?.get(ATTACH_KEY) {
            None => AttachKeyState::Missing,
            Some(pair) if parse_attach_key(pair).is_none() => AttachKeyState::Invalid,
            Some(_) => AttachKeyState::Valid,
        })
    }

    /// The key pair paired machines admit. The native attach identity is another key.
    pub fn attach_identity(&self) -> Result<Option<AttachIdentity>, StoreError> {
        Ok(self
            .entries()?
            .get(ATTACH_KEY)
            .and_then(|pair| parse_attach_key(pair)))
    }
}

/// The store file with its head. `Err(Unreadable)` when the head is damaged.
fn store_file(directory: &Path) -> Result<Option<(Head, Vec<u8>)>, StoreError> {
    let Some(sealed) = disk::read(&directory.join(STORE_FILE))? else {
        return Ok(None);
    };
    let head = Head::read(&sealed).ok_or(StoreError::Unreadable)?;
    Ok(Some((head, sealed)))
}

/// The store may be behind the page from now on.
fn mark_pending(directory: &Path) -> Result<(), StoreError> {
    let path = directory.join(PENDING_FILE);
    if disk::exists(&path)? {
        return Ok(());
    }
    std::fs::create_dir_all(directory)?;
    disk::write(&path, b"")
}

/// The directory the system keeps a web view's storage in, beside one that holds the store.
const WEB_STORAGE: Option<&str> = if cfg!(target_os = "android") {
    Some("app_webview")
} else if cfg!(target_os = "ios") {
    Some("WebKit")
} else {
    None
};

/// `false` only when it is sure that no web app ran here.
fn old_web_storage(directory: &Path, name: Option<&str>) -> bool {
    name.is_none_or(|name| {
        directory
            .ancestors()
            .skip(1)
            .take(3)
            .any(|parent| parent.join(name).is_dir())
    })
}

fn native_head(edit: u64) -> Head {
    Head {
        owner: Owner::Native,
        id: Uuid::new_v4(),
        edit: edit + 1,
        restore_pending: Databases::default(),
    }
}

fn values(document: &Document) -> BTreeMap<String, String> {
    document
        .entries
        .iter()
        .map(|(key, entry)| (key.clone(), entry.value.clone()))
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A pin as the page stores it.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PagePin {
    enrollment_epoch: String,
    attach_public_key: String,
}

fn parse_pin(value: &str) -> Option<PagePin> {
    serde_json::from_str(value).ok()
}

/// Reads the page's `{ publicKey, privateKey }` and checks that the halves belong together.
fn parse_attach_key(value: &str) -> Option<AttachIdentity> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PageKey {
        public_key: String,
        private_key: String,
    }
    let page: PageKey = serde_json::from_str(value).ok()?;
    let identity = AttachIdentity {
        public_key: page.public_key,
        private_key: page.private_key,
    };
    let bytes = Zeroizing::new(ferryx_attach_core::serialize_attach_identity(&identity).ok()?);
    parse_attach_identity(&bytes).ok()
}
