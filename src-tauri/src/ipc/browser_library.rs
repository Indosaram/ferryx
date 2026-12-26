//! Tauri commands for the browser library: bookmarks, history and omnibox suggestions.
//!
//! When the connected daemon advertises `browserSyncV1`, all 15 commands (plus live history visit
//! recording) forward directly to the daemon-owned `BrowserLibrary` via `BrowserLibraryCall`, and
//! the daemon emits `browser_library_changed` over `SubscribeRemoteEvents`.
//!
//! When talking to an older daemon without `browserSyncV1`, every command falls back cleanly to
//! the local `BrowserLibrary` under the app data dir (`FERRYX_DATA_DIR` when isolated).

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager};

use crate::browser::library::bookmarks::{
    Bookmark, BookmarkError, BookmarkFolder, BookmarkTree, ImportedBookmark, LoadOutcome, BAR_ROOT,
};
use crate::browser::library::history::{HistoryEntry, ImportedVisit};
use crate::browser::library::recorder::{HistoryRecorder, RecordAction};
use crate::browser::library::{suggest, BrowserLibrary};
use crate::browser::BrowserState;
use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::BrowserLibraryOp;
use crate::ipc::error::{IpcError, IpcErrorCode};

pub const BROWSER_LIBRARY_CHANGED_EVENT: &str = "browser_library_changed";
const LEGACY_MIGRATION_KEY: &str = "ferryx.browser.history.localStorageMigrated";

static LIBRARY: OnceLock<Arc<BrowserLibrary>> = OnceLock::new();
static RECORDER: OnceLock<HistoryRecorder> = OnceLock::new();
static SUGGEST_HTTP_CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();

fn suggest_http_client() -> Result<&'static reqwest::Client, IpcError> {
    SUGGEST_HTTP_CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent(concat!("Ferryx/", env!("CARGO_PKG_VERSION")))
                .timeout(std::time::Duration::from_millis(1500))
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| IpcError::internal(error.clone()))
}

fn recorder() -> &'static HistoryRecorder {
    RECORDER.get_or_init(HistoryRecorder::default)
}

/// Forgets a closed tab's last recorded page.
pub fn forget_tab(browser_id: &str) {
    recorder().forget(browser_id);
}

fn library_data_dir<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<PathBuf, IpcError> {
    crate::browser::data_paths::app_data_root(app)
        .map_err(|error| IpcError::new(IpcErrorCode::IoError, error))
}

pub(crate) fn library<R: tauri::Runtime>(
    app: &AppHandle<R>,
) -> Result<Arc<BrowserLibrary>, IpcError> {
    if let Some(library) = LIBRARY.get() {
        return Ok(Arc::clone(library));
    }
    let dir = library_data_dir(app)?;
    Ok(Arc::clone(
        LIBRARY.get_or_init(|| Arc::new(BrowserLibrary::new(dir))),
    ))
}

/// Tries forwarding a library operation to the daemon when it supports `browserSyncV1`.
/// Returns `None` when no daemon client is managed or the daemon predates `browserSyncV1`.
async fn try_daemon_library<R: tauri::Runtime, T: DeserializeOwned>(
    app: &AppHandle<R>,
    op: BrowserLibraryOp,
) -> Option<Result<T, IpcError>> {
    let client = app.try_state::<Arc<DaemonClient>>()?.inner().clone();
    match client.browser_library_call(op).await {
        Ok(value) => {
            crate::ipc::browser_sync::set_daemon_browser_sync_active(true);
            Some(
                serde_json::from_value(value).map_err(|error| {
                    IpcError::internal(format!("unexpected daemon browser library reply: {error}"))
                }),
            )
        }
        Err(error) if error.code == IpcErrorCode::DaemonUpgradeRequired => {
            crate::ipc::browser_sync::set_daemon_browser_sync_active(false);
            None
        }
        Err(error) => Some(Err(error)),
    }
}

#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum LibraryChange {
    Bookmarks,
    History,
}

