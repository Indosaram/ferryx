//! Legacy login-keychain item creation whose ACL trusts only this executable.

use core_foundation::{
    array::{CFArray, CFArrayRef},
    base::{CFType, CFTypeRef, OSStatus, TCFType},
    data::CFData,
    dictionary::CFMutableDictionary,
    string::{CFString, CFStringRef},
};
use security_framework::base::Error;
use security_framework_sys::base::{errSecSuccess, SecAccessRef};
use security_framework_sys::item::{
    kSecAttrAccount, kSecAttrService, kSecClass, kSecClassGenericPassword, kSecValueData,
};
use security_framework_sys::keychain_item::SecItemAdd;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::ptr;

use super::{DeviceId, IdentityError, Secret, SERVICE};

// security-framework-sys does not declare these three symbols, so they are
// declared here exactly as the macOS SDK declares them in SecAccess.h,
// SecTrustedApplication.h and SecItem.h.
#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    #[deprecated(note = "Apple deprecated the legacy keychain ACL APIs in 10.10")]
    fn SecTrustedApplicationCreateFromPath(
        path: *const std::ffi::c_char,
        app: *mut CFTypeRef,
    ) -> OSStatus;
    #[deprecated(note = "Apple deprecated the legacy keychain ACL APIs in 10.10")]
    fn SecAccessCreate(
        descriptor: CFStringRef,
        trustedlist: CFArrayRef,
        access: *mut SecAccessRef,
    ) -> OSStatus;
    static kSecAttrAccess: CFStringRef;
}

fn status(code: OSStatus) -> Result<(), IdentityError> {
    if code == errSecSuccess {
        return Ok(());
    }
    Err(Error::from_code(code).into())
}

/// Wraps a framework string constant so it can be stored in a CF dictionary.
fn attribute(raw: CFStringRef) -> CFType {
    // SAFETY: these constants are framework-owned and live for the whole process.
    unsafe { CFString::wrap_under_get_rule(raw).as_CFType() }
}

/// Creates the item with an access list that trusts only the current executable.
///
/// # Errors
/// Returns an error when the executable path is unusable or the keychain rejects
/// the item, so the caller can retry with the platform default access list.
///
/// The deprecated legacy APIs are used deliberately: they are the only way to
/// grant one executable silent access. The data-protection keychain instead
/// attaches `USER_PRESENCE` and prompts on every unattended broker start.
#[allow(deprecated)]
pub(super) fn create(device: DeviceId, secret: &Secret) -> Result<(), IdentityError> {
    let executable = std::env::current_exe()?;
    let bytes = executable.as_os_str().as_bytes();
    let path = CString::new(bytes).map_err(|_| IdentityError::InvalidSecret)?;
    let mut application: CFTypeRef = ptr::null();
    // SAFETY: `path` is NUL-terminated and outlives the call; the output slot is
    // writable and receives one retained SecTrustedApplication on success.
    status(unsafe { SecTrustedApplicationCreateFromPath(path.as_ptr(), &mut application) })?;
    if application.is_null() {
        return Err(IdentityError::InvalidSecret);
    }
    // SAFETY: a successful create transfers one retained SecTrustedApplication.
    let application = unsafe { CFType::wrap_under_create_rule(application) };
    let trusted = CFArray::from_CFTypes(&[application]);
    let descriptor = CFString::new(SERVICE);
    let mut access_ref: SecAccessRef = ptr::null_mut();
    // SAFETY: both inputs are live CF objects; `access_ref` receives one retained
    // SecAccess whose trusted list contains only this executable.
    status(unsafe {
        SecAccessCreate(
            descriptor.as_concrete_TypeRef(),
            trusted.as_concrete_TypeRef(),
            &mut access_ref,
        )
    })?;
    if access_ref.is_null() {
        return Err(IdentityError::InvalidSecret);
    }
    // SAFETY: a successful create transfers one retained SecAccess.
    let access = unsafe { CFType::wrap_under_create_rule(access_ref.cast_const().cast()) };
    let service = CFString::new(SERVICE);
    let account = CFString::new(&format!("device:{device}"));
    let value = CFData::from_buffer(secret.0.as_slice()).as_CFType();
    let mut attributes: CFMutableDictionary<CFType, CFType> = CFMutableDictionary::new();
    // SAFETY: every identifier read here is a framework-owned constant valid for
    // the whole process, and the dictionary retains each key and value on insert.
    unsafe {
        attributes.add(&attribute(kSecClass), &attribute(kSecClassGenericPassword));
        attributes.add(&attribute(kSecAttrService), &service.as_CFType());
        attributes.add(&attribute(kSecAttrAccount), &account.as_CFType());
        attributes.add(&attribute(kSecValueData), &value);
        attributes.add(&attribute(kSecAttrAccess), &access);
    }
    let attributes_ref = attributes.as_CFTypeRef().cast();
    // SAFETY: the dictionary holds valid item attributes; a null result pointer
    // asks for no copy of the newly created item.
    status(unsafe { SecItemAdd(attributes_ref, ptr::null_mut()) })?;
    Ok(())
}
