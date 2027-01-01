//! The phone's side of the end-to-end attach channel.
//!
//! - The device attach identity: an X25519 keypair. On iOS it is a Keychain item readable after
//!   first unlock and never migrated off the device; on Android it is AES-256-GCM sealed by a
//!   non-biometric Keystore key in no-backup storage (`NotificationTapBridge.kt`); either way a
//!   store error fails closed, and a legacy plaintext `attach-identity.json` is migrated and
//!   deleted. Host builds (unit tests) keep a `0600` file in the data directory. Only its public
//!   half ever leaves Rust ([`client_public_key`], for account device registration).
//! - The machine attach pin store (`machine-attach-pins.json`, `0600`): the first proven key for a
//!   machine is kept with its enrollment epoch. A later request naming a different key fails with
//!   `MACHINE_KEY_CHANGED` before anything is dialed, unless it comes with a strictly newer epoch
//!   (a re-enrollment), as the page's own pin (`verifyMachineAttachKeyPin`) allows.
//! - [`open_authenticated_stream`]: dials the relay's opaque tunnel (`wss://<relay>/tunnel/opaque/
//!   <session>`) or a direct route and completes the real `ferryx_attach_core` Noise IK handshake.
//! - [`open_pinned_stream`]: the same behind the pin store, for callers that keep the stream.
//! - [`prove_direct_route`]: one leg of the authenticated route race of
//!   `ui/src/remote/attachTunnel.ts`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use base64::Engine;
use ferryx_attach_core::crypto::{read_frame_or_end, write_frame, MAX_ATTACH_PLAINTEXT};
use ferryx_attach_core::{
    attach_opaque_session, generate_attach_identity, parse_attach_identity,
    serialize_attach_identity, AttachError, AttachIdentity, SecureStream, WebSocketByteStream,
    MAX_ATTACH_FRAME,
};
use serde::{Deserialize, Serialize};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf,
};
use zeroize::Zeroizing;

use crate::runtime;

/// The prologue session every direct (`/api/v1/attach`) handshake uses.
pub const DIRECT_ATTACH_SESSION_ID: &str = "direct";
const DIRECT_ATTACH_PATH: &str = "/api/v1/attach";
const IDENTITY_FILE: &str = "attach-identity.json";
const PINS_FILE: &str = "machine-attach-pins.json";
const MAX_PROBE_TIMEOUT_MS: u64 = 30_000;
/// How much the byte pipe of [`secure_byte_stream`] reads at once.
const SEGMENT: usize = 32 * 1024;

/// A typed refusal. The code is what the page matches on; nothing else crosses the bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum BridgeError {
    #[error("The computer no longer proves the key this phone pinned.")]
    MachineKeyChanged,
    #[error("The encrypted handshake did not complete.")]
    HandshakeFailed,
    #[error("The computer does not recognise this phone.")]
    Unauthenticated,
    #[error("The computer could not be reached.")]
    Unreachable,
    #[error("The computer did not answer in time.")]
    Timeout,
    #[error("The request was not valid.")]
    InvalidRequest,
    #[error("The phone could not read or save its attach keys.")]
    StoreFailed,
}

impl BridgeError {
    pub fn code(self) -> &'static str {
        match self {
            Self::MachineKeyChanged => "MACHINE_KEY_CHANGED",
            Self::HandshakeFailed => "HANDSHAKE_FAILED",
            Self::Unauthenticated => "UNAUTHENTICATED",
            Self::Unreachable => "UNREACHABLE",
            Self::Timeout => "TIMEOUT",
            Self::InvalidRequest => "INVALID_REQUEST",
            Self::StoreFailed => "ATTACH_STORE_FAILED",
        }
    }
}

/// The structured error Tauri commands reject with: `{ code, message }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandError {
    pub code: &'static str,
    pub message: String,
}

impl From<BridgeError> for CommandError {
    fn from(error: BridgeError) -> Self {
        Self {
            code: error.code(),
            message: error.to_string(),
        }
    }
}

/// A handshake or decryption failure means the pinned identity was not proven. A socket that
/// ends is reported as a disconnect: an IK responder that cannot open message 1 also just closes,
/// but so does every dropped network, and a reconnect must not be told the key changed.
pub(crate) fn map_attach_error(error: AttachError) -> BridgeError {
    match error {
        AttachError::KeyNotBound => BridgeError::Unauthenticated,
        AttachError::BadKeyEncoding => BridgeError::InvalidRequest,
        AttachError::StreamClosed => BridgeError::Unreachable,
        AttachError::HandshakeFailed(_) | AttachError::DecryptFailed(_) => {
            BridgeError::MachineKeyChanged
        }
        AttachError::FrameTooLarge(_) => BridgeError::HandshakeFailed,
    }
}

/// Serializes every read-modify-write of the files below within this process.
static STORE_LOCK: Mutex<()> = Mutex::new(());

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("no parent directory"))?;
    std::fs::create_dir_all(dir)?;
    let temp = dir.join(format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("attach")
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        use std::io::Write;
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&temp, path)
}

/// Loads this phone's attach identity, creating it on first use.
pub fn load_or_generate_identity(dir: &Path) -> Result<AttachIdentity, BridgeError> {
    let _guard = STORE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(identity) = stored_identity(dir)? {
        return Ok(identity);
    }
    let identity = generate_attach_identity();
    let bytes =
        Zeroizing::new(serialize_attach_identity(&identity).map_err(|_| BridgeError::StoreFailed)?);
    identity_store::save(dir, &bytes)?;
    Ok(identity)
}

/// Why the stored identity was not read.
enum Unread {
    /// It can never be read again: what is stored is damaged, or the key that sealed it is gone.
    Damaged,
    /// The store gave no answer, which a later try can change.
    Unavailable,
}

impl From<Unread> for BridgeError {
    fn from(_: Unread) -> Self {
        Self::StoreFailed
    }
}

impl From<BridgeError> for Unread {
    fn from(_: BridgeError) -> Self {
        Self::Unavailable
    }
}

fn stored_identity(dir: &Path) -> Result<Option<AttachIdentity>, Unread> {
    identity_store::load(dir)?
        .map(|bytes| parse_attach_identity(&bytes).map_err(|_| Unread::Damaged))
        .transpose()
}

