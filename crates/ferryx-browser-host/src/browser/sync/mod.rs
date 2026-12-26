//! End-to-end encrypted browser sync: bookmarks and folders, history, open Spaces and tabs, and
//! browser settings. Saved passwords sync through the vault's own device sync
//! (`vault::device_sync`) and are not handled here; cookies and extensions are not synced.
//! `docs/browser/SYNC.md` is the design document.
//!
//! * [`crypto`]: the per-account sync key, record AEAD, recovery secret.
//! * [`model`] / [`merge`]: plaintext record shapes and the merge rules.
//! * [`state`]: this device's cursor, mirror and settings clocks.
//! * [`transport`]: the account service client, the vault key broker, the local key slot.
//! * [`engine`]: one sync cycle; [`keys`]: turning sync on, joining, recovery, reset.
//!
//! Everything here blocks (SQLite, keystore, HTTP through a runtime handle): call it through
//! `ferryx_foundation::blocking::run_blocking`.

pub use ferryx_browser::browser::sync::{crypto, merge, model, state};
pub use ferryx_browser::browser::sync::{now_ms, SyncError, SyncReport};
pub mod engine;
pub mod keys;
pub mod transport;

#[cfg(test)]
mod e2e_tests;

use std::path::PathBuf;
use std::sync::Arc;

use crate::browser::library::BrowserLibrary;

pub use transport::{KeyBroker, KeySlot, SyncServer};

/// Every dependency one sync operation needs. Tests build it from in-process fakes and a real
/// in-process account server.
#[derive(Clone)]
pub struct SyncContext {
    pub data_dir: PathBuf,
    pub library: Arc<BrowserLibrary>,
    pub server: Arc<dyn SyncServer>,
    pub broker: Arc<dyn KeyBroker>,
    pub key_slot: Arc<dyn KeySlot>,
}

impl SyncContext {
    #[must_use]
    pub fn state_path(&self) -> PathBuf {
        state::SyncState::default_path(&self.data_dir)
    }

    /// # Errors
    /// [`SyncError::Local`] when the state database cannot be opened.
    pub fn state(&self) -> Result<state::SyncState, SyncError> {
        state::SyncState::open(&self.state_path())
    }
}
