//! iOS backend: one Keychain generic-password item per secret, readable only after Face ID /
//! Touch ID with the currently enrolled biometrics (`kSecAccessControlBiometryCurrentSet`), never
//! migrated off the device and gone if the passcode is removed
//! (`kSecAttrAccessibleWhenPasscodeSetThisDeviceOnly`). Each read builds a fresh `LAContext` whose
//! prompt names the secret and the asking machine; unlocked plaintext is never cached.
use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::data::{CFData, CFDataRef};
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::{CFString, CFStringRef};
use objc2::rc::Retained;
use objc2_foundation::NSString;
use objc2_local_authentication::{LAContext, LAPolicy};
use security_framework::access_control::{ProtectionMode, SecAccessControl};
use security_framework::passwords::AccessControlOptions;
use security_framework_sys::base::{errSecAuthFailed, errSecItemNotFound, errSecSuccess};
use security_framework_sys::item::{
    kSecAttrAccessControl, kSecAttrAccount, kSecAttrService, kSecClass, kSecClassGenericPassword,
    kSecMatchLimit, kSecMatchLimitAll, kSecReturnAttributes, kSecReturnData,
    kSecUseAuthenticationContext, kSecValueData,
};
use security_framework_sys::keychain_item::{SecItemAdd, SecItemCopyMatching, SecItemDelete};
use zeroize::Zeroizing;

use super::{BiometricError, BiometricSecretBackend, UnlockPrompt};

const SERVICE: &str = "com.ferryx.mobile.secret";
const ERR_SEC_USER_CANCELED: i32 = -128;
const ERR_SEC_INTERACTION_NOT_ALLOWED: i32 = -25308;
const LA_ERROR_BIOMETRY_LOCKOUT: isize = -8;

pub struct KeychainBackend;

fn key(constant: CFStringRef) -> CFString {
    // SAFETY: Security.framework constants are immortal CFStrings.
    unsafe { CFString::wrap_under_get_rule(constant) }
}

fn item_query(account: Option<&str>) -> Vec<(CFString, CFType)> {
    let mut query = vec![
        (
            key(unsafe { kSecClass }),
            key(unsafe { kSecClassGenericPassword }).as_CFType(),
        ),
        (
            key(unsafe { kSecAttrService }),
            CFString::new(SERVICE).as_CFType(),
        ),
    ];
    if let Some(account) = account {
        query.push((
            key(unsafe { kSecAttrAccount }),
            CFString::new(account).as_CFType(),
        ));
    }
    query
}

fn status_error(status: i32) -> BiometricError {
    match status {
        ERR_SEC_USER_CANCELED => BiometricError::UserCancelled,
        status if status == errSecItemNotFound => BiometricError::NotFound,
        status if status == errSecAuthFailed => BiometricError::BiometryLocked,
        ERR_SEC_INTERACTION_NOT_ALLOWED => BiometricError::Unavailable,
        _ => BiometricError::StoreFailed,
    }
}

/// Refuses to store anything a biometric prompt could not later protect.
fn require_biometry() -> Result<(), BiometricError> {
    // SAFETY: a fresh, unshared context; the preflight shows no UI.
    let context = unsafe { LAContext::new() };
    unsafe { context.canEvaluatePolicy_error(LAPolicy::DeviceOwnerAuthenticationWithBiometrics) }
        .map_err(|error| {
            if error.code() == LA_ERROR_BIOMETRY_LOCKOUT {
                BiometricError::BiometryLocked
            } else {
                BiometricError::Unavailable
            }
        })
}

