//! Credential and cached device-token persistence for the Car Bridge.
//!
//! - **iOS**: Keychain generic password items (`service = "com.ferryx.mobile.car-credentials"`,
//!   accounts `"credentials"` and `"device-tokens"`, `AccessibleAfterFirstUnlockThisDeviceOnly`,
//!   `kSecAttrSynchronizable = false`). Migrates legacy
//!   `Application Support/Ferryx/carplay-credentials.json` on first load and removes it.
//! - **Android**: Calls `com.ferryx.mobile.auto.CarCredentialsStore.{load,save,clear}` with slots
//!   `"credentials"` and `"device-tokens"`, on the context [`crate::android`] keeps. A cold-start
//!   Android Auto service passes its own `Context` first ([`CarStore::android_from_jni`]).
//! - **Host / tests**: `0600` atomic temp+rename files under a configurable directory.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use ferryx_attach_core::AttachIdentity;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::{CarError, CarErrorCode};

pub const SLOT_CREDENTIALS: &str = "credentials";
pub const SLOT_DEVICE_TOKENS: &str = "device-tokens";

#[cfg(target_os = "ios")]
const IOS_KEYCHAIN_SERVICE: &str = "com.ferryx.mobile.car-credentials";

static CREDENTIALS_LOCK: Mutex<()> = Mutex::new(());

/// One machine entry synced from the user's Ferryx account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct CarAccountMachine {
    pub machine_id: String,
    pub machine_record_id: String,
    pub display_name: String,
    pub enrollment_epoch: String,
    pub attach_public_key: String,
    #[serde(default)]
    pub relay_origin: Option<String>,
    #[serde(default)]
    pub home_relay_origin: Option<String>,
    #[serde(default)]
    pub online: bool,
}

/// Persisted credentials for CarPlay, Android Auto, and native Live Voice V2.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum CarCredentials {
    Direct {
        #[serde(rename = "baseUrl")]
        base_url: String,
        token: String,
        #[serde(default)]
        label: Option<String>,
    },
    Account {
        #[serde(rename = "accountOrigin")]
        account_origin: String,
        #[serde(rename = "relayOrigin")]
        relay_origin: String,
        #[serde(rename = "accountSessionToken")]
        account_session_token: String,
        #[serde(rename = "installationId")]
        installation_id: String,
        /// The name the phone has in a machine's list of devices.
        #[serde(default, rename = "deviceName")]
        device_name: Option<String>,
        #[serde(default, rename = "holderMachineId")]
        holder_machine_id: Option<String>,
        #[serde(default, rename = "botId")]
        bot_id: Option<String>,
        #[serde(default)]
        machines: Vec<CarAccountMachine>,
    },
}

impl std::fmt::Debug for CarCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mode = match self {
            Self::Direct { .. } => "CarCredentials::Direct",
            Self::Account { .. } => "CarCredentials::Account",
        };
        formatter.debug_struct(mode).finish_non_exhaustive()
    }
}

/// Cached per-machine device bearer token obtained by exchanging a grant inside a Noise IK tunnel.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedDeviceToken {
    pub machine_id: String,
    pub enrollment_epoch: String,
    pub device_token: String,
    pub relay_origin: String,
    pub machine_attach_public_key: String,
}

impl std::fmt::Debug for CachedDeviceToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CachedDeviceToken")
            .field("machine_id", &self.machine_id)
            .field("enrollment_epoch", &self.enrollment_epoch)
            .finish_non_exhaustive()
    }
}

/// Map of cached device tokens persisted in the `"device-tokens"` slot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceTokenCache {
    #[serde(default)]
    pub tokens: BTreeMap<String, CachedDeviceToken>,
}

impl DeviceTokenCache {
    pub fn get(&self, machine_id: &str, enrollment_epoch: &str) -> Option<&CachedDeviceToken> {
        self.tokens.get(machine_id).filter(|entry| {
            entry.enrollment_epoch == enrollment_epoch && !entry.device_token.is_empty()
        })
    }

    pub fn insert(&mut self, entry: CachedDeviceToken) {
        self.tokens.insert(entry.machine_id.clone(), entry);
    }

    pub fn evict(&mut self, machine_id: &str) -> bool {
        self.tokens.remove(machine_id).is_some()
    }
}

