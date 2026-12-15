//! GUI-side client of the daemon broker's owner surface for browser logins.
//!
//! The GUI never opens `vault.db` and never loads the device identity (IS-5). Every unified
//! browser-vault read and write is one `VaultOwnerV1` owner operation, sent through the same
//! `call_owner` helper `ferryx-cli vault` uses. The daemon's broker is the only writer of the
//! store (IS-6), and it runs its own OS presence check for `item.add`, `item.update`,
//! `item.delete`, `reveal` and `import` (IS-2). `items.list` is metadata only and needs no
//! presence.
//!
//! The owner surface's metadata projection has no username, so a browser login carries its
//! username as the item title (alongside the item's username) and the `browser-vault` tag.

use std::path::PathBuf;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::Deserialize;
use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::vault::cli::transport::{call_owner, OwnerCallError};

use super::origin::{canonicalize_origin, CredentialOrigin};
use super::store::{NewLogin, VaultError};

/// Tag on every login the browser vault writes.
pub const BROWSER_LOGIN_TAG: &str = "browser-vault";
const LOGIN_KIND: &str = "login";
/// Bitwarden's item type for a login, used for the batch `import` export.
const BITWARDEN_LOGIN_TYPE: u64 = 1;

/// One owner operation round trip. Production uses [`DaemonOwner`]; tests drive an in-process
/// broker fixture.
pub trait OwnerTransport: Send + Sync {
    /// Runs `method` with `params` on the broker's owner surface. Blocks the calling thread, so
    /// call it off the async executor (`run_blocking`).
    fn call(&self, method: &str, params: Value) -> Result<Value, VaultError>;
}

/// The running Ferryx daemon's broker, reached over `VaultOwnerV1`. Never starts a daemon.
pub struct DaemonOwner {
    socket: PathBuf,
}

impl DaemonOwner {
    #[must_use]
    pub fn new() -> Self {
        Self {
            socket: crate::daemon::client::DaemonClient::resolve_default_socket_path(),
        }
    }
}

impl Default for DaemonOwner {
    fn default() -> Self {
        Self::new()
    }
}

impl OwnerTransport for DaemonOwner {
    fn call(&self, method: &str, params: Value) -> Result<Value, VaultError> {
        let request = call_owner(&self.socket, method, params);
        let reply = match tokio::runtime::Handle::try_current() {
            Ok(handle) => handle.block_on(request),
            Err(_) => tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(request),
        };
        reply.map_err(owner_error)
    }
}

fn owner_error(error: OwnerCallError) -> VaultError {
    match error {
        OwnerCallError::Daemon { code, message } => wire_error(&code, message),
        OwnerCallError::Unreachable(message) => {
            VaultError::Unavailable(format!("the Ferryx daemon is not reachable: {message}"))
        }
        OwnerCallError::Unexpected(reply) => {
            VaultError::Unavailable(format!("unexpected Ferryx daemon reply: {reply}"))
        }
    }
}

/// Maps a broker or daemon wire error code to the browser vault's error.
pub(crate) fn wire_error(code: &str, message: String) -> VaultError {
    match code {
        "PRESENCE_DENIED"
        | "PRESENCE_TIMEOUT"
        | "PRESENCE_UNAVAILABLE"
        | "PRESENCE_FAILED"
        | "DENIED"
        | "REJECTED" => VaultError::PresenceRefused(message),
        "BAD_REQUEST" => VaultError::InvalidArgument(message),
        "STORE_FAILED" => VaultError::Corrupted(message),
        _ => VaultError::Unavailable(format!("{code}: {message}")),
    }
}

/// Metadata of one login item, as the owner `items.list` projection returns it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwnerLogin {
    pub(crate) id: String,
    pub(crate) origin: CredentialOrigin,
    pub(crate) username: String,
    /// The store's Lamport version: rises on every write, so it orders logins newest first.
    pub(crate) version: i64,
}

#[derive(Deserialize)]
struct OwnerItem {
    id: String,
    kind: String,
    title: String,
    origin: Option<String>,
    version: i64,
}

/// Every live login with a browser-fillable origin. Needs no presence.
pub(crate) fn list_logins(owner: &dyn OwnerTransport) -> Result<Vec<OwnerLogin>, VaultError> {
    let reply = owner.call("items.list", json!({}))?;
    let items: Vec<OwnerItem> = serde_json::from_value(reply).map_err(|error| {
        VaultError::Corrupted(format!("broker item list is malformed: {error}"))
    })?;
    Ok(items
        .into_iter()
        .filter(|item| item.kind == LOGIN_KIND)
        .filter_map(|item| {
            // A login whose origin is no exact web origin (an API host, an SSH target) is a
            // vault item the browser cannot fill, not damage.
            let origin = canonicalize_origin(item.origin.as_deref()?).ok()?;
            Some(OwnerLogin {
                id: item.id,
                origin,
                username: item.title,
                version: item.version,
            })
        })
        .collect())
}

