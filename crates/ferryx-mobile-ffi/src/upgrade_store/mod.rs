//! What keeps a user signed in when one app replaces the other: an encrypted, versioned store in the
//! app container that both apps write.
//!
//! The web app keeps living on its own localStorage and copies every change here; at launch it first
//! takes what the other app changed since ([`UpgradeStore::sync_web`]). The React Native app has no
//! other storage for these values ([`UpgradeStore::entries`], [`UpgradeStore::record`]).
//!
//! - [`keys`]: which keys take part.
//! - [`document`]: records, generations, sign-outs and who wins.
//! - [`disk`]: sealing and atomic writes.
//! - [`api`]: the functions both apps call.
//!
//! The rename of the store file commits a change. A sign-out is durable one step earlier, in
//! `signed-out.json`: it holds only hashes, needs no key, and outlives a damaged store, so no copy of
//! an old token can bring the account back.

pub mod api;
mod disk;
mod document;
pub mod keys;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use ferryx_attach_core::{parse_attach_identity, AttachIdentity};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::attach_bridge::{self, BridgeError};
use crate::mail::keystore::{load_or_create_secret, KeystoreError, MailKeyError, MailPlatform};
use disk::{Key, Unsealed};
use document::{BlobRef, Change, Document, Merge, Page, PageChange, SignOuts, Writer};
use keys::{KeyScope, ATTACH_KEY, PIN_PREFIX, TOKEN_KEY};

const KEY_NAME: &str = "ferryx-upgrade-store-key";
const DIRECTORY: &str = "upgrade-store";
const STORE_FILE: &str = "store";
const UNREADABLE_FILE: &str = "store.unreadable";
const SIGNED_OUT_FILE: &str = "signed-out.json";
const PENDING_FILE: &str = "web-pending";
const BLOBS: &str = "blobs";
/// How many starts try to read the old web storage before the new app goes on without it.
const WEB_ATTEMPTS: u32 = 5;
/// The largest theme background the app takes (`MAX_THEME_BACKGROUND_BYTES`).
const MAX_BLOB: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum StoreError {
    /// The phone is locked or its keystore failed. Nothing is lost; try again later.
    #[error("the phone's key store cannot be used right now")]
    KeyUnavailable,
    /// A newer version of the app wrote the store. It was left as it is.
    #[error("a newer version of Ferryx wrote the saved data")]
    NewerFormat,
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

/// What the new app finds at its start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct Opened {
    /// The web app left data this store does not have.
    pub needs_web_export: bool,
    /// An earlier store could not be read and was set aside.
    pub unreadable: bool,
}

/// What the new app took over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct ImportReport {
    /// An earlier launch had finished the import.
    pub already_imported: bool,
    pub signed_in: bool,
    pub attach_key: AttachKeyState,
    /// Machine key pins given to the native pin file.
    pub pins: u32,
    /// The native pin file could not be used. Its pins are tried again at the next start.
    pub pins_pending: bool,
    /// The old web storage could not be read, and is tried again at the next start. Until then a
    /// stored session can be one the web app has ended.
    pub web_waiting: bool,
    /// It could not be read at [`WEB_ATTEMPTS`] starts in a row, and is not tried again.
    pub web_given_up: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum AttachKeyState {
    Missing,
    /// Its halves do not belong together, so no machine can admit it.
    Invalid,
    Valid,
}

pub struct UpgradeStore {
    platform: Box<dyn MailPlatform>,
    directory: PathBuf,
    /// The keystore key once it was read, and the lock every operation holds.
    key: Mutex<Option<Key>>,
}

type Locked<'a> = MutexGuard<'a, Option<Key>>;

