//! Thin Tauri command adapter for the browser library (`ferryx_browser_desktop::ipc_browser_library`
//! and `ferryx_browser_host::ipc_browser_pure::search_suggest`).

use tauri::AppHandle;

use crate::browser::library::bookmarks::{Bookmark, BookmarkFolder, ImportedBookmark};
use crate::browser::library::history::{HistoryEntry, ImportedVisit};
use crate::ipc::error::IpcError;

pub use ferryx_browser_desktop::ipc_browser_library::{
    forget_tab, observe_browser_state, BookmarksView, LegacyMigration,
    BROWSER_LIBRARY_CHANGED_EVENT,
};
pub(crate) use ferryx_browser_desktop::ipc_browser_library::{library, notify_imported};

#[tauri::command]
pub async fn cmd_browser_bookmarks_get<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<BookmarksView, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_library::cmd_browser_bookmarks_get(app).await
}

#[tauri::command]
pub async fn cmd_browser_bookmark_add<R: tauri::Runtime>(
    app: AppHandle<R>,
    title: String,
    url: String,
    parent_id: Option<String>,
) -> Result<Bookmark, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_library::cmd_browser_bookmark_add(
        app, title, url, parent_id,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_bookmark_folder_create<R: tauri::Runtime>(
    app: AppHandle<R>,
    name: String,
    parent_id: Option<String>,
) -> Result<BookmarkFolder, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_library::cmd_browser_bookmark_folder_create(
        app, name, parent_id,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_bookmark_update<R: tauri::Runtime>(
    app: AppHandle<R>,
    id: String,
    title: Option<String>,
    url: Option<String>,
) -> Result<BookmarksView, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_library::cmd_browser_bookmark_update(app, id, title, url)
        .await
}

#[tauri::command]
pub async fn cmd_browser_bookmark_move<R: tauri::Runtime>(
    app: AppHandle<R>,
    id: String,
    parent_id: String,
    index: Option<usize>,
) -> Result<BookmarksView, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_library::cmd_browser_bookmark_move(
        app, id, parent_id, index,
    )
    .await
}

#[tauri::command]
pub async fn cmd_browser_bookmark_delete<R: tauri::Runtime>(
    app: AppHandle<R>,
    id: String,
) -> Result<BookmarksView, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_library::cmd_browser_bookmark_delete(app, id).await
}

#[tauri::command]
pub async fn cmd_browser_bookmarks_import<R: tauri::Runtime>(
    app: AppHandle<R>,
    root: String,
    entries: Vec<ImportedBookmark>,
) -> Result<usize, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_library::cmd_browser_bookmarks_import(app, root, entries)
        .await
}

#[tauri::command]
pub async fn cmd_browser_history_list<R: tauri::Runtime>(
    app: AppHandle<R>,
    query: Option<String>,
    before: Option<i64>,
    limit: Option<usize>,
) -> Result<Vec<HistoryEntry>, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_library::cmd_browser_history_list(app, query, before, limit)
        .await
}

#[tauri::command]
pub async fn cmd_browser_history_suggest<R: tauri::Runtime>(
    app: AppHandle<R>,
    query: String,
    limit: Option<usize>,
) -> Result<Vec<HistoryEntry>, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_library::cmd_browser_history_suggest(app, query, limit)
        .await
}

#[tauri::command]
pub async fn cmd_browser_history_delete<R: tauri::Runtime>(
    app: AppHandle<R>,
    url: String,
) -> Result<bool, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_library::cmd_browser_history_delete(app, url).await
}

#[tauri::command]
pub async fn cmd_browser_history_clear<R: tauri::Runtime>(
    app: AppHandle<R>,
    from: Option<i64>,
    to: Option<i64>,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_library::cmd_browser_history_clear(app, from, to).await
}

#[tauri::command]
pub async fn cmd_browser_history_import<R: tauri::Runtime>(
    app: AppHandle<R>,
    visits: Vec<ImportedVisit>,
) -> Result<usize, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_library::cmd_browser_history_import(app, visits).await
}

#[tauri::command]
pub async fn cmd_browser_history_migrate_legacy<R: tauri::Runtime>(
    app: AppHandle<R>,
    visits: Vec<ImportedVisit>,
) -> Result<LegacyMigration, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_library::cmd_browser_history_migrate_legacy(app, visits)
        .await
}

#[tauri::command]
pub async fn cmd_browser_history_set_enabled<R: tauri::Runtime>(app: AppHandle<R>, enabled: bool) {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_library::cmd_browser_history_set_enabled(app, enabled)
        .await;
}

#[tauri::command]
pub async fn cmd_browser_search_suggest<R: tauri::Runtime>(
    app: AppHandle<R>,
    engine: String,
    query: String,
) -> Result<Vec<String>, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_library::cmd_browser_search_suggest(app, engine, query)
        .await
}