/// Gives a new identity to a phone whose own is lost for good; `before_change` as in [`adopt_identity`].
/// An identity that reads well is never overwritten by a generated one: this holds the lock from the
/// first look to the write, looks again right before it, and keeps what was damaged aside.
pub fn replace_damaged_identity(
    dir: &Path,
    before_change: impl FnOnce() -> Result<(), BridgeError>,
) -> Result<(), BridgeError> {
    let _guard = STORE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let is_damaged = || matches!(stored_identity(dir), Err(Unread::Damaged));
    if !is_damaged() {
        return Ok(());
    }
    before_change()?;
    if !is_damaged() {
        return Ok(());
    }
    identity_store::keep_damaged(dir)?;
    let identity = generate_attach_identity();
    let bytes =
        Zeroizing::new(serialize_attach_identity(&identity).map_err(|_| BridgeError::StoreFailed)?);
    identity_store::save(dir, &bytes)?;
    match stored_identity(dir)? {
        Some(stored) if stored == identity => Ok(()),
        _ => Err(BridgeError::StoreFailed),
    }
}

/// Moves a damaged identity file aside, if there is one.
fn keep_file_aside(dir: &Path) -> Result<(), BridgeError> {
    let file = dir.join(IDENTITY_FILE);
    match std::fs::rename(&file, file.with_extension("json.damaged")) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(BridgeError::StoreFailed),
        _ => Ok(()),
    }
}

/// Makes `identity` this phone's attach identity, and proves it by reading it back. Before a different
/// one is replaced, `before_change` has to drop what only works with that; the same one stays as it is.
/// A damaged one counts as another. A store that gives no answer changes nothing. Call it only while no tunnel is open.
pub fn adopt_identity(
    dir: &Path,
    identity: &AttachIdentity,
    before_change: impl FnOnce() -> Result<(), BridgeError>,
) -> Result<(), BridgeError> {
    let _guard = STORE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let bytes =
        Zeroizing::new(serialize_attach_identity(identity).map_err(|_| BridgeError::StoreFailed)?);
    let wanted = parse_attach_identity(&bytes).map_err(|_| BridgeError::StoreFailed)?;
    let is_stored = || match stored_identity(dir) {
        Ok(stored) => Ok(stored.as_ref() == Some(&wanted)),
        Err(Unread::Damaged) => Ok(false),
        Err(Unread::Unavailable) => Err(BridgeError::StoreFailed),
    };
    if is_stored()? {
        return Ok(());
    }
    before_change()?;
    identity_store::save(dir, &bytes)?;
    if is_stored()? {
        Ok(())
    } else {
        Err(BridgeError::StoreFailed)
    }
}

fn read_optional(path: &Path) -> Result<Option<Zeroizing<Vec<u8>>>, BridgeError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(Zeroizing::new(bytes))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(BridgeError::StoreFailed),
    }
}

/// Host builds (desktop unit tests): a `0600` file in the attach directory.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
mod identity_store {
    use super::*;

    pub(super) fn load(dir: &Path) -> Result<Option<Zeroizing<Vec<u8>>>, Unread> {
        Ok(read_optional(&dir.join(IDENTITY_FILE))?)
    }

    pub(super) use super::keep_file_aside as keep_damaged;

    pub(super) fn save(dir: &Path, bytes: &[u8]) -> Result<(), BridgeError> {
        write_private(&dir.join(IDENTITY_FILE), bytes).map_err(|_| BridgeError::StoreFailed)
    }
}

/// iOS and Android: the platform secret store only. A store error is never answered from a
/// plaintext copy; a legacy `attach-identity.json` is moved into the store and then deleted.
#[cfg(any(target_os = "ios", target_os = "android"))]
mod identity_store {
    use super::*;

    fn remove_legacy(path: &Path) -> Result<(), BridgeError> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(BridgeError::StoreFailed),
        }
    }

    pub(super) fn load(dir: &Path) -> Result<Option<Zeroizing<Vec<u8>>>, Unread> {
        let legacy = dir.join(IDENTITY_FILE);
        if let Some(bytes) = platform::load()? {
            remove_legacy(&legacy)?;
            return Ok(Some(bytes));
        }
        let Some(bytes) = read_optional(&legacy)? else {
            return Ok(None);
        };
        // Keep the registered identity across the move, but never import a corrupt one.
        parse_attach_identity(&bytes).map_err(|_| Unread::Damaged)?;
        platform::save(&bytes)?;
        remove_legacy(&legacy)?;
        Ok(Some(bytes))
    }

    pub(super) fn keep_damaged(dir: &Path) -> Result<(), BridgeError> {
        platform::keep_damaged()?;
        keep_file_aside(dir)
    }

    pub(super) fn save(_dir: &Path, bytes: &[u8]) -> Result<(), BridgeError> {
        platform::save(bytes)
    }
}

/// One generic-password item, readable after the first unlock since boot so a background
/// reconnect needs no prompt, `ThisDeviceOnly` and not synchronizable so it never reaches an
/// iCloud or iTunes backup.
#[cfg(target_os = "ios")]
mod platform {
    use core_foundation::base::{CFType, CFTypeRef, TCFType};
    use core_foundation::boolean::CFBoolean;
    use core_foundation::data::{CFData, CFDataRef};
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::string::{CFString, CFStringRef};
    use security_framework::access_control::{ProtectionMode, SecAccessControl};
    use security_framework_sys::base::{errSecItemNotFound, errSecSuccess};
    use security_framework_sys::item::{
        kSecAttrAccessControl, kSecAttrAccount, kSecAttrService, kSecAttrSynchronizable, kSecClass,
        kSecClassGenericPassword, kSecReturnData, kSecValueData,
    };
    use security_framework_sys::keychain_item::{SecItemAdd, SecItemCopyMatching, SecItemDelete};
    use zeroize::Zeroizing;

    use super::{BridgeError, Unread};

    /// Security.framework's `errSecDecode`: the item is there and cannot be decrypted.
    const ERR_SEC_DECODE: i32 = -26275;
    const SERVICE: &str = "com.ferryx.mobile.attach-identity";
    const ACCOUNT: &str = "default";

    fn key(constant: CFStringRef) -> CFString {
        // SAFETY: Security.framework constants are immortal CFStrings.
        unsafe { CFString::wrap_under_get_rule(constant) }
    }

    fn item_query() -> Vec<(CFString, CFType)> {
        vec![
            (
                key(unsafe { kSecClass }),
                key(unsafe { kSecClassGenericPassword }).as_CFType(),
            ),
            (
                key(unsafe { kSecAttrService }),
                CFString::new(SERVICE).as_CFType(),
            ),
            (
                key(unsafe { kSecAttrAccount }),
                CFString::new(ACCOUNT).as_CFType(),
            ),
            (
                key(unsafe { kSecAttrSynchronizable }),
                CFBoolean::false_value().as_CFType(),
            ),
        ]
    }

