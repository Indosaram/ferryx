//! Daemon integration for reboot & crash visual terminal scrollback preservation.
//!
//! Coordinates:
//! - The persisted `persist_scrollback_across_reboots` preference (`<data>/scrollback-persistence.json`).
//! - Event-driven debounced snapshot persistence on terminal idle and agent turn-end.
//! - Graceful daemon shutdown flush for eligible live local sessions.
//! - Snapshot deletion on explicit user session close.
//! - Cold-boot recovery preload (fail-closed) into `RetainedHistory` / `OutputHub` + `ScreenMirror`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ferryx_terminal::preferences::DEFAULT_PERSIST_SCROLLBACK_ACROSS_REBOOTS;
use ferryx_terminal::scrollback_store::{ScrollbackDiskStore, ScrollbackSnapshot};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::daemon::pane_continuity::records::{is_background, RestoreSpawn};
use crate::daemon::pane_continuity::store::PaneState;
use crate::daemon::session_service::DaemonSessionService;

/// Filename holding the daemon's persisted scrollback-preservation toggle under `<data>`.
pub const SCROLLBACK_PERSISTENCE_FILE_NAME: &str = "scrollback-persistence.json";

/// Idle debounce after terminal output/input/resize activity before snapshotting to disk.
const IDLE_DEBOUNCE: Duration = Duration::from_secs(15);
/// Shorter debounce after an agent finishes a turn (`idle`, `waiting`, or explicit `outcome`).
const TURN_END_DEBOUNCE: Duration = Duration::from_secs(2);
/// Upper bound on how long a continuously busy pane stays unsaved in case of sudden crash.
const MAX_DIRTY_AGE: Duration = Duration::from_secs(60);
/// Overall time budget for flushing dirty sessions during graceful daemon shutdown.
const SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedScrollbackPersistence {
    enabled: bool,
}

fn read_persisted_enabled(path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return DEFAULT_PERSIST_SCROLLBACK_ACROSS_REBOOTS;
    };
    serde_json::from_slice::<PersistedScrollbackPersistence>(&bytes)
        .map(|doc| doc.enabled)
        .unwrap_or(DEFAULT_PERSIST_SCROLLBACK_ACROSS_REBOOTS)
}

/// Persisted daemon preference governing whether redacted scrollback tails are written to disk
/// and preloaded after a restart/reboot. Defaults to enabled; only an explicit readable `false`
/// turns it off.
#[derive(Debug)]
pub struct ScrollbackPersistenceSetting {
    enabled: AtomicBool,
    path: Option<PathBuf>,
    write_lock: std::sync::Mutex<()>,
}

impl ScrollbackPersistenceSetting {
    pub fn in_memory(enabled: bool) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
            path: None,
            write_lock: std::sync::Mutex::new(()),
        }
    }

    pub fn load(path: Option<PathBuf>) -> Self {
        let enabled = path.as_deref().map_or(
            DEFAULT_PERSIST_SCROLLBACK_ACROSS_REBOOTS,
            read_persisted_enabled,
        );
        Self {
            enabled: AtomicBool::new(enabled),
            path,
            write_lock: std::sync::Mutex::new(()),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Persists `enabled` atomically with owner-only permissions and updates the in-memory flag.
    /// Blocking: performs disk I/O (must run via `run_blocking`).
    pub fn set_blocking(&self, enabled: bool) -> std::io::Result<()> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(path) = self.path.as_deref() {
            crate::remote::auth::write_private_json(
                path,
                &PersistedScrollbackPersistence { enabled },
            )?;
        }
        self.enabled.store(enabled, Ordering::Release);
        Ok(())
    }
}

/// Daemon-owned coordinator holding the bounded on-disk scrollback store, persisted preference,
/// and per-session last-saved sequence tracking.
pub struct ScrollbackPersistence {
    store: ScrollbackDiskStore,
    setting: Arc<ScrollbackPersistenceSetting>,
    last_saved_seq: Mutex<HashMap<String, u64>>,
}

