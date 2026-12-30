//! Owner operations for connected password managers and per-item delivery settings.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::audit::Event;
use crate::identity::Identity;
use crate::provider::{
    self, ProviderError, ProviderKind, ProviderProgram, Providers, FIELD_PROVIDER, FIELD_REF,
    FIELD_REF_FIELD,
};
use crate::store::{Item, ItemId, SecretString, Store};

use super::broker::{Broker, BrokerError};
use super::signed_row;
use super::use_layer::{http_delivery, FIELD_HTTP_HEADER, FIELD_HTTP_HOSTS, FIELD_HTTP_PREFIX};

const PROGRAMS_KEY: &str = "provider_programs";
const LINK_FIELDS: [&str; 3] = [FIELD_PROVIDER, FIELD_REF, FIELD_REF_FIELD];
const DELIVERY_FIELDS: [&str; 3] = [FIELD_HTTP_HOSTS, FIELD_HTTP_HEADER, FIELD_HTTP_PREFIX];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredProgram {
    path: PathBuf,
    sha256: String,
}

/// Loads the connected programs. `None` means the row exists but cannot be trusted, which leaves
/// every manager disconnected until the owner connects it again.
pub(super) fn load(store: &Store<'_>, identity: &Identity) -> Option<Providers> {
    let stored: BTreeMap<String, StoredProgram> = signed_row::load(store, identity, PROGRAMS_KEY)?;
    let mut providers = Providers::default();
    for (name, program) in stored {
        let sha256 = <[u8; 32]>::try_from(hex::decode(program.sha256).ok()?).ok()?;
        providers.connect(
            ProviderKind::parse(&name)?,
            ProviderProgram::from_parts(program.path, sha256),
        );
    }
    Some(providers)
}

fn save(
    store: &mut Store<'_>,
    identity: &Identity,
    providers: &Providers,
) -> Result<(), BrokerError> {
    let programs: BTreeMap<&str, StoredProgram> = providers
        .programs()
        .map(|(kind, program)| {
            (
                kind.as_str(),
                StoredProgram {
                    path: program.path().to_path_buf(),
                    sha256: hex::encode(program.sha256()),
                },
            )
        })
        .collect();
    signed_row::save(store, identity, PROGRAMS_KEY, &programs)
}

/// Partial edit of one item. An absent field keeps its stored value.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ItemPatch {
    /// New title.
    pub title: Option<String>,
    /// New login name.
    pub username: Option<SecretString>,
    /// New value; storing one here removes a link to another manager.
    pub secret: Option<SecretString>,
    /// New origin; empty clears it.
    pub origin: Option<String>,
    /// Replacement labels.
    pub tags: Option<Vec<String>>,
    /// Link and delivery fields; `null` removes one.
    #[serde(default)]
    pub settings: BTreeMap<String, Option<String>>,
}

impl ItemPatch {
    /// Applies this edit and refuses a result that could not be used.
    ///
    /// # Errors
    /// Returns a bad request for an unknown setting, or a link or delivery failure.
    pub fn apply(self, item: &mut Item) -> Result<(), BrokerError> {
        if let Some(title) = self.title {
            if title.trim().is_empty() {
                return Err(BrokerError::BadRequest("title is required".to_owned()));
            }
            item.title = title;
        }
        if let Some(username) = self.username {
            item.fields.insert("username".to_owned(), username);
        }
        if let Some(origin) = self.origin {
            item.origin = Some(origin).filter(|value| !value.is_empty());
        }
        if let Some(tags) = self.tags {
            item.tags = tags;
        }
        if let Some(secret) = self.secret {
            for name in LINK_FIELDS {
                item.fields.remove(name);
            }
            item.secret = secret;
        }
        for (name, value) in self.settings {
            if !LINK_FIELDS.contains(&name.as_str()) && !DELIVERY_FIELDS.contains(&name.as_str()) {
                return Err(BrokerError::BadRequest("unknown item setting".to_owned()));
            }
            match value {
                Some(value) => item.fields.insert(name, SecretString::new(value)),
                None => item.fields.remove(&name),
            };
        }
        if provider::source_of(item)? != provider::SecretSource::BuiltIn {
            item.secret = SecretString::new(String::new());
        }
        if DELIVERY_FIELDS
            .iter()
            .any(|name| item.fields.contains_key(*name))
        {
            http_delivery(item)?;
        }
        Ok(())
    }
}

impl Broker {
    /// Edits one item without needing its current value.
    ///
    /// # Errors
    /// Returns validation, presence, store or audit failures.
    pub fn owner_item_patch(&self, id: &ItemId, patch: ItemPatch) -> Result<(), BrokerError> {
        let mut item = self.store()?.get(id)?.item;
        patch.apply(&mut item)?;
        self.confirm_owner("update vault item")?;
        self.store()?.update(&item)?;
        self.record(
            Event::ItemUpdated,
            "owner",
            Some(id.clone()),
            None,
            None,
            None,
        )
    }

    /// Item metadata for the owner's edit form. Values are never included.
    ///
    /// # Errors
    /// Returns store failures.
    pub fn owner_item_settings(&self, id: &ItemId) -> Result<Value, BrokerError> {
        let item = self.store()?.get(id)?.item;
        let settings: BTreeMap<&str, &str> = LINK_FIELDS
            .iter()
            .chain(&DELIVERY_FIELDS)
            .filter_map(|name| Some((*name, item.fields.get(*name)?.expose_secret())))
            .collect();
        Ok(json!({
            "id": item.id,
            "kind": item.kind,
            "title": item.title,
            "origin": item.origin,
            "tags": item.tags,
            "has_username": item.fields.contains_key("username") || item.username.is_some(),
            "settings": settings,
        }))
    }

