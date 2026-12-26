#[cfg(feature = "desktop")]
use crate::agent_history::history::index::IndexStatus;
use crate::agent_history::history::index::{
    HistoryIndex, HistoryRootSet, IndexConfig, IndexedSearchPage, IndexedSearchQuery, SearchError,
};
use crate::agent_history::history::{History, HistoryError};
#[cfg(any(feature = "desktop", test))]
use crate::agent_history::history::{Message, Page};
#[cfg(feature = "desktop")]
use crate::ipc::run_blocking;
use crate::ipc::{IpcError, IpcErrorCode};
#[cfg(test)]
use crate::scoped_contracts::CanonicalProvider;
use std::sync::{Mutex, OnceLock};

pub use ferryx_scope::agent_discovery::{
    history_root_for, provider_history_roots, provider_history_roots_with_env,
};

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

fn history_store() -> Result<&'static Mutex<History>, IpcError> {
    static STORE: OnceLock<Option<Mutex<History>>> = OnceLock::new();
    let store_opt = STORE.get_or_init(|| {
        crate::ipc::file_link::home_dir()
            .map(|home| Mutex::new(History::new(provider_history_roots(&home))))
    });
    store_opt.as_ref().ok_or_else(|| {
        IpcError::new(
            IpcErrorCode::InternalError,
            "failed to resolve user home directory for history store",
        )
    })
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_agent_history_search(
    provider: Option<String>,
    cwd: Option<String>,
    query: String,
    cursor: Option<String>,
    limit: Option<usize>,
    human_only: Option<bool>,
    tags: Option<Vec<String>>,
    account_id: Option<String>,
) -> Result<IndexedSearchPage, IpcError> {
    if query.len() > 4096 {
        return Err(IpcError::new(
            IpcErrorCode::InvalidRequest,
            "query cannot exceed 4096 bytes",
        ));
    }
    run_blocking(move || {
        search_local(IndexedSearchQuery {
            provider: provider.as_deref(),
            account_id: account_id.as_deref(),
            cwd: cwd.as_deref(),
            query: &query,
            cursor: cursor.as_deref(),
            limit: limit.unwrap_or(20),
            human_only: human_only.unwrap_or(false),
            tags: tags.as_deref().unwrap_or(&[]),
        })
    })
    .await
}

fn map_search_error(error: SearchError) -> IpcError {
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

fn index_roots() -> Result<HistoryRootSet, IpcError> {
    let home = crate::ipc::file_link::home_dir()
        .ok_or_else(|| IpcError::new(IpcErrorCode::IoError, "history home unavailable"))?;
    Ok(HistoryRootSet::resolve(
        &[("default".into(), home)],
        provider_history_roots,
    ))
}

fn open_index() -> Result<HistoryIndex, IpcError> {
    let data = crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key)).ok_or_else(
        || IpcError::new(IpcErrorCode::IoError, "history data directory unavailable"),
    )?;
    HistoryIndex::open(&data, IndexConfig::default()).map_err(map_search_error)
}

