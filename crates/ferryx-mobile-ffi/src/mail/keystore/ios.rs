//! iOS: one this-device-only, after-first-unlock Keychain generic-password item per secret, so a
//! background launch can read it while the phone is locked and it never leaves the device. No
//! access group is named, so the item lands in the first `keychain-access-groups` entry, the
//! shared `com.ferryx.mobile` group `scripts/ios-patches.mjs` writes.

use std::path::{Path, PathBuf};

use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::data::{CFData, CFDataRef};
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::{CFString, CFStringRef};
use objc2_foundation::{NSNumber, NSString, NSURLIsExcludedFromBackupKey, NSURL};
use security_framework_sys::access_control::kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly;
use security_framework_sys::base::{errSecItemNotFound, errSecSuccess};
use security_framework_sys::item::{
    kSecAttrAccount, kSecAttrService, kSecClass, kSecClassGenericPassword, kSecReturnData,
    kSecValueData,
};
use security_framework_sys::keychain_item::{SecItemAdd, SecItemCopyMatching, SecItemDelete};
use zeroize::Zeroizing;

use super::{KeystoreError, MailPlatform};

const SERVICE: &str = "com.ferryx.mobile.mail";
const BUNDLE_ID: &str = "com.ferryx.mobile";

pub struct IosKeychain;

// The one attribute key `security-framework-sys` does not declare.
#[link(name = "Security", kind = "framework")]
extern "C" {
    pub(crate) static kSecAttrAccessible: CFStringRef;
}

fn key(constant: CFStringRef) -> CFString {
    // SAFETY: Security.framework constants are immortal CFStrings.
    unsafe { CFString::wrap_under_get_rule(constant) }
}

fn item_query(name: &str) -> Vec<(CFString, CFType)> {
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
            CFString::new(name).as_CFType(),
        ),
    ]
}

fn status_error(action: &str, status: i32) -> KeystoreError {
    KeystoreError::Unavailable(format!("iOS keychain {action} failed (status {status})"))
}

/// Replaces a variable-length item in the shared access group; `None` removes it.
pub(crate) fn replace_shared_item(
    service: &str,
    account: &str,
    value: Option<&[u8]>,
) -> Result<(), KeystoreError> {
    let query = vec![
        (
            key(unsafe { kSecClass }),
            key(unsafe { kSecClassGenericPassword }).as_CFType(),
        ),
        (
            key(unsafe { kSecAttrService }),
            CFString::new(service).as_CFType(),
        ),
        (
            key(unsafe { kSecAttrAccount }),
            CFString::new(account).as_CFType(),
        ),
    ];
    let found = CFDictionary::from_CFType_pairs(&query);
    // SAFETY: a valid query dictionary.
    let status = unsafe { SecItemDelete(found.as_concrete_TypeRef()) };
    if status != errSecSuccess && status != errSecItemNotFound {
        return Err(status_error("delete", status));
    }
    let Some(value) = value else {
        return Ok(());
    };
    let mut attributes = query;
    attributes.push((
        key(unsafe { kSecValueData }),
        CFData::from_buffer(value).as_CFType(),
    ));
    attributes.push((
        key(unsafe { kSecAttrAccessible }),
        key(unsafe { kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly }).as_CFType(),
    ));
    let attributes = CFDictionary::from_CFType_pairs(&attributes);
    // SAFETY: a valid attribute dictionary; no result is requested.
    let status = unsafe { SecItemAdd(attributes.as_concrete_TypeRef(), std::ptr::null_mut()) };
    if status == errSecSuccess {
        Ok(())
    } else {
        Err(status_error("write", status))
    }
}

impl MailPlatform for IosKeychain {
    /// The app data directory, `Library/Application Support/<bundle id>` in the app container,
    /// found without an `AppHandle` so a background launch can use it.
    fn data_dir(&self) -> Result<PathBuf, KeystoreError> {
        std::env::var_os("HOME")
            .map(|home| {
                PathBuf::from(home)
                    .join("Library/Application Support")
                    .join(BUNDLE_ID)
            })
            .ok_or_else(|| KeystoreError::Unavailable("no app container".to_string()))
    }

    fn exclude_from_backup(&self, mail_dir: &Path) -> Result<(), KeystoreError> {
        let path = mail_dir
            .to_str()
            .ok_or_else(|| KeystoreError::Unavailable("mail path is not UTF-8".to_string()))?;
        let url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(path), true);
        let excluded = NSNumber::numberWithBool(true);
        // SAFETY: NSURLIsExcludedFromBackupKey is a Foundation constant that takes an NSNumber.
        unsafe { url.setResourceValue_forKey_error(Some(&excluded), NSURLIsExcludedFromBackupKey) }
            .map_err(|error| {
                KeystoreError::Unavailable(format!(
                    "backup exclusion failed: {}",
                    error.localizedDescription()
                ))
            })
    }

    fn load(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>, KeystoreError> {
        let mut query = item_query(name);
        query.push((
            key(unsafe { kSecReturnData }),
            CFBoolean::true_value().as_CFType(),
        ));
        let query = CFDictionary::from_CFType_pairs(&query);
        let mut result: CFTypeRef = std::ptr::null();
        // SAFETY: a valid query dictionary and out pointer.
        let status = unsafe { SecItemCopyMatching(query.as_concrete_TypeRef(), &mut result) };
        if status == errSecItemNotFound {
            return Ok(None);
        }
        if status != errSecSuccess || result.is_null() {
            return Err(status_error("read", status));
        }
        // SAFETY: with kSecReturnData the result is an owned CFData.
        let data = unsafe { CFData::wrap_under_create_rule(result as CFDataRef) };
        Ok(Some(Zeroizing::new(data.bytes().to_vec())))
    }

    /// Only adds: an existing item is never overwritten.
    fn store(&self, name: &str, secret: &[u8; 32]) -> Result<(), KeystoreError> {
        let mut attributes = item_query(name);
        attributes.push((
            key(unsafe { kSecValueData }),
            CFData::from_buffer(secret).as_CFType(),
        ));
        attributes.push((
            key(unsafe { kSecAttrAccessible }),
            key(unsafe { kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly }).as_CFType(),
        ));
        let attributes = CFDictionary::from_CFType_pairs(&attributes);
        // SAFETY: a valid attribute dictionary; no result is requested.
        let status = unsafe { SecItemAdd(attributes.as_concrete_TypeRef(), std::ptr::null_mut()) };
        if status == errSecSuccess {
            Ok(())
        } else {
            Err(status_error("write", status))
        }
    }

    fn delete(&self, name: &str) -> Result<(), KeystoreError> {
        let query = CFDictionary::from_CFType_pairs(&item_query(name));
        // SAFETY: a valid query dictionary.
        let status = unsafe { SecItemDelete(query.as_concrete_TypeRef()) };
        if status == errSecSuccess || status == errSecItemNotFound {
            Ok(())
        } else {
            Err(status_error("delete", status))
        }
    }
}