/// Legacy `Application Support/Ferryx/carplay-credentials.json` format.
#[derive(Deserialize)]
struct LegacyCarPlayCredentialsFile {
    #[serde(rename = "baseURL")]
    base_url: String,
    token: String,
}

fn is_valid_http_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    (trimmed.starts_with("https://") || trimmed.starts_with("http://"))
        && trimmed.len() > 8
        && !trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn is_valid_token(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty() && !trimmed.chars().any(|c| c.is_control())
}

/// Validates and normalizes `CarCredentials` before persistence or network use.
pub fn validate_credentials(credentials: &CarCredentials) -> Result<CarCredentials, CarError> {
    match credentials {
        CarCredentials::Direct {
            base_url,
            token,
            label,
        } => {
            let base_url = base_url.trim().trim_end_matches('/').to_owned();
            let token = token.trim().to_owned();
            if !is_valid_http_url(&base_url) {
                return Err(CarError::invalid_request("invalid Car base URL"));
            }
            if !is_valid_token(&token) {
                return Err(CarError::invalid_request("invalid Car bearer token"));
            }
            let label = label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Ok(CarCredentials::Direct {
                base_url,
                token,
                label,
            })
        }
        CarCredentials::Account {
            account_origin,
            relay_origin,
            account_session_token,
            installation_id,
            device_name,
            holder_machine_id,
            bot_id,
            machines,
        } => {
            let account_origin = account_origin.trim().trim_end_matches('/').to_owned();
            let relay_origin = relay_origin.trim().trim_end_matches('/').to_owned();
            let account_session_token = account_session_token.trim().to_owned();
            let installation_id = installation_id.trim().to_owned();
            if !is_valid_http_url(&account_origin) {
                return Err(CarError::invalid_request("invalid account origin"));
            }
            if !is_valid_http_url(&relay_origin) {
                return Err(CarError::invalid_request("invalid relay origin"));
            }
            if !is_valid_token(&account_session_token) {
                return Err(CarError::invalid_request("invalid account session token"));
            }
            if installation_id.is_empty() || installation_id.chars().any(|c| c.is_control()) {
                return Err(CarError::invalid_request("invalid installationId"));
            }
            Ok(CarCredentials::Account {
                account_origin,
                relay_origin,
                account_session_token,
                installation_id,
                device_name: device_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                holder_machine_id: holder_machine_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                bot_id: bot_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                machines: machines.clone(),
            })
        }
    }
}

/// Parses a legacy `carplay-credentials.json` file into `CarCredentials::Direct`.
pub fn parse_legacy_direct_credentials(bytes: &[u8]) -> Result<CarCredentials, CarError> {
    let legacy: LegacyCarPlayCredentialsFile = serde_json::from_slice(bytes)
        .map_err(|_| CarError::store_failed("legacy CarPlay credentials JSON is corrupt"))?;
    validate_credentials(&CarCredentials::Direct {
        base_url: legacy.base_url,
        token: legacy.token,
        label: None,
    })
}

/// Reads and migrates a legacy `carplay-credentials.json` file if present, then removes it.
pub fn migrate_legacy_direct_file(
    legacy_path: &Path,
    save_fn: impl FnOnce(&CarCredentials) -> Result<(), CarError>,
) -> Result<Option<CarCredentials>, CarError> {
    let bytes = match std::fs::read(legacy_path) {
        Ok(bytes) => Zeroizing::new(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(CarError::store_failed(format!(
                "failed to read legacy CarPlay credentials: {err}"
            )))
        }
    };
    let migrated = parse_legacy_direct_credentials(&bytes)?;
    save_fn(&migrated)?;
    let _ = std::fs::remove_file(legacy_path);
    Ok(Some(migrated))
}

fn slot_file_name(slot: &str) -> Result<&'static str, CarError> {
    match slot {
        SLOT_CREDENTIALS => Ok("credentials.json"),
        SLOT_DEVICE_TOKENS => Ok("device-tokens.json"),
        _ => Err(CarError::invalid_request("unknown car credential slot")),
    }
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), CarError> {
    let dir = path
        .parent()
        .ok_or_else(|| CarError::store_failed("missing parent directory"))?;
    std::fs::create_dir_all(dir)
        .map_err(|e| CarError::store_failed(format!("failed to create car store dir: {e}")))?;
    let temp = dir.join(format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("car-store")
    ));

    let write_res = (|| -> std::io::Result<()> {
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&temp, path)
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&temp);
        return Err(CarError::store_failed(format!(
            "failed to write car store file: {err}"
        )));
    }
    Ok(())
}

