//! Legacy AES-256-GCM browser vault store (`<app data>/browser-vault/vault.json`).
//!
//! Kept intact so existing legacy vaults can be verified and migrated into the unified
//! `keyferryx_core::store::Store` (and kept active as a non-destructive read fallback if
//! migration aborts on a corrupted record). Never deletes `vault.json` or its keystore key.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use super::crypto::{VaultKey, VaultKeyVersion};
use super::keystore::KeyStore;
use super::legacy_io::{
    corrupted, decrypt_item, load_existing_key, persist_file, read_existing_file, seal_item,
    LoginPayload, StoreFile, StoredItem, STORE_VERSION,
};
use super::origin::{canonicalize_origin, origin_of_page, CredentialOrigin};
use super::owner_client::ImportCounts;
use super::store::{
    now_ms, validate, NewLogin, SaveKind, VaultCredential, VaultError, VaultItemSummary, STORE_FILE,
};

pub(crate) struct LegacyStore {
    path: PathBuf,
    file: StoreFile,
    key: VaultKey,
    usernames: HashMap<String, String>,
    readonly_fallback: bool,
}

impl LegacyStore {
    /// Opens the legacy store in `dir`, creating it and its key on first use.
    pub(crate) fn load(dir: &Path, keystore: &dyn KeyStore) -> Result<Self, VaultError> {
        let path = dir.join(STORE_FILE);
        let (file, key) = match read_existing_file(&path)? {
            Some(file) => {
                let key = load_existing_key(&file, keystore)?;
                (file, key)
            }
            None => {
                let file = StoreFile {
                    version: STORE_VERSION,
                    key_id: uuid::Uuid::new_v4().to_string(),
                    key_version: VaultKeyVersion::new(1),
                    items: Vec::new(),
                };
                let key = VaultKey::generate(file.key_version).map_err(corrupted)?;
                keystore.store(&file.key_id, key.expose())?;
                (file, key)
            }
        };
        let mut store = Self {
            path,
            file,
            key,
            usernames: HashMap::new(),
            readonly_fallback: false,
        };
        for item in &store.file.items {
            let payload = decrypt_item(item, &store.key)?;
            store
                .usernames
                .insert(item.id.clone(), payload.username.clone());
        }
        if !store.path.exists() {
            store.persist()?;
        }
        Ok(store)
    }

    /// Opens an existing `<dir>/vault.json` as a non-destructive read fallback after a migration
    /// failure: intact records remain readable while writes are refused so `vault.json` stays intact.
    pub(crate) fn load_fallback(dir: &Path, keystore: &dyn KeyStore) -> Result<Self, VaultError> {
        let path = dir.join(STORE_FILE);
        let file = read_existing_file(&path)?
            .ok_or_else(|| VaultError::NotFound(path.display().to_string()))?;
        let key = load_existing_key(&file, keystore)?;
        let mut usernames = HashMap::new();
        for item in &file.items {
            if let Ok(payload) = decrypt_item(item, &key) {
                usernames.insert(item.id.clone(), payload.username.clone());
            }
        }
        Ok(Self {
            path,
            file,
            key,
            usernames,
            readonly_fallback: true,
        })
    }

    fn persist(&self) -> Result<(), VaultError> {
        if self.readonly_fallback {
            return Err(VaultError::MigrationFailed(
                "legacy vault is in read-only fallback mode after migration failure".into(),
            ));
        }
        persist_file(&self.path, &self.file)
    }

    fn summary(&self, item: &StoredItem) -> VaultItemSummary {
        VaultItemSummary {
            id: item.id.clone(),
            origin: item.origin.as_str().to_string(),
            username: self.usernames.get(&item.id).cloned().unwrap_or_default(),
            created_at: item.created_at,
            updated_at: item.updated_at,
        }
    }

    fn item(&self, id: &str) -> Result<&StoredItem, VaultError> {
        self.file
            .items
            .iter()
            .find(|item| item.id == id)
            .ok_or_else(|| VaultError::NotFound(id.to_string()))
    }

    pub(crate) fn saved_summary(&self, id: &str) -> Result<VaultItemSummary, VaultError> {
        Ok(self.summary(self.item(id)?))
    }

    fn is_readable(&self, item: &StoredItem) -> bool {
        !self.readonly_fallback || self.usernames.contains_key(&item.id)
    }

