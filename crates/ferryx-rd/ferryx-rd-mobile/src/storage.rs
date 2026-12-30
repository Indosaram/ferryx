use ferryx_rd_app::{PairingRecord, PairingStoreError};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use thiserror::Error;

const PAIRING_KEY_PREFIX: &str = "ferryx_rd_pairing_";

#[derive(Debug, Error)]
pub enum SecureStorageError {
    #[error("secure item not found: {0}")]
    NotFound(String),
    #[error("keystore or keychain access failure: {0}")]
    PlatformError(String),
    #[error("pairing store error: {0}")]
    PairingError(#[from] PairingStoreError),
    #[error("serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
}

pub trait SecureStorageBackend: Send + Sync {
    fn store_secret(&self, key: &str, secret: &[u8]) -> Result<(), SecureStorageError>;
    fn retrieve_secret(&self, key: &str) -> Result<Option<Vec<u8>>, SecureStorageError>;
    fn delete_secret(&self, key: &str) -> Result<(), SecureStorageError>;
    fn list_keys(&self) -> Result<Vec<String>, SecureStorageError>;

    /// Store a secret with an optional human-readable label (e.g. Keychain `kSecAttrLabel`).
    /// Backends without separate label metadata fall back to `store_secret`.
    fn store_secret_with_label(
        &self,
        key: &str,
        secret: &[u8],
        _label: Option<&str>,
    ) -> Result<(), SecureStorageError> {
        self.store_secret(key, secret)
    }

    /// List `(key, optional_label)` pairs in a single backend round-trip.
    /// Backends without label metadata return `(key, None)`.
    fn list_keys_with_labels(&self) -> Result<Vec<(String, Option<String>)>, SecureStorageError> {
        Ok(self.list_keys()?.into_iter().map(|k| (k, None)).collect())
    }
}

#[derive(Default)]
pub struct MockSecureStorage {
    vault: Arc<Mutex<HashMap<String, Vec<u8>>>>,
}

impl MockSecureStorage {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecureStorageBackend for MockSecureStorage {
    fn store_secret(&self, key: &str, secret: &[u8]) -> Result<(), SecureStorageError> {
        let mut vault = self
            .vault
            .lock()
            .map_err(|e| SecureStorageError::PlatformError(e.to_string()))?;
        vault.insert(key.to_string(), secret.to_vec());
        Ok(())
    }

    fn retrieve_secret(&self, key: &str) -> Result<Option<Vec<u8>>, SecureStorageError> {
        let vault = self
            .vault
            .lock()
            .map_err(|e| SecureStorageError::PlatformError(e.to_string()))?;
        Ok(vault.get(key).cloned())
    }

    fn delete_secret(&self, key: &str) -> Result<(), SecureStorageError> {
        let mut vault = self
            .vault
            .lock()
            .map_err(|e| SecureStorageError::PlatformError(e.to_string()))?;
        vault.remove(key);
        Ok(())
    }

    fn list_keys(&self) -> Result<Vec<String>, SecureStorageError> {
        let vault = self
            .vault
            .lock()
            .map_err(|e| SecureStorageError::PlatformError(e.to_string()))?;
        Ok(vault.keys().cloned().collect())
    }
}

#[derive(Default)]
struct PairingCache {
    /// Cached valid pairing records keyed by `record.id`.
    by_id: HashMap<String, PairingRecord>,
    /// True once `load_all` has hydrated the full set of valid records from the backend.
    all_loaded: bool,
}

pub struct MobilePairingStore {
    backend: Box<dyn SecureStorageBackend>,
    cache: RwLock<PairingCache>,
}

impl MobilePairingStore {
    pub fn new(backend: Box<dyn SecureStorageBackend>) -> Self {
        Self {
            backend,
            cache: RwLock::new(PairingCache::default()),
        }
    }

    pub fn invalidate_cache(&self) {
        let mut cache = self.cache.write().unwrap_or_else(|e| e.into_inner());
        cache.by_id.clear();
        cache.all_loaded = false;
    }

    pub fn save_record(&self, record: &PairingRecord) -> Result<(), SecureStorageError> {
        record.key_array()?;
        let serialized = serde_json::to_vec(record)?;
        let key = format!("{PAIRING_KEY_PREFIX}{}", record.id);
        self.backend
            .store_secret_with_label(&key, &serialized, Some(&record.name))?;
        let mut cache = self.cache.write().unwrap_or_else(|e| e.into_inner());
        cache.by_id.insert(record.id.clone(), record.clone());
        Ok(())
    }

    pub fn load_record(&self, id: &str) -> Result<Option<PairingRecord>, SecureStorageError> {
        {
            let cache = self.cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(record) = cache.by_id.get(id) {
                return Ok(Some(record.clone()));
            }
            if cache.all_loaded {
                return Ok(None);
            }
        }
        let key = format!("{PAIRING_KEY_PREFIX}{id}");
        match self.backend.retrieve_secret(&key)? {
            Some(bytes) => {
                let record: PairingRecord = serde_json::from_slice(&bytes)?;
                record.key_array()?;
                let mut cache = self.cache.write().unwrap_or_else(|e| e.into_inner());
                cache.by_id.insert(id.to_string(), record.clone());
                Ok(Some(record))
            }
            None => Ok(None),
        }
    }

