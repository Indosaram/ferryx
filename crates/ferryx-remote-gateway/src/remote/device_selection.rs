//! Per-device focus/selection state (todo 11), decoupled from the desktop's focus.
//!
//! Under the retired single-active-desktop-selection lock every remote client was bound
//! to the desktop's one focus: switching desktop focus disconnected every remote socket
//! (the "active desktop lock"). The Wave 2 model gives each remote device its own
//! selection, independent of the desktop's and of every other device's. A phone keeps
//! its session when the desktop (or another phone) moves focus; a socket bound to a
//! session closes only when *that device's own* selection changes to a different
//! session or its grant is revoked — never when the desktop or a sibling device moves.
//!
//! Desktop focus is never changed from remote: a remote selection request writes only
//! the requesting device's own [`DeviceSelection`], and the desktop's own
//! `active_selection` / `active_session` watch channels are left untouched.
//!
//! Session/pane state sync across devices is owned by the all-device-continuity-20261231
//! plan; this module supplies only its prerequisite, the per-device grant/focus model.

use std::collections::HashMap;

use ferryx_daemon_client::remote::protocol::RemoteActiveDesktopSelection;
use tokio::sync::watch;

/// What one remote device currently focuses, independent of the desktop and of every
/// other device. Built on todo 9's per-device grant model: a device may focus only a
/// session inside its grant, enforced at attach by `admit_device_selection`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeviceSelection {
    pub workspace_id: Option<String>,
    pub worktree_slug: Option<String>,
    pub worktree_label: Option<String>,
    pub session_id: Option<String>,
    pub tab_id: Option<String>,
}

impl DeviceSelection {
    fn from_selection(selection: &RemoteActiveDesktopSelection) -> Self {
        Self {
            workspace_id: selection.workspace_id.clone(),
            worktree_slug: selection.worktree_slug.clone(),
            worktree_label: selection.worktree_label.clone(),
            session_id: selection.session_id.clone(),
            tab_id: selection.tab_id.clone(),
        }
    }
}

/// One device's live selection plus the watch channel that device's focus watcher
/// subscribes to. The sender is retained so the value survives with no receiver and a
/// socket that attaches later observes the current selection instead of `None`.
struct DeviceFocusEntry {
    selection: DeviceSelection,
    tx: watch::Sender<Option<DeviceSelection>>,
}

/// Per-device focus state. Each paired device owns an entry keyed by its device id; the
/// desktop is not a device here — its own focus stays on the legacy
/// `active_selection` / `active_session` channels, which remote writes never touch.
#[derive(Default)]
pub struct DeviceFocusStore {
    entries: parking_lot::Mutex<HashMap<String, DeviceFocusEntry>>,
}