fn read_optional_file(path: &Path) -> Result<Option<Zeroizing<Vec<u8>>>, CarError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(Zeroizing::new(bytes))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(CarError::store_failed(format!(
            "failed to read car store file: {err}"
        ))),
    }
}

fn remove_optional_file(path: &Path) -> Result<(), CarError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CarError::store_failed(format!(
            "failed to clear car store file: {err}"
        ))),
    }
}

/// Platform-backed storage handle for credentials, cached device tokens, attach identity, and pins.
#[derive(Clone)]
pub enum CarStore {
    /// Directory-backed `0600` atomic files (desktop host & unit/E2E tests).
    Dir(PathBuf),
    /// iOS Keychain + Application Support attach pin directory.
    #[cfg(target_os = "ios")]
    Ios,
    /// Android `CarCredentialsStore` + `NotificationTapBridge`.
    #[cfg(target_os = "android")]
    Android,
}

impl CarStore {
    pub fn dir(path: impl Into<PathBuf>) -> Self {
        Self::Dir(path.into())
    }

    /// The store of the running phone app.
    pub fn phone() -> Result<Self, CarError> {
        #[cfg(target_os = "ios")]
        return Ok(Self::Ios);
        #[cfg(target_os = "android")]
        return Ok(Self::Android);
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        return Err(CarError::store_failed(
            "only the phone app has a car credential store",
        ));
    }

    /// The store of a process Android Auto started, which has only this `context`.
    #[cfg(target_os = "android")]
    pub fn android_from_jni(
        env: &mut jni::JNIEnv<'_>,
        context: &jni::objects::JObject<'_>,
    ) -> Result<Self, CarError> {
        if context.is_null() {
            return Err(CarError::invalid_request("Android Context is null"));
        }
        crate::android::remember(env, context)
            .map_err(|error| CarError::store_failed(format!("Android Context: {error}")))?;
        Ok(Self::Android)
    }

    fn load_slot(&self, slot: &str) -> Result<Option<Zeroizing<Vec<u8>>>, CarError> {
        match self {
            Self::Dir(dir) => read_optional_file(&dir.join(slot_file_name(slot)?)),
            #[cfg(target_os = "ios")]
            Self::Ios => ios::load_slot(slot),
            #[cfg(target_os = "android")]
            Self::Android => android::load_slot(slot),
        }
    }

    fn save_slot(&self, slot: &str, bytes: &[u8]) -> Result<(), CarError> {
        match self {
            Self::Dir(dir) => write_private_atomic(&dir.join(slot_file_name(slot)?), bytes),
            #[cfg(target_os = "ios")]
            Self::Ios => ios::save_slot(slot, bytes),
            #[cfg(target_os = "android")]
            Self::Android => android::save_slot(slot, bytes),
        }
    }

    fn clear_slot(&self, slot: &str) -> Result<(), CarError> {
        match self {
            Self::Dir(dir) => remove_optional_file(&dir.join(slot_file_name(slot)?)),
            #[cfg(target_os = "ios")]
            Self::Ios => ios::clear_slot(slot),
            #[cfg(target_os = "android")]
            Self::Android => android::clear_slot(slot),
        }
    }

    /// Loads stored credentials. On iOS, migrates legacy `carplay-credentials.json` on first load.
    pub fn load_credentials(&self) -> Result<Option<CarCredentials>, CarError> {
        let _guard = CREDENTIALS_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(bytes) = self.load_slot(SLOT_CREDENTIALS)? {
            let parsed: CarCredentials = serde_json::from_slice(&bytes)
                .map_err(|_| CarError::store_failed("stored car credentials are corrupt"))?;
            return Ok(Some(validate_credentials(&parsed)?));
        }

        #[cfg(target_os = "ios")]
        if matches!(self, Self::Ios) {
            if let Some(legacy_path) = ios::legacy_credentials_path() {
                return migrate_legacy_direct_file(&legacy_path, |creds| {
                    let encoded = Zeroizing::new(
                        serde_json::to_vec(creds)
                            .map_err(|_| CarError::store_failed("failed to encode credentials"))?,
                    );
                    ios::save_slot(SLOT_CREDENTIALS, &encoded)
                });
            }
        }

        Ok(None)
    }