    pub(super) fn load() -> Result<Option<Zeroizing<Vec<u8>>>, Unread> {
        let mut query = item_query();
        query.push((
            key(unsafe { kSecReturnData }),
            CFBoolean::true_value().as_CFType(),
        ));
        let query = CFDictionary::from_CFType_pairs(&query);
        let mut result: CFTypeRef = std::ptr::null();
        // SAFETY: a valid query dictionary and out pointer; the item has no access-control
        // constraint beyond its accessibility class, so no prompt is shown.
        let status = unsafe { SecItemCopyMatching(query.as_concrete_TypeRef(), &mut result) };
        if status == errSecItemNotFound {
            return Ok(None);
        }
        if status == ERR_SEC_DECODE {
            return Err(Unread::Damaged);
        }
        if status != errSecSuccess || result.is_null() {
            return Err(Unread::Unavailable);
        }
        // SAFETY: with kSecReturnData the result is an owned CFData.
        let data = unsafe { CFData::wrap_under_create_rule(result as CFDataRef) };
        Ok(Some(Zeroizing::new(data.bytes().to_vec())))
    }

    /// An item that cannot be decrypted has nothing to copy.
    pub(super) fn keep_damaged() -> Result<(), BridgeError> {
        Ok(())
    }

    pub(super) fn save(bytes: &[u8]) -> Result<(), BridgeError> {
        let access = SecAccessControl::create_with_protection(
            Some(ProtectionMode::AccessibleAfterFirstUnlockThisDeviceOnly),
            0,
        )
        .map_err(|_| BridgeError::StoreFailed)?;
        let existing = CFDictionary::from_CFType_pairs(&item_query());
        // SAFETY: a valid query dictionary. A missing item is the expected first-save case.
        let _ = unsafe { SecItemDelete(existing.as_concrete_TypeRef()) };
        let mut attributes = item_query();
        attributes.push((
            key(unsafe { kSecValueData }),
            CFData::from_buffer(bytes).as_CFType(),
        ));
        attributes.push((key(unsafe { kSecAttrAccessControl }), access.as_CFType()));
        let attributes = CFDictionary::from_CFType_pairs(&attributes);
        // SAFETY: a valid attribute dictionary; no result is requested.
        let status = unsafe { SecItemAdd(attributes.as_concrete_TypeRef(), std::ptr::null_mut()) };
        if status == errSecSuccess {
            Ok(())
        } else {
            Err(BridgeError::StoreFailed)
        }
    }
}

/// `NotificationTapBridge.loadDeviceKey` / `storeDeviceKey`: an AES-256-GCM blob in no-backup
/// storage under the non-biometric Keystore key `ferryx_attach_identity_v1`.
#[cfg(target_os = "android")]
mod platform {
    use jni::objects::{JByteArray, JClass, JObject, JValue};
    use jni::JNIEnv;
    use zeroize::Zeroizing;

    use super::{BridgeError, Unread};
    use crate::android::BridgeCallError;

    const BRIDGE_CLASS: &str = "com.ferryx.mobile.NotificationTapBridge";
    /// The message of the bridge exception for a blob that can never be opened.
    const DAMAGED: &str = "ATTACH_KEY_DAMAGED";

    impl From<BridgeCallError> for Unread {
        fn from(error: BridgeCallError) -> Self {
            match error {
                BridgeCallError::Exception { text, .. } if text.ends_with(DAMAGED) => Self::Damaged,
                _ => Self::Unavailable,
            }
        }
    }

    fn with_bridge<T>(
        work: impl for<'local> FnOnce(
            &mut JNIEnv<'local>,
            &JClass<'local>,
            &JObject<'static>,
        ) -> jni::errors::Result<T>,
    ) -> Result<T, Unread> {
        Ok(crate::android::with_class(BRIDGE_CLASS, work)?)
    }

    pub(super) fn load() -> Result<Option<Zeroizing<Vec<u8>>>, Unread> {
        with_bridge(|env, class, context| {
            let value = env
                .call_static_method(
                    class,
                    "loadDeviceKey",
                    "(Landroid/content/Context;)[B",
                    &[JValue::Object(context)],
                )?
                .l()?;
            if value.is_null() {
                return Ok(None);
            }
            let array = JByteArray::from(value);
            let plaintext = Zeroizing::new(env.convert_byte_array(&array)?);
            // Wipe the Java copy before it is left to the garbage collector.
            let zeros = vec![0i8; plaintext.len()];
            env.set_byte_array_region(&array, 0, &zeros)?;
            Ok(Some(plaintext))
        })
    }

    pub(super) fn keep_damaged() -> Result<(), BridgeError> {
        with_bridge(|env, class, context| {
            env.call_static_method(
                class,
                "keepDamagedDeviceKey",
                "(Landroid/content/Context;)V",
                &[JValue::Object(context)],
            )?;
            Ok(())
        })?;
        Ok(())
    }

    pub(super) fn save(bytes: &[u8]) -> Result<(), BridgeError> {
        with_bridge(|env, class, context| {
            // `storeDeviceKey` zeroes this Java copy once it is sealed.
            let value = env.byte_array_from_slice(bytes)?;
            env.call_static_method(
                class,
                "storeDeviceKey",
                "(Landroid/content/Context;[B)V",
                &[JValue::Object(context), JValue::Object(&value)],
            )?;
            Ok(())
        })?;
        Ok(())
    }
}

/// One machine's pin: the attach key a handshake proved, and the enrollment epoch it was proven at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MachinePin {
    enrollment_epoch: String,
    attach_public_key: String,
}

/// A stored pin. Before pins carried an epoch the file held a bare key: such an entry is read as a
/// pin of unknown epoch (no epoch is newer than it) and rewritten with the epoch of the next
/// handshake that proves the same key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum StoredPin {
    Current(MachinePin),
    Legacy(String),
}

impl StoredPin {
    fn key(&self) -> &str {
        match self {
            Self::Current(pin) => &pin.attach_public_key,
            Self::Legacy(key) => key,
        }
    }

    fn epoch(&self) -> Option<&str> {
        match self {
            Self::Current(pin) => Some(&pin.enrollment_epoch),
            Self::Legacy(_) => None,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PinStore {
    #[serde(default)]
    pins: BTreeMap<String, StoredPin>,
}

fn read_pins(path: &Path) -> Result<PinStore, BridgeError> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| BridgeError::StoreFailed),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(PinStore::default()),
        Err(_) => Err(BridgeError::StoreFailed),
    }
}

