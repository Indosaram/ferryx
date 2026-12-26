#[cfg(any(feature = "desktop", test))]
use crate::agent_history::history::index::IndexedSearchPage;
#[cfg(feature = "desktop")]
use crate::agent_history::history::index::{IndexStatus, IndexedSearchQuery};
#[cfg(test)]
use crate::agent_history::history::HistoryError;
#[cfg(any(feature = "desktop", test))]
use crate::agent_history::history::{Message, Page};
#[cfg(feature = "desktop")]
use crate::ipc::run_blocking;
#[cfg(feature = "desktop")]
use crate::ipc::IpcError;
#[cfg(any(feature = "desktop", test))]
use crate::ipc::IpcErrorCode;
#[cfg(test)]
use crate::scoped_contracts::CanonicalProvider;

pub use ferryx_remote_gateway::remote_ipc::agent_history::{
    history_now_ms, history_root_for, history_store, index_roots, map_history_error,
    map_search_error, open_index, provider_history_roots, provider_history_roots_with_env,
    sanitize_remote_page, search_for_remote, search_local,
};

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
