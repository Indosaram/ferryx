//! Where every browser data root lives.
//!
//! Pure path helpers and daemon data-root resolution live in
//! `ferryx_browser_host::browser::data_paths`; this module keeps only the Tauri `AppHandle` helper.

pub use ferryx_browser_host::browser::data_paths::*;

/// The browser data root for a running app.
#[cfg(feature = "desktop")]
pub fn app_data_root<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<std::path::PathBuf, String> {
    use tauri::Manager;
    let mut failure = None;
    data_root(std::env::var_os("FERRYX_DATA_DIR").as_deref(), || {
        app.path()
            .app_data_dir()
            .map_err(|error| failure = Some(error.to_string()))
            .ok()
    })
    .ok_or_else(|| failure.unwrap_or_else(|| "no app data dir".into()))
}