fn history_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn search_local(query: IndexedSearchQuery<'_>) -> Result<IndexedSearchPage, IpcError> {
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
pub(crate) fn search_for_remote(
    query: IndexedSearchQuery<'_>,
) -> Result<IndexedSearchPage, IpcError> {
    let terms = query.query.to_owned();
    let mut page = search_local(query)?;
    sanitize_remote_page(&mut page, &terms);
    Ok(page)
}

fn sanitize_remote_page(page: &mut IndexedSearchPage, query: &str) {
    use crate::remote::browser_security::sanitize_public_string;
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
        hit.snippet = crate::agent_history::history::index::make_snippet(&text, query);
    }
    for warning in &mut page.warnings {
        *warning = sanitize_public_string(warning);
    }
    for root in &mut page.coverage.excluded_roots {
        *root = sanitize_public_string(root);
    }
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_agent_history_index_status() -> Result<IndexStatus, IpcError> {
    run_blocking(|| Ok(open_index()?.status())).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_agent_history_index_rebuild() -> Result<IndexStatus, IpcError> {
    run_blocking(|| {
        let store = history_store()?;
        let mut history = store.lock().map_err(|_| {
            IpcError::new(IpcErrorCode::InternalError, "history store mutex poisoned")
        })?;
        open_index()?
            .purge_and_rebuild(&index_roots()?, &mut history, history_now_ms())
            .map_err(map_search_error)
    })
    .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_agent_history_read(
    entry_key: String,
    cursor: Option<String>,
    limit: Option<usize>,
) -> Result<Page<Message>, IpcError> {
    if entry_key.trim().is_empty() {
        return Err(IpcError::new(
            IpcErrorCode::InvalidRequest,
            "entry_key cannot be empty",
        ));
    }
    let limit = limit.unwrap_or(20);

    run_blocking(move || {
        let store = history_store()?;
        let guard = store.lock().map_err(|e| {
            IpcError::new(
                IpcErrorCode::InternalError,
                format!("history store mutex poisoned: {e}"),
            )
        })?;
        guard
            .read(&entry_key, cursor.as_deref(), limit)
            .map_err(map_history_error)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_errors_map_to_ipc_error_codes() {
        assert_eq!(
            map_history_error(HistoryError::Unsupported).code,
            IpcErrorCode::InvalidRequest
        );
        assert_eq!(
            map_history_error(HistoryError::InvalidRequest).code,
            IpcErrorCode::InvalidRequest
        );
        assert_eq!(
            map_history_error(HistoryError::NotFound).code,
            IpcErrorCode::NotFound
        );
        assert_ne!(
            map_history_error(HistoryError::Io).code,
            IpcErrorCode::NotFound
        );
    }

    #[test]
    fn history_page_serializes_with_camel_case_wire_keys() {
        let message = Message {
            ordinal: 1,
            role: "user".into(),
            text: "hello world".into(),
            id: Some("msg-1".into()),
            parent_id: None,
        };
        let page = Page {
            items: vec![message],
            next_cursor: Some("c1".into()),
            partial: false,
            warnings: vec![],
        };

        let val = serde_json::to_value(&page).expect("Page serializes to Value");
        let obj = val.as_object().expect("Page serializes to JSON object");

        assert!(obj.contains_key("items"), "must contain camelCase 'items'");
        assert!(
            obj.contains_key("nextCursor"),
            "must contain camelCase 'nextCursor'"
        );
        assert!(
            obj.contains_key("partial"),
            "must contain camelCase 'partial'"
        );
        assert!(
            obj.contains_key("warnings"),
            "must contain camelCase 'warnings'"
        );
        assert!(
            !obj.contains_key("next_cursor"),
            "must NOT contain snake_case 'next_cursor'"
        );
    }

    #[test]
    fn remote_search_response_strips_paths_and_recomputes_snippet_offsets() {
        use crate::agent_history::history::index::{Coverage, IndexedHit, Snippet};
        use crate::daemon::protocol::{AgentProviderSession, AgentProviderSessionKey};
        let mut page = IndexedSearchPage {
            items: vec![IndexedHit {
                entry: crate::agent_history::history::Entry {
                    entry_key: "opaque-key".into(),
                    provider: CanonicalProvider::Codex,
                    provider_session: AgentProviderSession {
                        key: AgentProviderSessionKey::SessionId,
                        id: "session".into(),
                        transcript_path: Some("/Users/private/transcript.jsonl".into()),
                        launcher: None,
                    },
                    cwd: "/Users/private/project".into(),
                    version: None,
                    parent_id: None,
                    modified_ms: None,
                },
                account_id: "default".into(),
                message_id: "/Users/private/message".into(),
                ordinal: 1,
                role: "user".into(),
                snippet: Snippet {
                    text: "read /Users/private/secret.txt hello".into(),
                    matches: vec![(0, 4)],
                },
                score: 2.0,
                timestamp_ms: 1,
                rank_bucket: 2_000_000,
                rowid: 1,
            }],
            next_cursor: None,
            partial: false,
            warnings: vec!["read /Users/private/log".into()],
            coverage: Coverage::default(),
        };
        sanitize_remote_page(&mut page, "hello");
        let wire = serde_json::to_string(&page).unwrap();
        assert!(!wire.contains("/Users/private"));
        assert!(page.items[0].entry.cwd.is_empty());
        assert!(page.items[0]
            .entry
            .provider_session
            .transcript_path
            .is_none());
        let snippet = &page.items[0].snippet;
        assert!(snippet
            .matches
            .iter()
            .any(|&(a, b)| &snippet.text[a..b] == "hello"));
    }
}
