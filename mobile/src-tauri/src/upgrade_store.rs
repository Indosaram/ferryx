//! Commands over [`ferryx_mobile_ffi::upgrade_store`]: the copy of the page's storage that the
//! React Native app takes over. `ui/src/remote/upgradeSnapshot.ts` calls them.

use ferryx_mobile_ffi::upgrade_store::api::{self, PageChanges, WebSnapshot, WebSync};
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
pub async fn upgrade_store_sync(snapshot: WebSnapshot) -> Result<WebSync, UpgradeStoreError> {
    Ok(api::sync_web(snapshot).await?)
}

#[tauri::command]
pub async fn upgrade_store_record(changes: PageChanges) -> Result<String, UpgradeStoreError> {
    Ok(api::record_web(changes).await?)
}

#[tauri::command]
pub async fn upgrade_store_put_blob(
    cursor: Option<String>,
    key: String,
    value: String,
    data: String,
) -> Result<String, UpgradeStoreError> {
    Ok(api::put_web_blob(cursor, key, value, data).await?)
}

#[tauri::command]
pub async fn upgrade_store_blob(key: String) -> Result<Option<String>, UpgradeStoreError> {
    Ok(api::web_blob(key).await?)
}

#[tauri::command]
pub async fn upgrade_store_settle(settled: bool) -> Result<(), UpgradeStoreError> {
    Ok(api::settle_web(settled).await?)
}