impl BiometricSecretBackend for KeychainBackend {
    fn list_names(&self) -> Result<Vec<String>, BiometricError> {
        let mut query = item_query(None);
        query.push((
            key(unsafe { kSecReturnAttributes }),
            CFBoolean::true_value().as_CFType(),
        ));
        query.push((
            key(unsafe { kSecMatchLimit }),
            key(unsafe { kSecMatchLimitAll }).as_CFType(),
        ));
        let query = CFDictionary::from_CFType_pairs(&query);
        let mut result: CFTypeRef = std::ptr::null();
        // SAFETY: a valid query dictionary and out pointer; attribute reads show no prompt.
        let status = unsafe { SecItemCopyMatching(query.as_concrete_TypeRef(), &mut result) };
        if status == errSecItemNotFound {
            return Ok(Vec::new());
        }
        if status != errSecSuccess || result.is_null() {
            return Err(status_error(status));
        }
        // SAFETY: with kSecMatchLimitAll + kSecReturnAttributes the result is an owned CFArray
        // of attribute dictionaries.
        let items: CFArray<CFDictionary> =
            unsafe { CFArray::wrap_under_create_rule(result as CFArrayRef) };
        let account = key(unsafe { kSecAttrAccount });
        let mut names: Vec<String> = items
            .iter()
            .filter_map(|item| {
                item.find(account.as_CFTypeRef())
                    // SAFETY: kSecAttrAccount values are CFStrings.
                    .map(|value| {
                        unsafe { CFString::wrap_under_get_rule(*value as CFStringRef) }.to_string()
                    })
            })
            .filter(|name| super::valid_secret_name(name))
            .collect();
        names.sort_unstable();
        names.dedup();
        Ok(names)
    }

    fn save_secret(&self, name: &str, value: &[u8]) -> Result<(), BiometricError> {
        require_biometry()?;
        let access = SecAccessControl::create_with_protection(
            Some(ProtectionMode::AccessibleWhenPasscodeSetThisDeviceOnly),
            AccessControlOptions::BIOMETRY_CURRENT_SET.bits(),
        )
        .map_err(|_| BiometricError::StoreFailed)?;
        let existing = CFDictionary::from_CFType_pairs(&item_query(Some(name)));
        // SAFETY: a valid query dictionary. A missing item is the expected first-save case.
        let _ = unsafe { SecItemDelete(existing.as_concrete_TypeRef()) };
        let mut attributes = item_query(Some(name));
        attributes.push((
            key(unsafe { kSecValueData }),
            CFData::from_buffer(value).as_CFType(),
        ));
        attributes.push((key(unsafe { kSecAttrAccessControl }), access.as_CFType()));
        let attributes = CFDictionary::from_CFType_pairs(&attributes);
        // SAFETY: a valid attribute dictionary; no result is requested.
        let status = unsafe { SecItemAdd(attributes.as_concrete_TypeRef(), std::ptr::null_mut()) };
        if status == errSecSuccess {
            Ok(())
        } else {
            Err(status_error(status))
        }
    }

    fn delete_secret(&self, name: &str) -> Result<(), BiometricError> {
        let query = CFDictionary::from_CFType_pairs(&item_query(Some(name)));
        // SAFETY: a valid query dictionary.
        let status = unsafe { SecItemDelete(query.as_concrete_TypeRef()) };
        if status == errSecSuccess {
            Ok(())
        } else {
            Err(status_error(status))
        }
    }

    fn read_for_sealing(
        &self,
        name: &str,
        prompt: &UnlockPrompt<'_>,
    ) -> Result<Zeroizing<Vec<u8>>, BiometricError> {
        // SAFETY: a fresh context per read, so no earlier unlock is ever reused.
        let context: Retained<LAContext> = unsafe { LAContext::new() };
        unsafe { context.setLocalizedReason(&NSString::from_str(&prompt.reason())) };
        let mut query = item_query(Some(name));
        query.push((
            key(unsafe { kSecReturnData }),
            CFBoolean::true_value().as_CFType(),
        ));
        // SAFETY: an LAContext is an Objective-C object, which is a valid CFTypeRef; the query
        // retains it for the duration of the call.
        let context_ref = unsafe { CFType::wrap_under_get_rule(Retained::as_ptr(&context).cast()) };
        query.push((key(unsafe { kSecUseAuthenticationContext }), context_ref));
        let query = CFDictionary::from_CFType_pairs(&query);
        let mut result: CFTypeRef = std::ptr::null();
        // SAFETY: a valid query and out pointer. This blocks on the biometric prompt, so it runs
        // on a blocking worker, never the main thread.
        let status = unsafe { SecItemCopyMatching(query.as_concrete_TypeRef(), &mut result) };
        unsafe { context.invalidate() };
        if status != errSecSuccess || result.is_null() {
            return Err(status_error(status));
        }
        // SAFETY: with kSecReturnData the result is an owned CFData.
        let data = unsafe { CFData::wrap_under_create_rule(result as CFDataRef) };
        Ok(Zeroizing::new(data.bytes().to_vec()))
    }
}
