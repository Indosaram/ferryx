//! The stored state of both apps on one phone: the store of `ferryx-mobile-ffi` in a directory, with
//! its key in a file where a phone has its keystore.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ferryx_mobile_ffi::car_bridge::credentials::CarStore;
use ferryx_mobile_ffi::mail::keystore::{KeystoreError, MailPlatform};
use ferryx_mobile_ffi::upgrade_store::keys::{rules, Databases};
use ferryx_mobile_ffi::upgrade_store::{
    PageCopy, PhoneKey, StoreError, TakeOverChoice, UpgradeStore,
};
use serde_json::{json, Value};
use uuid::Uuid;
use zeroize::Zeroizing;

struct Files(PathBuf);

fn unavailable(error: std::io::Error) -> KeystoreError {
    KeystoreError::Unavailable(error.kind().to_string())
}

impl Files {
    fn secret(&self, name: &str) -> PathBuf {
        self.0.join(format!("secret-{name}"))
    }
}

impl MailPlatform for Files {
    fn data_dir(&self) -> Result<PathBuf, KeystoreError> {
        Ok(self.0.clone())
    }

    fn exclude_from_backup(&self, _directory: &Path) -> Result<(), KeystoreError> {
        Ok(())
    }

    fn load(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>, KeystoreError> {
        match std::fs::read(self.secret(name)) {
            Ok(secret) => Ok(Some(Zeroizing::new(secret))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(unavailable(error)),
        }
    }

    fn store(&self, name: &str, secret: &[u8; 32]) -> Result<(), KeystoreError> {
        std::fs::write(self.secret(name), secret).map_err(unavailable)
    }

    fn delete(&self, name: &str) -> Result<(), KeystoreError> {
        std::fs::remove_file(self.secret(name)).map_err(unavailable)
    }
}

/// The store of the phone whose tunnels use `dir`.
pub fn open(dir: &Path) -> UpgradeStore {
    let attach_dir = dir.to_path_buf();
    let phone_key = move || {
        Ok(PhoneKey {
            attach_dir: attach_dir.clone(),
            car: CarStore::dir(&attach_dir),
        })
    };
    UpgradeStore::new(Box::new(Files(dir.to_path_buf())), Box::new(phone_key)).expect("store")
}

fn entries(list: &Value) -> Vec<(String, Option<String>)> {
    list.as_array()
        .expect("entries")
        .iter()
        .map(|entry| {
            let text = |name: &str| entry[name].as_str().map(String::from);
            (text("key").expect("a key"), text("value"))
        })
        .collect()
}

fn page(copy: &Value) -> Option<PageCopy> {
    let list = copy["entries"].as_array()?;
    Some(PageCopy {
        id: copy["id"].as_str().and_then(|id| Uuid::parse_str(id).ok()),
        edit: copy["edit"].as_u64().unwrap_or_default(),
        entries: entries(&json!(list))
            .into_iter()
            .filter_map(|(key, value)| Some((key, value?)))
            .collect(),
        unread: Databases::default(),
    })
}

fn listed(values: BTreeMap<String, String>) -> Value {
    values
        .into_iter()
        .map(|(key, value)| json!({ "key": key, "value": value }))
        .collect()
}

/// One call of the new app, or one of the previous app's page after the user went back to it.
pub fn call(
    store: &UpgradeStore,
    dir: &Path,
    name: &str,
    args: &Value,
) -> Result<Value, StoreError> {
    Ok(match name {
        "rules" => json!(rules()),
        "open" => {
            let opened = store.open_native()?;
            json!({
                "ready": opened.ready,
                "unreadable": opened.unreadable,
                "oldStorage": opened.old_storage,
                "copySavedAt": opened.copy_saved_at,
            })
        }
        "plan" => {
            let plan = store.plan_take_over(page(&args["page"]).as_ref())?;
            json!({
                "wantedBlobs": plan.wanted_blobs,
                "missing": plan.missing,
                "mayBeOld": plan.may_be_old,
            })
        }
        "takeOver" => {
            json!(store.take_over(page(&args["page"]).as_ref(), TakeOverChoice::Nothing)?)
        }
        "addPins" => json!({ "pending": store.add_pins(dir)?.pending }),
        "entries" => listed(store.entries()?),
        "record" => json!(store.record(entries(&args["entries"]))?),
        "pageBegins" => {
            let handover =
                store.begin_web(page(&args["page"]).ok_or(StoreError::InvalidRequest)?)?;
            json!({
                "id": handover.id.to_string(),
                "edit": handover.edit,
                "entries": listed(handover.entries),
            })
        }
        "pageOwns" => {
            let id = args["id"].as_str().and_then(|id| Uuid::parse_str(id).ok());
            json!(store.commit_web(id.ok_or(StoreError::InvalidRequest)?, Databases::default())?)
        }
        "pageExports" => {
            let page = page(&args["page"]).ok_or(StoreError::InvalidRequest)?;
            json!(store.export_web(page, false)?)
        }
        _ => return Err(StoreError::InvalidRequest),
    })
}