/// The login's password, after the broker's presence confirmation.
pub(crate) fn reveal(
    owner: &dyn OwnerTransport,
    id: &str,
) -> Result<Zeroizing<String>, VaultError> {
    let mut reply = owner.call("reveal", json!({ "id": id }))?;
    match reply.get_mut("secret").map(Value::take) {
        Some(Value::String(secret)) => Ok(Zeroizing::new(secret)),
        _ => Err(VaultError::Corrupted(
            "broker reveal reply has no secret".into(),
        )),
    }
}

/// Redeems one approved browser-fill use without falling back to reveal.
pub(crate) fn redeem_browser_fill(
    owner: &dyn OwnerTransport,
    lease_id: &str,
    item_id: &str,
    origin: &str,
) -> Result<Zeroizing<String>, VaultError> {
    let mut reply = owner.call(
        "lease.redeem_browser_fill",
        json!({
            "lease_id": lease_id, "item_id": item_id, "origin": origin,
        }),
    )?;
    match reply.get_mut("secret").map(Value::take) {
        Some(Value::String(secret)) => Ok(Zeroizing::new(secret)),
        _ => Err(VaultError::Corrupted(
            "broker redemption reply has no secret".into(),
        )),
    }
}

pub(crate) fn issue_browser_fill(
    owner: &dyn OwnerTransport,
    item_id: &str,
    origin: &str,
    principal: &str,
) -> Result<String, VaultError> {
    let reply = owner.call(
        "lease.issue",
        json!({
            "item": item_id, "principal": principal,
            "purpose": { "kind": "browser_fill", "origin": origin },
            "ttl_seconds": 60, "max_uses": 1,
        }),
    )?;
    reply
        .get("lease_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| VaultError::Corrupted("broker lease reply has no lease id".into()))
}

fn login_params(id: Option<&str>, login: NewLogin<'_>) -> Value {
    let mut params = json!({
        "kind": LOGIN_KIND,
        "title": login.username,
        "username": login.username,
        "secret": login.password,
        "origin": login.origin.as_str(),
        "tags": [BROWSER_LOGIN_TAG],
    });
    if let Some(id) = id {
        params["id"] = json!(id);
    }
    params
}

/// Adds one login and returns its new item id.
pub(crate) fn add_login(
    owner: &dyn OwnerTransport,
    login: NewLogin<'_>,
) -> Result<String, VaultError> {
    let reply = owner.call("item.add", login_params(None, login))?;
    reply
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| VaultError::Corrupted("broker add reply has no item id".into()))
}

/// Replaces login `id` (the owner surface rewrites the whole item, password included).
pub(crate) fn update_login(
    owner: &dyn OwnerTransport,
    id: &str,
    login: NewLogin<'_>,
) -> Result<(), VaultError> {
    owner
        .call("item.update", login_params(Some(id), login))
        .map(|_| ())
}

pub(crate) fn delete_login(owner: &dyn OwnerTransport, id: &str) -> Result<(), VaultError> {
    owner.call("item.delete", json!({ "id": id })).map(|_| ())
}

/// What one batch `import` stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImportCounts {
    pub imported: usize,
    /// Logins the broker already held (same title, username and origin), so it kept its copy.
    pub skipped_duplicates: usize,
}

/// Adds many logins in ONE owner `import` (one presence confirmation, not one per login).
///
/// The logins travel as an in-memory, unencrypted Bitwarden JSON export, the format the
/// broker's importer parses into `ItemKind::Login` items with username, origin and folder tag.
pub(crate) fn import_logins(
    owner: &dyn OwnerTransport,
    logins: &[NewLogin<'_>],
) -> Result<ImportCounts, VaultError> {
    let items: Vec<Value> = logins
        .iter()
        .map(|login| {
            json!({
                "type": BITWARDEN_LOGIN_TYPE,
                "name": login.username,
                "folderId": BROWSER_LOGIN_TAG,
                "login": {
                    "username": login.username,
                    "password": login.password,
                    "uris": [{ "uri": login.origin.as_str() }],
                },
            })
        })
        .collect();
    let export = Zeroizing::new(
        serde_json::to_vec(&json!({
            "encrypted": false,
            "folders": [{ "id": BROWSER_LOGIN_TAG, "name": BROWSER_LOGIN_TAG }],
            "items": items,
        }))
        .map_err(|error| VaultError::InvalidArgument(error.to_string()))?,
    );
    let data = Zeroizing::new(BASE64.encode(export.as_slice()));
    let reply = owner.call(
        "import",
        // An unencrypted export needs no export password, but the owner op requires the field.
        json!({ "format": "bitwarden", "data": data.as_str(), "password": "" }),
    )?;
    let count = |field: &str| {
        reply
            .get(field)
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| VaultError::Corrupted(format!("broker import reply has no {field}")))
    };
    Ok(ImportCounts {
        imported: count("imported")?,
        skipped_duplicates: count("skipped_duplicates")?,
    })
}