impl DeviceFocusStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// The device's current selection, if it has made one.
    pub fn selection(&self, device_id: &str) -> Option<DeviceSelection> {
        self.entries
            .lock()
            .get(device_id)
            .map(|entry| entry.selection.clone())
    }

    /// The session id the device currently focuses, if any.
    pub fn focused_session(&self, device_id: &str) -> Option<String> {
        self.entries
            .lock()
            .get(device_id)
            .and_then(|entry| entry.selection.session_id.clone())
    }

    /// Subscribe to the device's selection. A receiver created before any selection
    /// observes `None`; `send_replace` keeps the latest value so a receiver created
    /// after observes the current one. The returned receiver never parks: the watcher
    /// loop drives off `changed()` only, so a socket bound while the device has not
    /// selected yet still closes on the first later selection (the rust-remote.md
    /// `pending()` leak class).
    pub fn watch(&self, device_id: &str) -> watch::Receiver<Option<DeviceSelection>> {
        let mut entries = self.entries.lock();
        let entry = entries.entry(device_id.to_string()).or_insert_with(|| {
            let (tx, _) = watch::channel(None);
            DeviceFocusEntry {
                selection: DeviceSelection::default(),
                tx,
            }
        });
        entry.tx.subscribe()
    }

    /// Set the device's own selection. Never touches the desktop's
    /// `active_selection` / `active_session` channels: the desktop's focus is
    /// invariant under remote selection.
    pub fn set(&self, device_id: &str, selection: DeviceSelection) {
        let mut entries = self.entries.lock();
        let entry = entries.entry(device_id.to_string()).or_insert_with(|| {
            let (tx, _) = watch::channel(None);
            DeviceFocusEntry {
                selection: DeviceSelection::default(),
                tx,
            }
        });
        entry.selection = selection.clone();
        entry.tx.send_replace(Some(selection));
    }

    /// Seed the device's selection from a desktop-shaped selection payload (the
    /// `select_workspace` request). Only the focus fields are taken; the desktop's
    /// attention/tab inventory is not the device's.
    pub fn set_from_selection(&self, device_id: &str, selection: &RemoteActiveDesktopSelection) {
        self.set(device_id, DeviceSelection::from_selection(selection));
    }

    /// Clear the device's own selection. Desktop focus is unaffected.
    pub fn clear(&self, device_id: &str) {
        let mut entries = self.entries.lock();
        if let Some(entry) = entries.get_mut(device_id) {
            entry.selection = DeviceSelection::default();
            entry.tx.send_replace(None);
        }
    }

    /// Drop every selection entry for a revoked/unpaired device so its focus state does
    /// not outlive the pairing. Safe to call for a device with no entry.
    pub fn remove(&self, device_id: &str) {
        self.entries.lock().remove(device_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::server::watch_device_session_focus;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    fn sel(session_id: &str) -> DeviceSelection {
        DeviceSelection {
            workspace_id: Some("ws".to_string()),
            worktree_slug: None,
            worktree_label: None,
            session_id: Some(session_id.to_string()),
            tab_id: None,
        }
    }

    /// Spawns the watcher on a receiver subscribed before `act`, deterministically: the
    /// spawned task borrows once (marking the pre-`act` value as seen) and signals
    /// readiness before `act` runs, so `changed()` inside the watcher observes only the
    /// `act` mutation. Returns the join handle and the close flag.
    async fn spawn_watcher(
        store: &DeviceFocusStore,
        device_id: &str,
        target_session: &str,
        act: impl FnOnce(),
    ) -> (tokio::task::JoinHandle<()>, Arc<AtomicBool>) {
        let mut rx = store.watch(device_id);
        let closed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&closed);
        let target = target_session.to_string();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        let watcher = tokio::spawn(async move {
            // Establish the pre-act value as seen, then hand control back so `act`
            // cannot run before this receiver's cursor is past it.
            let _ = rx.borrow();
            let _ = ready_tx.send(());
            watch_device_session_focus(rx, &target, move || flag.store(true, Ordering::SeqCst))
                .await;
        });
        ready_rx.await.expect("watcher signals readiness");
        act();
        (watcher, closed)
    }

    /// The watcher must close the socket after `act`.
    async fn watcher_closed(
        store: &DeviceFocusStore,
        device_id: &str,
        target_session: &str,
        act: impl FnOnce(),
    ) -> bool {
        let (watcher, closed) = spawn_watcher(store, device_id, target_session, act).await;
        tokio::time::timeout(Duration::from_secs(5), watcher)
            .await
            .expect("watcher must terminate, never park")
            .expect("watcher task");
        closed.load(Ordering::SeqCst)
    }

    /// The watcher must NOT close the socket after `act`; assert it stays open across a
    /// bounded window, then abort the parked watcher (a parked watcher is not a leak —
    /// it terminates as soon as the device's own selection later moves).
    async fn watcher_survives(
        store: &DeviceFocusStore,
        device_id: &str,
        target_session: &str,
        act: impl FnOnce(),
    ) -> bool {
        let (watcher, closed) = spawn_watcher(store, device_id, target_session, act).await;
        // Bounded negative assertion: the watcher must not close within the window. A
        // timeout means it stayed parked on the unchanged selection, as intended; the
        // parked task ends with the test runtime.
        let _ = tokio::time::timeout(Duration::from_millis(200), watcher).await;
        closed.load(Ordering::SeqCst)
    }

    #[tokio::test]
    async fn device_a_selection_change_does_not_close_device_b_socket() {
        // Phone A focuses session-1, phone B focuses session-2. A moving to session-3
        // must not close B's socket on session-2: selections are independent.
        let store = DeviceFocusStore::new();
        store.set("phone-a", sel("session-1"));
        store.set("phone-b", sel("session-2"));
        let store = Arc::new(store);

        let b_store = Arc::clone(&store);
        let b_closed = watcher_survives(&b_store, "phone-b", "session-2", {
            let store = Arc::clone(&store);
            move || {
                store.set("phone-a", sel("session-3"));
            }
        })
        .await;
        assert!(
            !b_closed,
            "device A moving focus must not close device B's socket"
        );
        assert_eq!(
            store.focused_session("phone-b").as_deref(),
            Some("session-2")
        );
    }

    #[tokio::test]
    async fn socket_closes_when_own_device_selection_moves_to_a_different_session() {
        // Fail-closed: the device's own selection moving to a different session closes
        // its socket bound to the previous one.
        let store = DeviceFocusStore::new();
        store.set("phone", sel("session-1"));
        let closed = watcher_closed(&store, "phone", "session-1", || {
            store.set("phone", sel("session-2"));
        })
        .await;
        assert!(closed, "own selection moving away must close the socket");
    }

    #[tokio::test]
    async fn cleared_selection_does_not_close_the_socket() {
        // A cleared selection (None) is not "focus moved away": the upgrade gate admits
        // a device before it has selected, so clearing must not drop the socket.
        let store = DeviceFocusStore::new();
        store.set("phone", sel("session-1"));
        let closed = watcher_survives(&store, "phone", "session-1", || {
            store.clear("phone");
        })
        .await;
        assert!(!closed, "clearing the selection must not close the socket");
    }

    #[tokio::test]
    async fn watcher_bound_before_any_selection_closes_on_first_selection_no_leak() {
        // The rust-remote.md leak class: a socket bound while the device has no
        // selection must not park forever. The watcher drives off `changed()` only, so
        // the device's first later selection naming a different session still closes it.
        let store = DeviceFocusStore::new();
        let closed = watcher_closed(&store, "phone", "session-1", || {
            store.set("phone", sel("session-2"));
        })
        .await;
        assert!(
            closed,
            "a watcher bound before any selection must close on the first selection, not leak"
        );
    }

    #[tokio::test]
    async fn remove_drops_focus_state_and_closes_its_socket() {
        // Revocation (todo 9 hook drops the entry) closes the sender: the watcher's
        // `changed()` errors out and it terminates rather than parking. With the entry
        // gone the device holds no focus.
        let store = DeviceFocusStore::new();
        store.set("phone", sel("session-1"));
        watcher_closed(&store, "phone", "session-1", || {
            store.remove("phone");
        })
        .await;
        assert!(store.focused_session("phone").is_none());
    }

    #[test]
    fn remote_selection_never_touches_desktop_focus_channels() {
        // Desktop-focus invariant (IS-4): the per-device store has no handle to the
        // desktop's `active_selection`/`active_session` channels at all, so a remote
        // selection cannot move desktop focus. The store records only the device's own
        // focus fields from a desktop-shaped selection payload.
        let store = DeviceFocusStore::new();
        let desktop_shaped = RemoteActiveDesktopSelection {
            workspace_id: Some("ws".to_string()),
            session_id: Some("session-9".to_string()),
            tab_id: Some("tab-1".to_string()),
            ..RemoteActiveDesktopSelection::default()
        };
        store.set_from_selection("phone", &desktop_shaped);
        let recorded = store.selection("phone").expect("selection recorded");
        assert_eq!(recorded.session_id.as_deref(), Some("session-9"));
        assert_eq!(recorded.tab_id.as_deref(), Some("tab-1"));
        assert_eq!(recorded.workspace_id.as_deref(), Some("ws"));
        // A sibling device holds no selection from this device's remote select.
        assert!(store.selection("other-device").is_none());
    }
}