    pub fn delete_record(&self, id: &str) -> Result<(), SecureStorageError> {
        let key = format!("{PAIRING_KEY_PREFIX}{id}");
        self.backend.delete_secret(&key)?;
        let mut cache = self.cache.write().unwrap_or_else(|e| e.into_inner());
        cache.by_id.remove(id);
        Ok(())
    }

    pub fn load_all(&self) -> Result<Vec<PairingRecord>, SecureStorageError> {
        {
            let cache = self.cache.read().unwrap_or_else(|e| e.into_inner());
            if cache.all_loaded {
                return Ok(cache.by_id.values().cloned().collect());
            }
        }
        let mut records = Vec::new();
        let mut hydrated = HashMap::new();
        for key in self.backend.list_keys()? {
            if let Some(id) = key.strip_prefix(PAIRING_KEY_PREFIX) {
                let cached = {
                    let cache = self.cache.read().unwrap_or_else(|e| e.into_inner());
                    cache.by_id.get(id).cloned()
                };
                if let Some(record) = cached {
                    hydrated.insert(record.id.clone(), record.clone());
                    records.push(record);
                } else if let Some(bytes) = self.backend.retrieve_secret(&key)? {
                    if let Ok(record) = serde_json::from_slice::<PairingRecord>(&bytes) {
                        if record.key_array().is_ok() {
                            hydrated.insert(record.id.clone(), record.clone());
                            records.push(record);
                        }
                    }
                }
            }
        }
        let mut cache = self.cache.write().unwrap_or_else(|e| e.into_inner());
        cache.by_id = hydrated;
        cache.all_loaded = true;
        Ok(records)
    }

    pub fn find_by_host(
        &self,
        host_name: &str,
    ) -> Result<Option<PairingRecord>, SecureStorageError> {
        // 1. Check in-memory cache first (0 backend calls on warm hit).
        {
            let cache = self.cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(record) = cache.by_id.get(host_name) {
                return Ok(Some(record.clone()));
            }
            if let Some(record) = cache
                .by_id
                .values()
                .find(|record| record.name.eq_ignore_ascii_case(host_name))
            {
                return Ok(Some(record.clone()));
            }
            if cache.all_loaded {
                return Ok(None);
            }
        }

        // 2. O(1) direct ID lookup (1 backend call instead of 1 + N).
        match self.load_record(host_name) {
            Ok(Some(record)) => return Ok(Some(record)),
            Ok(None)
            | Err(SecureStorageError::Serialization(_))
            | Err(SecureStorageError::PairingError(_)) => {}
            Err(err) => return Err(err),
        }

        // 3. Single-round-trip attribute/label scan: fetch only matching labels
        //    first, then fall back to legacy unlabeled entries if needed.
        let entries = self.backend.list_keys_with_labels()?;
        let mut unlabeled_keys = Vec::new();
        for (key, label) in entries {
            if !key.starts_with(PAIRING_KEY_PREFIX) {
                continue;
            }
            match label {
                Some(ref lbl) if lbl.eq_ignore_ascii_case(host_name) => {
                    if let Some(bytes) = self.backend.retrieve_secret(&key)? {
                        if let Ok(record) = serde_json::from_slice::<PairingRecord>(&bytes) {
                            if record.key_array().is_ok() {
                                let matched = record.name.eq_ignore_ascii_case(host_name)
                                    || record.id == host_name;
                                let mut cache =
                                    self.cache.write().unwrap_or_else(|e| e.into_inner());
                                cache.by_id.insert(record.id.clone(), record.clone());
                                if matched {
                                    return Ok(Some(record));
                                }
                            }
                        }
                    }
                }
                Some(_) => {}
                None => unlabeled_keys.push(key),
            }
        }

        for key in unlabeled_keys {
            if let Some(bytes) = self.backend.retrieve_secret(&key)? {
                if let Ok(record) = serde_json::from_slice::<PairingRecord>(&bytes) {
                    if record.key_array().is_ok() {
                        let matched =
                            record.name.eq_ignore_ascii_case(host_name) || record.id == host_name;
                        let mut cache = self.cache.write().unwrap_or_else(|e| e.into_inner());
                        cache.by_id.insert(record.id.clone(), record.clone());
                        if matched {
                            return Ok(Some(record));
                        }
                    }
                }
            }
        }

        Ok(None)
    }

    #[cfg(any(target_os = "ios", target_os = "macos"))]
    pub fn default_keychain() -> Self {
        Self::new(Box::new(IosKeychainStorage::new("app.ferryx.rd.pairing")))
    }

    #[cfg(not(any(target_os = "ios", target_os = "macos")))]
    pub fn default_keychain() -> Self {
        Self::new(Box::new(MockSecureStorage::new()))
    }
}

#[cfg(any(target_os = "ios", target_os = "macos"))]
mod security_ffi {
    use std::os::raw::c_void;