    /// Connects a password manager by pinning its executable.
    ///
    /// # Errors
    /// Returns provider, presence or store failures.
    pub fn owner_provider_connect(
        &self,
        kind: ProviderKind,
        path: Option<&Path>,
    ) -> Result<(), BrokerError> {
        let program = match path {
            Some(path) => ProviderProgram::pin(path)?,
            None => ProviderProgram::pin(&find_program(kind).ok_or(ProviderError::Spawn)?)?,
        };
        self.confirm_owner(&format!(
            "connect {} at {}",
            kind.as_str(),
            program.path().display()
        ))?;
        self.change_providers(|providers| providers.connect(kind, program))
    }

    /// Disconnects a password manager. Narrowing access needs no presence.
    ///
    /// # Errors
    /// Returns store failures.
    pub fn owner_provider_disconnect(&self, kind: ProviderKind) -> Result<(), BrokerError> {
        self.change_providers(|providers| providers.disconnect(kind))
    }

    /// Unlocks Bitwarden for this broker's lifetime.
    ///
    /// # Errors
    /// Returns presence or provider failures.
    pub async fn owner_provider_unlock(
        &self,
        password: Zeroizing<String>,
    ) -> Result<(), BrokerError> {
        self.confirm_owner("unlock Bitwarden for approved agent requests")?;
        let providers = self.providers()?.clone();
        let session = providers.unlock_bitwarden(&password).await?;
        self.providers()?.set_bitwarden_session(session);
        Ok(())
    }

    /// Wipes the Bitwarden session.
    ///
    /// # Errors
    /// Returns a poisoned-lock failure.
    pub fn owner_provider_lock(&self) -> Result<(), BrokerError> {
        self.providers()?.lock_bitwarden();
        Ok(())
    }

    /// Connection state of every supported manager.
    ///
    /// # Errors
    /// Returns a poisoned-lock failure.
    pub fn owner_provider_list(&self) -> Result<Value, BrokerError> {
        let providers = self.providers()?;
        let rows: Vec<Value> = ProviderKind::ALL
            .into_iter()
            .map(|kind| {
                let program = providers.programs().find(|(found, _)| *found == kind);
                json!({
                    "kind": kind.as_str(),
                    "connected": program.is_some(),
                    "path": program.map(|(_, program)| program.path()),
                    "available_path": find_program(kind),
                    "unlocked": match kind {
                        ProviderKind::Bitwarden => Some(providers.bitwarden_unlocked()),
                        ProviderKind::OnePassword => None,
                    },
                })
            })
            .collect();
        Ok(json!(rows))
    }

    fn change_providers(&self, change: impl FnOnce(&mut Providers)) -> Result<(), BrokerError> {
        let mut providers = self.providers()?;
        let mut next = providers.clone();
        change(&mut next);
        save(&mut self.store()?, &self.identity, &next)?;
        *providers = next;
        Ok(())
    }
}

fn find_program(kind: ProviderKind) -> Option<PathBuf> {
    let name = format!("{}{}", kind.program_name(), std::env::consts::EXE_SUFFIX);
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    // A broker started by the desktop has the login PATH, which misses these.
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    dirs.extend(dirs::home_dir().map(|home| home.join(".local/bin")));
    dirs.into_iter()
        .map(|dir| dir.join(&name))
        .find(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ItemKind;

    fn item() -> Item {
        Item {
            id: ItemId::new(),
            kind: ItemKind::ApiKey,
            title: "key".into(),
            username: None,
            secret: SecretString::new("old".into()),
            origin: None,
            fields: BTreeMap::new(),
            tags: vec!["keep".into()],
            totp: Some(SecretString::new("seed".into())),
        }
    }

    fn patch(value: Value) -> ItemPatch {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn an_edit_keeps_everything_it_does_not_name() {
        let mut edited = item();
        patch(json!({"title": "renamed"}))
            .apply(&mut edited)
            .unwrap();
        assert_eq!(edited.title, "renamed");
        assert_eq!(edited.secret.expose_secret(), "old");
        assert_eq!(edited.tags, ["keep"]);
        assert!(edited.totp.is_some());
    }

    #[test]
    fn linking_drops_the_local_value_and_storing_one_drops_the_link() {
        let mut edited = item();
        patch(json!({"settings": {
            FIELD_PROVIDER: "onepassword", FIELD_REF: "op://vault/item/field"
        }}))
        .apply(&mut edited)
        .unwrap();
        assert!(edited.secret.expose_secret().is_empty());
        patch(json!({"secret": "new"})).apply(&mut edited).unwrap();
        assert_eq!(
            provider::source_of(&edited),
            Ok(provider::SecretSource::BuiltIn)
        );
        assert_eq!(edited.secret.expose_secret(), "new");
    }

    #[test]
    fn unknown_settings_and_half_a_delivery_rule_are_refused() {
        for settings in [
            json!({"username": "x"}),
            json!({FIELD_HTTP_HOSTS: "api.example.com"}),
        ] {
            assert!(patch(json!({"settings": settings}))
                .apply(&mut item())
                .is_err());
        }
    }
}