fn notify<R: tauri::Runtime>(app: &AppHandle<R>, change: LibraryChange) {
    let _ = app.emit(BROWSER_LIBRARY_CHANGED_EVENT, change);
    crate::ipc::browser_sync::poke();
}

/// Tells every window (and the daemon, when it owns `BrowserLibrary`) that an import changed
/// bookmarks and history.
pub(crate) fn notify_imported<R: tauri::Runtime>(app: &AppHandle<R>) {
    if let Some(client) = app.try_state::<Arc<DaemonClient>>().map(|s| s.inner().clone()) {
        if crate::ipc::browser_sync::daemon_browser_sync_active() {
            tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
                let _ = client.browser_library_call(BrowserLibraryOp::Reload).await;
            }));
            return;
        }
    }
    notify(app, LibraryChange::Bookmarks);
    notify(app, LibraryChange::History);
}

/// Feeds a browser state change from either engine into history. Called from the places that
/// publish `browser_state_changed`; forwards to the daemon when it owns `BrowserLibrary`, or
/// writes locally on a blocking thread when talking to an older daemon.
pub fn observe_browser_state<R: tauri::Runtime>(app: &AppHandle<R>, state: &BrowserState) {
    let Some(action) = recorder().observe(state) else {
        return;
    };
    let app = app.clone();
    tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
        if let Some(client) = app
            .try_state::<Arc<DaemonClient>>()
            .map(|s| s.inner().clone())
        {
            let op = match &action {
                RecordAction::Visit { url, title } => BrowserLibraryOp::HistoryRecordVisit {
                    url: url.clone(),
                    title: title.clone(),
                    visited_at: now_ms(),
                },
                RecordAction::Title { url, title } => BrowserLibraryOp::HistoryUpdateTitle {
                    url: url.clone(),
                    title: title.clone(),
                },
            };
            match client.browser_library_call(op).await {
                Ok(_) => return,
                Err(error) if error.code == IpcErrorCode::DaemonUpgradeRequired => {
                    crate::ipc::browser_sync::set_daemon_browser_sync_active(false);
                }
                Err(error) => {
                    tracing::warn!(?error, "daemon could not record a history visit");
                    return;
                }
            }
        }
        let Ok(library) = library(&app) else { return };
        let result = crate::ipc::run_blocking(move || {
            library
                .with_history(|history| match action {
                    RecordAction::Visit { url, title } => history
                        .record_visit(&url, title.as_deref(), now_ms(), false)
                        .map(|_| ()),
                    RecordAction::Title { url, title } => history.update_title(&url, &title),
                })
                .map_err(IpcError::from)
        })
        .await;
        match result {
            Ok(()) => notify(&app, LibraryChange::History),
            Err(error) => tracing::warn!(?error, "could not record a history visit"),
        }
    }));
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BookmarksView {
    pub tree: BookmarkTree,
    /// "recoveredFromBackup" or "resetCorrupt" when the store needed recovery at open.
    pub recovery: Option<String>,
}

fn bookmarks_view(library: &BrowserLibrary) -> Result<BookmarksView, IpcError> {
    let tree = library.with_bookmarks(|store| Ok(store.tree().clone()))?;
    let recovery = match library.bookmark_recovery() {
        Some(LoadOutcome::RecoveredFromBackup) => Some("recoveredFromBackup".to_string()),
        Some(LoadOutcome::ResetCorrupt) => Some("resetCorrupt".to_string()),
        _ => None,
    };
    Ok(BookmarksView { tree, recovery })
}

/// Runs a bookmark mutation locally, saves atomically, and answers the new tree.
async fn mutate_bookmarks<R, T, F>(
    app: &AppHandle<R>,
    change: F,
) -> Result<(T, BookmarksView), IpcError>
where
    R: tauri::Runtime,
    T: Send + 'static,
    F: FnOnce(&mut crate::browser::library::bookmarks::BookmarkStore) -> Result<T, BookmarkError>
        + Send
        + 'static,
{
    let library = library(app)?;
    let result = crate::ipc::run_blocking(move || {
        let value = library.with_bookmarks(|store| {
            let value = change(store)?;
            store.save()?;
            Ok(value)
        })?;
        Ok((value, bookmarks_view(&library)?))
    })
    .await?;
    notify(app, LibraryChange::Bookmarks);
    Ok(result)
}