/// Whether `next` is a strictly newer enrollment epoch than `pinned`: numerically for canonical
/// decimals, otherwise any different value (the rule of `isNewerEpoch` in `accountSession.ts`).
fn is_newer_epoch(next: &str, pinned: &str) -> bool {
    fn decimal(value: &str) -> bool {
        !value.is_empty()
            && value.bytes().all(|byte| byte.is_ascii_digit())
            && (value == "0" || !value.starts_with('0'))
    }
    if decimal(next) && decimal(pinned) {
        return (next.len(), next) > (pinned.len(), pinned);
    }
    next != pinned
}

/// Whether two encoded keys are the same bytes: the web app stored some without padding or in the
/// URL alphabet. Text that is no base64 equals only itself.
fn same_key(a: &str, b: &str) -> bool {
    fn bytes(key: &str) -> Option<Vec<u8>> {
        let plain = key.trim().trim_end_matches('=');
        STANDARD_NO_PAD
            .decode(plain)
            .or_else(|_| URL_SAFE_NO_PAD.decode(plain))
            .ok()
    }
    a == b || matches!((bytes(a), bytes(b)), (Some(a), Some(b)) if !a.is_empty() && a == b)
}

/// Whether `key` proven at `epoch` may stand in for what is pinned: the same key always may, a
/// different one only with a strictly newer epoch than the pin's.
fn pin_allows(pinned: Option<&StoredPin>, epoch: &str, key: &str) -> bool {
    match pinned {
        None => true,
        Some(pin) if same_key(pin.key(), key) => true,
        Some(pin) => pin
            .epoch()
            .is_some_and(|pinned_epoch| is_newer_epoch(epoch, pinned_epoch)),
    }
}

/// Refuses a key that differs from the one pinned for `machine_id` unless `epoch` is newer.
pub fn check_pin(dir: &Path, machine_id: &str, epoch: &str, key: &str) -> Result<(), BridgeError> {
    let _guard = STORE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    if pin_allows(
        read_pins(&dir.join(PINS_FILE))?.pins.get(machine_id),
        epoch,
        key,
    ) {
        Ok(())
    } else {
        Err(BridgeError::MachineKeyChanged)
    }
}

/// Pins a key the handshake just proved at `epoch` (trust on first use). An existing different
/// pin wins unless `epoch` is newer; the same key keeps the newest epoch it was proven at.
pub fn record_pin(dir: &Path, machine_id: &str, epoch: &str, key: &str) -> Result<(), BridgeError> {
    let _guard = STORE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let path = dir.join(PINS_FILE);
    let mut store = read_pins(&path)?;
    let pinned = store.pins.get(machine_id);
    if !pin_allows(pinned, epoch, key) {
        return Err(BridgeError::MachineKeyChanged);
    }
    let unchanged = matches!(
        pinned,
        Some(StoredPin::Current(pin))
            if same_key(&pin.attach_public_key, key) && !is_newer_epoch(epoch, &pin.enrollment_epoch)
    );
    if unchanged {
        return Ok(());
    }
    let pin = MachinePin {
        enrollment_epoch: epoch.to_owned(),
        attach_public_key: key.to_owned(),
    };
    store
        .pins
        .insert(machine_id.to_owned(), StoredPin::Current(pin));
    write_pins(&path, &store)
}

/// Forgets the pin for `machine_id`, so the next proven key is trusted on first use again.
pub fn clear_pin(dir: &Path, machine_id: &str) -> Result<(), BridgeError> {
    let _guard = STORE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let path = dir.join(PINS_FILE);
    let mut store = read_pins(&path)?;
    if store.pins.remove(machine_id).is_none() {
        return Ok(());
    }
    write_pins(&path, &store)
}

fn write_pins(path: &Path, store: &PinStore) -> Result<(), BridgeError> {
    let bytes = serde_json::to_vec_pretty(store).map_err(|_| BridgeError::StoreFailed)?;
    write_private(path, &bytes).map_err(|_| BridgeError::StoreFailed)
}

/// Where a tunnel goes and which machine identity it must prove.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct StreamParams {
    pub machine_id: String,
    pub session_id: String,
    pub enrollment_epoch: String,
    pub pinned_machine_attach_public_key: String,
    #[serde(default)]
    pub relay_origin: Option<String>,
    /// A direct LAN/tailnet `ws(s)://` route; preferred over the relay when present.
    #[serde(default)]
    pub direct_ws_url: Option<String>,
}

fn is_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn has_userinfo_or_fragment(url: &str) -> bool {
    let authority = url
        .split("://")
        .nth(1)
        .unwrap_or("")
        .split('/')
        .next()
        .unwrap_or("");
    authority.contains('@')
        || url.contains('#')
        || url
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b' ')
}

/// The websocket URL for an origin the page names (`http(s)://` or `ws(s)://`); a bare origin
/// gets the direct attach path.
pub fn direct_attach_url(origin: &str) -> Result<String, BridgeError> {
    let trimmed = origin.trim().trim_end_matches('/');
    if has_userinfo_or_fragment(trimmed) {
        return Err(BridgeError::InvalidRequest);
    }
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or(BridgeError::InvalidRequest)?;
    let scheme = match scheme.to_ascii_lowercase().as_str() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        _ => return Err(BridgeError::InvalidRequest),
    };
    if rest.is_empty() || rest.starts_with('/') {
        return Err(BridgeError::InvalidRequest);
    }
    let url = if rest.contains('/') {
        format!("{scheme}://{rest}")
    } else {
        format!("{scheme}://{rest}{DIRECT_ATTACH_PATH}")
    };
    Ok(url)
}

fn validate_machine(params: &StreamParams) -> Result<(), BridgeError> {
    if !is_identifier(&params.machine_id) || params.enrollment_epoch.len() > 128 {
        return Err(BridgeError::InvalidRequest);
    }
    Ok(())
}

/// Checks what a handshake binds to when the caller brings its own transport: a valid machine, and
/// a session id that is an identifier, optionally behind one `fxw1|` prefix.
pub fn validate_session(params: &StreamParams) -> Result<(), BridgeError> {
    validate_machine(params)?;
    // A machine names a WebRTC data channel session `fxw1|<uuid>`, and the handshake binds to all of it.
    let id = &params.session_id;
    if !is_identifier(id.strip_prefix("fxw1|").unwrap_or(id)) {
        return Err(BridgeError::InvalidRequest);
    }
    Ok(())
}

