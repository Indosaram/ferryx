//! Unified age-encrypted browser login backend over `keyferryx_core::store::Store`.
//!
//! Stores browser credentials as `ItemKind::Login` items with an exact canonical `origin`
//! inside `<home>/vault.db`. Only metadata (id, origin, username, timestamps) is cached in
//! memory; passwords stay encrypted at rest and are decrypted on demand in `credential` and
//! `classify`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use keyferryx_core::identity::Identity;
use keyferryx_core::store::{Item, ItemId, ItemKind, SecretString, Store, StoreError, StoredItem};
use zeroize::Zeroizing;

use super::origin::{canonicalize_origin, origin_of_page, CredentialOrigin};
use super::store::{now_ms, validate, SaveKind, VaultCredential, VaultError, VaultItemSummary};
use super::unified_meta::{
    build_login_item, load_identity, map_store_error, LoginRecordInput, CREATED_AT_MS_FIELD,
    UPDATED_AT_MS_FIELD,
};

#[derive(Clone)]
struct CachedLogin {
    origin: CredentialOrigin,
    username: String,
    created_at: i64,
    updated_at: i64,
}

pub(crate) struct UnifiedStore {
    home: PathBuf,
    identity: Identity,
    index: HashMap<String, CachedLogin>,
}

fn parse_timestamp_field(item: &Item, field: &str, fallback_ms: i64) -> i64 {
    item.fields
        .get(field)
        .and_then(|value| value.expose_secret().parse::<i64>().ok())
        .unwrap_or(fallback_ms)
}

fn cached_from_stored(stored: &StoredItem) -> Option<(String, CachedLogin)> {
    if stored.item.kind != ItemKind::Login {
        return None;
    }
    let origin = canonicalize_origin(stored.item.origin.as_deref()?).ok()?;
    let username = stored
        .item
        .username
        .as_ref()
        .map(|value| value.expose_secret().to_owned())
        .unwrap_or_default();
    let fallback_ms = stored.updated_at.value().saturating_mul(1000);
    let created_at = parse_timestamp_field(&stored.item, CREATED_AT_MS_FIELD, fallback_ms);
    let updated_at = parse_timestamp_field(&stored.item, UPDATED_AT_MS_FIELD, fallback_ms);
    Some((stored.item.id.to_string(), CachedLogin { origin, username, created_at, updated_at }))
}

fn parse_item_id(id: &str) -> Result<ItemId, VaultError> {
    ItemId::try_from(id.to_owned()).map_err(|_| VaultError::NotFound(id.to_owned()))
}

impl UnifiedStore {
    pub(crate) fn open(home: &Path, identity: Identity) -> Result<Self, VaultError> {
        let recipients = [identity.recipient()];
        let store = Store::open(home, &identity, &recipients).map_err(map_store_error)?;
        let summaries = store.list().map_err(map_store_error)?;
        let mut index = HashMap::new();
        for summary in summaries {
            if summary.kind != ItemKind::Login || summary.origin.is_none() {
                continue;
            }
            let stored = store.get(&summary.id).map_err(map_store_error)?;
            if let Some((id, cached)) = cached_from_stored(&stored) {
                index.insert(id, cached);
            }
        }
        Ok(Self { home: home.to_path_buf(), identity, index })
    }

    pub(crate) fn open_default(home: &Path) -> Result<Self, VaultError> {
        let identity = load_identity(home)?;
        Self::open(home, identity)
    }