impl UpgradeStore {
    pub fn new(platform: Box<dyn MailPlatform>) -> Result<Self, StoreError> {
        let directory = platform.data_dir()?.join(DIRECTORY);
        Ok(Self {
            platform,
            directory,
            key: Mutex::new(None),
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

    fn signed_out(&self) -> Result<SignOuts, StoreError> {
        // A damaged list is made whole again from the copy in the store.
        Ok(disk::read(&self.path(SIGNED_OUT_FILE))?
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default())
    }

    /// The current content, or an empty document when there is no store or it cannot be read. In
    /// that second case the file is set aside first.
    fn load(&self, locked: &mut Locked<'_>) -> Result<Document, StoreError> {
        let mut document = match disk::read(&self.path(STORE_FILE))? {
            None => Document::new(),
            Some(sealed) => match self.unseal(locked, &sealed)? {
                Some(document) => document,
                None => {
                    disk::rename(&self.path(STORE_FILE), &self.path(UNREADABLE_FILE))?;
                    Document::new()
                }
            },
        };
        document.signed_out.merge(self.signed_out()?);
        if document.finish_sign_out() {
            self.save(locked, &document)?;
        }
        Ok(document)
    }

    fn unseal(
        &self,
        locked: &mut Locked<'_>,
        sealed: &[u8],
    ) -> Result<Option<Document>, StoreError> {
        // Before the key: a newer format may keep its key elsewhere.
        let plaintext = match disk::check_format(sealed) {
            Ok(()) => disk::unseal(&self.keystore_key(locked)?, STORE_FILE, sealed),
            Err(error) => Err(error),
        };
        match plaintext {
            Ok(plaintext) => Ok(serde_json::from_slice(&plaintext).ok()),
            Err(Unsealed::Newer) => Err(StoreError::NewerFormat),
            Err(Unsealed::Unreadable) => Ok(None),
        }
    }

    fn save(&self, locked: &mut Locked<'_>, document: &Document) -> Result<(), StoreError> {
        let key = self.keystore_key(locked)?;
        if self.signed_out()? != document.signed_out {
            let list =
                serde_json::to_vec(&document.signed_out).map_err(|_| StoreError::InvalidRequest)?;
            disk::write(&self.path(SIGNED_OUT_FILE), &list)?;
        }
        let plaintext =
            Zeroizing::new(serde_json::to_vec(document).map_err(|_| StoreError::InvalidRequest)?);
        disk::write(
            &self.path(STORE_FILE),
            &disk::seal(&key, STORE_FILE, &plaintext)?,
        )
    }

    fn mark_pending(&self) -> Result<(), StoreError> {
        let path = self.path(PENDING_FILE);
        if disk::exists(&path)? {
            return Ok(());
        }
        disk::write(&path, b"")
    }

    /// The launch of the web app: takes the newer side of every key and returns what the page has to
    /// change in its own storage, with the cursor to keep once it has. The new app calls it too, with
    /// what the hidden page of the old origin read, as if the web app had started once more.
    pub fn sync_web(
        &self,
        local: BTreeMap<String, String>,
        page: &Page,
    ) -> Result<(Merge, String), StoreError> {
        let mut locked = self.lock()?;
        // First of all: from here on the page may have changes that do not get here.
        self.mark_pending()?;
        let mut document = self.load(&mut locked)?;
        let (merge, changed) = document.merge_web(local, page);
        // A cursor names a store, so there has to be one even when nothing was exported.
        if changed || !disk::exists(&self.path(STORE_FILE))? {
            self.save(&mut locked, &document)?;
        }
        Ok((merge, document.cursor()))
    }

    /// Changes of the running web app. Returns the new cursor.
    ///
    /// The page says which state of the store it knows. It can run without having taken what the new
    /// app changed, and then must not overwrite that: see [`Document::record_page`].
    pub fn record_web(&self, page: &Page, changes: Vec<PageChange>) -> Result<String, StoreError> {
        let mut locked = self.lock()?;
        self.mark_pending()?;
        let mut document = self.load(&mut locked)?;
        let removes_blob = changes
            .iter()
            .any(|change| keys::scope(&change.key) == Some(KeyScope::Blob));
        if document.record_page(page, changes) {
            self.save(&mut locked, &document)?;
        }
        if removes_blob {
            self.collect_blobs(&document)?;
        }
        Ok(document.cursor())
    }

    /// A theme background of the web app. See [`Self::put_blob`].
    pub fn put_web_blob(
        &self,
        page: &Page,
        key: String,
        value: String,
        bytes: &[u8],
    ) -> Result<String, StoreError> {
        self.write_blob(Writer::Web, Some(page), key, value, bytes)
    }

    /// Changes the user just made. Returns the new cursor.
    pub fn record(&self, writer: Writer, changes: Vec<Change>) -> Result<String, StoreError> {
        let mut locked = self.lock()?;
        let mut document = self.load(&mut locked)?;
        let removes_blob = changes
            .iter()
            .any(|(key, _)| keys::scope(key) == Some(KeyScope::Blob));
        if document.record(writer, changes) {
            self.save(&mut locked, &document)?;
        }
        if removes_blob {
            self.collect_blobs(&document)?;
        }
        Ok(document.cursor())
    }

    /// Stores a theme background: the bytes first, then the record that names them.
    pub fn put_blob(
        &self,
        writer: Writer,
        key: String,
        value: String,
        bytes: &[u8],
    ) -> Result<String, StoreError> {
        self.write_blob(writer, None, key, value, bytes)
    }

    fn write_blob(
        &self,
        writer: Writer,
        page: Option<&Page>,
        key: String,
        value: String,
        bytes: &[u8],
    ) -> Result<String, StoreError> {
        if keys::scope(&key) != Some(KeyScope::Blob) || bytes.is_empty() || bytes.len() > MAX_BLOB {
            return Err(StoreError::InvalidRequest);
        }
        let mut locked = self.lock()?;
        if writer == Writer::Web {
            self.mark_pending()?;
        }
        let mut document = self.load(&mut locked)?;
        if page.is_some_and(|page| document.hides_from(page, &key)) {
            return Ok(document.cursor());
        }
        let blob = BlobRef {
            sha256: hex(&Sha256::digest(bytes)),
        };
        let key_material = self.keystore_key(&mut locked)?;
        disk::write(
            &self.blob_path(&blob),
            &disk::seal(&key_material, &blob.sha256, bytes)?,
        )?;
        document.record_blob(writer, key, value, blob);
        self.save(&mut locked, &document)?;
        self.collect_blobs(&document)?;
        Ok(document.cursor())
    }

    /// The bytes of a theme background; nothing when there is none or its file is damaged.
    pub fn blob(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let mut locked = self.lock()?;
        let document = self.load(&mut locked)?;
        let Some(blob) = document
            .records
            .get(key)
            .and_then(|record| record.blob.as_ref())
        else {
            return Ok(None);
        };
        let Some(sealed) = disk::read(&self.blob_path(blob))? else {
            return Ok(None);
        };
        let key_material = self.keystore_key(&mut locked)?;
        match disk::unseal(&key_material, &blob.sha256, &sealed) {
            Ok(bytes) => Ok(Some(bytes.to_vec())),
            Err(Unsealed::Newer) => Err(StoreError::NewerFormat),
            Err(Unsealed::Unreadable) => Ok(None),
        }
    }

    /// Removes the background files no record names, also those of an interrupted write.
    fn collect_blobs(&self, document: &Document) -> Result<(), StoreError> {
        let named: BTreeSet<&str> = document
            .records
            .values()
            .filter_map(|record| Some(record.blob.as_ref()?.sha256.as_str()))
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

    /// The page says whether everything it changed was recorded: yes when it goes to the background
    /// with nothing queued, no when it comes back.
    pub fn settle_web(&self, settled: bool) -> Result<(), StoreError> {
        let _locked = self.lock()?;
        if settled {
            disk::remove(&self.path(PENDING_FILE))
        } else {
            self.mark_pending()
        }
    }

    /// The start of the new app. A store that cannot be read is set aside here. The web data is not
    /// asked for then: it can be older than what was lost.
    pub fn open_native(&self) -> Result<Opened, StoreError> {
        let mut locked = self.lock()?;
        self.load(&mut locked)?;
        let unreadable = disk::exists(&self.path(UNREADABLE_FILE))?;
        let has_store = disk::exists(&self.path(STORE_FILE))?;
        Ok(Opened {
            needs_web_export: if has_store {
                disk::exists(&self.path(PENDING_FILE))?
            } else {
                !unreadable
            },
            unreadable: unreadable && !has_store,
        })
    }

    /// Ends the first launch: gives the machine pins to the native pin file, checks the attach key
    /// and marks the import done. Every step can run again after a crash; the mark is set once.
    ///
    /// `web_unread`: the old web storage was needed and could not be read in full. The import then
    /// stays open for the next starts, up to [`WEB_ATTEMPTS`] in a row.
    pub fn finish_import(
        &self,
        attach_dir: &Path,
        web_unread: bool,
    ) -> Result<ImportReport, StoreError> {
        let mut locked = self.lock()?;
        let mut document = self.load(&mut locked)?;
        let already_imported = document.imported;
        let waiting = web_unread && document.web_failures + 1 < WEB_ATTEMPTS;
        let mut pins = 0;
        let mut pins_pending = false;
        for (key, record) in &document.records {
            let Some(machine) = key.strip_prefix(PIN_PREFIX) else {
                continue;
            };
            if record.generation <= document.pins_generation {
                continue;
            }
            if let Some(pin) = record.value.as_deref().and_then(parse_pin) {
                match attach_bridge::record_pin(
                    attach_dir,
                    machine,
                    &pin.enrollment_epoch,
                    &pin.attach_public_key,
                ) {
                    Ok(()) => pins += 1,
                    // The native app proved another key itself: its pin stays, and stays strict.
                    Err(BridgeError::MachineKeyChanged) => {}
                    // The pin file is damaged or cannot be written. It is not replaced, which would
                    // trust any key again; connections go on refusing until it can be read.
                    Err(_) => {
                        pins_pending = true;
                        break;
                    }
                }
            }
        }
        if web_unread {
            document.waiting_since.get_or_insert(document.generation);
        }
        if waiting {
            // Before the store exists, so that its first version is not taken for a whole one.
            self.mark_pending()?;
            document.web_failures += 1;
        } else {
            document.web_failures = 0;
        }
        document.imported |= !waiting;
        if !pins_pending {
            document.pins_generation = document.generation;
        }
        // A start that changes nothing writes nothing.
        if web_unread
            || !already_imported
            || pins > 0
            || disk::exists(&self.path(PENDING_FILE))?
            || !disk::exists(&self.path(STORE_FILE))?
        {
            self.save(&mut locked, &document)?;
        }
        if !waiting {
            disk::remove(&self.path(PENDING_FILE))?;
        }
        Ok(ImportReport {
            already_imported,
            signed_in: document.value(TOKEN_KEY).is_some(),
            attach_key: match document.value(ATTACH_KEY).map(parse_attach_key) {
                None => AttachKeyState::Missing,
                Some(None) => AttachKeyState::Invalid,
                Some(Some(_)) => AttachKeyState::Valid,
            },
            pins,
            pins_pending,
            web_waiting: waiting,
            web_given_up: web_unread && !waiting,
        })
    }

    /// Every value the store holds.
    pub fn entries(&self) -> Result<BTreeMap<String, String>, StoreError> {
        let mut locked = self.lock()?;
        Ok(self
            .load(&mut locked)?
            .records
            .into_iter()
            .filter_map(|(key, record)| Some((key, record.value?)))
            .collect())
    }

    /// The key pair paired machines admit. The native attach identity is another key.
    pub fn attach_identity(&self) -> Result<Option<AttachIdentity>, StoreError> {
        let mut locked = self.lock()?;
        Ok(self
            .load(&mut locked)?
            .value(ATTACH_KEY)
            .and_then(parse_attach_key))
    }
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