/// The URL to dial and the prologue session the handshake binds to.
pub fn tunnel_target(params: &StreamParams) -> Result<(String, String), BridgeError> {
    validate_machine(params)?;
    if let Some(direct) = params
        .direct_ws_url
        .as_deref()
        .filter(|url| !url.trim().is_empty())
    {
        return Ok((
            direct_attach_url(direct)?,
            DIRECT_ATTACH_SESSION_ID.to_owned(),
        ));
    }
    if !is_identifier(&params.session_id) {
        return Err(BridgeError::InvalidRequest);
    }
    let relay = params
        .relay_origin
        .as_deref()
        .ok_or(BridgeError::InvalidRequest)?
        .trim()
        .trim_end_matches('/');
    if has_userinfo_or_fragment(relay) {
        return Err(BridgeError::InvalidRequest);
    }
    // The relay is reached over TLS only; the direct route may be plain ws:// because the Noise
    // channel, not the socket, carries the confidentiality.
    let host = relay
        .strip_prefix("https://")
        .or_else(|| relay.strip_prefix("wss://"))
        .filter(|host| !host.is_empty() && !host.contains('/'))
        .ok_or(BridgeError::InvalidRequest)?;
    Ok((
        format!("wss://{host}/tunnel/opaque/{}", params.session_id),
        params.session_id.clone(),
    ))
}

pub type TunnelStream =
    SecureStream<WebSocketByteStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>>;

/// Dials the tunnel and completes the Noise IK handshake against the pinned machine key.
pub async fn open_authenticated_stream(
    params: &StreamParams,
    identity: &AttachIdentity,
    timeout: Duration,
) -> Result<TunnelStream, BridgeError> {
    let (url, prologue_session) = tunnel_target(params)?;
    tokio::time::timeout(timeout, async {
        let (socket, _) = tokio_tungstenite::connect_async(url.as_str())
            .await
            .map_err(|_| BridgeError::Unreachable)?;
        attach_opaque_session(
            socket,
            identity,
            &params.pinned_machine_attach_public_key,
            &params.machine_id,
            &prologue_session,
            &params.enrollment_epoch,
        )
        .await
        .map_err(map_attach_error)
    })
    .await
    .map_err(|_| BridgeError::Timeout)?
}

/// The receiving half of a finished handshake.
pub struct SecureReader<R> {
    inner: R,
    transport: Arc<Mutex<snow::TransportState>>,
}

impl<R: AsyncRead + Unpin> SecureReader<R> {
    /// The plaintext of the next frame, or `None` once the machine has finished the stream.
    pub async fn read(&mut self) -> Result<Option<Vec<u8>>, BridgeError> {
        let frame = read_frame_or_end(&mut self.inner, MAX_ATTACH_FRAME + 16)
            .await
            .map_err(map_attach_error)?;
        let Some(frame) = frame else {
            return Ok(None);
        };
        let mut plaintext = vec![0u8; frame.len().max(1)];
        let read = self
            .transport
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .read_message(&frame, &mut plaintext)
            .map_err(|error| map_attach_error(AttachError::DecryptFailed(error.to_string())))?;
        plaintext.truncate(read);
        Ok(Some(plaintext))
    }
}

/// The sending half of a finished handshake.
pub struct SecureWriter<W> {
    inner: W,
    transport: Arc<Mutex<snow::TransportState>>,
}

impl<W: AsyncWrite + Unpin> SecureWriter<W> {
    /// Sends `bytes` as encrypted frames. What fits one frame is never cut: the mux of
    /// `relay_mux` reads exactly one of its own frames from each.
    pub async fn write(&mut self, bytes: &[u8]) -> Result<(), BridgeError> {
        for segment in bytes.chunks(MAX_ATTACH_PLAINTEXT) {
            let mut ciphertext = vec![0u8; segment.len() + 16];
            let written = self
                .transport
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .write_message(segment, &mut ciphertext)
                .map_err(|_| BridgeError::HandshakeFailed)?;
            write_frame(&mut self.inner, &ciphertext[..written])
                .await
                .map_err(map_attach_error)?;
        }
        Ok(())
    }

    pub async fn shutdown(&mut self) {
        let _ = self.inner.shutdown().await;
    }
}

/// Splits a finished handshake into its two directions.
pub fn split_secure<S>(
    secure: SecureStream<S>,
) -> (SecureReader<ReadHalf<S>>, SecureWriter<WriteHalf<S>>)
where
    S: AsyncRead + AsyncWrite,
{
    let SecureStream { inner, transport } = secure;
    let transport = Arc::new(Mutex::new(transport));
    let (read, write) = tokio::io::split(inner);
    (
        SecureReader {
            inner: read,
            transport: Arc::clone(&transport),
        },
        SecureWriter {
            inner: write,
            transport,
        },
    )
}

/// Turns a finished handshake into a plain byte pipe: what is written to the returned half is
/// sent as encrypted frames, and decrypted frames are readable from it. Ends when either side does.
pub fn secure_byte_stream<S>(secure: SecureStream<S>) -> DuplexStream
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let (local, remote) = tokio::io::duplex(4 * SEGMENT);
    let (mut reader, mut writer) = split_secure(secure);
    let (mut app_rx, mut app_tx) = tokio::io::split(remote);
    tokio::spawn(async move {
        while let Ok(Some(plaintext)) = reader.read().await {
            if app_tx.write_all(&plaintext).await.is_err() {
                break;
            }
        }
        let _ = app_tx.shutdown().await;
    });
    tokio::spawn(async move {
        let mut buffer = vec![0u8; SEGMENT];
        loop {
            let count = match app_rx.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(count) => count,
            };
            if writer.write(&buffer[..count]).await.is_err() {
                break;
            }
        }
        writer.shutdown().await;
    });
    local
}

/// Opens a stream to the machine `params` names, as its pin allows: a key other than the pinned one
/// is refused before anything is dialed, and the key a completed handshake proved is pinned.
pub async fn open_pinned_stream(
    dir: &Path,
    identity: &AttachIdentity,
    params: &StreamParams,
    timeout: Duration,
) -> Result<TunnelStream, BridgeError> {
    pin_store(dir, params, check_pin).await?;
    let secure = open_authenticated_stream(params, identity, timeout).await?;
    pin_store(dir, params, record_pin).await?;
    Ok(secure)
}

/// Runs [`check_pin`] or [`record_pin`] for `params` off the async runtime.
pub(crate) async fn pin_store(
    dir: &Path,
    params: &StreamParams,
    step: fn(&Path, &str, &str, &str) -> Result<(), BridgeError>,
) -> Result<(), BridgeError> {
    let dir = dir.to_owned();
    let machine_id = params.machine_id.clone();
    let epoch = params.enrollment_epoch.clone();
    let key = params.pinned_machine_attach_public_key.clone();
    runtime::spawn_blocking(move || step(&dir, &machine_id, &epoch, &key))
        .await
        .map_err(|_| BridgeError::StoreFailed)?
}

/// Where the attach keys and pins live inside the app data directory.
pub fn attach_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("attach")
}