    pub type CFTypeRef = *const c_void;
    pub type CFStringRef = *const c_void;
    pub type CFDataRef = *const c_void;
    pub type CFDictionaryRef = *const c_void;
    pub type CFArrayRef = *const c_void;
    pub type CFIndex = isize;
    pub type OSStatus = i32;

    pub const ERR_SEC_SUCCESS: OSStatus = 0;
    pub const ERR_SEC_ITEM_NOT_FOUND: OSStatus = -25300;
    pub const ERR_SEC_DUPLICATE_ITEM: OSStatus = -25299;

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        pub static kSecClass: CFStringRef;
        pub static kSecClassGenericPassword: CFTypeRef;
        pub static kSecAttrService: CFStringRef;
        pub static kSecAttrAccount: CFStringRef;
        pub static kSecAttrLabel: CFStringRef;
        pub static kSecValueData: CFStringRef;
        pub static kSecReturnData: CFStringRef;
        pub static kSecReturnAttributes: CFStringRef;
        pub static kSecMatchLimit: CFStringRef;
        pub static kSecMatchLimitOne: CFTypeRef;
        pub static kSecMatchLimitAll: CFTypeRef;
        pub static kSecAttrAccessible: CFStringRef;
        pub static kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly: CFTypeRef;

        pub fn SecItemAdd(attributes: CFDictionaryRef, result: *mut CFTypeRef) -> OSStatus;
        pub fn SecItemCopyMatching(query: CFDictionaryRef, result: *mut CFTypeRef) -> OSStatus;
        pub fn SecItemUpdate(
            query: CFDictionaryRef,
            attributesToUpdate: CFDictionaryRef,
        ) -> OSStatus;
        pub fn SecItemDelete(query: CFDictionaryRef) -> OSStatus;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        pub static kCFBooleanTrue: CFTypeRef;
        pub static kCFTypeDictionaryKeyCallBacks: c_void;
        pub static kCFTypeDictionaryValueCallBacks: c_void;

        pub fn CFStringCreateWithBytes(
            alloc: CFTypeRef,
            bytes: *const u8,
            numBytes: CFIndex,
            encoding: u32,
            isExternalRepresentation: u8,
        ) -> CFStringRef;
        pub fn CFDataCreate(alloc: CFTypeRef, bytes: *const u8, length: CFIndex) -> CFDataRef;
        pub fn CFDataGetLength(theData: CFDataRef) -> CFIndex;
        pub fn CFDataGetBytePtr(theData: CFDataRef) -> *const u8;
        pub fn CFDictionaryCreate(
            alloc: CFTypeRef,
            keys: *const CFTypeRef,
            values: *const CFTypeRef,
            numValues: CFIndex,
            keyCallBacks: *const c_void,
            valueCallBacks: *const c_void,
        ) -> CFDictionaryRef;
        pub fn CFDictionaryGetValue(theDict: CFDictionaryRef, theKey: CFTypeRef) -> CFTypeRef;
        pub fn CFArrayGetCount(theArray: CFArrayRef) -> CFIndex;
        pub fn CFArrayGetValueAtIndex(theArray: CFArrayRef, idx: CFIndex) -> CFTypeRef;
        pub fn CFStringGetCString(
            theString: CFStringRef,
            buffer: *mut u8,
            bufferSize: CFIndex,
            encoding: u32,
        ) -> u8;
        pub fn CFStringGetLength(theString: CFStringRef) -> CFIndex;
        pub fn CFRelease(cf: CFTypeRef);
    }
    pub const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
}

#[cfg(any(target_os = "ios", target_os = "macos"))]
struct CfWrapper<T>(*const T);

#[cfg(any(target_os = "ios", target_os = "macos"))]
impl<T> Drop for CfWrapper<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                security_ffi::CFRelease(self.0 as security_ffi::CFTypeRef);
            }
        }
    }
}

#[cfg(any(target_os = "ios", target_os = "macos"))]
fn make_cf_string(s: &str) -> Option<CfWrapper<std::os::raw::c_void>> {
    unsafe {
        let cf = security_ffi::CFStringCreateWithBytes(
            std::ptr::null(),
            s.as_ptr(),
            s.len() as isize,
            security_ffi::K_CF_STRING_ENCODING_UTF8,
            0,
        );
        if cf.is_null() {
            None
        } else {
            Some(CfWrapper(cf))
        }
    }
}

#[cfg(any(target_os = "ios", target_os = "macos"))]
fn make_cf_data(bytes: &[u8]) -> Option<CfWrapper<std::os::raw::c_void>> {
    unsafe {
        let cf = security_ffi::CFDataCreate(std::ptr::null(), bytes.as_ptr(), bytes.len() as isize);
        if cf.is_null() {
            None
        } else {
            Some(CfWrapper(cf))
        }
    }
}