    /// Validates and persists `CarCredentials`, evicting cached device tokens if account identity changed.
    pub fn save_credentials(&self, credentials: &CarCredentials) -> Result<(), CarError> {
        let normalized = validate_credentials(credentials)?;
        let _guard = CREDENTIALS_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        let should_clear_tokens = match self.load_slot(SLOT_CREDENTIALS).ok().flatten() {
            Some(prev_bytes) => match serde_json::from_slice::<CarCredentials>(&prev_bytes).ok() {
                Some(CarCredentials::Account {
                    account_origin: prev_origin,
                    installation_id: prev_install,
                    ..
                }) => match &normalized {
                    CarCredentials::Account {
                        account_origin,
                        installation_id,
                        ..
                    } => prev_origin != *account_origin || prev_install != *installation_id,
                    CarCredentials::Direct { .. } => true,
                },
                Some(CarCredentials::Direct { .. }) => false,
                None => true,
            },
            None => false,
        };

        let encoded = Zeroizing::new(
            serde_json::to_vec(&normalized)
                .map_err(|_| CarError::store_failed("failed to encode car credentials"))?,
        );
        self.save_slot(SLOT_CREDENTIALS, &encoded)?;
        if should_clear_tokens {
            let _ = self.clear_slot(SLOT_DEVICE_TOKENS);
        }

        #[cfg(target_os = "ios")]
        if matches!(self, Self::Ios) {
            if let Some(legacy_path) = ios::legacy_credentials_path() {
                let _ = std::fs::remove_file(legacy_path);
            }
        }

        Ok(())
    }

    /// Clears stored credentials, cached device tokens, and any legacy iOS file.
    pub fn clear_all(&self) -> Result<(), CarError> {
        let _guard = CREDENTIALS_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.clear_slot(SLOT_CREDENTIALS)?;
        self.clear_slot(SLOT_DEVICE_TOKENS)?;
        #[cfg(target_os = "ios")]
        if matches!(self, Self::Ios) {
            if let Some(legacy_path) = ios::legacy_credentials_path() {
                let _ = remove_optional_file(&legacy_path);
            }
        }
        Ok(())
    }

    /// Loads cached per-machine device tokens.
    pub fn load_device_tokens(&self) -> Result<DeviceTokenCache, CarError> {
        let _guard = CREDENTIALS_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match self.load_slot(SLOT_DEVICE_TOKENS)? {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map_err(|_| CarError::store_failed("cached device token store is corrupt")),
            None => Ok(DeviceTokenCache::default()),
        }
    }

    /// Saves cached per-machine device tokens.
    pub fn save_device_tokens(&self, cache: &DeviceTokenCache) -> Result<(), CarError> {
        let _guard = CREDENTIALS_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let encoded = Zeroizing::new(
            serde_json::to_vec(cache)
                .map_err(|_| CarError::store_failed("failed to encode device token cache"))?,
        );
        self.save_slot(SLOT_DEVICE_TOKENS, &encoded)
    }

