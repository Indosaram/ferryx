//! Browser login backend over the daemon broker's keyferryx store.
//!
//! Holds no identity, no `Store` handle and no secret: every call is one owner operation
//! (`owner_client`). Metadata comes from `items.list` (no presence); a password is read only by
//! `reveal` or approved lease redemption, and every write is `item.add` / `item.update` / `item.delete` / `import`, each
//! confirmed by the broker's own OS presence check.

use super::origin::{canonicalize_origin, origin_of_page, CredentialOrigin};
use super::owner_client::{self, ImportCounts, OwnerLogin, OwnerTransport};
use super::store::{validate, NewLogin, SaveKind, VaultCredential, VaultError, VaultItemSummary};

pub(crate) struct UnifiedStore {
    owner: Box<dyn OwnerTransport>,
}

fn summary(login: &OwnerLogin) -> VaultItemSummary {
    VaultItemSummary {
        id: login.id.clone(),
        origin: login.origin.as_str().to_owned(),
        username: login.username.clone(),
        created_at: login.version,
        updated_at: login.version,
    }
}

fn newest_first(mut items: Vec<VaultItemSummary>) -> Vec<VaultItemSummary> {
    items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.id.cmp(&b.id)));
    items
}

fn is_item_id(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok()
}

impl UnifiedStore {
    /// Checks the broker answers before the store is handed out, so an unreachable daemon is
    /// reported by `open` (and the IPC status) instead of as an empty vault.
    pub(crate) fn connect(owner: Box<dyn OwnerTransport>) -> Result<Self, VaultError> {
        owner_client::list_logins(owner.as_ref())?;
        Ok(Self { owner })
    }

    pub(crate) fn logins(&self) -> Result<Vec<OwnerLogin>, VaultError> {
        owner_client::list_logins(self.owner.as_ref())
    }

    fn login(&self, id: &str) -> Result<OwnerLogin, VaultError> {
        if !is_item_id(id) {
            return Err(VaultError::NotFound(id.to_owned()));
        }
        self.logins()?
            .into_iter()
            .find(|login| login.id == id)
            .ok_or_else(|| VaultError::NotFound(id.to_owned()))
    }

    /// Logs and returns an empty list when the broker fails: `list` has no error channel.
    fn logins_or_empty(&self) -> Vec<OwnerLogin> {
        self.logins().unwrap_or_else(|error| {
            tracing::warn!(%error, "could not list browser logins from the vault broker");
            Vec::new()
        })
    }

    pub(crate) fn list(&self, query: Option<&str>) -> Vec<VaultItemSummary> {
        let query = query.map(str::trim).filter(|q| !q.is_empty()).map(str::to_lowercase);
        newest_first(
            self.logins_or_empty()
                .iter()
                .map(summary)
                .filter(|item| {
                    query.as_ref().is_none_or(|q| {
                        item.origin.to_lowercase().contains(q)
                            || item.username.to_lowercase().contains(q)
                    })
                })
                .collect(),
        )
    }

    pub(crate) fn matches(&self, page_url: &str) -> Vec<VaultItemSummary> {
        let Ok(origin) = origin_of_page(page_url) else { return Vec::new(); };
        newest_first(
            self.logins_or_empty()
                .iter()
                .filter(|login| login.origin == origin)
                .map(summary)
                .collect(),
        )
    }

    /// The login with its password, read by the broker's presence-gated `reveal`.
    pub(crate) fn credential(&self, id: &str) -> Result<VaultCredential, VaultError> {
        let login = self.login(id)?;
        let password = owner_client::reveal(self.owner.as_ref(), id)?;
        Ok(VaultCredential {
            origin: login.origin,
            username: zeroize::Zeroizing::new(login.username),
            password,
        })
    }

    /// Issues one single-use fill lease through the broker's presence gate.
    pub(crate) fn request_fill_lease(
        &self, id: &str, origin: &str, principal: &str,
    ) -> Result<String, VaultError> {
        let login = self.login(id)?;
        if login.origin.as_str() != origin {
            return Err(VaultError::InvalidArgument("credential origin mismatch".into()));
        }
        owner_client::issue_browser_fill(self.owner.as_ref(), id, origin, principal)
    }

    /// An approved lease is the authority for this read, not a new presence prompt.
    pub(crate) fn leased_credential(
        &self, id: &str, lease_id: &str, origin: &str,
    ) -> Result<VaultCredential, VaultError> {
        let login = self.login(id)?;
        let password = owner_client::redeem_browser_fill(self.owner.as_ref(), lease_id, id, origin)?;
        if login.origin.as_str() != origin {
            return Err(VaultError::InvalidArgument("credential origin mismatch".into()));
        }
        Ok(VaultCredential {
            origin: login.origin,
            username: zeroize::Zeroizing::new(login.username),
            password,
        })
    }

    /// New or update from metadata alone. A saved username on the origin is reported as an
    /// update without revealing its password: comparing passwords would need a presence prompt
    /// on every submitted login form. `save` treats an identical password as a no-op rewrite.
    pub(crate) fn classify(
        &self,
        origin: &CredentialOrigin,
        username: &str,
        _password: &str,
    ) -> Result<SaveKind, VaultError> {
        Ok(self
            .logins()?
            .into_iter()
            .find(|login| &login.origin == origin && login.username == username)
            .map_or(SaveKind::New, |login| SaveKind::Update { id: login.id }))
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
        let login = NewLogin { origin: &origin, username, password };
        match self.classify(&origin, username, password)? {
            SaveKind::Update { id } => {
                owner_client::update_login(self.owner.as_ref(), &id, login)?;
                Ok(summary(&self.login(&id)?))
            }
            SaveKind::Unchanged | SaveKind::New => {
                let id = owner_client::add_login(self.owner.as_ref(), login)?;
                Ok(summary(&self.login(&id)?))
            }
        }
    }

    pub(crate) fn update(
        &mut self,
        id: &str,
        username: &str,
        password: Option<&str>,
    ) -> Result<VaultItemSummary, VaultError> {
        let current = self.login(id)?;
        // The owner surface rewrites the whole item, so keeping the password means reading it.
        let kept = match password {
            Some(_) => None,
            None => Some(owner_client::reveal(self.owner.as_ref(), id)?),
        };
        let password = password.or(kept.as_deref().map(String::as_str)).unwrap_or_default();
        validate(username, password)?;
        let login = NewLogin { origin: &current.origin, username, password };
        owner_client::update_login(self.owner.as_ref(), id, login)?;
        Ok(summary(&self.login(id)?))
    }

    pub(crate) fn delete(&mut self, id: &str) -> Result<(), VaultError> {
        self.login(id)?;
        owner_client::delete_login(self.owner.as_ref(), id)
    }

    pub(crate) fn import(&mut self, logins: &[NewLogin<'_>]) -> Result<ImportCounts, VaultError> {
        for login in logins {
            validate(login.username, login.password)?;
        }
        owner_client::import_logins(self.owner.as_ref(), logins)
    }
}
