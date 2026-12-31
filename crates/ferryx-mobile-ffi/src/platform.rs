//! What the operating system knows about this app: whether Rust may call it yet, and where the
//! app keeps its data.

use std::path::PathBuf;

/// Why the platform could not answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum PlatformError {
    /// Android only: no component has passed its `Context` yet (see [`crate::android`]).
    #[error("the native context was never set")]
    NotInitialized,
    #[error("{message}")]
    Unavailable { message: String },
}

/// The bundle identifier of the phone app, and with it the name of its directory.
#[cfg(target_os = "ios")]
pub(crate) const IOS_BUNDLE_ID: &str = "com.ferryx.mobile";

/// `Library/Application Support` of the app container.
#[cfg(target_os = "ios")]
pub(crate) fn application_support_dir() -> Option<PathBuf> {
    use objc2_foundation::{
        NSSearchPathDirectory, NSSearchPathDomainMask, NSSearchPathForDirectoriesInDomains,
    };

    NSSearchPathForDirectoriesInDomains(
        NSSearchPathDirectory::ApplicationSupportDirectory,
        NSSearchPathDomainMask::UserDomainMask,
        true,
    )
    .firstObject()
    .map(|path| PathBuf::from(path.to_string()))
}

/// Runs `work` on the main thread: at once when the caller is on it, or it may come too late for
/// an app that is being suspended.
#[cfg(target_os = "ios")]
pub(crate) fn on_main(work: impl FnOnce(objc2::MainThreadMarker) + Send + 'static) {
    if let Some(main) = objc2::MainThreadMarker::new() {
        return work(main);
    }
    dispatch2::DispatchQueue::main().exec_async(move || {
        if let Some(main) = objc2::MainThreadMarker::new() {
            work(main);
        }
    });
}

/// The app data directory: the one Tauri's `app_data_dir` names, so an update of the app in
/// place finds the files of the previous version.
#[cfg(target_os = "ios")]
pub fn app_data_dir() -> Result<PathBuf, PlatformError> {
    application_support_dir()
        .map(|support| support.join(IOS_BUNDLE_ID))
        .ok_or_else(|| PlatformError::Unavailable {
            message: "iOS Application Support directory unavailable".to_string(),
        })
}

#[cfg(target_os = "android")]
pub fn app_data_dir() -> Result<PathBuf, PlatformError> {
    crate::android::directory("getDataDir")?.ok_or_else(|| PlatformError::Unavailable {
        message: "Android data directory unavailable".to_string(),
    })
}

/// A development host has no app container.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub fn app_data_dir() -> Result<PathBuf, PlatformError> {
    Err(PlatformError::Unavailable {
        message: "only the phone app has a data directory".to_string(),
    })
}

#[cfg(target_os = "android")]
impl From<crate::android::BridgeCallError> for PlatformError {
    fn from(error: crate::android::BridgeCallError) -> Self {
        match error {
            crate::android::BridgeCallError::NotInitialized => Self::NotInitialized,
            error => Self::Unavailable {
                message: error.to_string(),
            },
        }
    }
}