/// Loads the device identity off the async runtime (the store is synchronous file I/O).
pub async fn device_identity(dir: &Path) -> Result<AttachIdentity, BridgeError> {
    let dir = dir.to_owned();
    runtime::spawn_blocking(move || load_or_generate_identity(&dir))
        .await
        .map_err(|_| BridgeError::StoreFailed)?
}

/// The public half of this phone's attach key, for account device registration.
pub async fn client_public_key(dir: &Path) -> Result<String, BridgeError> {
    device_identity(dir)
        .await
        .map(|identity| identity.public_key)
}

/// `native_direct_probe` request, as `ui/src/remote/attachTunnel.ts` sends it.
#[derive(Debug, Clone, Deserialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct NativeDirectProbeRequest {
    pub origin: String,
    pub machine_id: String,
    pub enrollment_epoch: String,
    pub machine_attach_public_key: String,
    pub timeout_ms: u64,
}

/// A direct route whose machine proved the pinned key.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ProvenRoute {
    pub rtt_ms: u64,
    pub machine_attach_public_key: String,
}

/// `{ ok: true, rttMs, machineAttachPublicKey }` or `{ ok: false, code }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeDirectProbeResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_attach_public_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
}

impl NativeDirectProbeResponse {
    pub fn failed(error: BridgeError) -> Self {
        Self {
            ok: false,
            rtt_ms: None,
            machine_attach_public_key: None,
            code: Some(error.code()),
        }
    }
}

/// Dials `origin` directly, proves the pinned machine key with a real handshake, and closes.
/// No credential or pairing token is sent: the handshake alone is the probe.
pub async fn prove_direct_route(
    dir: &Path,
    identity: &AttachIdentity,
    request: &NativeDirectProbeRequest,
) -> Result<ProvenRoute, BridgeError> {
    check_pin(
        dir,
        &request.machine_id,
        &request.enrollment_epoch,
        &request.machine_attach_public_key,
    )?;
    let params = StreamParams {
        machine_id: request.machine_id.clone(),
        session_id: DIRECT_ATTACH_SESSION_ID.to_owned(),
        enrollment_epoch: request.enrollment_epoch.clone(),
        pinned_machine_attach_public_key: request.machine_attach_public_key.clone(),
        relay_origin: None,
        direct_ws_url: Some(request.origin.clone()),
    };
    let timeout = Duration::from_millis(request.timeout_ms.clamp(1, MAX_PROBE_TIMEOUT_MS));
    let started = Instant::now();
    let mut secure = open_authenticated_stream(&params, identity, timeout).await?;
    let rtt_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let _ = secure.inner.shutdown().await;
    record_pin(
        dir,
        &request.machine_id,
        &request.enrollment_epoch,
        &request.machine_attach_public_key,
    )?;
    Ok(ProvenRoute {
        rtt_ms,
        machine_attach_public_key: request.machine_attach_public_key.clone(),
    })
}

/// [`prove_direct_route`] as the page's JSON answer.
pub async fn probe_direct_route(
    dir: &Path,
    identity: &AttachIdentity,
    request: &NativeDirectProbeRequest,
) -> NativeDirectProbeResponse {
    match prove_direct_route(dir, identity, request).await {
        Ok(route) => NativeDirectProbeResponse {
            ok: true,
            rtt_ms: Some(route.rtt_ms),
            machine_attach_public_key: Some(route.machine_attach_public_key),
            code: None,
        },
        Err(error) => NativeDirectProbeResponse::failed(error),
    }
}

/// Forgets this phone's pin for `machine_id`. The page calls it only when the user chooses to
/// sign in again after `MACHINE_KEY_CHANGED`, which is their decision to trust the machine anew.
pub async fn forget_pin(dir: &Path, machine_id: String) -> Result<(), BridgeError> {
    if !is_identifier(&machine_id) {
        return Err(BridgeError::InvalidRequest);
    }
    let dir = dir.to_owned();
    runtime::spawn_blocking(move || clear_pin(&dir, &machine_id))
        .await
        .map_err(|_| BridgeError::StoreFailed)?
}

#[cfg(test)]
pub(crate) mod test_machine {
    //! An in-process machine: a `127.0.0.1:0` websocket listener running the real
    //! `ferryx_attach_core` Noise IK responder, then handing each secure byte pipe to `serve`.

    use super::*;
    use ferryx_attach_core::AttachResponder;
    use std::future::Future;
    use std::net::SocketAddr;