    pub(crate) fn list(&self, query: Option<&str>) -> Vec<VaultItemSummary> {
        let query = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_lowercase);
        let mut items: Vec<VaultItemSummary> = self
            .file
            .items
            .iter()
            .filter(|item| self.is_readable(item))
            .map(|item| self.summary(item))
            .filter(|summary| {
                query.as_ref().is_none_or(|q| {
                    summary.origin.to_lowercase().contains(q)
                        || summary.username.to_lowercase().contains(q)
                })
            })
            .collect();
        items.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        items
    }

    pub(crate) fn matches(&self, page_url: &str) -> Vec<VaultItemSummary> {
        let Ok(origin) = origin_of_page(page_url) else {
            return Vec::new();
        };
        let mut items: Vec<VaultItemSummary> = self
            .file
            .items
            .iter()
            .filter(|item| item.origin == origin && self.is_readable(item))
            .map(|item| self.summary(item))
            .collect();
        items.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        items
    }

    pub(crate) fn credential(&self, id: &str) -> Result<VaultCredential, VaultError> {
        let item = self.item(id)?;
        let payload = decrypt_item(item, &self.key)?;
        Ok(VaultCredential {
            origin: item.origin.clone(),
            username: Zeroizing::new(payload.username.clone()),
            password: Zeroizing::new(payload.password.clone()),
        })
    }

    pub(crate) fn classify(
        &self,
        origin: &CredentialOrigin,
        username: &str,
        password: &str,
    ) -> Result<SaveKind, VaultError> {
        for item in self
            .file
            .items
            .iter()
            .filter(|i| &i.origin == origin && self.is_readable(i))
        {
            let payload = decrypt_item(item, &self.key)?;
            if payload.username == username {
                return Ok(if payload.password == password {
                    SaveKind::Unchanged
                } else {
                    SaveKind::Update {
                        id: item.id.clone(),
                    }
                });
            }
        }
        Ok(SaveKind::New)
    }

    /// Batch version of [`Self::classify`]: indexes readable `(origin, username)` entries once
    /// and decrypts only matching candidates.
    pub(crate) fn classify_many(
        &self,
        logins: &[NewLogin<'_>],
    ) -> Result<Vec<SaveKind>, VaultError> {
        if logins.is_empty() {
            return Ok(Vec::new());
        }
        let mut by_key: HashMap<(&CredentialOrigin, &str), &StoredItem> =
            HashMap::with_capacity(self.file.items.len());
        for item in self.file.items.iter().filter(|i| self.is_readable(i)) {
            if let Some(username) = self.usernames.get(&item.id) {
                by_key
                    .entry((&item.origin, username.as_str()))
                    .or_insert(item);
            }
        }
        let mut kinds = Vec::with_capacity(logins.len());
        for login in logins {
            let kind = match by_key.get(&(login.origin, login.username)) {
                None => SaveKind::New,
                Some(item) => {
                    let payload = decrypt_item(item, &self.key)?;
                    if payload.password == login.password {
                        SaveKind::Unchanged
                    } else {
                        SaveKind::Update {
                            id: item.id.clone(),
                        }
                    }
                }
            };
            kinds.push(kind);
        }
        Ok(kinds)
    }

    /// Seals and appends all new logins in memory and persists once at the end (rolling back all
    /// in-memory mutations on any seal or persist error).
    pub(crate) fn save_new_batch(
        &mut self,
        logins: &[NewLogin<'_>],
    ) -> Result<ImportCounts, VaultError> {
        if logins.is_empty() {
            return Ok(ImportCounts {
                imported: 0,
                skipped_duplicates: 0,
            });
        }
        if self.readonly_fallback {
            return Err(VaultError::MigrationFailed(
                "legacy vault is in read-only fallback mode after migration failure".into(),
            ));
        }
        for login in logins {
            validate(login.username, login.password)?;
        }
        let mut existing: HashSet<(CredentialOrigin, String)> =
            HashSet::with_capacity(self.file.items.len() + logins.len());
        for item in self.file.items.iter().filter(|i| self.is_readable(i)) {
            if let Some(username) = self.usernames.get(&item.id) {
                existing.insert((item.origin.clone(), username.clone()));
            }
        }
        let initial_len = self.file.items.len();
        let mut added_ids: Vec<String> = Vec::with_capacity(logins.len());
        let mut skipped_duplicates = 0usize;
        let now = now_ms();
        for login in logins {
            if !existing.insert((login.origin.clone(), login.username.to_string())) {
                skipped_duplicates += 1;
                continue;
            }
            let id = uuid::Uuid::new_v4().to_string();
            let payload = LoginPayload {
                username: login.username.to_string(),
                password: login.password.to_string(),
            };
            let record = match seal_item(&self.key, (&id, login.origin), &payload) {
                Ok(record) => record,
                Err(error) => {
                    self.file.items.truncate(initial_len);
                    for added_id in added_ids {
                        self.usernames.remove(&added_id);
                    }
                    return Err(error);
                }
            };
            self.file.items.push(StoredItem {
                id: id.clone(),
                origin: login.origin.clone(),
                created_at: now,
                updated_at: now,
                record,
            });
            self.usernames
                .insert(id.clone(), login.username.to_string());
            added_ids.push(id);
        }
        if !added_ids.is_empty() {
            if let Err(error) = self.persist() {
                self.file.items.truncate(initial_len);
                for added_id in added_ids {
                    self.usernames.remove(&added_id);
                }
                return Err(error);
            }
        }
        Ok(ImportCounts {
            imported: added_ids.len(),
            skipped_duplicates,
        })
    }

    pub(crate) fn save(
        &mut self,
        origin: &str,
        username: &str,
        password: &str,
    ) -> Result<VaultItemSummary, VaultError> {
        validate(username, password)?;
        let origin = canonicalize_origin(origin)
            .map_err(|error| VaultError::InvalidArgument(error.to_string()))?;
        match self.classify(&origin, username, password)? {
            SaveKind::Update { id } => self.update(&id, username, Some(password)),
            SaveKind::Unchanged => {
                let id = self
                    .file
                    .items
                    .iter()
                    .find(|i| {
                        i.origin == origin
                            && self.usernames.get(&i.id).map(String::as_str) == Some(username)
                    })
                    .map(|i| i.id.clone())
                    .ok_or_else(|| VaultError::NotFound(username.to_string()))?;
                Ok(self.summary(self.item(&id)?))
            }
            SaveKind::New => {
                let id = uuid::Uuid::new_v4().to_string();
                let payload = LoginPayload {
                    username: username.to_string(),
                    password: password.to_string(),
                };
                let record = seal_item(&self.key, (&id, &origin), &payload)?;
                let now = now_ms();
                self.file.items.push(StoredItem {
                    id: id.clone(),
                    origin,
                    created_at: now,
                    updated_at: now,
                    record,
                });
                self.usernames.insert(id.clone(), username.to_string());
                if let Err(error) = self.persist() {
                    self.file.items.retain(|item| item.id != id);
                    self.usernames.remove(&id);
                    return Err(error);
                }
                Ok(self.summary(self.item(&id)?))
            }
        }
    }

    pub(crate) fn update(
        &mut self,
        id: &str,
        username: &str,
        password: Option<&str>,
    ) -> Result<VaultItemSummary, VaultError> {
        let item = self.item(id)?.clone();
        let current = decrypt_item(&item, &self.key)?;
        let password = password.unwrap_or(&current.password).to_string();
        validate(username, &password)?;
        let payload = LoginPayload {
            username: username.to_string(),
            password,
        };
        let record = seal_item(&self.key, (id, &item.origin), &payload)?;
        let previous = (item.clone(), self.usernames.get(id).cloned());
        let index = self
            .file
            .items
            .iter()
            .position(|stored| stored.id == id)
            .ok_or_else(|| VaultError::NotFound(id.to_string()))?;
        self.file.items[index].record = record;
        self.file.items[index].updated_at = now_ms().max(item.updated_at + 1);
        self.usernames.insert(id.to_string(), username.to_string());
        if let Err(error) = self.persist() {
            self.file.items[index] = previous.0;
            match previous.1 {
                Some(name) => self.usernames.insert(id.to_string(), name),
                None => self.usernames.remove(id),
            };
            return Err(error);
        }
        Ok(self.summary(&self.file.items[index]))
    }

    pub(crate) fn delete(&mut self, id: &str) -> Result<(), VaultError> {
        let index = self
            .file
            .items
            .iter()
            .position(|item| item.id == id)
            .ok_or_else(|| VaultError::NotFound(id.to_string()))?;
        let removed = self.file.items.remove(index);
        if let Err(error) = self.persist() {
            self.file.items.insert(index, removed);
            return Err(error);
        }
        self.usernames.remove(id);
        Ok(())
    }
}