    fn open_core(&self) -> Result<Store<'_>, VaultError> {
        let recipients = [self.identity.recipient()];
        Store::open(&self.home, &self.identity, &recipients).map_err(map_store_error)
    }

    fn summary(id: &str, cached: &CachedLogin) -> VaultItemSummary {
        VaultItemSummary {
            id: id.to_owned(),
            origin: cached.origin.as_str().to_owned(),
            username: cached.username.clone(),
            created_at: cached.created_at,
            updated_at: cached.updated_at,
        }
    }

    pub(crate) fn list(&self, query: Option<&str>) -> Vec<VaultItemSummary> {
        let query = query.map(str::trim).filter(|q| !q.is_empty()).map(str::to_lowercase);
        let mut items: Vec<VaultItemSummary> = self
            .index
            .iter()
            .map(|(id, cached)| Self::summary(id, cached))
            .filter(|summary| {
                query.as_ref().is_none_or(|q| {
                    summary.origin.to_lowercase().contains(q)
                        || summary.username.to_lowercase().contains(q)
                })
            })
            .collect();
        items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.id.cmp(&b.id)));
        items
    }

    pub(crate) fn matches(&self, page_url: &str) -> Vec<VaultItemSummary> {
        let Ok(origin) = origin_of_page(page_url) else { return Vec::new(); };
        let mut items: Vec<VaultItemSummary> = self
            .index
            .iter()
            .filter(|(_, cached)| cached.origin == origin)
            .map(|(id, cached)| Self::summary(id, cached))
            .collect();
        items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.id.cmp(&b.id)));
        items
    }

    pub(crate) fn credential(&self, id: &str) -> Result<VaultCredential, VaultError> {
        let item_id = parse_item_id(id)?;
        let store = self.open_core()?;
        let stored = store.get(&item_id).map_err(|error| match error {
            StoreError::NotFound => VaultError::NotFound(id.to_owned()),
            other => map_store_error(other),
        })?;
        if stored.item.kind != ItemKind::Login {
            return Err(VaultError::NotFound(id.to_owned()));
        }
        let origin_raw = stored
            .item
            .origin
            .as_deref()
            .ok_or_else(|| VaultError::Corrupted("saved login is missing its origin".into()))?;
        let origin = canonicalize_origin(origin_raw)
            .map_err(|err| VaultError::Corrupted(format!("saved login origin is invalid: {err}")))?;
        let username = stored
            .item
            .username
            .as_ref()
            .map(|value| value.expose_secret().to_owned())
            .unwrap_or_default();
        Ok(VaultCredential {
            origin,
            username: Zeroizing::new(username),
            password: Zeroizing::new(stored.item.secret.expose_secret().to_owned()),
        })
    }

    pub(crate) fn classify(
        &self,
        origin: &CredentialOrigin,
        username: &str,
        password: &str,
    ) -> Result<SaveKind, VaultError> {
        for (id, cached) in &self.index {
            if &cached.origin == origin && cached.username == username {
                let credential = self.credential(id)?;
                return Ok(if credential.password.as_str() == password {
                    SaveKind::Unchanged
                } else {
                    SaveKind::Update { id: id.clone() }
                });
            }
        }
        Ok(SaveKind::New)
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
                let (id, cached) = self
                    .index
                    .iter()
                    .find(|(_, c)| c.origin == origin && c.username == username)
                    .ok_or_else(|| VaultError::NotFound(username.to_owned()))?;
                Ok(Self::summary(id, cached))
            }
            SaveKind::New => {
                let item_id = ItemId::new();
                let id = item_id.to_string();
                let now = now_ms();
                let item = build_login_item(LoginRecordInput {
                    id: item_id,
                    origin: &origin,
                    username,
                    password,
                    created_at: now,
                    updated_at: now,
                });
                let mut store = self.open_core()?;
                store.add(&item).map_err(map_store_error)?;
                let cached = CachedLogin {
                    origin,
                    username: username.to_owned(),
                    created_at: now,
                    updated_at: now,
                };
                let summary = Self::summary(&id, &cached);
                self.index.insert(id, cached);
                Ok(summary)
            }
        }
    }

    pub(crate) fn update(
        &mut self,
        id: &str,
        username: &str,
        password: Option<&str>,
    ) -> Result<VaultItemSummary, VaultError> {
        let item_id = parse_item_id(id)?;
        let mut store = self.open_core()?;
        let stored = store.get(&item_id).map_err(|error| match error {
            StoreError::NotFound => VaultError::NotFound(id.to_owned()),
            other => map_store_error(other),
        })?;
        let current_password = Zeroizing::new(stored.item.secret.expose_secret().to_owned());
        let next_password = password.unwrap_or(current_password.as_str());
        validate(username, next_password)?;

        let prev_cached =
            self.index.get(id).ok_or_else(|| VaultError::NotFound(id.to_owned()))?;
        let updated_at = now_ms().max(prev_cached.updated_at + 1);
        let created_at = prev_cached.created_at;
        let origin = prev_cached.origin.clone();

        let mut next_item = stored.item;
        next_item.username = Some(SecretString::new(username.to_owned()));
        next_item.secret = SecretString::new(next_password.to_owned());
        next_item
            .fields
            .insert(UPDATED_AT_MS_FIELD.to_owned(), SecretString::new(updated_at.to_string()));
        next_item
            .fields
            .entry(CREATED_AT_MS_FIELD.to_owned())
            .or_insert_with(|| SecretString::new(created_at.to_string()));
        store.update(&next_item).map_err(map_store_error)?;

        let cached =
            CachedLogin { origin, username: username.to_owned(), created_at, updated_at };
        let summary = Self::summary(id, &cached);
        self.index.insert(id.to_owned(), cached);
        Ok(summary)
    }

    pub(crate) fn delete(&mut self, id: &str) -> Result<(), VaultError> {
        let item_id = parse_item_id(id)?;
        let mut store = self.open_core()?;
        store.delete(&item_id).map_err(|error| match error {
            StoreError::NotFound => VaultError::NotFound(id.to_owned()),
            other => map_store_error(other),
        })?;
        self.index.remove(id);
        Ok(())
    }
}