#[cfg(any(target_os = "ios", target_os = "macos"))]
fn make_cf_dictionary(
    pairs: &[(security_ffi::CFTypeRef, security_ffi::CFTypeRef)],
) -> Option<CfWrapper<std::os::raw::c_void>> {
    let mut keys = Vec::with_capacity(pairs.len());
    let mut values = Vec::with_capacity(pairs.len());
    for (k, v) in pairs {
        keys.push(*k);
        values.push(*v);
    }
    unsafe {
        let dict = security_ffi::CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            pairs.len() as isize,
            &security_ffi::kCFTypeDictionaryKeyCallBacks as *const _ as *const _,
            &security_ffi::kCFTypeDictionaryValueCallBacks as *const _ as *const _,
        );
        if dict.is_null() {
            None
        } else {
            Some(CfWrapper(dict))
        }
    }
}

#[cfg(any(target_os = "ios", target_os = "macos"))]
fn cf_data_to_vec(data: security_ffi::CFDataRef) -> Vec<u8> {
    unsafe {
        let len = security_ffi::CFDataGetLength(data) as usize;
        let ptr = security_ffi::CFDataGetBytePtr(data);
        if ptr.is_null() || len == 0 {
            return Vec::new();
        }
        std::slice::from_raw_parts(ptr, len).to_vec()
    }
}

#[cfg(any(target_os = "ios", target_os = "macos"))]
fn cf_string_to_string(s: security_ffi::CFStringRef) -> Option<String> {
    unsafe {
        let len = security_ffi::CFStringGetLength(s);
        let max_len = len * 4 + 1;
        let mut buf = vec![0u8; max_len as usize];
        if security_ffi::CFStringGetCString(
            s,
            buf.as_mut_ptr(),
            max_len,
            security_ffi::K_CF_STRING_ENCODING_UTF8,
        ) != 0
        {
            let nul_idx = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            String::from_utf8(buf[..nul_idx].to_vec()).ok()
        } else {
            None
        }
    }
}

#[cfg(any(target_os = "ios", target_os = "macos"))]
#[derive(Debug, Clone)]
pub struct IosKeychainStorage {
    service: String,
}