    /// Inserts or updates one cached device token entry.
    pub fn upsert_device_token(&self, entry: CachedDeviceToken) -> Result<(), CarError> {
        let _guard = CREDENTIALS_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut cache = match self.load_slot(SLOT_DEVICE_TOKENS)? {
            Some(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            None => DeviceTokenCache::default(),
        };
        cache.insert(entry);
        let encoded = Zeroizing::new(
            serde_json::to_vec(&cache)
                .map_err(|_| CarError::store_failed("failed to encode device token cache"))?,
        );
        self.save_slot(SLOT_DEVICE_TOKENS, &encoded)
    }

    /// Evicts one machine's cached device token (e.g. after HTTP 401).
    pub fn evict_device_token(&self, machine_id: &str) -> Result<(), CarError> {
        let _guard = CREDENTIALS_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut cache = match self.load_slot(SLOT_DEVICE_TOKENS)? {
            Some(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            None => DeviceTokenCache::default(),
        };
        if !cache.evict(machine_id) {
            return Ok(());
        }
        let encoded = Zeroizing::new(
            serde_json::to_vec(&cache)
                .map_err(|_| CarError::store_failed("failed to encode device token cache"))?,
        );
        self.save_slot(SLOT_DEVICE_TOKENS, &encoded)
    }

    /// Directory holding `machine-attach-pins.json` (shared with `attach_bridge`).
    pub fn attach_dir(&self) -> Result<PathBuf, CarError> {
        match self {
            Self::Dir(dir) => Ok(dir.join("attach")),
            #[cfg(target_os = "ios")]
            Self::Ios => ios::attach_dir(),
            #[cfg(target_os = "android")]
            Self::Android => android::attach_dir(),
        }
    }

    /// Loads or creates the device's X25519 attach identity, the same one on every surface.
    pub fn load_or_generate_identity(&self) -> Result<AttachIdentity, CarError> {
        crate::attach_bridge::load_or_generate_identity(&self.attach_dir()?)
            .map_err(CarError::from_bridge)
    }
}

/// Direct error helper for missing credentials.
pub fn require_credentials(store: &CarStore) -> Result<CarCredentials, CarError> {
    store.load_credentials()?.ok_or_else(|| {
        CarError::new(
            CarErrorCode::NotSignedIn,
            "Sign in to Ferryx on your phone to use this screen.",
        )
    })
}

#[cfg(target_os = "ios")]
mod ios {
    use std::path::PathBuf;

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

    use super::IOS_KEYCHAIN_SERVICE;
    use crate::car_bridge::CarError;
    use crate::platform::{app_data_dir, application_support_dir};

    fn key(constant: CFStringRef) -> CFString {
        // SAFETY: Security.framework constants are immortal CFStrings.
        unsafe { CFString::wrap_under_get_rule(constant) }
    }

    fn item_query(account: &str) -> Vec<(CFString, CFType)> {
        vec![
            (
                key(unsafe { kSecClass }),
                key(unsafe { kSecClassGenericPassword }).as_CFType(),
            ),
            (
                key(unsafe { kSecAttrService }),
                CFString::new(IOS_KEYCHAIN_SERVICE).as_CFType(),
            ),
            (
                key(unsafe { kSecAttrAccount }),
                CFString::new(account).as_CFType(),
            ),
            (
                key(unsafe { kSecAttrSynchronizable }),
                CFBoolean::false_value().as_CFType(),
            ),
        ]
    }

    pub(super) fn load_slot(slot: &str) -> Result<Option<Zeroizing<Vec<u8>>>, CarError> {
        let mut query = item_query(slot);
        query.push((
            key(unsafe { kSecReturnData }),
            CFBoolean::true_value().as_CFType(),
        ));
        let query = CFDictionary::from_CFType_pairs(&query);
        let mut result: CFTypeRef = std::ptr::null();
        // SAFETY: valid query dictionary and out pointer; accessibility class requires no UI prompt.
        let status = unsafe { SecItemCopyMatching(query.as_concrete_TypeRef(), &mut result) };
        if status == errSecItemNotFound {
            return Ok(None);
        }
        if status != errSecSuccess || result.is_null() {
            return Err(CarError::store_failed(format!(
                "iOS Keychain read failed ({status})"
            )));
        }
        // SAFETY: with kSecReturnData the returned CFTypeRef is an owned CFData.
        let data = unsafe { CFData::wrap_under_create_rule(result as CFDataRef) };
        Ok(Some(Zeroizing::new(data.bytes().to_vec())))
    }

    pub(super) fn save_slot(slot: &str, bytes: &[u8]) -> Result<(), CarError> {
        let access = SecAccessControl::create_with_protection(
            Some(ProtectionMode::AccessibleAfterFirstUnlockThisDeviceOnly),
            0,
        )
        .map_err(|_| CarError::store_failed("iOS Keychain access control creation failed"))?;
        let existing = CFDictionary::from_CFType_pairs(&item_query(slot));
        // SAFETY: valid query dictionary; deleting a missing item is harmless.
        let _ = unsafe { SecItemDelete(existing.as_concrete_TypeRef()) };

        let mut attributes = item_query(slot);
        attributes.push((
            key(unsafe { kSecValueData }),
            CFData::from_buffer(bytes).as_CFType(),
        ));
        attributes.push((key(unsafe { kSecAttrAccessControl }), access.as_CFType()));
        let attributes = CFDictionary::from_CFType_pairs(&attributes);
        // SAFETY: valid attribute dictionary; no result requested.
        let status = unsafe { SecItemAdd(attributes.as_concrete_TypeRef(), std::ptr::null_mut()) };
        if status == errSecSuccess {
            Ok(())
        } else {
            Err(CarError::store_failed(format!(
                "iOS Keychain write failed ({status})"
            )))
        }
    }

    pub(super) fn clear_slot(slot: &str) -> Result<(), CarError> {
        let query = CFDictionary::from_CFType_pairs(&item_query(slot));
        // SAFETY: valid query dictionary.
        let status = unsafe { SecItemDelete(query.as_concrete_TypeRef()) };
        if status == errSecSuccess || status == errSecItemNotFound {
            Ok(())
        } else {
            Err(CarError::store_failed(format!(
                "iOS Keychain delete failed ({status})"
            )))
        }
    }

    pub(super) fn legacy_credentials_path() -> Option<PathBuf> {
        application_support_dir().map(|dir| dir.join("Ferryx").join("carplay-credentials.json"))
    }

    pub(super) fn attach_dir() -> Result<PathBuf, CarError> {
        app_data_dir()
            .map(|dir| crate::attach_bridge::attach_dir(&dir))
            .map_err(|error| CarError::store_failed(error.to_string()))
    }
}

#[cfg(target_os = "android")]
mod android {
    use std::path::PathBuf;

    use jni::objects::{JByteArray, JClass, JObject, JValue};
    use jni::JNIEnv;
    use zeroize::Zeroizing;

    use crate::android::{directory, BridgeCallError};
    use crate::car_bridge::{with_app_class, CarError};

    const CREDENTIALS_STORE_CLASS: &str = "com.ferryx.mobile.auto.CarCredentialsStore";

    fn with_store<T>(
        work: impl for<'local> FnOnce(
            &mut JNIEnv<'local>,
            &JClass<'local>,
            &JObject<'static>,
        ) -> jni::errors::Result<T>,
    ) -> Result<T, CarError> {
        with_app_class(CREDENTIALS_STORE_CLASS, work)
    }

    pub(super) fn load_slot(slot: &str) -> Result<Option<Zeroizing<Vec<u8>>>, CarError> {
        with_store(|env, class, context| {
            let j_slot = env.new_string(slot)?;
            let value = env
                .call_static_method(
                    class,
                    "load",
                    "(Landroid/content/Context;Ljava/lang/String;)[B",
                    &[JValue::Object(context), JValue::Object(&j_slot)],
                )?
                .l()?;
            if value.is_null() {
                return Ok(None);
            }
            let array = JByteArray::from(value);
            let bytes = Zeroizing::new(env.convert_byte_array(&array)?);
            let zeros = vec![0i8; bytes.len()];
            let _ = env.set_byte_array_region(&array, 0, &zeros);
            Ok(Some(bytes))
        })
    }

    pub(super) fn save_slot(slot: &str, bytes: &[u8]) -> Result<(), CarError> {
        with_store(|env, class, context| {
            let j_slot = env.new_string(slot)?;
            let j_bytes = env.byte_array_from_slice(bytes)?;
            env.call_static_method(
                class,
                "save",
                "(Landroid/content/Context;Ljava/lang/String;[B)V",
                &[
                    JValue::Object(context),
                    JValue::Object(&j_slot),
                    JValue::Object(&j_bytes),
                ],
            )?;
            let zeros = vec![0i8; bytes.len()];
            let _ = env.set_byte_array_region(&j_bytes, 0, &zeros);
            Ok(())
        })
    }

    pub(super) fn clear_slot(slot: &str) -> Result<(), CarError> {
        with_store(|env, class, context| {
            let j_slot = env.new_string(slot)?;
            env.call_static_method(
                class,
                "clear",
                "(Landroid/content/Context;Ljava/lang/String;)V",
                &[JValue::Object(context), JValue::Object(&j_slot)],
            )?;
            Ok(())
        })
    }

    pub(super) fn attach_dir() -> Result<PathBuf, CarError> {
        let unresolved = |error: BridgeCallError| {
            CarError::store_failed(format!("failed to resolve Android attach dir: {error}"))
        };
        let dir = match directory("getNoBackupFilesDir").map_err(unresolved)? {
            Some(dir) => Some(dir),
            None => directory("getFilesDir").map_err(unresolved)?,
        };
        dir.map(|dir| dir.join("ferryx-attach"))
            .ok_or_else(|| CarError::store_failed("Android files dir is null"))
    }
}
