//! Pure agent history indexing/search core shared between desktop IPC and the remote gateway.

use std::sync::{Mutex, OnceLock};

use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
pub use ferryx_scope::agent_discovery::{
    history_root_for, provider_history_roots, provider_history_roots_with_env,
};
use ferryx_scope::history::index::{
    HistoryIndex, HistoryRootSet, IndexConfig, IndexedSearchPage, IndexedSearchQuery, SearchError,
};
use ferryx_scope::history::{History, HistoryError};

pub fn map_history_error(error: HistoryError) -> IpcError {
    match error {
        HistoryError::Unsupported => {
            IpcError::new(IpcErrorCode::InvalidRequest, "unsupported history provider")
        }
        HistoryError::InvalidRequest => {
            IpcError::new(IpcErrorCode::InvalidRequest, "invalid history request")
        }
        HistoryError::NotFound => IpcError::new(IpcErrorCode::NotFound, "history entry not found"),
        HistoryError::SourceChanged => IpcError::new(
            IpcErrorCode::InternalError,
            "history source modified during scan",
        ),
        HistoryError::OutsideRoot => IpcError::new(
            IpcErrorCode::InternalError,
            "history path escapes root directory",
        ),
        HistoryError::Io => IpcError::new(IpcErrorCode::IoError, "history i/o error"),
        HistoryError::ProviderOwned => IpcError::new(
            IpcErrorCode::InternalError,
            "history conversation already owned",
        ),
        HistoryError::InvalidIdentity => IpcError::new(
            IpcErrorCode::InternalError,
            "invalid history session identity",
        ),
    }
}

pub fn history_store() -> Result<&'static Mutex<History>, IpcError> {
    static STORE: OnceLock<Option<Mutex<History>>> = OnceLock::new();
    let store_opt = STORE.get_or_init(|| {
        ferryx_foundation::runtime_paths::home_dir()
            .map(|home| Mutex::new(History::new(provider_history_roots(&home))))
    });
    store_opt.as_ref().ok_or_else(|| {
        IpcError::new(
            IpcErrorCode::InternalError,
            "failed to resolve user home directory for history store",
        )
    })
}

pub fn map_search_error(error: SearchError) -> IpcError {
    match error {
        SearchError::InvalidRequest => IpcError::new(
            IpcErrorCode::InvalidRequest,
            "invalid history search request",
        ),
        SearchError::DeadlineExceeded => IpcError::new(
            IpcErrorCode::InternalError,
            "DEADLINE_EXCEEDED: history search exceeded 1000 ms",
        ),
        SearchError::Io => IpcError::new(IpcErrorCode::IoError, "history index i/o error"),
        SearchError::SourceChanged => {
            IpcError::new(IpcErrorCode::InternalError, "history source changed")
        }
    }
}

pub fn index_roots() -> Result<HistoryRootSet, IpcError> {
    let home = ferryx_foundation::runtime_paths::home_dir()
        .ok_or_else(|| IpcError::new(IpcErrorCode::IoError, "history home unavailable"))?;
    Ok(HistoryRootSet::resolve(
        &[("default".into(), home)],
        provider_history_roots,
    ))
}

pub fn open_index() -> Result<HistoryIndex, IpcError> {
    let data = ferryx_worktree::naming::data_dir_with_env(|key| std::env::var_os(key)).ok_or_else(
        || IpcError::new(IpcErrorCode::IoError, "history data directory unavailable"),
    )?;
    HistoryIndex::open(&data, IndexConfig::default()).map_err(map_search_error)
}

pub fn history_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

pub fn search_local(query: IndexedSearchQuery<'_>) -> Result<IndexedSearchPage, IpcError> {
    if query.query.len() > 4096 || query.limit == 0 {
        return Err(map_search_error(SearchError::InvalidRequest));
    }
    let store = history_store()?;
    let mut history = store
        .lock()
        .map_err(|_| IpcError::new(IpcErrorCode::InternalError, "history store mutex poisoned"))?;
    let mut index = open_index()?;
    index
        .refresh(&index_roots()?, &mut history, history_now_ms())
        .map_err(map_search_error)?;
    index.search_indexed(query).map_err(map_search_error)
}