    pub(crate) async fn spawn<F, Fut>(
        machine: AttachIdentity,
        machine_id: &str,
        epoch: &str,
        serve: F,
    ) -> SocketAddr
    where
        F: Fn(DuplexStream) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        spawn_bound(machine, machine_id, epoch, |_| true, serve).await
    }

    /// A machine that admits only the phone keys `is_bound` knows, as a paired one does.
    pub(crate) async fn spawn_bound<F, Fut>(
        machine: AttachIdentity,
        machine_id: &str,
        epoch: &str,
        is_bound: impl Fn(&str) -> bool + Send + Sync + 'static,
        serve: F,
    ) -> SocketAddr
    where
        F: Fn(DuplexStream) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;
        let is_bound = Arc::new(is_bound);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind machine");
        let addr = listener.local_addr().expect("machine addr");
        let responder = Arc::new(
            AttachResponder::new(&machine, machine_id, DIRECT_ATTACH_SESSION_ID, epoch)
                .expect("responder"),
        );
        let serve = Arc::new(serve);
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let responder = Arc::clone(&responder);
                let serve = Arc::clone(&serve);
                let is_bound = Arc::clone(&is_bound);
                tokio::spawn(async move {
                    let Ok(socket) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    let Ok((secure, _)) = responder
                        .accept(WebSocketByteStream::new(socket), |key| {
                            is_bound(&STANDARD.encode(key))
                        })
                        .await
                    else {
                        return;
                    };
                    serve(secure_byte_stream(secure)).await;
                });
            }
        });
        addr
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_data_channel_session_id_is_accepted_and_nothing_else_with_a_bar() {
        let params = |session: &str| StreamParams {
            machine_id: "m1".to_owned(),
            session_id: session.to_owned(),
            enrollment_epoch: "1".to_owned(),
            pinned_machine_attach_public_key: String::new(),
            relay_origin: None,
            direct_ws_url: None,
        };
        assert!(validate_session(&params("fxw1|6f9619ff-8b86-4011-b42d-00c04fc964ff")).is_ok());
        for bad in ["fxw1|", "fxw1|a|b", "a|b", "fxw1|../x/y"] {
            assert!(validate_session(&params(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_identity_that_reads_well_never_gives_way_to_a_new_one() {
        let dir = tempfile::tempdir().expect("temp");
        let (store, aside) = (dir.path().join("attach"), dir.path().join("aside"));
        let healthy = load_or_generate_identity(&store).expect("generate");
        let is_healthy = || load_or_generate_identity(&store).expect("load") == healthy;
        let replace = |meanwhile: &dyn Fn()| {
            let mut asked = false;
            replace_damaged_identity(&store, || {
                asked = true;
                meanwhile();
                Ok(())
            })
            .expect("replace");
            asked
        };
        assert!(!replace(&|| {}));
        assert!(is_healthy());

        // A store that gives no answer.
        std::fs::rename(&store, &aside).expect("aside");
        std::fs::write(&store, b"").expect("block");
        assert!(!replace(&|| {}));
        std::fs::remove_file(&store).expect("unblock");
        std::fs::rename(&aside, &store).expect("back");
        assert!(is_healthy());

        // The first read fails and the next one is good.
        let file = store.join(IDENTITY_FILE);
        let good = std::fs::read(&file).expect("read");
        std::fs::write(&file, b"damaged").expect("damage");
        assert!(replace(&|| std::fs::write(&file, &good).expect("heal")));
        assert!(is_healthy());

        std::fs::write(&file, b"damaged").expect("damage");
        assert!(replace(&|| {}));
        assert!(!is_healthy());
        let kept = std::fs::read(store.join("attach-identity.json.damaged")).expect("kept");
        assert_eq!(kept, b"damaged");
    }

    #[test]
    fn the_identity_is_created_once_and_kept_private() {
        let dir = tempfile::tempdir().expect("temp");
        let first = load_or_generate_identity(dir.path()).expect("generate");
        let second = load_or_generate_identity(dir.path()).expect("reload");
        assert_eq!(first, second);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(IDENTITY_FILE))
                .expect("meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_closed_stream_is_a_disconnect_and_a_failed_proof_is_a_key_change() {
        assert_eq!(
            map_attach_error(AttachError::StreamClosed),
            BridgeError::Unreachable
        );
        assert_eq!(
            map_attach_error(AttachError::DecryptFailed("tag".into())),
            BridgeError::MachineKeyChanged
        );
        assert_eq!(
            map_attach_error(AttachError::HandshakeFailed("static".into())),
            BridgeError::MachineKeyChanged
        );
    }

    #[test]
    fn a_pin_is_compared_by_its_bytes() {
        let dir = tempfile::tempdir().expect("dir");
        let key = base64::engine::general_purpose::STANDARD.encode([0xfbu8; 32]);
        let other_spelling = URL_SAFE_NO_PAD.encode([0xfbu8; 32]);
        assert_ne!(key, other_spelling);
        record_pin(dir.path(), "m", "3", &key).expect("first use");
        check_pin(dir.path(), "m", "3", &other_spelling).expect("the same bytes");
        record_pin(dir.path(), "m", "3", &other_spelling).expect("the same bytes");
        let other = URL_SAFE_NO_PAD.encode([0xfau8; 32]);
        assert_eq!(
            check_pin(dir.path(), "m", "3", &other),
            Err(BridgeError::MachineKeyChanged)
        );
    }

    #[test]
    fn a_pinned_machine_key_never_silently_changes() {
        let dir = tempfile::tempdir().expect("temp");
        assert_eq!(check_pin(dir.path(), "m1", "1", "key-a"), Ok(()));
        record_pin(dir.path(), "m1", "1", "key-a").expect("pin");
        assert_eq!(check_pin(dir.path(), "m1", "1", "key-a"), Ok(()));
        assert_eq!(
            check_pin(dir.path(), "m1", "1", "key-b"),
            Err(BridgeError::MachineKeyChanged)
        );
        assert_eq!(
            record_pin(dir.path(), "m1", "1", "key-b"),
            Err(BridgeError::MachineKeyChanged)
        );
        assert_eq!(check_pin(dir.path(), "m2", "1", "key-b"), Ok(()));
    }

    #[test]
    fn a_new_key_is_accepted_only_with_a_strictly_newer_enrollment_epoch() {
        let dir = tempfile::tempdir().expect("temp");
        record_pin(dir.path(), "m1", "9", "key-a").expect("pin");

        // The same or an older epoch never replaces the key, and decimals compare by value.
        assert_eq!(
            check_pin(dir.path(), "m1", "9", "key-b"),
            Err(BridgeError::MachineKeyChanged)
        );
        assert_eq!(
            check_pin(dir.path(), "m1", "8", "key-b"),
            Err(BridgeError::MachineKeyChanged)
        );
        assert_eq!(
            record_pin(dir.path(), "m1", "8", "key-b"),
            Err(BridgeError::MachineKeyChanged)
        );

        // A re-enrollment (epoch 10 > 9) may bring a new key, which then becomes the pin.
        assert_eq!(check_pin(dir.path(), "m1", "10", "key-b"), Ok(()));
        record_pin(dir.path(), "m1", "10", "key-b").expect("re-pin");
        assert_eq!(
            check_pin(dir.path(), "m1", "10", "key-a"),
            Err(BridgeError::MachineKeyChanged)
        );
        assert_eq!(check_pin(dir.path(), "m1", "10", "key-b"), Ok(()));

        // The same key proven at an older epoch keeps the newer one.
        record_pin(dir.path(), "m1", "3", "key-b").expect("same key");
        assert_eq!(
            check_pin(dir.path(), "m1", "10", "key-c"),
            Err(BridgeError::MachineKeyChanged)
        );
        assert_eq!(check_pin(dir.path(), "m1", "11", "key-c"), Ok(()));
    }

    #[test]
    fn a_legacy_bare_key_pin_is_migrated_and_cleared_on_request() {
        let dir = tempfile::tempdir().expect("temp");
        let legacy = br#"{ "pins": { "m1": "key-a" } }"#;
        write_private(&dir.path().join(PINS_FILE), legacy).expect("legacy store");

        // A pin of unknown epoch: no epoch can replace its key, but the same key still works.
        assert_eq!(
            check_pin(dir.path(), "m1", "99", "key-b"),
            Err(BridgeError::MachineKeyChanged)
        );
        assert_eq!(check_pin(dir.path(), "m1", "4", "key-a"), Ok(()));

        // Proving the same key rewrites the entry with its epoch, which later re-enrollments beat.
        record_pin(dir.path(), "m1", "4", "key-a").expect("migrate");
        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join(PINS_FILE)).expect("read"))
                .expect("json");
        assert_eq!(
            stored["pins"]["m1"],
            serde_json::json!({ "enrollmentEpoch": "4", "attachPublicKey": "key-a" })
        );
        assert_eq!(check_pin(dir.path(), "m1", "5", "key-b"), Ok(()));

        // Signing in again forgets the pin, so the next proven key is trusted on first use.
        record_pin(dir.path(), "m2", "1", "key-x").expect("pin m2");
        clear_pin(dir.path(), "m2").expect("clear");
        assert_eq!(check_pin(dir.path(), "m2", "1", "key-y"), Ok(()));
        assert_eq!(
            check_pin(dir.path(), "m1", "4", "key-b"),
            Err(BridgeError::MachineKeyChanged)
        );
        clear_pin(dir.path(), "absent").expect("clearing an absent pin is a no-op");
    }

    #[test]
    fn tunnel_targets_are_tls_relay_or_explicit_direct_routes() {
        let params = StreamParams {
            machine_id: "m1".into(),
            session_id: "opaque-1".into(),
            enrollment_epoch: "3".into(),
            pinned_machine_attach_public_key: "k".into(),
            relay_origin: Some("https://relay.example.com/".into()),
            direct_ws_url: None,
        };
        assert_eq!(
            tunnel_target(&params),
            Ok((
                String::from("wss://relay.example.com/tunnel/opaque/opaque-1"),
                String::from("opaque-1")
            ))
        );
        // A home node is dialed on its own origin, with the session it issued.
        let home = StreamParams {
            relay_origin: Some("https://node-1.relay.example.com".into()),
            ..params.clone()
        };
        assert_eq!(
            tunnel_target(&home),
            Ok((
                String::from("wss://node-1.relay.example.com/tunnel/opaque/opaque-1"),
                String::from("opaque-1")
            ))
        );
        let plain_relay = StreamParams {
            relay_origin: Some("http://relay.example.com".into()),
            ..params.clone()
        };
        assert_eq!(
            tunnel_target(&plain_relay),
            Err(BridgeError::InvalidRequest)
        );
        let bad_session = StreamParams {
            session_id: "../x".into(),
            ..params.clone()
        };
        assert_eq!(
            tunnel_target(&bad_session),
            Err(BridgeError::InvalidRequest)
        );
        let direct = StreamParams {
            direct_ws_url: Some("http://192.168.1.5:7681".into()),
            ..params.clone()
        };
        assert_eq!(
            tunnel_target(&direct),
            Ok((
                String::from("ws://192.168.1.5:7681/api/v1/attach"),
                String::from("direct")
            ))
        );
        assert_eq!(
            direct_attach_url("wss://host.tail/api/v1/attach").as_deref(),
            Ok("wss://host.tail/api/v1/attach")
        );
        for hostile in [
            "javascript:alert(1)",
            "ws://user@host",
            "ws://host/#frag",
            "ftp://host",
            "ws://",
        ] {
            assert_eq!(
                direct_attach_url(hostile),
                Err(BridgeError::InvalidRequest),
                "{hostile}"
            );
        }
    }

    async fn echo(mut pipe: DuplexStream) {
        let mut buffer = [0u8; 1024];
        while let Ok(count) = pipe.read(&mut buffer).await {
            if count == 0 || pipe.write_all(&buffer[..count]).await.is_err() {
                break;
            }
        }
    }

    #[tokio::test]
    async fn the_direct_probe_proves_the_pinned_key_and_refuses_a_changed_one() {
        let machine = generate_attach_identity();
        let device = generate_attach_identity();
        let addr = test_machine::spawn(machine.clone(), "m1", "7", echo).await;
        let store = tempfile::tempdir().expect("temp");
        let request = NativeDirectProbeRequest {
            origin: format!("http://{addr}"),
            machine_id: "m1".into(),
            enrollment_epoch: "7".into(),
            machine_attach_public_key: machine.public_key.clone(),
            timeout_ms: 10_000,
        };
        let answer = probe_direct_route(store.path(), &device, &request).await;
        assert!(answer.ok, "{answer:?}");
        assert_eq!(
            answer.machine_attach_public_key.as_deref(),
            Some(machine.public_key.as_str())
        );
        assert!(answer.rtt_ms.is_some());
        let json = serde_json::to_value(&answer).expect("json");
        assert_eq!(json["ok"], true);
        assert!(json.get("code").is_none());

        // A responder holding a different static key cannot open message 1 and just closes the
        // socket, which reads the same as a dropped network: never proven, never pinned.
        let impostor = generate_attach_identity();
        let impostor_addr = test_machine::spawn(impostor, "m2", "7", echo).await;
        let changed = NativeDirectProbeRequest {
            origin: format!("http://{impostor_addr}"),
            machine_id: "m2".into(),
            ..request.clone()
        };
        let answer = probe_direct_route(store.path(), &device, &changed).await;
        assert_eq!(
            answer,
            NativeDirectProbeResponse::failed(BridgeError::Unreachable)
        );
        assert_eq!(
            serde_json::to_value(&answer).expect("json")["code"],
            "UNREACHABLE"
        );
        assert_eq!(
            check_pin(
                store.path(),
                "m2",
                "7",
                &generate_attach_identity().public_key
            ),
            Ok(())
        );

        // The first proven key is pinned: a request naming another key never dials.
        let other = generate_attach_identity();
        let repinned = NativeDirectProbeRequest {
            machine_attach_public_key: other.public_key,
            ..request
        };
        let answer = probe_direct_route(store.path(), &device, &repinned).await;
        assert_eq!(answer.code, Some("MACHINE_KEY_CHANGED"));
    }

    #[tokio::test]
    async fn the_secure_byte_stream_carries_bytes_both_ways() {
        let machine = generate_attach_identity();
        let device = generate_attach_identity();
        let addr = test_machine::spawn(machine.clone(), "m1", "1", echo).await;
        let params = StreamParams {
            machine_id: "m1".into(),
            session_id: DIRECT_ATTACH_SESSION_ID.into(),
            enrollment_epoch: "1".into(),
            pinned_machine_attach_public_key: machine.public_key,
            relay_origin: None,
            direct_ws_url: Some(format!("ws://{addr}")),
        };
        let secure = open_authenticated_stream(&params, &device, Duration::from_secs(10))
            .await
            .expect("attach");
        let mut pipe = secure_byte_stream(secure);
        let payload = vec![0x5au8; SEGMENT * 3 + 17];
        pipe.write_all(&payload).await.expect("write");
        let mut echoed = vec![0u8; payload.len()];
        pipe.read_exact(&mut echoed).await.expect("read");
        assert_eq!(echoed, payload);
    }
}