#[tauri::command]
pub async fn cmd_browser_bookmarks_get<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<BookmarksView, IpcError> {
    if let Some(result) = try_daemon_library(&app, BrowserLibraryOp::BookmarksGet).await {
        return result;
    }
    let library = library(&app)?;
    crate::ipc::run_blocking(move || bookmarks_view(&library)).await
}

#[tauri::command]
pub async fn cmd_browser_bookmark_add<R: tauri::Runtime>(
    app: AppHandle<R>,
    title: String,
    url: String,
    parent_id: Option<String>,
) -> Result<Bookmark, IpcError> {
    if let Some(result) = try_daemon_library(
        &app,
        BrowserLibraryOp::BookmarkAdd {
            title: title.clone(),
            url: url.clone(),
            parent_id: parent_id.clone(),
        },
    )
    .await
    {
        return result;
    }
    let parent = parent_id.unwrap_or_else(|| BAR_ROOT.to_string());
    Ok(
        mutate_bookmarks(&app, move |store| store.add_bookmark(&title, &url, &parent))
            .await?
            .0,
    )
}

#[tauri::command]
pub async fn cmd_browser_bookmark_folder_create<R: tauri::Runtime>(
    app: AppHandle<R>,
    name: String,
    parent_id: Option<String>,
) -> Result<BookmarkFolder, IpcError> {
    if let Some(result) = try_daemon_library(
        &app,
        BrowserLibraryOp::BookmarkFolderCreate {
            name: name.clone(),
            parent_id: parent_id.clone(),
        },
    )
    .await
    {
        return result;
    }
    let parent = parent_id.unwrap_or_else(|| BAR_ROOT.to_string());
    Ok(
        mutate_bookmarks(&app, move |store| store.create_folder(&name, &parent))
            .await?
            .0,
    )
}

#[tauri::command]
pub async fn cmd_browser_bookmark_update<R: tauri::Runtime>(
    app: AppHandle<R>,
    id: String,
    title: Option<String>,
    url: Option<String>,
) -> Result<BookmarksView, IpcError> {
    if let Some(result) = try_daemon_library(
        &app,
        BrowserLibraryOp::BookmarkUpdate {
            id: id.clone(),
            title: title.clone(),
            url: url.clone(),
        },
    )
    .await
    {
        return result;
    }
    Ok(mutate_bookmarks(&app, move |store| {
        store.update(&id, title.as_deref(), url.as_deref())
    })
    .await?
    .1)
}

#[tauri::command]
pub async fn cmd_browser_bookmark_move<R: tauri::Runtime>(
    app: AppHandle<R>,
    id: String,
    parent_id: String,
    index: Option<usize>,
) -> Result<BookmarksView, IpcError> {
    if let Some(result) = try_daemon_library(
        &app,
        BrowserLibraryOp::BookmarkMove {
            id: id.clone(),
            parent_id: parent_id.clone(),
            index,
        },
    )
    .await
    {
        return result;
    }
    Ok(
        mutate_bookmarks(&app, move |store| store.move_item(&id, &parent_id, index))
            .await?
            .1,
    )
}

#[tauri::command]
pub async fn cmd_browser_bookmark_delete<R: tauri::Runtime>(
    app: AppHandle<R>,
    id: String,
) -> Result<BookmarksView, IpcError> {
    if let Some(result) = try_daemon_library(
        &app,
        BrowserLibraryOp::BookmarkDelete { id: id.clone() },
    )
    .await
    {
        return result;
    }
    Ok(mutate_bookmarks(&app, move |store| store.delete(&id))
        .await?
        .1)
}