impl ScrollbackPersistence {
    pub fn new(store: ScrollbackDiskStore, setting: Arc<ScrollbackPersistenceSetting>) -> Self {
        Self {
            store,
            setting,
            last_saved_seq: Mutex::new(HashMap::new()),
        }
    }

    pub fn under_data_dir(data_dir: &Path) -> Self {
        let store = ScrollbackDiskStore::under_data_dir(data_dir);
        let setting = Arc::new(ScrollbackPersistenceSetting::load(Some(
            data_dir.join(SCROLLBACK_PERSISTENCE_FILE_NAME),
        )));
        Self::new(store, setting)
    }

    pub fn store(&self) -> &ScrollbackDiskStore {
        &self.store
    }

    pub fn setting(&self) -> &Arc<ScrollbackPersistenceSetting> {
        &self.setting
    }

    pub fn enabled(&self) -> bool {
        self.setting.enabled()
    }

    pub fn forget_tracking(&self, session_id: &str) {
        self.last_saved_seq.lock().remove(session_id);
    }

    fn last_saved(&self, session_id: &str) -> Option<u64> {
        self.last_saved_seq.lock().get(session_id).copied()
    }

    fn mark_saved(&self, session_id: &str, sequence: u64) {
        self.last_saved_seq
            .lock()
            .insert(session_id.to_string(), sequence);
    }

    fn retain_live(&self, live: &HashSet<String>) {
        self.last_saved_seq.lock().retain(|id, _| live.contains(id));
    }
}

#[derive(Clone, Copy)]
struct PendingFlush {
    first_dirty: tokio::time::Instant,
    flush_at: tokio::time::Instant,
}

impl DaemonSessionService {
    /// Whether persisting and restoring visual terminal scrollback across restarts is enabled.
    pub fn scrollback_persistence_enabled(&self) -> bool {
        self.scrollback_persistence.enabled()
    }

    /// Whether `session_id` is eligible to persist its visual scrollback tail to disk.
    /// Excludes disabled preference, handover-closed writers, non-local/paired/remote sessions,
    /// hidden/role/supervisor background panes, private/isolated launch profiles, ephemeral
    /// (`continuity_not_saved`) panes, and closing/closed panes.
    pub fn should_persist_scrollback(&self, session_id: &str) -> bool {
        if !self.scrollback_persistence.enabled() || self.pane_continuity.writes_closed() {
            return false;
        }
        if !self.session_router.is_local_session(session_id) {
            return false;
        }
        if !self.shown_to_people(session_id) {
            return false;
        }
        if let Some(meta) = self.session_metadata.read().get(session_id) {
            if meta.continuity_not_saved {
                return false;
            }
            if meta.launch_profile.as_ref().is_some_and(|stored| {
                stored.profile.hub_env.private_agent.is_some() || stored.profile.hub_env.isolated
            }) {
                return false;
            }
        }
        if let Some(record) = self.pane_records.get(session_id) {
            if is_background(&record)
                || matches!(record.state, PaneState::Closing | PaneState::Closed)
            {
                return false;
            }
        }
        true
    }

    /// Persists `session_id`'s redacted, compressed scrollback tail if eligible and changed since
    /// its last snapshot. All disk I/O runs strictly via `run_blocking`.
    pub async fn persist_session_scrollback_if_changed(&self, session_id: &str) -> bool {
        if !self.should_persist_scrollback(session_id) {
            return false;
        }
        let Some((bytes, end_seq, missing_output)) = self
            .terminal_service
            .output_hub()
            .scrollback_snapshot_bytes(session_id)
        else {
            return false;
        };
        if self.scrollback_persistence.last_saved(session_id) == Some(end_seq) {
            return false;
        }
        if self.pane_continuity.writes_closed() {
            return false;
        }
        let store = self.scrollback_persistence.store();
        let id = session_id.to_string();
        let saved = if missing_output {
            store.save_partial(id, bytes).await
        } else {
            store.save(id, bytes).await
        };
        match saved {
            Ok(_) => {
                self.scrollback_persistence.mark_saved(session_id, end_seq);
                true
            }
            Err(error) => {
                tracing::warn!(
                    %session_id,
                    %error,
                    "Failed to persist terminal scrollback snapshot"
                );
                false
            }
        }
    }

