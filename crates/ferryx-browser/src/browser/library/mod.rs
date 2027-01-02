//! The browser library: bookmarks, history and omnibox suggestions, shared by both engines.
//! Stores live under `<data>/browser/`; see each module for the bulk-insert API importers use.

pub mod bookmarks;
pub mod context_awareness;
pub mod history;
pub mod recorder;
pub mod suggest;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use bookmarks::{BookmarkError, BookmarkStore, LoadOutcome};
use context_awareness::{ContextAwarenessError, ContextAwarenessStore};
use history::{HistoryError, HistoryStore};

/// Lazily opened stores for one data dir. Every method does blocking I/O.
pub struct BrowserLibrary {
    data_dir: PathBuf,
    bookmarks: Mutex<Option<BookmarkStore>>,
    history: Mutex<Option<HistoryStore>>,
    context_awareness: Mutex<Option<ContextAwarenessStore>>,
    recovered: Mutex<Option<LoadOutcome>>,
}

impl BrowserLibrary {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            bookmarks: Mutex::new(None),
            history: Mutex::new(None),
            context_awareness: Mutex::new(None),
            recovered: Mutex::new(None),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Runs `f` on the bookmark store, opening it on first use.
    pub fn with_bookmarks<T>(
        &self,
        f: impl FnOnce(&mut BookmarkStore) -> Result<T, BookmarkError>,
    ) -> Result<T, BookmarkError> {
        let mut guard = self
            .bookmarks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let store = match guard.as_mut() {
            Some(store) => store,
            None => {
                let (store, outcome) =
                    BookmarkStore::open(BookmarkStore::default_path(&self.data_dir));
                if matches!(
                    outcome,
                    LoadOutcome::RecoveredFromBackup | LoadOutcome::ResetCorrupt
                ) {
                    tracing::warn!(?outcome, "bookmark store was unreadable");
                    *self
                        .recovered
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = Some(outcome);
                }
                guard.insert(store)
            }
        };
        f(store)
    }

    /// The recovery the bookmark store needed when it was opened, if any.
    pub fn bookmark_recovery(&self) -> Option<LoadOutcome> {
        *self
            .recovered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `f` on the history store, opening it on first use.
    pub fn with_history<T>(
        &self,
        f: impl FnOnce(&mut HistoryStore) -> Result<T, HistoryError>,
    ) -> Result<T, HistoryError> {
        let mut guard = self.history.lock().unwrap_or_else(PoisonError::into_inner);
        let store = match guard.as_mut() {
            Some(store) => store,
            None => guard.insert(HistoryStore::open(&HistoryStore::default_path(
                &self.data_dir,
            ))?),
        };
        f(store)
    }

    /// Runs `f` on the context awareness store, opening it on first use.
    pub fn with_context_awareness<T>(
        &self,
        f: impl FnOnce(&mut ContextAwarenessStore) -> Result<T, ContextAwarenessError>,
    ) -> Result<T, ContextAwarenessError> {
        let mut guard = self
            .context_awareness
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let store = match guard.as_mut() {
            Some(store) => store,
            None => guard.insert(ContextAwarenessStore::open(
                &ContextAwarenessStore::default_path(&self.data_dir),
            )?),
        };
        f(store)
    }

    /// Closes any cached bookmark, history, and context awareness handles so another process
    /// (for example an older desktop app that does not speak `browserSyncV1`) has uncontended
    /// disk access. The next `with_*` call reloads fresh state from disk.
    pub fn close(&self) {
        *self
            .bookmarks
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        *self.history.lock().unwrap_or_else(PoisonError::into_inner) = None;
        *self
            .context_awareness
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        *self
            .recovered
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Whether any library store is currently open in memory.
    #[must_use]
    pub fn is_open(&self) -> bool {
        let bookmarks_open = self
            .bookmarks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        let history_open = self
            .history
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        let context_open = self
            .context_awareness
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        bookmarks_open || history_open || context_open
    }
}

#[cfg(test)]
mod close_reload_tests {
    use super::*;
    use bookmarks::{BookmarkStore, BAR_ROOT};

    #[test]
    fn close_releases_handles_and_reloads_external_bookmark_writes_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let lib = BrowserLibrary::new(dir.path());
        assert!(!lib.is_open());

        lib.with_bookmarks(|store| {
            store.add_bookmark("Initial", "https://initial.example/", BAR_ROOT)?;
            store.save()
        })
        .unwrap();
        assert!(lib.is_open());

        lib.close();
        assert!(!lib.is_open());

        // Simulate another process (e.g. an older app) editing bookmarks.json while closed.
        let (mut external, _) = BookmarkStore::open(BookmarkStore::default_path(dir.path()));
        external
            .add_bookmark("External", "https://external.example/", BAR_ROOT)
            .unwrap();
        external.save().unwrap();

        let titles: Vec<String> = lib
            .with_bookmarks(|store| {
                Ok(store
                    .tree()
                    .bookmarks
                    .iter()
                    .map(|b| b.title.clone())
                    .collect())
            })
            .unwrap();
        assert!(lib.is_open());
        assert!(titles.contains(&"Initial".to_string()));
        assert!(titles.contains(&"External".to_string()));
    }
}