/// Bulk insert for the import lane: `root` is "bar" or "other".
#[tauri::command]
pub async fn cmd_browser_bookmarks_import<R: tauri::Runtime>(
    app: AppHandle<R>,
    root: String,
    entries: Vec<ImportedBookmark>,
) -> Result<usize, IpcError> {
    let serialized = serde_json::to_value(&entries)
        .map_err(|error| IpcError::internal(error.to_string()))?;
    if let Some(result) = try_daemon_library(
        &app,
        BrowserLibraryOp::BookmarksImport {
            root: root.clone(),
            entries: serialized,
        },
    )
    .await
    {
        return result;
    }
    Ok(
        mutate_bookmarks(&app, move |store| store.import(&root, &entries))
            .await?
            .0,
    )
}

#[tauri::command]
pub async fn cmd_browser_history_list<R: tauri::Runtime>(
    app: AppHandle<R>,
    query: Option<String>,
    before: Option<i64>,
    limit: Option<usize>,
) -> Result<Vec<HistoryEntry>, IpcError> {
    if let Some(result) = try_daemon_library(
        &app,
        BrowserLibraryOp::HistoryList {
            query: query.clone(),
            before,
            limit,
        },
    )
    .await
    {
        return result;
    }
    let library = library(&app)?;
    crate::ipc::run_blocking(move || {
        Ok(library.with_history(|history| {
            history.list(query.as_deref().unwrap_or(""), before, limit.unwrap_or(200))
        })?)
    })
    .await
}

#[tauri::command]
pub async fn cmd_browser_history_suggest<R: tauri::Runtime>(
    app: AppHandle<R>,
    query: String,
    limit: Option<usize>,
) -> Result<Vec<HistoryEntry>, IpcError> {
    if let Some(result) = try_daemon_library(
        &app,
        BrowserLibraryOp::HistorySuggest {
            query: query.clone(),
            limit,
        },
    )
    .await
    {
        return result;
    }
    let library = library(&app)?;
    crate::ipc::run_blocking(move || {
        Ok(library.with_history(|history| history.suggest(&query, limit.unwrap_or(8)))?)
    })
    .await
}

#[tauri::command]
pub async fn cmd_browser_history_delete<R: tauri::Runtime>(
    app: AppHandle<R>,
    url: String,
) -> Result<bool, IpcError> {
    if let Some(result) = try_daemon_library(
        &app,
        BrowserLibraryOp::HistoryDelete { url: url.clone() },
    )
    .await
    {
        return result;
    }
    let library = library(&app)?;
    let removed = crate::ipc::run_blocking(move || {
        Ok(library.with_history(|history| history.delete_url(&url))?)
    })
    .await?;
    notify(&app, LibraryChange::History);
    Ok(removed)
}

/// Clears visits in `[from, to)` (ms since the Unix epoch); both absent clears everything.
#[tauri::command]
pub async fn cmd_browser_history_clear<R: tauri::Runtime>(
    app: AppHandle<R>,
    from: Option<i64>,
    to: Option<i64>,
) -> Result<(), IpcError> {
    if let Some(result) =
        try_daemon_library::<_, Value>(&app, BrowserLibraryOp::HistoryClear { from, to }).await
    {
        return result.map(|_| ());
    }
    let library = library(&app)?;
    crate::ipc::run_blocking(move || {
        library.with_history(|history| match (from, to) {
            (None, None) => history.clear_all(),
            (from, to) => history
                .clear_range(from.unwrap_or(0), to.unwrap_or(i64::MAX))
                .map(|_| ()),
        })?;
        Ok(())
    })
    .await?;
    notify(&app, LibraryChange::History);
    Ok(())
}

