//! Commands over [`ferryx_mobile_ffi::upgrade_store`]: the copy of the page's storage that the
//! React Native app takes over. `ui/src/remote/upgradeSnapshot.ts` calls them.

use ferryx_mobile_ffi::upgrade_store::api::{self, WebRequest};
use ferryx_mobile_ffi::upgrade_store::StoreError;

/// A failure as the page gets it: a code and a sentence without values or paths.
#[derive(Debug, serde::Serialize)]
pub struct UpgradeStoreError {
    code: &'static str,
    message: String,
}

impl From<StoreError> for UpgradeStoreError {
    fn from(error: StoreError) -> Self {
        Self {
            code: error.code(),
            message: error.to_string(),
        }
    }
}

/// Tells the page whose the data was when the process started. The page reads it without a call, so it
/// also knows when the store does not answer.
pub struct PageStart;

impl<R: tauri::Runtime> tauri::plugin::Plugin<R> for PageStart {
    fn name(&self) -> &'static str {
        "upgrade-store"
    }

    fn initialization_script(&self) -> Option<String> {
        #[cfg(target_os = "android")]
        if let Err(error) = remember_context() {
            eprintln!("the application context could not be kept: {error}");
        }
        api::page_script()
            .inspect_err(|error| eprintln!("the page gets no upgrade state: {error}"))
            .ok()
    }
}

/// The web view is made before `setup`, which gives the Rust core its context.
#[cfg(target_os = "android")]
fn remember_context() -> Result<(), String> {
    let context = ndk_context::android_context();
    // SAFETY: tao fills ndk-context with the process JavaVM and a global reference to the
    // application context before the app starts; `JObject` does not delete it.
    let (vm, context) = unsafe {
        (
            jni::JavaVM::from_raw(context.vm().cast()),
            jni::objects::JObject::from_raw(context.context().cast()),
        )
    };
    let vm = vm.map_err(|error| error.to_string())?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| error.to_string())?;
    ferryx_mobile_ffi::android::remember(&mut env, &context).map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn upgrade_store_request(
    request: WebRequest,
) -> Result<serde_json::Value, UpgradeStoreError> {
    Ok(api::web_request(request).await?)
}
