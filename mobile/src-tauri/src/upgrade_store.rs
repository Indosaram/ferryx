//! Commands over [`ferryx_mobile_ffi::upgrade_store`]: the copy of the page's storage that the
//! React Native app takes over. `ui/src/remote/upgradeSnapshot.ts` calls them.

use ferryx_mobile_ffi::upgrade_store::api::{self, WebRequest};
use ferryx_mobile_ffi::upgrade_store::keys::KeyRule;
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

#[tauri::command]
pub fn upgrade_store_rules() -> Vec<KeyRule> {
    api::upgrade_store_rules()
}

#[tauri::command]
pub async fn upgrade_store_request(
    request: WebRequest,
) -> Result<serde_json::Value, UpgradeStoreError> {
    Ok(api::web_request(request).await?)
}