    /// Event-driven debounced background task that persists dirty eligible panes after idle
    /// output settles or promptly after an agent turn finishes. Parks with zero timer wakeups
    /// while no pane has unsaved output.
    pub fn spawn_scrollback_persistence(self: &Arc<Self>) {
        let service = Arc::downgrade(self);
        let mut activity = self.terminal_service.output_hub().subscribe_activity();
        let mut agents = self.agent_states.subscribe_updates();
        ferryx_foundation::task::spawn(async move {
            let mut pending: HashMap<String, PendingFlush> = HashMap::new();
            loop {
                let next_due = pending.values().map(|entry| entry.flush_at).min();
                let wait_due = async {
                    match next_due {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    touched = activity.changed() => {
                        if touched.is_err() {
                            return;
                        }
                        let Some(service) = service.upgrade() else {
                            return;
                        };
                        if service.pane_continuity.writes_closed() {
                            return;
                        }
                        if !service.scrollback_persistence.enabled() {
                            pending.clear();
                            continue;
                        }
                        let now = tokio::time::Instant::now();
                        for sid in service.terminal_service.list_sessions() {
                            if !service.session_has_unsaved_scrollback(&sid) {
                                continue;
                            }
                            let entry = pending.entry(sid).or_insert(PendingFlush {
                                first_dirty: now,
                                flush_at: now + IDLE_DEBOUNCE,
                            });
                            entry.flush_at =
                                (now + IDLE_DEBOUNCE).min(entry.first_dirty + MAX_DIRTY_AGE);
                        }
                    }
                    update = agents.recv() => {
                        match update {
                            Err(broadcast::error::RecvError::Closed) => return,
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                let Some(service) = service.upgrade() else {
                                    return;
                                };
                                if service.pane_continuity.writes_closed() {
                                    return;
                                }
                                if service.scrollback_persistence.enabled() {
                                    let now = tokio::time::Instant::now();
                                    for sid in service.terminal_service.list_sessions() {
                                        if service.session_has_unsaved_scrollback(&sid) {
                                            schedule_turn_end(&mut pending, sid, now);
                                        }
                                    }
                                }
                            }
                            Ok(update) => {
                                if update.is_snapshot {
                                    continue;
                                }
                                let is_turn_end = update.state.outcome.is_some()
                                    || matches!(update.state.state.as_str(), "idle" | "waiting");
                                if !is_turn_end {
                                    continue;
                                }
                                let Some(service) = service.upgrade() else {
                                    return;
                                };
                                if service.pane_continuity.writes_closed() {
                                    return;
                                }
                                if service.session_has_unsaved_scrollback(&update.state.session_id) {
                                    schedule_turn_end(
                                        &mut pending,
                                        update.state.session_id,
                                        tokio::time::Instant::now(),
                                    );
                                }
                            }
                        }
                    }
                    () = wait_due => {
                        let Some(service) = service.upgrade() else {
                            return;
                        };
                        if service.pane_continuity.writes_closed() {
                            return;
                        }
                        let now = tokio::time::Instant::now();
                        let due_ids: Vec<String> = pending
                            .iter()
                            .filter_map(|(sid, entry)| (entry.flush_at <= now).then(|| sid.clone()))
                            .collect();
                        for sid in due_ids {
                            pending.remove(&sid);
                            service.persist_session_scrollback_if_changed(&sid).await;
                        }
                        let live: HashSet<String> = service
                            .terminal_service
                            .list_sessions()
                            .into_iter()
                            .collect();
                        pending.retain(|sid, _| live.contains(sid));
                        service.scrollback_persistence.retain_live(&live);
                    }
                }
            }
        });
    }