/// Blocking adapter used by remote routes, which must invoke it through `run_blocking`.
pub fn read_for_remote(
    entry_key: &str,
    cursor: Option<&str>,
    limit: usize,
) -> Result<ferryx_scope::history::Page<ferryx_scope::history::Message>, IpcError> {
    let trimmed = entry_key.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return Err(IpcError::new(
            IpcErrorCode::InvalidRequest,
            "entryKey must be a valid opaque history key",
        ));
    }
    let store = history_store()?;
    let guard = store
        .lock()
        .map_err(|_| IpcError::new(IpcErrorCode::InternalError, "history store mutex poisoned"))?;
    let mut page = guard
        .read(trimmed, cursor, limit)
        .map_err(map_history_error)?;
    sanitize_remote_read_page(&mut page);
    Ok(page)
}

fn sanitize_remote_read_page(
    page: &mut ferryx_scope::history::Page<ferryx_scope::history::Message>,
) {
    use ferryx_remote_core::browser_security::sanitize_public_string;
    for msg in &mut page.items {
        msg.role = sanitize_public_string(&msg.role);
        msg.text = sanitize_public_string(&msg.text);
        msg.id = msg.id.as_deref().map(sanitize_public_string);
        msg.parent_id = msg.parent_id.as_deref().map(sanitize_public_string);
    }
    for warning in &mut page.warnings {
        *warning = sanitize_public_string(warning);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_for_remote_rejects_empty_and_path_like_keys() {
        for bad in ["", "   ", "../etc/passwd", "foo/bar", "foo\\bar"] {
            let err = read_for_remote(bad, None, 20).expect_err("path-like key must fail");
            assert_eq!(err.code, IpcErrorCode::InvalidRequest);
        }
    }

    #[test]
    fn read_for_remote_rejects_unknown_key() {
        let err = read_for_remote("nonexistent-opaque-key-12345", None, 20)
            .expect_err("unknown key must fail");
        assert!(matches!(
            err.code,
            IpcErrorCode::NotFound | IpcErrorCode::InvalidRequest | IpcErrorCode::InternalError
        ));
    }
}

/// Blocking adapter used by remote routes, which must invoke it through `run_blocking`.
pub fn search_for_remote(query: IndexedSearchQuery<'_>) -> Result<IndexedSearchPage, IpcError> {
    let terms = query.query.to_owned();
    let mut page = search_local(query)?;
    sanitize_remote_page(&mut page, &terms);
    Ok(page)
}

pub fn sanitize_remote_page(page: &mut IndexedSearchPage, query: &str) {
    use ferryx_remote_core::browser_security::sanitize_public_string;
    for hit in &mut page.items {
        hit.entry.cwd.clear();
        hit.entry.provider_session.transcript_path = None;
        hit.entry.provider_session.id = sanitize_public_string(&hit.entry.provider_session.id);
        hit.entry.provider_session.launcher = None;
        hit.entry.version = hit.entry.version.as_deref().map(sanitize_public_string);
        hit.entry.parent_id = hit.entry.parent_id.as_deref().map(sanitize_public_string);
        hit.account_id = sanitize_public_string(&hit.account_id);
        hit.message_id = sanitize_public_string(&hit.message_id);
        hit.role = sanitize_public_string(&hit.role);
        let text = sanitize_public_string(&hit.snippet.text);
        hit.snippet = ferryx_scope::history::index::make_snippet(&text, query);
    }
    for warning in &mut page.warnings {
        *warning = sanitize_public_string(warning);
    }
    for root in &mut page.coverage.excluded_roots {
        *root = sanitize_public_string(root);
    }
}