#[cfg(any(target_os = "ios", target_os = "macos"))]
impl IosKeychainStorage {
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }

    fn store_secret_inner(
        &self,
        key: &str,
        secret: &[u8],
        label: Option<&str>,
    ) -> Result<(), SecureStorageError> {
        unsafe {
            let service_cf = make_cf_string(&self.service).ok_or_else(|| {
                SecureStorageError::PlatformError("Failed to allocate CFString for service".into())
            })?;
            let account_cf = make_cf_string(key).ok_or_else(|| {
                SecureStorageError::PlatformError("Failed to allocate CFString for account".into())
            })?;
            let data_cf = make_cf_data(secret).ok_or_else(|| {
                SecureStorageError::PlatformError("Failed to allocate CFData for secret".into())
            })?;
            let label_cf = match label {
                Some(lbl) => Some(make_cf_string(lbl).ok_or_else(|| {
                    SecureStorageError::PlatformError(
                        "Failed to allocate CFString for label".into(),
                    )
                })?),
                None => None,
            };

            let mut pairs = vec![
                (
                    security_ffi::kSecClass as security_ffi::CFTypeRef,
                    security_ffi::kSecClassGenericPassword,
                ),
                (
                    security_ffi::kSecAttrService as security_ffi::CFTypeRef,
                    service_cf.0,
                ),
                (
                    security_ffi::kSecAttrAccount as security_ffi::CFTypeRef,
                    account_cf.0,
                ),
                (
                    security_ffi::kSecValueData as security_ffi::CFTypeRef,
                    data_cf.0,
                ),
                (
                    security_ffi::kSecAttrAccessible as security_ffi::CFTypeRef,
                    security_ffi::kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
                ),
            ];
            if let Some(ref lbl_cf) = label_cf {
                pairs.push((
                    security_ffi::kSecAttrLabel as security_ffi::CFTypeRef,
                    lbl_cf.0,
                ));
            }
            let dict = make_cf_dictionary(&pairs).ok_or_else(|| {
                SecureStorageError::PlatformError("Failed to allocate CFDictionary".into())
            })?;

            let status = security_ffi::SecItemAdd(dict.0, std::ptr::null_mut());
            if status == security_ffi::ERR_SEC_DUPLICATE_ITEM {
                let query_pairs = [
                    (
                        security_ffi::kSecClass as security_ffi::CFTypeRef,
                        security_ffi::kSecClassGenericPassword,
                    ),
                    (
                        security_ffi::kSecAttrService as security_ffi::CFTypeRef,
                        service_cf.0,
                    ),
                    (
                        security_ffi::kSecAttrAccount as security_ffi::CFTypeRef,
                        account_cf.0,
                    ),
                ];
                let query_dict = make_cf_dictionary(&query_pairs).ok_or_else(|| {
                    SecureStorageError::PlatformError(
                        "Failed to allocate query CFDictionary".into(),
                    )
                })?;
                let mut update_pairs = vec![(
                    security_ffi::kSecValueData as security_ffi::CFTypeRef,
                    data_cf.0,
                )];
                if let Some(ref lbl_cf) = label_cf {
                    update_pairs.push((
                        security_ffi::kSecAttrLabel as security_ffi::CFTypeRef,
                        lbl_cf.0,
                    ));
                }
                let update_dict = make_cf_dictionary(&update_pairs).ok_or_else(|| {
                    SecureStorageError::PlatformError(
                        "Failed to allocate update CFDictionary".into(),
                    )
                })?;

                let update_status = security_ffi::SecItemUpdate(query_dict.0, update_dict.0);
                if update_status != security_ffi::ERR_SEC_SUCCESS {
                    return Err(SecureStorageError::PlatformError(format!(
                        "SecItemUpdate failed: OSStatus {update_status}"
                    )));
                }
                Ok(())
            } else if status != security_ffi::ERR_SEC_SUCCESS {
                Err(SecureStorageError::PlatformError(format!(
                    "SecItemAdd failed: OSStatus {status}"
                )))
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(any(target_os = "ios", target_os = "macos"))]
impl SecureStorageBackend for IosKeychainStorage {
    fn store_secret(&self, key: &str, secret: &[u8]) -> Result<(), SecureStorageError> {
        self.store_secret_inner(key, secret, None)
    }

    fn store_secret_with_label(
        &self,
        key: &str,
        secret: &[u8],
        label: Option<&str>,
    ) -> Result<(), SecureStorageError> {
        self.store_secret_inner(key, secret, label)
    }

    fn retrieve_secret(&self, key: &str) -> Result<Option<Vec<u8>>, SecureStorageError> {
        unsafe {
            let service_cf = make_cf_string(&self.service).ok_or_else(|| {
                SecureStorageError::PlatformError("Failed to allocate CFString for service".into())
            })?;
            let account_cf = make_cf_string(key).ok_or_else(|| {
                SecureStorageError::PlatformError("Failed to allocate CFString for account".into())
            })?;

            let query_pairs = [
                (
                    security_ffi::kSecClass as security_ffi::CFTypeRef,
                    security_ffi::kSecClassGenericPassword,
                ),
                (
                    security_ffi::kSecAttrService as security_ffi::CFTypeRef,
                    service_cf.0,
                ),
                (
                    security_ffi::kSecAttrAccount as security_ffi::CFTypeRef,
                    account_cf.0,
                ),
                (
                    security_ffi::kSecReturnData as security_ffi::CFTypeRef,
                    security_ffi::kCFBooleanTrue,
                ),
                (
                    security_ffi::kSecMatchLimit as security_ffi::CFTypeRef,
                    security_ffi::kSecMatchLimitOne,
                ),
            ];
            let query = make_cf_dictionary(&query_pairs).ok_or_else(|| {
                SecureStorageError::PlatformError("Failed to allocate CFDictionary".into())
            })?;

            let mut result: security_ffi::CFTypeRef = std::ptr::null();
            let status = security_ffi::SecItemCopyMatching(query.0, &mut result);
            if status == security_ffi::ERR_SEC_ITEM_NOT_FOUND {
                return Ok(None);
            }
            if status != security_ffi::ERR_SEC_SUCCESS {
                return Err(SecureStorageError::PlatformError(format!(
                    "SecItemCopyMatching failed: OSStatus {status}"
                )));
            }
            if result.is_null() {
                return Ok(None);
            }
            let wrapper = CfWrapper(result);
            let bytes = cf_data_to_vec(wrapper.0);
            Ok(Some(bytes))
        }
    }

    fn delete_secret(&self, key: &str) -> Result<(), SecureStorageError> {
        unsafe {
            let service_cf = make_cf_string(&self.service).ok_or_else(|| {
                SecureStorageError::PlatformError("Failed to allocate CFString for service".into())
            })?;
            let account_cf = make_cf_string(key).ok_or_else(|| {
                SecureStorageError::PlatformError("Failed to allocate CFString for account".into())
            })?;

            let query_pairs = [
                (
                    security_ffi::kSecClass as security_ffi::CFTypeRef,
                    security_ffi::kSecClassGenericPassword,
                ),
                (
                    security_ffi::kSecAttrService as security_ffi::CFTypeRef,
                    service_cf.0,
                ),
                (
                    security_ffi::kSecAttrAccount as security_ffi::CFTypeRef,
                    account_cf.0,
                ),
            ];
            let query = make_cf_dictionary(&query_pairs).ok_or_else(|| {
                SecureStorageError::PlatformError("Failed to allocate CFDictionary".into())
            })?;

            let status = security_ffi::SecItemDelete(query.0);
            if status == security_ffi::ERR_SEC_SUCCESS
                || status == security_ffi::ERR_SEC_ITEM_NOT_FOUND
            {
                Ok(())
            } else {
                Err(SecureStorageError::PlatformError(format!(
                    "SecItemDelete failed: OSStatus {status}"
                )))
            }
        }
    }

    fn list_keys(&self) -> Result<Vec<String>, SecureStorageError> {
        Ok(self
            .list_keys_with_labels()?
            .into_iter()
            .map(|(k, _)| k)
            .collect())
    }

    fn list_keys_with_labels(&self) -> Result<Vec<(String, Option<String>)>, SecureStorageError> {
        unsafe {
            let service_cf = make_cf_string(&self.service).ok_or_else(|| {
                SecureStorageError::PlatformError("Failed to allocate CFString for service".into())
            })?;

            let query_pairs = [
                (
                    security_ffi::kSecClass as security_ffi::CFTypeRef,
                    security_ffi::kSecClassGenericPassword,
                ),
                (
                    security_ffi::kSecAttrService as security_ffi::CFTypeRef,
                    service_cf.0,
                ),
                (
                    security_ffi::kSecReturnAttributes as security_ffi::CFTypeRef,
                    security_ffi::kCFBooleanTrue,
                ),
                (
                    security_ffi::kSecMatchLimit as security_ffi::CFTypeRef,
                    security_ffi::kSecMatchLimitAll,
                ),
            ];
            let query = make_cf_dictionary(&query_pairs).ok_or_else(|| {
                SecureStorageError::PlatformError("Failed to allocate CFDictionary".into())
            })?;

            let mut result: security_ffi::CFTypeRef = std::ptr::null();
            let status = security_ffi::SecItemCopyMatching(query.0, &mut result);
            if status == security_ffi::ERR_SEC_ITEM_NOT_FOUND {
                return Ok(Vec::new());
            }
            if status != security_ffi::ERR_SEC_SUCCESS {
                return Err(SecureStorageError::PlatformError(format!(
                    "SecItemCopyMatching list failed: OSStatus {status}"
                )));
            }
            if result.is_null() {
                return Ok(Vec::new());
            }
            let wrapper = CfWrapper(result);
            let count = security_ffi::CFArrayGetCount(wrapper.0);
            let mut entries = Vec::with_capacity(count as usize);
            for i in 0..count {
                let dict = security_ffi::CFArrayGetValueAtIndex(wrapper.0, i);
                if !dict.is_null() {
                    let account_val = security_ffi::CFDictionaryGetValue(
                        dict,
                        security_ffi::kSecAttrAccount as security_ffi::CFTypeRef,
                    );
                    if !account_val.is_null() {
                        if let Some(key_str) = cf_string_to_string(account_val) {
                            let label_val = security_ffi::CFDictionaryGetValue(
                                dict,
                                security_ffi::kSecAttrLabel as security_ffi::CFTypeRef,
                            );
                            let label_opt = if !label_val.is_null() {
                                cf_string_to_string(label_val)
                            } else {
                                None
                            };
                            entries.push((key_str, label_opt));
                        }
                    }
                }
            }
            Ok(entries)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secure_pairing_store_round_trip_and_delete() {
        let backend = Box::new(MockSecureStorage::new());
        let store = MobilePairingStore::new(backend);

        let record = PairingRecord {
            id: "mobile-peer-1".into(),
            name: "Galaxy S24".into(),
            key: vec![0x42; 32],
            added_at_unix_ms: 1700000000000,
            last_endpoint: None,
            endpoint_aliases: Vec::new(),
            relay_url: None,
            relay_host_id: None,
            trust: ferryx_rd_proto::PairingTrust::Owner,
        };

        store.save_record(&record).unwrap();
        let loaded = store.load_record("mobile-peer-1").unwrap();
        assert_eq!(loaded, Some(record.clone()));

        let all = store.load_all().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, "mobile-peer-1");

        store.delete_record("mobile-peer-1").unwrap();
        assert_eq!(store.load_record("mobile-peer-1").unwrap(), None);
        assert!(store.load_all().unwrap().is_empty());
    }

    #[test]
    fn find_by_host_matches_name_and_id() {
        let backend = Box::new(MockSecureStorage::new());
        let store = MobilePairingStore::new(backend);

        let record = PairingRecord {
            id: "host-uuid-1234".into(),
            name: "Workstation".into(),
            key: vec![0x33; 32],
            added_at_unix_ms: 1700000000000,
            last_endpoint: None,
            endpoint_aliases: Vec::new(),
            relay_url: None,
            relay_host_id: None,
            trust: ferryx_rd_proto::PairingTrust::Owner,
        };
        store.save_record(&record).unwrap();

        assert_eq!(
            store.find_by_host("Workstation").unwrap(),
            Some(record.clone())
        );
        assert_eq!(
            store.find_by_host("workstation").unwrap(),
            Some(record.clone())
        );
        assert_eq!(
            store.find_by_host("host-uuid-1234").unwrap(),
            Some(record.clone())
        );
        assert_eq!(store.find_by_host("Laptop").unwrap(), None);
    }

    type LabeledEntries = Arc<Mutex<HashMap<String, (Vec<u8>, Option<String>)>>>;
    type Counter = Arc<std::sync::atomic::AtomicUsize>;

    struct CountingLabeledBackend {
        entries: LabeledEntries,
        retrieves: Counter,
        lists: Counter,
    }

    impl CountingLabeledBackend {
        fn new() -> (Self, LabeledEntries, Counter, Counter) {
            let entries = Arc::new(Mutex::new(HashMap::new()));
            let retrieves = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let lists = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            (
                Self {
                    entries: Arc::clone(&entries),
                    retrieves: Arc::clone(&retrieves),
                    lists: Arc::clone(&lists),
                },
                entries,
                retrieves,
                lists,
            )
        }
    }

    impl SecureStorageBackend for CountingLabeledBackend {
        fn store_secret(&self, key: &str, secret: &[u8]) -> Result<(), SecureStorageError> {
            self.store_secret_with_label(key, secret, None)
        }

        fn store_secret_with_label(
            &self,
            key: &str,
            secret: &[u8],
            label: Option<&str>,
        ) -> Result<(), SecureStorageError> {
            let mut map = self.entries.lock().unwrap();
            map.insert(
                key.to_string(),
                (secret.to_vec(), label.map(str::to_string)),
            );
            Ok(())
        }

        fn retrieve_secret(&self, key: &str) -> Result<Option<Vec<u8>>, SecureStorageError> {
            self.retrieves
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let map = self.entries.lock().unwrap();
            Ok(map.get(key).map(|(bytes, _)| bytes.clone()))
        }

        fn delete_secret(&self, key: &str) -> Result<(), SecureStorageError> {
            let mut map = self.entries.lock().unwrap();
            map.remove(key);
            Ok(())
        }

        fn list_keys(&self) -> Result<Vec<String>, SecureStorageError> {
            self.lists
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let map = self.entries.lock().unwrap();
            Ok(map.keys().cloned().collect())
        }

        fn list_keys_with_labels(
            &self,
        ) -> Result<Vec<(String, Option<String>)>, SecureStorageError> {
            self.lists
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let map = self.entries.lock().unwrap();
            Ok(map
                .iter()
                .map(|(k, (_, lbl))| (k.clone(), lbl.clone()))
                .collect())
        }
    }

    fn make_record(id: &str, name: &str, key_byte: u8) -> PairingRecord {
        PairingRecord {
            id: id.into(),
            name: name.into(),
            key: vec![key_byte; 32],
            added_at_unix_ms: 1700000000000,
            last_endpoint: None,
            endpoint_aliases: Vec::new(),
            relay_url: None,
            relay_host_id: None,
            trust: ferryx_rd_proto::PairingTrust::Owner,
        }
    }

    #[test]
    fn find_by_host_uses_o1_direct_lookup_and_cache_over_many_hosts() {
        let (backend, _entries, retrieves, lists) = CountingLabeledBackend::new();
        let store = MobilePairingStore::new(Box::new(backend));
        for i in 0..100 {
            store
                .save_record(&make_record(
                    &format!("host-id-{i:03}"),
                    &format!("Workstation-{i:03}"),
                    (i % 250) as u8 + 1,
                ))
                .unwrap();
        }

        // Cold cache: direct ID lookup should do 1 retrieve and 0 lists.
        store.invalidate_cache();
        retrieves.store(0, std::sync::atomic::Ordering::Relaxed);
        lists.store(0, std::sync::atomic::Ordering::Relaxed);
        let found = store.find_by_host("host-id-057").unwrap().unwrap();
        assert_eq!(found.name, "Workstation-057");
        assert_eq!(retrieves.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(lists.load(std::sync::atomic::Ordering::Relaxed), 0);

        // Warm cache: repeated ID and name lookups hit memory with 0 backend calls.
        let found_again = store.find_by_host("workstation-057").unwrap().unwrap();
        assert_eq!(found_again.id, "host-id-057");
        assert_eq!(retrieves.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(lists.load(std::sync::atomic::Ordering::Relaxed), 0);

        // Cold cache name lookup with labels: 1 direct ID miss + 1 list + 1 matching retrieve.
        store.invalidate_cache();
        retrieves.store(0, std::sync::atomic::Ordering::Relaxed);
        lists.store(0, std::sync::atomic::Ordering::Relaxed);
        let found_by_name = store.find_by_host("WORKSTATION-088").unwrap().unwrap();
        assert_eq!(found_by_name.id, "host-id-088");
        assert_eq!(lists.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(retrieves.load(std::sync::atomic::Ordering::Relaxed), 2);

        // Cold cache negative lookup against 100 labeled items: 1 direct miss + 1 list, 0 extra retrieves.
        store.invalidate_cache();
        retrieves.store(0, std::sync::atomic::Ordering::Relaxed);
        lists.store(0, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(store.find_by_host("NonExistentHost").unwrap(), None);
        assert_eq!(lists.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(retrieves.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn find_by_host_handles_legacy_unlabeled_and_corrupt_entries() {
        let (backend, entries, _retrieves, _lists) = CountingLabeledBackend::new();
        {
            let mut map = entries.lock().unwrap();
            // Legacy item saved without kSecAttrLabel
            let legacy = make_record("legacy-id-1", "LegacyMac", 0x77);
            map.insert(
                format!("{PAIRING_KEY_PREFIX}legacy-id-1"),
                (serde_json::to_vec(&legacy).unwrap(), None),
            );
            // Corrupt JSON entry
            map.insert(
                format!("{PAIRING_KEY_PREFIX}corrupt-json"),
                (b"{not-valid-json".to_vec(), Some("CorruptHost".into())),
            );
            // Invalid key length entry
            let mut bad_key = make_record("bad-key-id", "BadKeyHost", 0x11);
            bad_key.key = vec![0x11; 5];
            map.insert(
                format!("{PAIRING_KEY_PREFIX}bad-key-id"),
                (
                    serde_json::to_vec(&bad_key).unwrap(),
                    Some("BadKeyHost".into()),
                ),
            );
            // Unrelated keychain entry
            map.insert(
                "other_app_secret".into(),
                (b"irrelevant".to_vec(), Some("LegacyMac".into())),
            );
        }

        let store = MobilePairingStore::new(Box::new(backend));
        let found = store.find_by_host("legacymac").unwrap().unwrap();
        assert_eq!(found.id, "legacy-id-1");
        assert_eq!(store.find_by_host("CorruptHost").unwrap(), None);
        assert_eq!(store.find_by_host("BadKeyHost").unwrap(), None);
        assert_eq!(store.find_by_host("corrupt-json").unwrap(), None);
        let all = store.load_all().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, "legacy-id-1");
    }

    #[test]
    fn cache_stays_coherent_across_updates_deletes_and_invalidation() {
        let (backend, _entries, retrieves, lists) = CountingLabeledBackend::new();
        let store = MobilePairingStore::new(Box::new(backend));
        let rec_v1 = make_record("host-1", "OldName", 0x10);
        store.save_record(&rec_v1).unwrap();
        let _ = store.load_all().unwrap();

        // Warm load_all should not hit backend again.
        retrieves.store(0, std::sync::atomic::Ordering::Relaxed);
        lists.store(0, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(store.load_all().unwrap().len(), 1);
        assert_eq!(retrieves.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(lists.load(std::sync::atomic::Ordering::Relaxed), 0);

        // Update record name & key: cache must reflect new name and drop old name.
        let rec_v2 = make_record("host-1", "NewName", 0x20);
        store.save_record(&rec_v2).unwrap();
        assert_eq!(store.find_by_host("OldName").unwrap(), None);
        assert_eq!(store.find_by_host("NewName").unwrap(), Some(rec_v2.clone()));

        // Delete record: cache must immediately return None.
        store.delete_record("host-1").unwrap();
        assert_eq!(store.load_record("host-1").unwrap(), None);
        assert_eq!(store.find_by_host("NewName").unwrap(), None);
        assert!(store.load_all().unwrap().is_empty());
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_mobile_pairing_store_find_by_host() {
        const HOSTS: usize = 100;
        const ITERS: usize = 5_000;
        let (backend, _entries, retrieves, lists) = CountingLabeledBackend::new();
        let store = MobilePairingStore::new(Box::new(backend));
        for i in 0..HOSTS {
            store
                .save_record(&make_record(
                    &format!("host-id-{i:03}"),
                    &format!("Workstation-{i:03}"),
                    (i % 250) as u8 + 1,
                ))
                .unwrap();
        }

        // Cold O(1) ID lookups (invalidate between iterations to measure cold backend path).
        retrieves.store(0, std::sync::atomic::Ordering::Relaxed);
        lists.store(0, std::sync::atomic::Ordering::Relaxed);
        let t0 = std::time::Instant::now();
        for i in 0..ITERS {
            store.invalidate_cache();
            let id = format!("host-id-{:03}", i % HOSTS);
            let found = store.find_by_host(&id).unwrap();
            assert!(found.is_some());
        }
        let cold_id_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let cold_id_calls = retrieves.load(std::sync::atomic::Ordering::Relaxed)
            + lists.load(std::sync::atomic::Ordering::Relaxed);

        // Warm cached lookups.
        let _ = store.load_all().unwrap();
        retrieves.store(0, std::sync::atomic::Ordering::Relaxed);
        lists.store(0, std::sync::atomic::Ordering::Relaxed);
        let t1 = std::time::Instant::now();
        for i in 0..ITERS {
            let name = format!("Workstation-{:03}", i % HOSTS);
            let found = store.find_by_host(&name).unwrap();
            assert!(found.is_some());
        }
        let warm_ms = t1.elapsed().as_secs_f64() * 1000.0;
        let warm_calls = retrieves.load(std::sync::atomic::Ordering::Relaxed)
            + lists.load(std::sync::atomic::Ordering::Relaxed);

        println!(
            "10WH_BENCH ferryx-rd-mobile find_by_host hosts={HOSTS} iters={ITERS} cold_id_ms={cold_id_ms:.2} cold_id_backend_calls={cold_id_calls} warm_ms={warm_ms:.2} warm_backend_calls={warm_calls}"
        );
    }
}