    fn session_has_unsaved_scrollback(&self, session_id: &str) -> bool {
        if !self.should_persist_scrollback(session_id) {
            return false;
        }
        let Some((_, Some(end_seq))) = self
            .terminal_service
            .output_hub()
            .session_sequence_range(session_id)
        else {
            return false;
        };
        self.scrollback_persistence.last_saved(session_id) != Some(end_seq)
    }

    /// Flushes all dirty eligible sessions to disk on graceful daemon shutdown, bounded so a
    /// slow filesystem cannot stall exit.
    pub async fn flush_scrollback_on_shutdown(&self) {
        if !self.scrollback_persistence.enabled() || self.pane_continuity.writes_closed() {
            return;
        }
        let sessions = self.terminal_service.list_sessions();
        let flush = async {
            let mut saved = 0usize;
            for sid in sessions {
                if self.persist_session_scrollback_if_changed(&sid).await {
                    saved += 1;
                }
            }
            saved
        };
        match tokio::time::timeout(SHUTDOWN_FLUSH_TIMEOUT, flush).await {
            Ok(saved) if saved > 0 => {
                tracing::info!(
                    saved,
                    "Flushed terminal scrollback snapshots before shutdown"
                );
            }
            Ok(_) => {}
            Err(_) => {
                tracing::warn!("Timed out flushing terminal scrollback snapshots during shutdown");
            }
        }
    }

    /// Deletes on-disk scrollback snapshots for an explicitly closed session and any prior
    /// restored-from lineage IDs so closed terminal history does not linger on disk.
    pub async fn delete_scrollback_for_closed_session(&self, session_id: &str) {
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        {
            let records = self.pane_continuity.records();
            let mut current = Some(session_id.to_string());
            for _ in 0..16 {
                let Some(id) = current.take() else {
                    break;
                };
                if !seen.insert(id.clone()) {
                    break;
                }
                ids.push(id.clone());
                current = records
                    .records
                    .get(&id)
                    .and_then(|record| record.recovered_from.clone());
            }
        }
        for id in ids {
            self.scrollback_persistence.forget_tracking(&id);
            if let Err(error) = self.scrollback_persistence.store().delete(id.clone()).await {
                if !matches!(
                    error,
                    ferryx_terminal::scrollback_store::ScrollbackStoreError::InvalidSessionId(_)
                ) {
                    tracing::warn!(
                        session_id = %id,
                        %error,
                        "Failed to remove persisted scrollback snapshot on session close"
                    );
                }
            }
        }
    }

    /// Loads persisted scrollback for a cold-boot restored pane (`RestoreSpawn`), checking
    /// `recovered_from` and walking its ancestor chain (fail-closed on corrupt/future files).
    pub async fn load_restored_scrollback(
        &self,
        restore: &RestoreSpawn,
    ) -> Option<ScrollbackSnapshot> {
        if !self.scrollback_persistence.enabled() {
            return None;
        }
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        {
            let records = self.pane_continuity.records();
            let mut current = Some(restore.recovered_from.clone());
            for _ in 0..8 {
                let Some(id) = current.take() else {
                    break;
                };
                if !seen.insert(id.clone()) {
                    break;
                }
                candidates.push(id.clone());
                current = records
                    .records
                    .get(&id)
                    .and_then(|record| record.recovered_from.clone());
            }
        }
        if seen.insert(restore.session_id.clone()) {
            candidates.push(restore.session_id.clone());
        }
        for candidate in candidates {
            if let Some(snapshot) = self
                .scrollback_persistence
                .store()
                .load_for_recovery(candidate)
                .await
            {
                return Some(snapshot);
            }
        }
        None
    }
}

fn schedule_turn_end(
    pending: &mut HashMap<String, PendingFlush>,
    session_id: String,
    now: tokio::time::Instant,
) {
    let target = now + TURN_END_DEBOUNCE;
    pending
        .entry(session_id)
        .and_modify(|entry| {
            entry.flush_at = entry.flush_at.min(target);
        })
        .or_insert(PendingFlush {
            first_dirty: now,
            flush_at: target,
        });
}