/// Bulk insert for the import lane.
#[tauri::command]
pub async fn cmd_browser_history_import<R: tauri::Runtime>(
    app: AppHandle<R>,
    visits: Vec<ImportedVisit>,
) -> Result<usize, IpcError> {
    let serialized = serde_json::to_value(&visits)
        .map_err(|error| IpcError::internal(error.to_string()))?;
    if let Some(result) = try_daemon_library(
        &app,
        BrowserLibraryOp::HistoryImport { visits: serialized },
    )
    .await
    {
        return result;
    }
    let library = library(&app)?;
    let inserted = crate::ipc::run_blocking(move || {
        Ok(library.with_history(|history| history.import(&visits))?)
    })
    .await?;
    notify(&app, LibraryChange::History);
    Ok(inserted)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyMigration {
    pub imported: usize,
    pub already_migrated: bool,
}

/// One-time move of the UI's old localStorage history into the host store. A second call
/// (another window, a later launch) imports nothing; a failed one leaves nothing to re-import.
#[tauri::command]
pub async fn cmd_browser_history_migrate_legacy<R: tauri::Runtime>(
    app: AppHandle<R>,
    visits: Vec<ImportedVisit>,
) -> Result<LegacyMigration, IpcError> {
    let serialized = serde_json::to_value(&visits)
        .map_err(|error| IpcError::internal(error.to_string()))?;
    if let Some(result) = try_daemon_library(
        &app,
        BrowserLibraryOp::HistoryMigrateLegacy { visits: serialized },
    )
    .await
    {
        return result;
    }
    let library = library(&app)?;
    let result = crate::ipc::run_blocking(move || {
        let imported = library.with_history(|history| {
            history.import_once(LEGACY_MIGRATION_KEY, &now_ms().to_string(), &visits)
        })?;
        Ok(match imported {
            Some(imported) => LegacyMigration {
                imported,
                already_migrated: false,
            },
            None => LegacyMigration {
                imported: 0,
                already_migrated: true,
            },
        })
    })
    .await?;
    if result.imported > 0 {
        notify(&app, LibraryChange::History);
    }
    Ok(result)
}

/// The UI owns the "remember browsing history" setting and reports it here; nothing is
/// recorded until it does.
#[tauri::command]
pub async fn cmd_browser_history_set_enabled<R: tauri::Runtime>(
    app: AppHandle<R>,
    enabled: bool,
) {
    recorder().set_enabled(enabled);
    let _ = try_daemon_library::<_, Value>(&app, BrowserLibraryOp::HistorySetEnabled { enabled })
        .await;
}

/// Opt-in search-engine suggestions. Any failure (offline, timeout, unexpected body) is an
/// error the omnibox answers by showing local suggestions only.
#[tauri::command]
pub async fn cmd_browser_search_suggest<R: tauri::Runtime>(
    app: AppHandle<R>,
    engine: String,
    query: String,
) -> Result<Vec<String>, IpcError> {
    if let Some(result) = try_daemon_library(
        &app,
        BrowserLibraryOp::SearchSuggest {
            engine: engine.clone(),
            query: query.clone(),
        },
    )
    .await
    {
        return result;
    }
    let unavailable = |message: String| IpcError::new(IpcErrorCode::HostUnavailable, message);
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    let url = suggest::suggest_url(&engine, &query).ok_or_else(|| {
        IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!("unknown search engine: {engine}"),
        )
    })?;
    let client = suggest_http_client()?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|error| unavailable(error.to_string()))?;
    if !response.status().is_success() {
        return Err(unavailable(format!(
            "suggest endpoint answered {}",
            response.status()
        )));
    }
    let body = response
        .bytes()
        .await
        .map_err(|error| unavailable(error.to_string()))?;
    suggest::parse_open_search(&body, 6)
        .ok_or_else(|| unavailable("suggest endpoint sent an unexpected body".into()))
}

#[cfg(test)]
mod suggest_client_tests {
    use super::*;

    #[test]
    fn suggest_http_client_reuses_same_static_instance() {
        let first = suggest_http_client().expect("suggest HTTP client should initialize");
        let second = suggest_http_client().expect("suggest HTTP client should be reused");
        assert!(std::ptr::eq(first, second));
    }
}
